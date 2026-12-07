//! Full in-memory search engine for serve mode — the Everything-style route:
//! queries never touch the database, they run against compact sorted arrays
//! and SIMD scans.
//!
//! Layout (56-byte packed `Entry` + string arenas + a per-entry allocated-size
//! section, ≈1 GB for 4M files):
//! * one packed `Entry` per file (id, arena offsets, size, timestamps, flags)
//! * `paths` (original case, for display + CI prefix search),
//!   `names` (lowercased, for substring/glob scans),
//!   `revs` (reversed lowercased names, for suffix binary search)
//! * sorted permutations: `by_path` (CI order), `by_rev`, `by_size`,
//!   `by_mtime`, `by_ctime`, `by_frn` (FRN order — the monitor's delete
//!   lookup) — all queries reduce to two binary searches
//!   (partition points) over one of these
//!
//! All query-language terms evaluate in memory.
//!
//! Known divergence: path CI ordering folds ASCII case only; non-ASCII
//! letters with Unicode case (É/Ö/ü) compare bytewise. Extremely rare in
//! Windows paths.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

use crate::EntryMeta;
use crate::Hit;
use crate::basename;
use crate::lower_rev;
use crate::query::{Query, Term};

/// Dump file magic + format version. v2 pads every section to 8-byte
/// alignment so the file can be memory-mapped and viewed in place (zero-copy
/// loading); v1 had unaligned sections and is rejected. v3 adds the `by_frn`
/// permutation section (FRN → entry binary search for the monitor). v4 adds
/// the `name_offs` / `path_offs` accelerator arrays (arena-offset → entry
/// mapping, enabling whole-arena SIMD scans). v5 adds the trigram index
/// (`trigrams` / `trig_offs` / `trig_posts`) for O(posting) substring
/// candidate generation. v6 appends the `alloc` section (per-entry allocated
/// cluster bytes, one u64 each) for WizTree-style disk-usage totals. Older
/// dumps stay loadable: v3 rebuilds the accelerator arrays in memory, v3/v4
/// fall back to arena scans, and pre-v6 dumps report `allocated = size`
/// (approximation — only a fresh `fer index` recovers true cluster counts).
const MAGIC: &[u8; 8] = b"FERIDX01";
const FORMAT_VERSION: u32 = 6;

/// Fixed dump section order: entries, paths, names, revs, the six sorted
/// permutations, the six id lists, `by_frn`, `name_offs`, `path_offs`, the
/// trigram index (`trigrams` sorted-unique u32, `trig_offs` cumulative
/// u32 posting offsets, `trig_posts` ascending entry indices), then `alloc`
/// (u64 allocated bytes per entry, v6). The header stores byte offsets for
/// each section plus the total file length (SEC+1 table entries), followed by
/// the six id-list element counts — logical lengths come from these, so
/// inter-section alignment padding never leaks into the data.
const SEC: usize = 23;
const HDR_LEN: usize = 32 + (SEC + 1) * 8 + 6 * 4; // 248
/// v3 layout constants (no accelerator/trigram sections) for
/// backward-compatible loading: existing dumps keep working without an
/// immediate rebuild.
const SEC_V3: usize = 17;
const HDR_LEN_V3: usize = 32 + (SEC_V3 + 1) * 8 + 6 * 4; // 200
/// v4 layout (accelerator arrays, no trigram index): loads with mapped
/// accelerators and arena-scan fallback for substrings.
const SEC_V4: usize = 19;
const HDR_LEN_V4: usize = 32 + (SEC_V4 + 1) * 8 + 6 * 4; // 216
/// v5 layout (trigram index, no alloc section): loads zero-copy, `allocated`
/// falls back to the logical size.
const SEC_V5: usize = 22;
const HDR_LEN_V5: usize = 32 + (SEC_V5 + 1) * 8 + 6 * 4; // 240

/// Packed, dump-stable 56-byte record. Field order groups the u64s so there
/// is no interior padding; the dump is written/read as raw little-endian
/// sections, so this layout is part of the on-disk format.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Entry {
    size: u64,
    mtime: i64,
    ctime: i64,
    frn: u64,
    id: u32,
    path_off: u32,
    name_off: u32,
    rev_off: u32,
    path_len: u16,
    name_len: u16,
    rev_len: u16,
    flags: u8,
    is_dir: u8,
}

const _: () = assert!(std::mem::size_of::<Entry>() == 56);

/// Streaming builder: feeds (path, meta) into the compact structure; IDs are
/// assigned sequentially and FRNs carried for the monitor.
#[derive(Default)]
pub struct MemBuilder {
    entries: Vec<Entry>,
    paths: Vec<u8>,
    names: Vec<u8>,
    revs: Vec<u8>,
    alloc: Vec<u64>,
}

impl MemBuilder {
    pub fn push(&mut self, path: &str, meta: EntryMeta) {
        let id = self.entries.len() as u32;
        let name = basename(path);
        let po = self.paths.len() as u32;
        self.paths.extend_from_slice(path.as_bytes());
        let no = self.names.len() as u32;
        let ro = self.revs.len() as u32;
        let (name_len, rev_len) = if name.is_ascii() {
            // ASCII is the common path: fold and reverse directly into the
            // arenas, avoiding two temporary Strings per indexed entry.
            self.names
                .extend(name.as_bytes().iter().map(u8::to_ascii_lowercase));
            self.revs
                .extend(name.as_bytes().iter().rev().map(u8::to_ascii_lowercase));
            (name.len(), name.len())
        } else {
            // Preserve the existing Unicode case/reversal semantics for the
            // uncommon non-ASCII path.
            let name_l = name.to_lowercase();
            let rev = lower_rev(&name_l);
            self.names.extend_from_slice(name_l.as_bytes());
            self.revs.extend_from_slice(rev.as_bytes());
            (name_l.len(), rev.len())
        };
        self.entries.push(Entry {
            id,
            path_off: po,
            path_len: path.len() as u16,
            name_off: no,
            name_len: name_len as u16,
            rev_off: ro,
            rev_len: rev_len as u16,
            size: meta.size,
            mtime: meta.mtime,
            ctime: meta.ctime,
            flags: meta.flags,
            is_dir: meta.is_dir as u8,
            frn: meta.frn.unwrap_or(0),
        });
        self.alloc.push(meta.allocated);
    }

    pub fn finish(self) -> MemIndex {
        finalize(self.entries, self.paths, self.names, self.revs, self.alloc)
    }

    /// Append an entry whose arena strings are already materialized (the
    /// monitor's flush fast path): no basename extraction, no case
    /// folding/reversal, no String allocations — bytes are copied straight
    /// out of the old index's arenas.
    pub(crate) fn push_arena(&mut self, path: &[u8], name_l: &[u8], rev: &[u8], meta: EntryMeta) {
        let id = self.entries.len() as u32;
        let po = self.paths.len() as u32;
        self.paths.extend_from_slice(path);
        let no = self.names.len() as u32;
        self.names.extend_from_slice(name_l);
        let ro = self.revs.len() as u32;
        self.revs.extend_from_slice(rev);
        self.entries.push(Entry {
            id,
            path_off: po,
            path_len: path.len() as u16,
            name_off: no,
            name_len: name_l.len() as u16,
            rev_off: ro,
            rev_len: rev.len() as u16,
            size: meta.size,
            mtime: meta.mtime,
            ctime: meta.ctime,
            flags: meta.flags,
            is_dir: meta.is_dir as u8,
            frn: meta.frn.unwrap_or(0),
        });
        self.alloc.push(meta.allocated);
    }
}

pub struct MemIndex {
    _keep: Keep,
    sec: Sections,
    /// Lazily computed byte histograms of the name/path arenas — the glob
    /// prefilter picks the rarest literal byte as its seed so 1-byte-run
    /// patterns (`a?c`) scan the fewest candidates. Computed once per process
    /// on first use.
    name_freq: OnceLock<[u32; 256]>,
    path_freq: OnceLock<[u32; 256]>,
    /// Entry ids whose Unicode-lowercased name order differs from the public
    /// ASCII-only display order. Built only for a broad name-sorted page.
    name_order_exceptions: OnceLock<Vec<u32>>,
}

/// What keeps the section memory alive. `Owned` holds the Vecs produced by
/// finalize (their heap buffers are stable across moves, so the raw pointers
/// in `Sections` stay valid); `Mapped` holds the mmap of a dump file plus, for
/// v3 dumps, the accelerator arrays rebuilt in memory (their heap buffers are
/// likewise stable). (Payloads are ownership anchors only — the live data is
/// reached through the `Sections` views — hence the dead_code allow.)
#[allow(dead_code, clippy::large_enum_variant)]
enum Keep {
    Owned(OwnedData),
    Mapped(MappedData),
}

/// v3 compatibility payload: the two accelerator arrays derived from the
/// id-ordered entries section (arena offsets are monotone there), plus —
/// after `fer upgrade` — the trigram index rebuilt in memory.
#[derive(Default)]
struct AuxAccel {
    name_offs: Vec<u32>,
    path_offs: Vec<u32>,
    trig: Option<(Vec<u32>, Vec<u32>, Vec<u32>)>,
}

/// Ownership anchor for dump-backed indexes: the mmap keeps every mapped
/// section alive, and `aux` (v3 dumps only) keeps the rebuilt accelerator
/// arrays alive. Neither field is read directly — the live data is reached
/// through the `Sections` views.
#[allow(dead_code)]
struct MappedData {
    mmap: memmap2::Mmap,
    aux: Option<AuxAccel>,
}

#[derive(Default)]
struct OwnedData {
    entries: Vec<Entry>,
    paths: Vec<u8>,
    names: Vec<u8>,
    revs: Vec<u8>,
    by_path: Vec<u32>,
    by_name: Vec<u32>,
    by_rev: Vec<u32>,
    by_size: Vec<u32>,
    by_mtime: Vec<u32>,
    by_ctime: Vec<u32>,
    by_frn: Vec<u32>,
    dir_ids: Vec<u32>,
    file_ids: Vec<u32>,
    hidden_ids: Vec<u32>,
    system_ids: Vec<u32>,
    readonly_ids: Vec<u32>,
    reparse_ids: Vec<u32>,
    name_offs: Vec<u32>,
    path_offs: Vec<u32>,
    trigrams: Vec<u32>,
    trig_offs: Vec<u32>,
    trig_posts: Vec<u32>,
    alloc: Vec<u64>,
}

/// Immutable pointer+len slice view. Backed either by the owned Vecs or by the
/// mmap'd dump; read-only after construction. Send/Sync are implemented
/// manually because raw pointers are !Send — soundness rests on the sections
/// never being mutated or reallocated once published (MemIndex is read-only).
#[derive(Clone, Copy)]
struct View<T> {
    ptr: *const T,
    len: usize,
}

unsafe impl<T: Send + Sync> Send for View<T> {}
unsafe impl<T: Send + Sync> Sync for View<T> {}

impl<T> View<T> {
    fn from_slice(s: &[T]) -> Self {
        View {
            ptr: s.as_ptr(),
            len: s.len(),
        }
    }
    fn slice(&self) -> &[T] {
        // SAFETY: the pointer/len were captured from a live allocation (owned
        // Vec or mapping) that `Keep` still owns, and are never mutated.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl<T> std::ops::Deref for View<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        self.slice()
    }
}

impl<'a, T> IntoIterator for &'a View<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.slice().iter()
    }
}

/// The sixteen dump sections as views; `MemIndex` derefs to this, so query
/// code reads `self.entries` etc. exactly as if they were owned slices.
/// (`pub` only because `Deref` exposes it in the public interface.)
#[derive(Clone, Copy)]
pub struct Sections {
    entries: View<Entry>,
    paths: View<u8>,
    names: View<u8>,
    revs: View<u8>,
    by_path: View<u32>,
    by_name: View<u32>,
    by_rev: View<u32>,
    by_size: View<u32>,
    by_mtime: View<u32>,
    by_ctime: View<u32>,
    dir_ids: View<u32>,
    file_ids: View<u32>,
    hidden_ids: View<u32>,
    system_ids: View<u32>,
    readonly_ids: View<u32>,
    reparse_ids: View<u32>,
    by_frn: View<u32>,
    name_offs: View<u32>,
    path_offs: View<u32>,
    trigrams: View<u32>,
    trig_offs: View<u32>,
    trig_posts: View<u32>,
    /// v6 only: per-entry allocated bytes (`None` for pre-v6 dumps — the
    /// metadata path then falls back to the logical size).
    alloc: Option<View<u64>>,
}

impl std::ops::Deref for MemIndex {
    type Target = Sections;
    fn deref(&self) -> &Sections {
        &self.sec
    }
}

/// Sort key for [`MemIndex::hits_sorted`] and the `/api/search?...&sort=`
/// knob. The variants mirror the [`Hit`] fields one-to-one, so a caller names
/// the field it wants to order by.
///
/// This is the single source of truth for the wire vocabulary: the CLI parses
/// `--sort` with [`SortKey::parse`], the server forwards it verbatim, and the
/// GUI re-exports this type instead of keeping its own copy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SortKey {
    #[default]
    Name,
    Path,
    Size,
    Allocated,
    Mtime,
    Ctime,
}

impl SortKey {
    /// Canonical wire spellings, in documentation order.
    pub const ALL: [SortKey; 6] = [
        SortKey::Name,
        SortKey::Path,
        SortKey::Size,
        SortKey::Allocated,
        SortKey::Mtime,
        SortKey::Ctime,
    ];

    /// Parse a wire spelling (ASCII case-insensitive). `None` for anything
    /// unknown — the caller decides whether that is a hard error.
    pub fn parse(s: &str) -> Option<SortKey> {
        match s.to_ascii_lowercase().as_str() {
            "name" => Some(SortKey::Name),
            "path" => Some(SortKey::Path),
            "size" => Some(SortKey::Size),
            "allocated" => Some(SortKey::Allocated),
            "mtime" => Some(SortKey::Mtime),
            "ctime" => Some(SortKey::Ctime),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SortKey::Name => "name",
            SortKey::Path => "path",
            SortKey::Size => "size",
            SortKey::Allocated => "allocated",
            SortKey::Mtime => "mtime",
            SortKey::Ctime => "ctime",
        }
    }

    /// Order two [`Hit`]s by this key; `desc` reverses the key **only**, so
    /// the tie-break stays ascending in both directions.
    ///
    /// The tie-break is the raw path bytes — a total order over distinct
    /// paths. That matters beyond tidiness: the overlay merge in
    /// `server.rs` picks a top-N from the delta and dump sides separately and
    /// then re-sorts the pool, and that is only the union's true top-N if both
    /// sides share one total order. [`MemIndex::cmp_entries`] is the
    /// entry-side twin of this function; the two must stay in lockstep.
    pub fn cmp_hits(self, a: &Hit, b: &Hit, desc: bool) -> Ordering {
        let mut c = match self {
            SortKey::Name => ci_cmp(
                basename_bytes(a.path.as_bytes()),
                basename_bytes(b.path.as_bytes()),
            ),
            SortKey::Path => ci_cmp(a.path.as_bytes(), b.path.as_bytes()),
            SortKey::Size => a.size.cmp(&b.size),
            SortKey::Allocated => a.allocated.cmp(&b.allocated),
            SortKey::Mtime => a.mtime.cmp(&b.mtime),
            SortKey::Ctime => a.ctime.cmp(&b.ctime),
        };
        if desc {
            c = c.reverse();
        }
        c.then_with(|| a.path.as_bytes().cmp(b.path.as_bytes()))
    }
}

impl MemIndex {
    /// Serialize the finished index (packed entries + arenas + permutations)
    /// as one contiguous dump. Written to a temp file then renamed, so a crash
    /// either leaves the previous dump or no dump at all.
    pub fn save(&self, path: &Path) -> Result<()> {
        let n = self.entries.len();
        anyhow::ensure!(
            n <= u32::MAX as usize,
            "too many entries for the dump format"
        );
        // The default index dir (%LOCALAPPDATA%\file-engine-rust) does not
        // exist on a fresh machine — create it (and any missing ancestors)
        // instead of failing "The system cannot find the path specified".
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating index directory {}", parent.display()))?;
        }
        let mut tmp = std::ffi::OsString::from(path.as_os_str());
        tmp.push(".tmp");
        let mut tmp = PathBuf::from(tmp);
        let file = match File::create(&tmp) {
            Ok(f) => f,
            Err(e) => {
                // A stale temp file held open by a crashed run makes the fixed
                // ".tmp" name unusable, and Windows reports that as a plain
                // ACCESS_DENIED. Say exactly what the path looks like, then fall
                // back to a pid-unique name so one leftover file cannot block
                // every future index run.
                eprintln!(
                    "[save] File::create({}) failed: {e:?}; exists={} is_file={} is_dir={} \
                     parent_exists={} cwd={:?} pid={} elevated={}",
                    tmp.display(),
                    tmp.exists(),
                    tmp.is_file(),
                    tmp.is_dir(),
                    tmp.parent().map(|p| p.exists()).unwrap_or(false),
                    std::env::current_dir().ok(),
                    std::process::id(),
                    crate::is_elevated()
                );
                let mut alt = tmp.clone().into_os_string();
                alt.push(format!(".{}", std::process::id()));
                tmp = PathBuf::from(alt);
                eprintln!("[save] retrying with {}", tmp.display());
                File::create(&tmp)
                    .with_context(|| format!("creating temp dump (retry) {}", tmp.display()))?
            }
        };
        let mut w = BufWriter::with_capacity(1 << 21, file);
        let mut offs = [0u64; SEC + 1];
        w.write_all(&[0u8; HDR_LEN])?; // header placeholder, rewritten below
        let mut off = HDR_LEN as u64;
        // Pre-v6 dumps loaded in memory have no alloc section; upgrading them
        // writes the size-fallback approximation (only `fer index` recovers
        // true cluster counts from the $MFT).
        let alloc_fallback: Option<Vec<u64>> = self
            .sec
            .alloc
            .is_none()
            .then(|| self.entries.slice().iter().map(|e| e.size).collect());
        let alloc_bytes: &[u64] = match &self.sec.alloc {
            Some(a) => a.slice(),
            None => alloc_fallback.as_deref().expect("fallback built above"),
        };
        let secs: [&[u8]; SEC] = [
            pod_bytes(&self.entries),
            &self.paths,
            &self.names,
            &self.revs,
            pod_bytes(&self.by_path),
            pod_bytes(&self.by_name),
            pod_bytes(&self.by_rev),
            pod_bytes(&self.by_size),
            pod_bytes(&self.by_mtime),
            pod_bytes(&self.by_ctime),
            pod_bytes(&self.dir_ids),
            pod_bytes(&self.file_ids),
            pod_bytes(&self.hidden_ids),
            pod_bytes(&self.system_ids),
            pod_bytes(&self.readonly_ids),
            pod_bytes(&self.reparse_ids),
            pod_bytes(&self.by_frn),
            pod_bytes(&self.name_offs),
            pod_bytes(&self.path_offs),
            pod_bytes(&self.trigrams),
            pod_bytes(&self.trig_offs),
            pod_bytes(&self.trig_posts),
            pod_bytes(alloc_bytes),
        ];
        for (i, bytes) in secs.into_iter().enumerate() {
            offs[i] = off;
            w.write_all(bytes)?;
            off += bytes.len() as u64;
            // pad to 8-byte alignment so the dump can be mmap-viewed in place
            let pad = (8 - (off as usize) % 8) % 8;
            w.write_all(&[0u8; 8][..pad])?;
            off += pad as u64;
        }
        offs[SEC] = off;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mut hdr = Vec::with_capacity(HDR_LEN);
        hdr.extend_from_slice(MAGIC);
        hdr.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        hdr.extend_from_slice(&(n as u32).to_le_bytes());
        hdr.extend_from_slice(&now.to_le_bytes()); // created (informational)
        hdr.extend_from_slice(&0i64.to_le_bytes()); // reserved
        for o in offs {
            hdr.extend_from_slice(&o.to_le_bytes());
        }
        for c in [
            self.dir_ids.len(),
            self.file_ids.len(),
            self.hidden_ids.len(),
            self.system_ids.len(),
            self.readonly_ids.len(),
            self.reparse_ids.len(),
        ] {
            hdr.extend_from_slice(&(c as u32).to_le_bytes());
        }
        let mut file = w.into_inner()?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&hdr)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Load a dump written by [`MemIndex::save`] — zero-copy: the file is
    /// memory-mapped and every section becomes a view over the mapping, so
    /// queries page in only the pages they touch (a ~1 GB index loads in
    /// ~1 ms). The mapping is kept alive by the returned index and unmapped
    /// when it is dropped.
    pub fn load_dump(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let mmap = unsafe { memmap2::MmapOptions::new().map(&file)? };
        let buf: &[u8] = &mmap;
        if buf.len() < HDR_LEN_V3 || buf[0..8] != *MAGIC {
            bail!("not a FERIDX dump: {}", path.display());
        }
        let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        if !(3..=FORMAT_VERSION).contains(&version) {
            bail!(
                "dump format v{version} unsupported (want v{FORMAT_VERSION} or v3-v{}) — re-run `fer index`",
                FORMAT_VERSION - 1
            );
        }
        let (sec, hdr_len) = match version {
            3 => (SEC_V3, HDR_LEN_V3),
            4 => (SEC_V4, HDR_LEN_V4),
            5 => (SEC_V5, HDR_LEN_V5),
            _ => (SEC, HDR_LEN),
        };
        let n = u32::from_le_bytes(buf[12..16].try_into().unwrap()) as usize;
        let mut offs = [0u64; SEC + 1];
        for (i, o) in offs.iter_mut().enumerate().take(sec + 1) {
            *o = u64::from_le_bytes(buf[32 + i * 8..40 + i * 8].try_into().unwrap());
        }
        let mut counts = [0usize; 6];
        for (i, c) in counts.iter_mut().enumerate() {
            *c = u32::from_le_bytes(
                buf[32 + (sec + 1) * 8 + i * 4..32 + (sec + 1) * 8 + (i + 1) * 4]
                    .try_into()
                    .unwrap(),
            ) as usize;
        }
        // Section sizes: entries are 56B (always 8-divisible, exact check);
        // u32 sections may carry up to 7 bytes of alignment padding when
        // n*4 isn't a multiple of 8, so use the padded bound.
        let padded = |bytes: u64, logical: usize| {
            bytes as usize >= logical && (bytes as usize - logical) < 8
        };
        anyhow::ensure!(
            offs[0] == hdr_len as u64
                && offs[sec] == len
                && offs[..sec].windows(2).all(|w| w[0] <= w[1])
                && offs.iter().take(sec).all(|o| o % 8 == 0)
                && (offs[1] - offs[0]) as usize == n * std::mem::size_of::<Entry>()
                && padded(offs[17] - offs[16], n * 4)
                && (version == 3 || padded(offs[18] - offs[17], n * 4))
                && (version < 6 || padded(offs[23] - offs[22], n * 8))
                && counts[0] + counts[1] == n,
            "dump layout corrupt: {}",
            path.display()
        );
        let view = |i: usize| -> &[u8] { &buf[offs[i] as usize..offs[i + 1] as usize] };
        let view_at =
            |start: u64, len: usize| -> &[u8] { &buf[start as usize..start as usize + len] };
        // SAFETY (view_of): each section starts 8-byte aligned; Entry/u32/u8
        // have no invalid bit patterns.
        fn view_of<T>(b: &[u8]) -> View<T> {
            View {
                ptr: b.as_ptr().cast::<T>(),
                len: b.len() / std::mem::size_of::<T>(),
            }
        }
        let entry_bytes = n * std::mem::size_of::<Entry>();
        let perm_bytes = n * 4;
        // Arena-span sanity. The layout check above only proves the sections
        // are where the header says; a corrupt path/name length would still
        // make every consumer walk a bogus (up to 64 KB) slice per entry —
        // the monitor's flush then copies that into a fresh arena and dies on
        // a tens-of-GB allocation. Cheap O(n) check, run on every load.
        {
            let entries_view: View<Entry> = view_of(view_at(offs[0], entry_bytes));
            let entries = entries_view.slice();
            let paths_len = (offs[2] - offs[1]) as usize;
            let names_len = (offs[3] - offs[2]) as usize;
            let revs_len = (offs[4] - offs[3]) as usize;
            anyhow::ensure!(
                entries.iter().enumerate().all(|(i, e)| e.id == i as u32),
                "dump entry ids are not dense: {}",
                path.display()
            );
            anyhow::ensure!(
                entries.iter().all(|e| {
                    e.path_off as usize + e.path_len as usize <= paths_len
                        && e.name_off as usize + e.name_len as usize <= names_len
                        && e.rev_off as usize + e.rev_len as usize <= revs_len
                }),
                "dump arena spans corrupt (entry offsets/lengths out of range): {}",
                path.display()
            );
        }
        // v3 dumps predate the accelerator arrays: rebuild them in memory from
        // the id-ordered entries section (arena offsets are monotone there).
        let aux = if version == 3 {
            let entries_view: View<Entry> = view_of(view_at(offs[0], entry_bytes));
            let mut acc = AuxAccel {
                name_offs: Vec::with_capacity(n),
                path_offs: Vec::with_capacity(n),
                trig: None,
            };
            for e in entries_view.slice() {
                acc.name_offs.push(e.name_off);
                acc.path_offs.push(e.path_off);
            }
            eprintln!(
                "fer: loaded v3 dump (accelerator arrays rebuilt in memory) — run `fer upgrade` for the v5 trigram index, or `fer index` for a full refresh"
            );
            Some(acc)
        } else {
            None
        };
        let name_offs = match &aux {
            Some(a) => View::from_slice(&a.name_offs),
            None => view_of(view_at(offs[17], perm_bytes)),
        };
        let path_offs = match &aux {
            Some(a) => View::from_slice(&a.path_offs),
            None => view_of(view_at(offs[18], perm_bytes)),
        };
        // Trigram sections exist from v5; older dumps fall back to the
        // whole-arena scan path (empty views).
        let (trigrams, trig_offs, trig_posts) = if version >= 5 {
            (
                view_of(view_at(offs[19], (offs[20] - offs[19]) as usize)),
                view_of(view_at(offs[20], (offs[21] - offs[20]) as usize)),
                view_of(view_at(offs[21], (offs[22] - offs[21]) as usize)),
            )
        } else {
            (
                View::<u32>::from_slice(&[]),
                View::<u32>::from_slice(&[]),
                View::<u32>::from_slice(&[]),
            )
        };
        // v6 only: per-entry allocated bytes (pre-v6 dumps fall back to size).
        let alloc = if version >= 6 {
            Some(view_of(view_at(offs[22], n * 8)))
        } else {
            None
        };
        let sec = Sections {
            entries: view_of(view_at(offs[0], entry_bytes)),
            paths: view_of(view(1)),
            names: view_of(view(2)),
            revs: view_of(view(3)),
            by_path: view_of(view_at(offs[4], perm_bytes)),
            by_name: view_of(view_at(offs[5], perm_bytes)),
            by_rev: view_of(view_at(offs[6], perm_bytes)),
            by_size: view_of(view_at(offs[7], perm_bytes)),
            by_mtime: view_of(view_at(offs[8], perm_bytes)),
            by_ctime: view_of(view_at(offs[9], perm_bytes)),
            dir_ids: view_of(view_at(offs[10], counts[0] * 4)),
            file_ids: view_of(view_at(offs[11], counts[1] * 4)),
            hidden_ids: view_of(view_at(offs[12], counts[2] * 4)),
            system_ids: view_of(view_at(offs[13], counts[3] * 4)),
            readonly_ids: view_of(view_at(offs[14], counts[4] * 4)),
            reparse_ids: view_of(view_at(offs[15], counts[5] * 4)),
            by_frn: view_of(view_at(offs[16], perm_bytes)),
            name_offs,
            path_offs,
            trigrams,
            trig_offs,
            trig_posts,
            alloc,
        };
        Ok(MemIndex {
            _keep: Keep::Mapped(MappedData { mmap, aux }),
            sec,
            name_freq: OnceLock::new(),
            path_freq: OnceLock::new(),
            name_order_exceptions: OnceLock::new(),
        })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Number of distinct trigrams in the index (0 when absent — v3/v4 dumps).
    pub fn trigram_count(&self) -> usize {
        self.trigrams.len()
    }

    /// Rebuild the trigram index in memory when it is missing (v3/v4 dumps)
    /// and repoint the section views at the new arrays. The arrays live in
    /// the `Keep` anchor (OwnedData fields or the MappedData aux slot).
    /// Returns false when the index was already present. `fer upgrade` uses
    /// this for a format-only migration — no admin, no MFT re-read; a later
    /// `save()` then rewrites the dump as v5.
    pub fn build_missing_trigrams(&mut self) -> bool {
        if !self.trigrams.is_empty() {
            return false;
        }
        let (t, o, p) = build_trigrams(self.names.slice(), self.entries.slice());
        let (tv, ov, pv) = match &mut self._keep {
            Keep::Owned(owned) => {
                owned.trigrams = t;
                owned.trig_offs = o;
                owned.trig_posts = p;
                (
                    View::from_slice(&owned.trigrams),
                    View::from_slice(&owned.trig_offs),
                    View::from_slice(&owned.trig_posts),
                )
            }
            Keep::Mapped(mapped) => {
                let aux = mapped.aux.get_or_insert_with(AuxAccel::default);
                aux.trig = Some((t, o, p));
                let trig = aux.trig.as_ref().expect("just set");
                (
                    View::from_slice(&trig.0),
                    View::from_slice(&trig.1),
                    View::from_slice(&trig.2),
                )
            }
        };
        self.sec.trigrams = tv;
        self.sec.trig_offs = ov;
        self.sec.trig_posts = pv;
        true
    }

    /// Number of directory entries (from the precomputed id lists, no scan).
    pub fn dir_count(&self) -> usize {
        self.dir_ids.len()
    }

    /// Number of file entries (from the precomputed id lists, no scan).
    pub fn file_count(&self) -> usize {
        self.file_ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Path of entry `i` reconstructed from the arena (display casing).
    pub fn path_at(&self, i: usize) -> String {
        let e = &self.entries[i];
        String::from_utf8_lossy(
            &self.paths[e.path_off as usize..(e.path_off as usize + e.path_len as usize)],
        )
        .into_owned()
    }

    /// Arena bytes of entry `i`'s path / lowercased name / reversed name
    /// (zero-allocation views — the monitor's flush fast path copies these
    /// straight into the rebuilt index).
    pub fn path_bytes(&self, i: usize) -> &[u8] {
        let e = &self.entries[i];
        &self.paths[e.path_off as usize..e.path_off as usize + e.path_len as usize]
    }
    pub fn name_l_bytes(&self, i: usize) -> &[u8] {
        let e = &self.entries[i];
        &self.names[e.name_off as usize..e.name_off as usize + e.name_len as usize]
    }
    pub fn rev_bytes(&self, i: usize) -> &[u8] {
        let e = &self.entries[i];
        &self.revs[e.rev_off as usize..e.rev_off as usize + e.rev_len as usize]
    }

    /// Metadata of entry `i` (monitor / dupes / flush use).
    pub fn meta_at(&self, i: usize) -> EntryMeta {
        let e = &self.entries[i];
        EntryMeta {
            is_dir: e.is_dir != 0,
            size: e.size,
            // pre-v6 dumps: approximation (only `fer index` recovers true
            // cluster counts from the $MFT)
            allocated: self.alloc.map(|a| a[i]).unwrap_or(e.size),
            mtime: e.mtime,
            ctime: e.ctime,
            flags: e.flags,
            frn: (e.frn != 0).then_some(e.frn),
        }
    }

    /// FRN → entry index via the `by_frn` permutation (two binary searches).
    /// Replaces the ~100 MB FRN HashMap the monitor used to materialize at
    /// startup and on every flush. `0` means "no FRN" and never matches.
    pub fn find_frn(&self, frn: u64) -> Option<u32> {
        if frn == 0 {
            return None;
        }
        let lo = self
            .by_frn
            .partition_point(|&i| self.entries[i as usize].frn < frn);
        self.by_frn
            .get(lo)
            .copied()
            .filter(|&i| self.entries[i as usize].frn == frn)
    }

    /// Every entry index sharing `frn`, in ascending id order (the `by_frn`
    /// permutation is sorted by `(frn, id)`, so the range is already ordered).
    ///
    /// One FILE record carries one `$FILE_NAME` per hard link, i.e. several
    /// entries can share an FRN. `find_frn` returns only the first, so a delete
    /// that uses it leaves every other alias behind as a permanent ghost:
    /// measured with two hard links to one record, both deleted — the second
    /// stayed searchable 30 s later and was written into the next dump (the
    /// "still indexed 5 minutes after deleting" defect). The monitor uses this
    /// to retire the whole record.
    pub fn find_frn_all(&self, frn: u64) -> Vec<u32> {
        if frn == 0 {
            return Vec::new();
        }
        let lo = self
            .by_frn
            .partition_point(|&i| self.entries[i as usize].frn < frn);
        let hi = self
            .by_frn
            .partition_point(|&i| self.entries[i as usize].frn <= frn);
        self.by_frn.slice()[lo..hi].to_vec()
    }

    /// Exact (ASCII-CI) path lookup — the monitor dedupes create/rename events
    /// against existing entries via the CI-sorted path permutation.
    pub fn find_path_idx(&self, path: &str) -> Option<usize> {
        let needle = path.as_bytes();
        let lo = self.by_path.partition_point(|&i| {
            ci_cmp(path_of(&self.entries, &self.paths, i), needle) == Ordering::Less
        });
        self.by_path
            .get(lo)
            .copied()
            .filter(|&i| ci_cmp(self.path_bytes(i as usize), needle) == Ordering::Equal)
            .map(|i| i as usize)
    }

    /// Boundary-aware subtree enumeration: ids of every entry whose path is
    /// `prefix_lc` itself or below it (case-insensitive, component boundary
    /// respected — `d:\proj` matches `d:\proj\src` but never `d:\proj2`).
    /// The caller must lower the prefix (ASCII-CI is the engine-wide
    /// contract); trailing separators are tolerated (`D:\` → `d:`).
    pub fn subtree_ids(&self, prefix_lc: &[u8]) -> Vec<u32> {
        // Builders assign dense ids and load_dump validates them: the two
        // spaces coincide, so no second allocation or sort is necessary.
        self.subtree_indexes(prefix_lc)
    }

    /// [`Self::subtree_ids`] in *index* space: entry-table indexes rather than
    /// dump ids. The monitor expresses its pending retirement set in indexes
    /// ([`crate::monitor`]'s `Pending::removed`). Both are dense today.
    pub fn subtree_indexes(&self, prefix_lc: &[u8]) -> Vec<u32> {
        let mut out: Vec<_> = self.subtree_path_order(prefix_lc).collect();
        out.sort_unstable();
        out
    }

    /// Boundary-aware subtree in ASCII-CI path order. Borrow the existing
    /// permutation so directory aggregation can traverse without sorting.
    pub(crate) fn subtree_path_order<'a>(
        &'a self,
        prefix_lc: &'a [u8],
    ) -> impl Iterator<Item = u32> + 'a {
        let prefix_lc = trim_seps(prefix_lc);
        let range = if prefix_lc.is_empty() {
            &[][..]
        } else {
            self.path_prefix_indexes(prefix_lc)
        };
        range.iter().copied().filter(move |&i| {
            let p = path_of(&self.entries, &self.paths, i);
            p.len() == prefix_lc.len() || p[prefix_lc.len()] == b'\\' || p[prefix_lc.len()] == b'/'
        })
    }

    /// Size of the sorted prefix range before component-boundary filtering.
    /// It is a cheap estimate for choosing sparse IDs versus a dense bitmap.
    pub(crate) fn subtree_path_candidate_count(&self, prefix_lc: &[u8]) -> usize {
        let prefix_lc = trim_seps(prefix_lc);
        if prefix_lc.is_empty() {
            0
        } else {
            self.path_prefix_indexes(prefix_lc).len()
        }
    }

    /// Select files in a boundary-aware subtree without materializing or
    /// sorting its entry IDs. Returns the raw subtree entry count as well.
    pub(crate) fn subtree_file_bitmap(&self, prefix_lc: &[u8]) -> (u64, Bitset) {
        let mut files = Bitset::new(self.id_cap());
        let mut entries = 0;
        for id in self.subtree_path_order(prefix_lc) {
            entries += 1;
            if self.entries[id as usize].is_dir == 0 {
                files.set(id);
            }
        }
        (entries, files)
    }

    /// Keep the first file ID per nonzero FRN within ascending unique subtree
    /// ID list. Broad requests merge against by_frn using a compact bitmap;
    /// small subtrees hash only their own FRNs. Missing FRNs stay distinct.
    pub(crate) fn dedup_file_ids(&self, ids: &mut Vec<u32>) {
        let max_frn = self
            .by_frn
            .last()
            .map_or(0, |&id| self.entries[id as usize].frn);
        if max_frn == 0 {
            return;
        }
        // NTFS record numbers use 48 bits. Preserve the old top-bit-tagged
        // key semantics even for synthetic indexes carrying larger values.
        let tagged_frns = max_frn >> 63 != 0;
        if ids.len() < (self.len() / 8).max(4096) || tagged_frns {
            let mut seen = std::collections::HashSet::new();
            ids.retain(|&id| {
                let frn = self.entries[id as usize].frn;
                frn == 0 || seen.insert(frn | (1 << 63))
            });
            return;
        }
        let mut selected = Bitset::new(self.id_cap());
        for &id in ids.iter() {
            selected.set(id);
        }
        let mut previous = 0;
        for &id in self.by_frn.slice() {
            let frn = self.entries[id as usize].frn;
            if frn == 0 || !selected.test(id) {
                continue;
            }
            if frn == previous {
                selected.clear(id);
            } else {
                previous = frn;
            }
        }
        ids.retain(|&id| selected.test(id));
    }

    /// Keep the first selected file ID per FRN in a subtree bitmap.
    pub(crate) fn dedup_file_bitmap(&self, selected: &mut Bitset) {
        let tagged_frns = self
            .by_frn
            .last()
            .is_some_and(|&id| self.entries[id as usize].frn >> 63 != 0);
        if tagged_frns || selected.ones() < (self.len() / 8).max(4096) as u64 {
            let mut seen = std::collections::HashSet::new();
            for id in selected.to_vec() {
                let frn = self.entries[id as usize].frn;
                if frn != 0 && !seen.insert(frn | (1 << 63)) {
                    selected.clear(id);
                }
            }
            return;
        }
        let mut previous = 0;
        for &id in self.by_frn.slice() {
            let frn = self.entries[id as usize].frn;
            if frn == 0 || !selected.test(id) {
                continue;
            }
            if frn == previous {
                selected.clear(id);
            } else {
                previous = frn;
            }
        }
    }

    pub fn memory_bytes(&self) -> usize {
        self.entries.len() * std::mem::size_of::<Entry>()
            + self.paths.len()
            + self.names.len()
            + self.revs.len()
            + self.alloc.map(|a| a.len() * 8).unwrap_or(0)
            + (self.by_path.len()
                + self.by_name.len()
                + self.by_rev.len()
                + self.by_size.len()
                + self.by_mtime.len()
                + self.by_ctime.len()
                + self.by_frn.len()
                + self.name_offs.len()
                + self.path_offs.len())
                * 4
            + (self.dir_ids.len()
                + self.file_ids.len()
                + self.hidden_ids.len()
                + self.system_ids.len()
                + self.readonly_ids.len()
                + self.reparse_ids.len())
                * 4
            + (self.trigrams.len() + self.trig_offs.len() + self.trig_posts.len()) * 4
    }

    /// Evaluate the whole query in memory; returns matching file ids ascending.
    /// Start with a selective indexed term when possible, then test only its
    /// candidates. Broad queries keep the parallel whole-index evaluator.
    pub fn search(&self, q: &Query) -> Vec<u32> {
        if q.include.len() + q.exclude.len() <= 1 {
            return self.search_eager(q);
        }
        let budget = (self.len() / 16).clamp(256, 131_072);
        let seed = q
            .include
            .iter()
            .enumerate()
            .filter_map(|(i, t)| self.estimate(t).map(|n| (i, n)))
            .min_by_key(|&(_, n)| n)
            .filter(|&(_, n)| n <= budget);
        let Some((seed, _)) = seed else {
            return self.search_eager(q);
        };
        let mut ids = self.eval(&q.include[seed]).into_owned();
        for (i, term) in q.include.iter().enumerate() {
            if ids.is_empty() {
                return ids;
            }
            if i != seed {
                self.filter_term(&mut ids, term, false);
            }
        }
        for term in &q.exclude {
            if ids.is_empty() {
                break;
            }
            self.filter_term(&mut ids, term, true);
        }
        ids
    }

    /// Cardinality upper bounds from existing permutations/postings. Never
    /// scan an arena or materialize a result just to choose a query seed.
    fn estimate(&self, term: &Term) -> Option<usize> {
        Some(match term {
            Term::Name(s) if s.len() >= 3 && !self.trigrams.is_empty() => s
                .as_bytes()
                .windows(3)
                .map(|w| self.trigram_posts(trigram(w)).len())
                .min()?,
            Term::Suffix(s) => self
                .rev_prefix_indexes(s.chars().rev().collect::<String>().as_bytes())
                .len(),
            Term::Ext(list) => list
                .iter()
                .map(|s| {
                    self.rev_prefix_indexes(
                        format!(".{s}").chars().rev().collect::<String>().as_bytes(),
                    )
                    .len()
                })
                .sum(),
            Term::PathPrefix(p) => self.path_prefix_indexes(p.as_bytes()).len(),
            Term::Size { min, max } => self
                .key_range(
                    &self.by_size,
                    |e| e.size,
                    min.unwrap_or(0),
                    max.unwrap_or(u64::MAX),
                )
                .len(),
            Term::Mtime { min, max } => self
                .key_range(
                    &self.by_mtime,
                    |e| e.mtime,
                    min.unwrap_or(i64::MIN),
                    max.unwrap_or(i64::MAX),
                )
                .len(),
            Term::Ctime { min, max } => self
                .key_range(
                    &self.by_ctime,
                    |e| e.ctime,
                    min.unwrap_or(i64::MIN),
                    max.unwrap_or(i64::MAX),
                )
                .len(),
            Term::IsDir(true) => self.dir_ids.len(),
            Term::IsDir(false) => self.file_ids.len(),
            Term::Flag { bit, on } => {
                let n = self.flag_ids(*bit).len();
                if *on { n } else { self.len() - n }
            }
            _ => return None,
        })
    }

    /// Retain in place: ids already belong to this index and are ascending.
    /// Complex matchers keep their existing evaluator and matching semantics.
    fn filter_term(&self, ids: &mut Vec<u32>, term: &Term, exclude: bool) {
        let mut retain = |matches: &dyn Fn(usize) -> bool| {
            ids.retain(|&id| matches(id as usize) != exclude);
        };
        match term {
            Term::Name(s) => {
                let finder = memchr::memmem::Finder::new(s.as_bytes());
                retain(&|i| finder.find(self.name_l_bytes(i)).is_some());
            }
            Term::Suffix(s) => {
                let rev: String = s.chars().rev().collect();
                retain(&|i| self.rev_bytes(i).starts_with(rev.as_bytes()));
            }
            Term::Ext(list) => {
                let revs: Vec<String> = list
                    .iter()
                    .map(|s| format!(".{s}").chars().rev().collect())
                    .collect();
                retain(&|i| {
                    revs.iter()
                        .any(|r| self.rev_bytes(i).starts_with(r.as_bytes()))
                });
            }
            Term::PathPrefix(p) => retain(&|i| ci_starts_with(self.path_bytes(i), p.as_bytes())),
            Term::PathSubstr(p) => {
                retain(&|i| path_contains(self.path_bytes(i), p.as_bytes(), false))
            }
            Term::PathComponent(list) => retain(&|i| {
                list.iter()
                    .any(|p| !p.is_empty() && path_contains(self.path_bytes(i), p.as_bytes(), true))
            }),
            Term::NameWild(pattern) | Term::PathWild(pattern) => {
                let names = matches!(term, Term::NameWild(_));
                let prog = GlobProg::compile(&glob_tokens(pattern));
                let prefix = glob_prefix(pattern);
                retain(&|i| {
                    let hay = if names { self.name_l_bytes(i) } else { self.path_bytes(i) };
                    // The name permutation anchors literal prefixes of at
                    // least two bytes; path globs and one-byte prefixes keep
                    // the engine's existing substring semantics.
                    (!names || prefix.len() < 2 || hay.starts_with(&prefix)) && prog.matches(hay)
                });
            }
            Term::Size { min, max } => retain(&|i| {
                (min.unwrap_or(0)..max.unwrap_or(u64::MAX)).contains(&self.entries[i].size)
            }),
            Term::Mtime { min, max } => retain(&|i| {
                (min.unwrap_or(i64::MIN)..max.unwrap_or(i64::MAX)).contains(&self.entries[i].mtime)
            }),
            Term::Ctime { min, max } => retain(&|i| {
                (min.unwrap_or(i64::MIN)..max.unwrap_or(i64::MAX)).contains(&self.entries[i].ctime)
            }),
            Term::IsDir(want) => retain(&|i| (self.entries[i].is_dir != 0) == *want),
            Term::Flag { bit, on } => {
                let mask = match bit {
                    1 | 2 | 4 => *bit,
                    _ => 8,
                };
                retain(&|i| (self.entries[i].flags & mask != 0) == *on);
            }
            Term::Regex(pattern) => {
                let matches = self.scan_regex(pattern, Some(ids));
                *ids = if exclude {
                    subtract(ids, &matches)
                } else {
                    matches
                };
            }
        }
    }

    fn search_eager(&self, q: &Query) -> Vec<u32> {
        let evals = |terms: &[Term]| -> Vec<IdSet<'_>> {
            if terms.len() > 1 {
                std::thread::scope(|s| {
                    let handles: Vec<_> = terms.iter().map(|t| s.spawn(|| self.eval(t))).collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("query eval thread panicked"))
                        .collect()
                })
            } else {
                terms.iter().map(|t| self.eval(t)).collect()
            }
        };
        // Intersect in ascending cardinality order: the accumulator stays as
        // small as possible and galloping intersect turns each step into
        // O(|small| log |large|) instead of O(|small| + |large|). All term
        // results are already materialized, so this sort is free.
        let n = self.id_cap();
        let mut include = evals(&q.include);
        include.sort_by_key(IdSet::cardinality);
        let mut acc: Option<IdSet<'_>> = None;
        for ids in include {
            acc = Some(match acc {
                None => ids,
                Some(a) => combine_and(a, ids, n),
            });
            if acc.as_ref().is_some_and(IdSet::is_empty) {
                return Vec::new();
            }
        }
        // No include terms → start from everything (a full bitmap: complements
        // and large subtracts are then near-free).
        let mut acc = acc.unwrap_or_else(|| IdSet::Bits(Bitset::full(n)));
        for ids in evals(&q.exclude) {
            acc = combine_subtract(acc, ids);
            if acc.is_empty() {
                break;
            }
        }
        acc.into_owned()
    }

    /// Build full hits for ids (order preserved), capped at `limit`.
    pub fn hits(&self, ids: &[u32], limit: usize) -> Vec<Hit> {
        let mut out = Vec::with_capacity(ids.len().min(limit));
        let push = |out: &mut Vec<Hit>, idx: usize| {
            let e = &self.entries[idx];
            let path = String::from_utf8_lossy(
                &self.paths[e.path_off as usize..(e.path_off as usize + e.path_len as usize)],
            )
            .into_owned();
            out.push(Hit {
                path,
                is_dir: e.is_dir != 0,
                size: e.size,
                allocated: self.alloc.map(|a| a[idx]).unwrap_or(e.size),
                mtime: e.mtime,
                ctime: e.ctime,
                flags: e.flags,
            });
        };
        // Dump and in-memory builder ids are dense (id == entry index), so
        // materializing a page needs no per-hit binary search.
        for &id in ids.iter().take(limit) {
            let idx = id as usize;
            if idx < self.entries.len() {
                push(&mut out, idx);
            }
        }
        out
    }

    /// Allocated bytes of entry `i`, with the same pre-v6 fallback
    /// [`MemIndex::hits`] reports (logical size).
    fn alloc_at(&self, i: usize) -> u64 {
        self.alloc.map_or_else(|| self.entries[i].size, |a| a[i])
    }

    /// Entry-side twin of [`SortKey::cmp_hits`]: identical key, identical
    /// ascending raw-path tie-break. Keep the two in lockstep — the overlay
    /// merge relies on both sides agreeing on one total order.
    fn cmp_entries(&self, a: usize, b: usize, sort: SortKey, desc: bool) -> Ordering {
        let c = self.cmp_entry_key(a, b, sort);
        let c = if desc { c.reverse() } else { c };
        c.then_with(|| self.path_bytes(a).cmp(self.path_bytes(b)))
    }

    fn cmp_entry_key(&self, a: usize, b: usize, sort: SortKey) -> Ordering {
        let (ea, eb) = (&self.entries[a], &self.entries[b]);
        match sort {
            SortKey::Name => ci_cmp(
                basename_bytes(self.path_bytes(a)),
                basename_bytes(self.path_bytes(b)),
            ),
            // ASCII-CI, matching the `by_path` permutation's order; the raw
            // path tie-break below keeps the order total.
            SortKey::Path => ci_cmp(self.path_bytes(a), self.path_bytes(b)),
            SortKey::Size => ea.size.cmp(&eb.size),
            SortKey::Allocated => self.alloc_at(a).cmp(&self.alloc_at(b)),
            SortKey::Mtime => ea.mtime.cmp(&eb.mtime),
            SortKey::Ctime => ea.ctime.cmp(&eb.ctime),
        }
    }

    /// Top-`limit` hits of `ids` in the requested order.
    ///
    /// Try existing sorted permutations, selective zero-size ties, then a heap;
    /// `select_nth_unstable_by` handles the remaining cases in O(n). Only the
    /// N winners are turned into strings. The result is a true top-N under
    /// [`SortKey::cmp_hits`], independent of the input order of `ids`.
    pub fn hits_sorted(&self, ids: &[u32], limit: usize, sort: SortKey, desc: bool) -> Vec<Hit> {
        if limit == 0 {
            return Vec::new();
        }
        if let Some(page) = self.sorted_index_page(ids, limit, sort, desc) {
            return self.hits(&page, limit);
        }
        if !desc
            && matches!(sort, SortKey::Size | SortKey::Allocated)
            && ids.len() / 16 > limit
            && let Some(page) = self.zero_key_page(ids, limit, sort)
        {
            return self.hits(&page, limit);
        }
        if limit <= 1024
            && ids.len() / 16 > limit
            && let Some(page) = self.heap_page(ids, limit, sort, desc)
        {
            return self.hits(&page, limit);
        }
        // Drop ids this index cannot resolve, so the comparator below never
        // needs a fallback index.
        let mut buf: Vec<u32> = Vec::with_capacity(ids.len());
        for &id in ids {
            if (id as usize) < self.len() {
                buf.push(id);
            }
        }
        if buf.is_empty() {
            return Vec::new();
        }
        self.select_page(&mut buf, limit, sort, desc);
        // Materialize in the sorted order (hits() preserves input order).
        self.hits(&buf, limit)
    }

    fn select_page(&self, ids: &mut Vec<u32>, limit: usize, sort: SortKey, desc: bool) {
        let cmp = |a: &u32, b: &u32| self.cmp_entries(*a as usize, *b as usize, sort, desc);
        select_top(ids, limit, cmp);
    }

    /// Zero is the minimum unsigned size key. If it fills the page, only
    /// those ties can win; partition them by raw path without comparing
    /// paths for every nonzero candidate or repeatedly reading the size key.
    fn zero_key_page(&self, ids: &[u32], limit: usize, sort: SortKey) -> Option<Vec<u32>> {
        if sort == SortKey::Allocated {
            // When most candidates tie, gathering a separate zero bucket
            // saves little. A bounded sample chooses the ordinary heap;
            // it never decides membership or contributes output IDs.
            let (samples, zeros) = ids.iter().step_by((ids.len() / 64).max(1)).take(64)
                .filter(|&&id| (id as usize) < self.len())
                .fold((0, 0), |(n, z), &id| (n + 1, z + usize::from(self.alloc_at(id as usize) == 0)));
            if zeros == 0 || zeros * 2 >= samples {
                return None;
            }
        }
        if sort == SortKey::Size {
            let range = self.key_range(&self.by_size, |e| e.size, 0, 1);
            if range.len() < limit {
                return None;
            }
            // A sparse zero group is cheaper to intersect through by_size
            // than to read the Entry of every matched file. Duplicates or
            // unordered inputs use the scan below, preserving multiplicity.
            if range.len() < ids.len() / 16 && self.ids_are_ordered(ids) {
                let zeros: Vec<_> = range.iter().copied()
                    .filter(|id| ids.binary_search(id).is_ok()).collect();
                return (zeros.len() >= limit).then(|| self.raw_path_page(zeros, limit));
            }
        }
        let zeros: Vec<u32> = ids.iter().copied()
            .filter(|&id| {
                let i = id as usize;
                i < self.len() && match sort {
                    SortKey::Size => self.entries[i].size == 0,
                    SortKey::Allocated => self.alloc_at(i) == 0,
                    _ => unreachable!("unsigned size sort"),
                }
            }).collect();
        if zeros.len() < limit {
            return None;
        }
        Some(self.raw_path_page(zeros, limit))
    }

    /// Select raw-path ties in four-byte steps. A prefix below the page's
    /// boundary is already a winner; only the equal-prefix bucket needs the
    /// next step. Retain full comparison for short paths (including embedded
    /// zero bytes) and the final small bucket.
    fn raw_path_page(&self, ids: Vec<u32>, limit: usize) -> Vec<u32> {
        let mut ranked: Vec<_> = ids.into_iter().map(|id| (0u32, id)).collect();
        let mut out = Vec::with_capacity(limit);
        let mut offset = 0;
        while ranked.len() / 16 > limit - out.len() {
            for (key, id) in &mut ranked {
                let path = &self.path_bytes(*id as usize)[offset..];
                *key = (sort_prefix(&path[..path.len().min(4)], false) >> 32) as u32;
            }
            let boundary = ranked
                .select_nth_unstable_by_key(limit - out.len() - 1, |r| r.0).1.0;
            ranked.retain(|&(key, id)| {
                if key < boundary {
                    out.push(id);
                }
                key == boundary
            });
            offset += 4;
            if ranked.iter().any(|&(_, id)| self.path_bytes(id as usize).len() <= offset) {
                break;
            }
        }
        let compare = |a: &u32, b: &u32| self.path_bytes(*a as usize).cmp(self.path_bytes(*b as usize));
        select_top(&mut ranked, limit - out.len(), |a, b| compare(&a.1, &b.1));
        out.extend(ranked.into_iter().map(|r| r.1));
        out.sort_unstable_by(compare);
        out
    }

    fn ids_are_ordered(&self, ids: &[u32]) -> bool {
        // Bitwise folding keeps the full valid-id check vectorizable. A
        // short-circuit `all` adds a branch per pair in this hot path.
        ids.last().is_none_or(|&id| (id as usize) < self.len())
            && ids.windows(2).fold(true, |ordered, w| ordered & (w[0] < w[1]))
    }

    fn name_sort_exceptions(&self) -> &[u32] {
        self.name_order_exceptions.get_or_init(|| {
            (0..self.len() as u32)
                .filter(|&id| {
                    let raw = basename_bytes(self.path_bytes(id as usize));
                    !raw.is_ascii()
                        && ci_cmp(raw, self.name_l_bytes(id as usize)) != Ordering::Equal
                })
                .collect()
        })
    }

    /// Keep only N winners for a small page. Cached key prefixes reject most
    /// losing candidates without repeating basename extraction / path reads
    /// in a full-result partition. Prefix ties use the original comparator.
    fn heap_page(&self, ids: &[u32], limit: usize, sort: SortKey, desc: bool) -> Option<Vec<u32>> {
        let rank = |id: u32| {
            let i = id as usize;
            let key = match sort {
                SortKey::Name => sort_prefix(basename_bytes(self.path_bytes(i)), true),
                SortKey::Path => sort_prefix(self.path_bytes(i), true),
                SortKey::Size => self.entries[i].size,
                SortKey::Allocated => self.alloc_at(i),
                SortKey::Mtime => self.entries[i].mtime as u64 ^ (1 << 63),
                SortKey::Ctime => self.entries[i].ctime as u64 ^ (1 << 63),
            };
            (key, id)
        };
        let cmp = |a: &(u64, u32), b: &(u64, u32)| {
            let key = a.0.cmp(&b.0);
            (if desc { key.reverse() } else { key })
                .then_with(|| self.cmp_entries(a.1 as usize, b.1 as usize, sort, desc))
        };
        let mut valid = ids.iter().copied().filter(|&id| (id as usize) < self.len());
        let mut heap: Vec<_> = valid.by_ref().take(limit).map(rank).collect();
        for i in (0..heap.len() / 2).rev() {
            sift_down(&mut heap, i, &cmp);
        }
        let mut replacements = 0;
        for (seen, id) in valid.enumerate() {
            let item = rank(id);
            if cmp(&item, &heap[0]) == Ordering::Less {
                replacements += 1;
                // Already ordered inputs can replace the root on every
                // entry. Bound that O(n log N) case and use linear selection.
                if replacements > limit * 32 || (replacements >= limit * 2 && seen < limit * 4) {
                    return None;
                }
                heap[0] = item;
                sift_down(&mut heap, 0, &cmp);
            }
        }
        heap.sort_unstable_by(cmp);
        Some(heap.into_iter().map(|(_, id)| id).collect())
    }

    /// Walk an existing key permutation for broad, ascending unique id sets
    /// (the search contract). Finish the entire boundary tie before taking N:
    /// descending keys still break ties by ascending raw path. A work budget
    /// bounds sparse matches / giant ties and falls back to selection.
    fn sorted_index_page(
        &self,
        ids: &[u32],
        limit: usize,
        sort: SortKey,
        desc: bool,
    ) -> Option<Vec<u32>> {
        if ids.len() / 16 <= limit || !self.ids_are_ordered(ids) {
            return None;
        }
        let perm = match sort {
            SortKey::Name => &self.by_name,
            SortKey::Path => &self.by_path,
            SortKey::Size => &self.by_size,
            SortKey::Mtime => &self.by_mtime,
            SortKey::Ctime => &self.by_ctime,
            SortKey::Allocated => return None,
        };
        let exceptions = if sort == SortKey::Name {
            self.name_sort_exceptions()
        } else {
            &[]
        };
        let budget = (ids.len() / 16).clamp(256, 16_384);
        let mut out = Vec::with_capacity(limit);
        let mut boundary = None;
        for step in 0..perm.len().min(budget) {
            let id = perm[if desc { perm.len() - 1 - step } else { step }];
            if exceptions.binary_search(&id).is_ok() {
                continue;
            }
            if let Some(last) = boundary
                && self.cmp_entry_key(id as usize, last, sort) != Ordering::Equal
            {
                // Unchanged names keep by_name's ordering. Every changed
                // name must also compete, even if it lies outside this page
                // in Unicode order (e.g. Kelvin sign lowercases to ASCII k).
                out.extend(
                    exceptions
                        .iter()
                        .copied()
                        .filter(|id| ids.binary_search(id).is_ok()),
                );
                self.select_page(&mut out, limit, sort, desc);
                return Some(out);
            }
            if ids.binary_search(&id).is_ok() {
                out.push(id);
                if out.len() == limit {
                    boundary = Some(id as usize);
                }
            }
        }
        None
    }

    /// Exclusive upper bound of an entry id in this index.
    ///
    /// Dump and in-memory builder ids are dense, so the entry count is the
    /// exclusive upper bound for every bitmap operation.
    fn id_cap(&self) -> u32 {
        self.entries.len() as u32
    }

    fn all_ids(&self) -> Vec<u32> {
        self.entries.iter().map(|e| e.id).collect()
    }

    /// Touch one byte per page of every large section so the first real query
    /// does not pay the mmap page-fault tax. Sequential reads (~1s for a 4M
    /// entry dump); meant for a low-priority background thread in serve mode.
    /// CLI single-shot runs skip this — warm-up would cost more than the query.
    pub fn warm(&self) {
        fn touch(bytes: &[u8]) {
            let mut off = 0usize;
            while off < bytes.len() {
                // SAFETY: off < bytes.len(), read-only; volatile defeats
                // dead-load elimination so the page is actually faulted in.
                unsafe { std::ptr::read_volatile(bytes.as_ptr().add(off)) };
                off += 4096;
            }
        }
        for s in [
            pod_bytes(self.entries.slice()),
            self.paths.slice(),
            self.names.slice(),
            self.revs.slice(),
            pod_bytes(self.by_path.slice()),
            pod_bytes(self.by_name.slice()),
            pod_bytes(self.by_rev.slice()),
            pod_bytes(self.by_size.slice()),
            pod_bytes(self.by_mtime.slice()),
            pod_bytes(self.by_ctime.slice()),
            pod_bytes(self.by_frn.slice()),
            pod_bytes(self.name_offs.slice()),
            pod_bytes(self.path_offs.slice()),
            pod_bytes(self.trigrams.slice()),
            pod_bytes(self.trig_offs.slice()),
            pod_bytes(self.trig_posts.slice()),
        ] {
            touch(s);
        }
    }

    fn eval(&self, t: &Term) -> IdSet<'_> {
        match t {
            Term::Name(s) => IdSet::Owned(self.scan_names(s.as_bytes())),
            Term::PathSubstr(s) => IdSet::Owned(self.scan_paths_ci(s.as_bytes())),
            Term::Suffix(s) => {
                let rev: String = s.chars().rev().collect();
                IdSet::Owned(self.range_by_rev(rev.as_bytes()))
            }
            Term::Ext(list) => {
                let mut out: Vec<u32> = Vec::new();
                for e in list {
                    let rev: String = format!(".{e}").chars().rev().collect();
                    out = union(&out, &self.range_by_rev(rev.as_bytes()));
                }
                IdSet::Owned(out)
            }
            Term::NameWild(p) => IdSet::Owned(self.scan_glob(&self.names, p, true)),
            Term::PathWild(p) => IdSet::Owned(self.scan_glob(&self.paths, p, false)),
            Term::Size { min, max } => self.range_set(
                &self.by_size,
                |e| e.size,
                min.unwrap_or(0),
                max.unwrap_or(u64::MAX),
            ),
            Term::Mtime { min, max } => self.range_set(
                &self.by_mtime,
                |e| e.mtime,
                min.unwrap_or(i64::MIN),
                max.unwrap_or(i64::MAX),
            ),
            Term::Ctime { min, max } => self.range_set(
                &self.by_ctime,
                |e| e.ctime,
                min.unwrap_or(i64::MIN),
                max.unwrap_or(i64::MAX),
            ),
            Term::IsDir(b) => {
                if *b {
                    IdSet::Borrowed(self.dir_ids.slice())
                } else {
                    IdSet::Borrowed(self.file_ids.slice())
                }
            }
            Term::Flag { bit, on } => {
                let list = self.flag_ids(*bit);
                if *on {
                    IdSet::Borrowed(list)
                } else {
                    // Complement of a (small) flag list: a full bitmap minus
                    // the flagged ids — ~0.5ms instead of materializing a
                    // 4M-entry complement Vec.
                    let mut bits = Bitset::full(self.id_cap());
                    bits.clear_ids(list);
                    IdSet::Bits(bits)
                }
            }
            Term::PathPrefix(p) => IdSet::Owned(self.range_by_path_prefix(p.as_bytes())),
            Term::PathComponent(list) => {
                let mut out: Vec<u32> = Vec::new();
                for c in list {
                    out = union(&out, &self.scan_path_component(c.as_bytes()));
                }
                IdSet::Owned(out)
            }
            Term::Regex(pat) => IdSet::Owned(self.scan_regex(pat, None)),
        }
    }

    fn flag_ids(&self, bit: u8) -> &[u32] {
        match bit {
            1 => &self.hidden_ids,
            2 => &self.system_ids,
            4 => &self.readonly_ids,
            _ => &self.reparse_ids,
        }
    }

    /// Regex scan over the (lowercased) name arena. The pattern was validated
    /// and lowercased at parse time, so this compile cannot fail. When the
    /// pattern yields exact literals, they prefilter the whole-arena SIMD
    /// scan (every match must contain at least one extracted literal);
    /// candidates are then verified with the full regex on the entry's own
    /// bytes. Patterns with no usable literal keep the per-entry scan.
    fn scan_regex(&self, pattern: &str, candidates: Option<&[u32]>) -> Vec<u32> {
        let re = regex::bytes::Regex::new(pattern).expect("regex pattern validated at parse");
        let seeds = regex_literal_seeds(pattern);
        if let Some(ids) = candidates {
            return ids
                .iter()
                .copied()
                .filter(|&i| {
                    let name = self.name_l_bytes(i as usize);
                    seeds.as_ref().is_none_or(|seeds| {
                        seeds
                            .iter()
                            .any(|s| memchr::memmem::find(name, s).is_some())
                    }) && re.is_match(name)
                })
                .collect();
        }
        let mut out = Vec::new();
        if let Some(seeds) = seeds {
            let mut cands: Vec<u32> = Vec::new();
            for seed in &seeds {
                cands = union(&cands, &self.scan_name_hits(seed));
            }
            for idx in cands {
                let e = &self.entries[idx as usize];
                let name =
                    &self.names[e.name_off as usize..e.name_off as usize + e.name_len as usize];
                if re.is_match(name) {
                    out.push(e.id);
                }
            }
            return out;
        }
        for e in &self.entries {
            let name = &self.names[e.name_off as usize..e.name_off as usize + e.name_len as usize];
            if re.is_match(name) {
                out.push(e.id);
            }
        }
        out
    }

    /// Substring scan over the (lowercased) name arena, returning ids ascending.
    /// See [`Self::scan_name_hits`] for the scanning strategy.
    fn scan_names(&self, needle: &[u8]) -> Vec<u32> {
        if needle.is_empty() {
            return self.all_ids();
        }
        self.scan_name_hits(needle)
            .iter()
            .map(|&i| self.entries[i as usize].id)
            .collect()
    }

    /// Whole-arena substring scan returning matching entry INDICES (ascending:
    /// the arena is laid out in entry order and the scan cursor only ever
    /// advances). This is the hot path for substring and regex-prefilter
    /// queries — ONE SIMD pass over the contiguous names arena instead of one
    /// tiny scan per entry (4M short-haystack scans waste the SIMD setup).
    ///
    /// Correctness notes:
    /// * a hit straddling an entry boundary is an arena concatenation
    ///   artifact and is rejected, advancing just one byte so a real
    ///   overlapping match is never shadowed (non-overlapping iterators
    ///   would silently drop it);
    /// * after a real hit the scan jumps to the entry's end (contains
    ///   semantics — at most one hit per entry);
    /// * the entry cursor advances monotonically because `from` only grows.
    fn scan_name_hits(&self, needle: &[u8]) -> Vec<u32> {
        // Trigram fast path: ≥3-byte needles intersect posting lists down to a
        // tiny candidate set (O(posting) instead of O(arena)); each candidate
        // is still verified with a real memmem on its own name, so the trigram
        // index is only a sound superset filter. Absent index (v3/v4 dumps) →
        // whole-arena scan.
        if needle.len() >= 3
            && let Some(cands) = self.trigram_candidates(needle)
        {
            let mut out = Vec::with_capacity(cands.len());
            let names = self.names.slice();
            let finder = memchr::memmem::Finder::new(needle);
            for &idx in cands.iter() {
                let e = &self.entries[idx as usize];
                let name = &names[e.name_off as usize..e.name_off as usize + e.name_len as usize];
                if finder.find(name).is_some() {
                    out.push(idx);
                }
            }
            return out;
        }
        let mut out = Vec::new();
        let arena = self.names.slice();
        let n = self.entries.len();
        if arena.is_empty() || n == 0 {
            return out;
        }
        let offs = self.name_offs.slice();
        let mut from = 0usize;
        let mut e_idx = 0usize;
        loop {
            if from >= arena.len() {
                break;
            }
            let rel = if needle.len() == 1 {
                memchr::memchr(needle[0], &arena[from..])
            } else {
                memchr::memmem::find(&arena[from..], needle)
            };
            let Some(rel) = rel else { break };
            let abs = from + rel;
            while e_idx + 1 < n && offs[e_idx + 1] as usize <= abs {
                e_idx += 1;
            }
            let e = &self.entries[e_idx];
            let end = e.name_off as usize + e.name_len as usize;
            if abs + needle.len() <= end {
                // fully inside this entry: real match; record and skip the
                // rest of the entry (boolean contains semantics)
                out.push(e_idx as u32);
                from = end;
            } else {
                // straddles a concatenation boundary: artifact
                from = abs + 1;
            }
        }
        out
    }

    /// Start with the shortest posting and intersect while the candidate set
    /// is large. Tiny sets go straight to full-needle verification. Resolve
    /// postings once, rather than repeating binary searches inside the sort.
    fn trigram_candidates(&self, needle: &[u8]) -> Option<Cow<'_, [u32]>> {
        if self.trigrams.is_empty() {
            return None;
        }
        let mut lists: Vec<_> = needle
            .windows(3)
            .map(|w| self.trigram_posts(trigram(w)))
            .collect();
        lists.sort_unstable_by_key(|p| p.len());
        let mut candidates = Cow::Borrowed(lists[0]);
        for list in &lists[1..] {
            if candidates.len() <= 64 {
                break;
            }
            if !std::ptr::eq(candidates.as_ref(), *list) {
                candidates = Cow::Owned(intersect(&candidates, list));
            }
        }
        Some(candidates)
    }

    fn trigram_posts(&self, trigram: u32) -> &[u32] {
        let Ok(pos) = self.trigrams.binary_search(&trigram) else {
            return &[];
        };
        &self.trig_posts[self.trig_offs[pos] as usize..self.trig_offs[pos + 1] as usize]
    }

    /// ASCII-case-insensitive substring scan over the (original-case) path
    /// arena, returning ids ascending. See [`Self::scan_paths_hits`].
    fn scan_paths_ci(&self, needle: &[u8]) -> Vec<u32> {
        if needle.is_empty() {
            return self.all_ids();
        }
        self.scan_paths_hits(needle)
            .iter()
            .map(|&i| self.entries[i as usize].id)
            .collect()
    }

    /// ASCII-case-insensitive scan for `name` occupying a **whole path
    /// component** (a leading `name` + separator, a separator-delimited middle
    /// component, or a trailing separator + `name`). `node_modules_old` does
    /// not match — that is the difference from [`Self::scan_paths_ci`].
    fn scan_path_component(&self, name: &[u8]) -> Vec<u32> {
        if name.is_empty() {
            return Vec::new();
        }
        self.scan_paths_hits_bounded(name, true)
            .iter()
            .map(|&i| self.entries[i as usize].id)
            .collect()
    }

    /// Whole-arena CI seed scan over the path arena returning entry INDICES:
    /// a SIMD byte-pair prefilter followed by full folded verification, with
    /// the same boundary mapping and entry-end jumps as `scan_name_hits`.
    /// Shared by path-substring terms and the glob prefilter.
    fn scan_paths_hits(&self, needle: &[u8]) -> Vec<u32> {
        self.scan_paths_hits_bounded(needle, false)
    }

    /// Same scan, optionally requiring the hit to sit on whole path-component
    /// boundaries (used by `skip:`). `boundary` only changes *which* hits are
    /// accepted; the arena pass, the entry cursor and the cross-entry
    /// false-positive handling are identical.
    fn scan_paths_hits_bounded(&self, needle: &[u8], boundary: bool) -> Vec<u32> {
        let mut out = Vec::new();
        let arena = self.paths.slice();
        let n = self.entries.len();
        if arena.is_empty() || n == 0 {
            return out;
        }
        let offs = self.path_offs.slice();
        let exact = (!needle.iter().any(u8::is_ascii_alphabetic))
            .then(|| memchr::memmem::Finder::new(needle));
        let mut from = 0usize;
        let mut e_idx = 0usize;
        let mut probes = 0;
        let mut dense = false;
        loop {
            if from >= arena.len() {
                break;
            }
            let rel = match &exact {
                Some(finder) => finder.find(&arena[from..]),
                None if dense => ci_first_byte(&arena[from..], needle[0]),
                None => ci_literal_candidate(&arena[from..], needle),
            };
            let Some(rel) = rel else { break };
            let abs = from + rel;
            // Dense starts leave too few bytes between calls to amortize
            // the two-load filter setup. Sample once and use memchr there.
            if probes < 32 {
                probes += 1;
                dense = probes == 32 && abs < 32 * 64;
            }
            while e_idx + 1 < n && offs[e_idx + 1] as usize <= abs {
                e_idx += 1;
            }
            let e = &self.entries[e_idx];
            let start = e.path_off as usize;
            let end = start + e.path_len as usize;
            if abs + needle.len() <= end
                && ci_eq_at(arena, abs, needle)
                && (!boundary || path_component_at(arena, abs, needle.len(), start, end))
            {
                out.push(e_idx as u32);
                from = end;
            } else {
                from = abs + 1;
            }
        }
        out
    }

    /// Whole-arena seed scan (entry indices) over the name or path arena,
    /// depending on `use_names`; names are pre-lowercased (plain memmem),
    /// paths keep original case (ASCII-CI byte-pair prefilter + tail check).
    fn scan_arena_hits(&self, seed: &[u8], use_names: bool) -> Vec<u32> {
        if use_names {
            self.scan_name_hits(seed)
        } else {
            self.scan_paths_hits(seed)
        }
    }

    fn range_by_rev(&self, rev: &[u8]) -> Vec<u32> {
        let mut out = self.rev_prefix_indexes(rev).to_vec();
        out.sort_unstable();
        out
    }

    fn rev_prefix_indexes(&self, rev: &[u8]) -> &[u32] {
        // Both predicates must be monotone over the sorted permutation:
        // "r < rev" is false→true; "r < rev OR starts_with" is true→false.
        let lo = self
            .by_rev
            .partition_point(|&i| rev_of(&self.entries, &self.revs, i) < rev);
        let hi = self.by_rev.partition_point(|&i| {
            let r = rev_of(&self.entries, &self.revs, i);
            r < rev || (r.len() >= rev.len() && &r[..rev.len()] == rev)
        });
        &self.by_rev[lo..hi]
    }

    /// CI prefix range over the CI-sorted path permutation.
    fn range_by_path_prefix(&self, prefix: &[u8]) -> Vec<u32> {
        let mut out = self.path_prefix_indexes(prefix).to_vec();
        out.sort_unstable();
        out
    }

    fn path_prefix_indexes(&self, prefix: &[u8]) -> &[u32] {
        let lo = self.by_path.partition_point(|&i| {
            ci_cmp(path_of(&self.entries, &self.paths, i), prefix) == Ordering::Less
        });
        let hi = self.by_path.partition_point(|&i| {
            let p = path_of(&self.entries, &self.paths, i);
            ci_cmp(p, prefix) == Ordering::Less || ci_starts_with(p, prefix)
        });
        &self.by_path[lo..hi]
    }

    /// Tiny ranges need only a sorted id list; broad ranges use a bitmap.
    /// In particular an empty range must not allocate a full-index bitmap.
    fn range_set<K: Ord>(
        &self,
        perm: &[u32],
        key: impl Fn(&Entry) -> K,
        lo: K,
        hi: K,
    ) -> IdSet<'static> {
        let range = self.key_range(perm, key, lo, hi);
        if range.len() <= 64 {
            let mut ids = range.to_vec();
            ids.sort_unstable();
            return IdSet::Owned(ids);
        }
        let mut bits = Bitset::new(self.entries.len() as u32);
        for &i in range {
            bits.set(i);
        }
        IdSet::Bits(bits)
    }

    fn key_range<'a, K: Ord>(
        &self,
        perm: &'a [u32],
        key: impl Fn(&Entry) -> K,
        lo: K,
        hi: K,
    ) -> &'a [u32] {
        let a = perm.partition_point(|&i| key(&self.entries[i as usize]) < lo);
        let b = perm.partition_point(|&i| key(&self.entries[i as usize]) < hi);
        &perm[a..b]
    }

    /// Glob scan. Three layers, in order:
    /// 1. pure-star pattern → everything;
    /// 2. leading literal prefix ≥ 2 bytes → byte-sorted name permutation
    ///    narrows the candidate range (unchanged fast path);
    /// 3. a selective two-literal/one-'?' trigram fragment uses postings;
    /// 4. otherwise a whole-arena SIMD prefilter on the longest literal run
    ///    of the pattern (every glob literal must appear in any match, so any
    ///    run is a sound superset filter), then the compiled bit-parallel
    ///    matcher verifies each candidate (zero allocation).
    fn scan_glob(&self, arena: &[u8], pattern: &str, use_names: bool) -> Vec<u32> {
        let tokens = glob_tokens(pattern);
        if tokens.iter().all(|t| *t == GTok::Star) {
            return self.all_ids();
        }
        let prog = GlobProg::compile(&tokens);
        let prefix = glob_prefix(pattern);
        let mut out = Vec::new();
        if use_names && prefix.len() >= 2 {
            let lo = self
                .by_name
                .partition_point(|&i| name_of(&self.entries, &self.names, i) < prefix.as_slice());
            let hi = self.by_name.partition_point(|&i| {
                let n = name_of(&self.entries, &self.names, i);
                n < prefix.as_slice()
                    || (n.len() >= prefix.len() && &n[..prefix.len()] == prefix.as_slice())
            });
            for &i in &self.by_name[lo..hi] {
                let e = &self.entries[i as usize];
                let name = &arena[e.name_off as usize..e.name_off as usize + e.name_len as usize];
                if prog.matches(name) {
                    out.push(e.id);
                }
            }
            out.sort_unstable();
            return out;
        }
        // A literal suffix narrows by_rev, but is only a prefilter: every
        // earlier segment must still match. Reverse Unicode characters like
        // the stored arena, not UTF-8 bytes (e.g. *?告).
        if use_names
            && prog.anchored_end
            && let Some(suffix) = pattern.rsplit(['*', '?']).next().filter(|s| !s.is_empty())
        {
            let rev = lower_rev(suffix);
            for &i in self.rev_prefix_indexes(rev.as_bytes()) {
                if prog.matches(self.name_l_bytes(i as usize)) {
                    out.push(i);
                }
            }
            out.sort_unstable();
            return out;
        }
        let run = longest_literal_run(&tokens);
        if use_names
            && run.len() < 3
            && let Some((mut ids, exact)) = self.glob_trigram_candidates(&tokens)
        {
            // *<three bytes>* is exactly this posting union. Longer patterns
            // still need the full matcher (position, order and end anchor).
            if !exact {
                ids.retain(|&i| prog.matches(self.name_l_bytes(i as usize)));
            }
            return ids;
        }
        let seed: Vec<u8> = if run.len() >= 2 {
            run
        } else if !run.is_empty() {
            // All runs are 1 byte: every literal byte of the pattern must
            // appear in any match, so any one of them is a sound superset
            // filter — seed with the globally rarest byte to minimize the
            // candidate set (`a?c` seeds 'c', not 'a').
            let freq = if use_names {
                self.name_freq
                    .get_or_init(|| arena_byte_freq(self.names.slice()))
            } else {
                self.path_freq
                    .get_or_init(|| arena_byte_freq(self.paths.slice()))
            };
            let rarest = tokens
                .iter()
                .filter_map(|t| match t {
                    GTok::Lit(b) => Some(b),
                    _ => None,
                })
                .min_by_key(|b| freq[**b as usize])
                .copied()
                .expect("run non-empty implies a literal token");
            vec![rarest]
        } else {
            Vec::new()
        };
        let cands: Vec<u32> = if seed.is_empty() {
            (0..self.entries.len() as u32).collect()
        } else {
            self.scan_arena_hits(&seed, use_names)
        };
        for idx in cands {
            let e = &self.entries[idx as usize];
            let slice = if use_names {
                &arena[e.name_off as usize..e.name_off as usize + e.name_len as usize]
            } else {
                &arena[e.path_off as usize..e.path_off as usize + e.path_len as usize]
            };
            if prog.matches(slice) {
                out.push(e.id);
            }
        }
        out
    }

    /// A three-byte glob fragment with two literals and one '?' can use
    /// existing trigram postings without scanning names. The postings are
    /// entry-local, so a match can never cross concatenated arena boundaries.
    fn glob_trigram_candidates(&self, tokens: &[GTok]) -> Option<(Vec<u32>, bool)> {
        if self.trigrams.is_empty() {
            return None;
        }
        let (mask, key) = tokens.windows(3).find_map(|w| {
            let (mut mask, mut key) = (0u32, 0u32);
            for t in w {
                mask <<= 8;
                key <<= 8;
                match t {
                    GTok::Lit(b) => {
                        mask |= 255;
                        key |= *b as u32;
                    }
                    GTok::Any => {}
                    GTok::Star => return None,
                }
            }
            (mask.count_ones() == 16).then_some((mask, key))
        })?;
        let exact = tokens.len() == 5 && tokens.last() == Some(&GTok::Star);
        let mut lists = Vec::new();
        let mut count = 0;
        // One of these two u32 sections may have an alignment-padding word.
        // Zipping with posting intervals excludes that word in either case.
        for (&t, span) in self.trigrams.iter().zip(self.trig_offs.windows(2)) {
            if t & mask == key {
                let list = &self.trig_posts[span[0] as usize..span[1] as usize];
                count += list.len();
                // Broad inexact fragments use the existing SIMD prefilter.
                if !exact && count > self.len() / 2 {
                    return None;
                }
                lists.push(list);
            }
        }
        let mut bits = Bitset::new(self.id_cap());
        for list in lists {
            for &id in list {
                bits.set(id);
            }
        }
        Some((bits.to_vec(), exact))
    }
}

// ---------------------------------------------------------------------------
// pure helpers

/// Build the query permutations (sorted id arrays) from the packed entries.
/// The six sorts and the attribute filter pass are independent — they run on
/// scoped threads, so finalizing a 4M-entry index takes a few hundred
/// milliseconds instead of a serial second-plus.
fn finalize(
    entries: Vec<Entry>,
    paths: Vec<u8>,
    names: Vec<u8>,
    revs: Vec<u8>,
    alloc: Vec<u64>,
) -> MemIndex {
    let n = entries.len();
    let seq = (0..n as u32).collect::<Vec<u32>>();
    let mut by_path = seq.clone();
    let mut by_name = seq.clone();
    let mut by_rev = seq.clone();
    let mut by_size = seq;
    let mut by_mtime = (0..n as u32).collect::<Vec<u32>>();
    let mut by_ctime = (0..n as u32).collect::<Vec<u32>>();
    let mut by_frn = (0..n as u32).collect::<Vec<u32>>();
    let mut dir_ids: Vec<u32> = Vec::new();
    let mut file_ids: Vec<u32> = Vec::new();
    let mut hidden_ids: Vec<u32> = Vec::new();
    let mut system_ids: Vec<u32> = Vec::new();
    let mut readonly_ids: Vec<u32> = Vec::new();
    let mut reparse_ids: Vec<u32> = Vec::new();
    // Accelerator arrays: arena offsets in id order (monotone by construction),
    // used to map whole-arena scan hits back to entries. They are filled by the
    // attribute pass below — that walk already touches every entry, so a second
    // traversal (two more 4 MB collects) is pure waste.
    let mut name_offs: Vec<u32> = Vec::with_capacity(n);
    let mut path_offs: Vec<u32> = Vec::with_capacity(n);
    let e: &[Entry] = &entries;
    // The trigram build is independent of the sorts/attribute pass — run it in
    // the same scope so finalize stays one parallel phase.
    let mut trig: Option<(Vec<u32>, Vec<u32>, Vec<u32>)> = None;
    std::thread::scope(|s| {
        s.spawn(|| {
            by_path.sort_unstable_by(|&a, &b| ci_cmp(path_of(e, &paths, a), path_of(e, &paths, b)));
        });
        s.spawn(|| {
            by_name.sort_unstable_by(|&a, &b| name_of(e, &names, a).cmp(name_of(e, &names, b)));
        });
        s.spawn(|| {
            by_rev.sort_unstable_by(|&a, &b| rev_of(e, &revs, a).cmp(rev_of(e, &revs, b)));
        });
        s.spawn(|| by_size.sort_unstable_by_key(|&i| e[i as usize].size));
        // One thread per permutation: the three time/FRN sorts used to share a
        // single thread, which left the slowest one (by_frn, on a tuple key)
        // gating the whole finalize phase on a machine with threads to spare.
        s.spawn(|| by_mtime.sort_unstable_by_key(|&i| e[i as usize].mtime));
        s.spawn(|| by_ctime.sort_unstable_by_key(|&i| e[i as usize].ctime));
        s.spawn(|| {
            // id tiebreak keeps the sort deterministic (dump bytes stable).
            by_frn.sort_unstable_by_key(|&i| (e[i as usize].frn, e[i as usize].id));
        });
        s.spawn(|| {
            for t in e {
                let id = t.id;
                if t.is_dir != 0 {
                    dir_ids.push(id);
                } else {
                    file_ids.push(id);
                }
                if t.flags & 1 != 0 {
                    hidden_ids.push(id);
                }
                if t.flags & 2 != 0 {
                    system_ids.push(id);
                }
                if t.flags & 4 != 0 {
                    readonly_ids.push(id);
                }
                if t.flags & 8 != 0 {
                    reparse_ids.push(id);
                }
                name_offs.push(t.name_off);
                path_offs.push(t.path_off);
            }
        });
        s.spawn(|| {
            trig = Some(build_trigrams(&names, e));
        });
    });
    let (trigrams, trig_offs, trig_posts) = trig.expect("trigram build thread");
    MemIndex::from_owned(OwnedData {
        entries,
        paths,
        names,
        revs,
        by_path,
        by_name,
        by_rev,
        by_size,
        by_mtime,
        by_ctime,
        by_frn,
        dir_ids,
        file_ids,
        hidden_ids,
        system_ids,
        readonly_ids,
        reparse_ids,
        name_offs,
        path_offs,
        trigrams,
        trig_offs,
        trig_posts,
        alloc,
    })
}

/// Build the trigram index: every distinct 3-byte window of every (lowercased)
/// name maps to the sorted list of entries containing it.
///
/// Memory-conscious construction — NO (trigram, idx) pair array, NO sort:
/// 1. pass one counts occurrences per trigram (HashMap, ~85K entries ≈ 3 MB);
/// 2. prefix sums turn counts into the `trig_offs` layout and per-trigram
///    fill cursors;
/// 3. pass two walks entries in order and appends each entry index directly
///    into its trigram's posting slot — entry order IS ascending index order,
///    so postings come out sorted for free.
///
/// Per-entry duplicate trigrams are filtered by a 256-slot open-addressing
/// set with an epoch counter (no per-entry allocation, no rehash cost).
/// Peak extra memory ≈ the final trigs/offs/posts arrays (~255 MB at 4.17M
/// entries), instead of ~530 MB of sortable u64 pairs.
fn build_trigrams(names: &[u8], entries: &[Entry]) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
    use std::collections::HashMap;
    let mut counts: HashMap<u32, u32> = HashMap::new();
    let mut dedup: Vec<(u32, u32)> = vec![(0, u32::MAX); 256]; // (epoch, trigram)
    let mut epoch: u32 = 0;
    // pass 1: per-entry distinct-trigram counting
    for e in entries {
        epoch = epoch.wrapping_add(1);
        let name = &names[e.name_off as usize..e.name_off as usize + e.name_len as usize];
        for w in name.windows(3) {
            let t = trigram(w);
            // open addressing: 24-bit trigram hashed into 256 slots
            let mut slot = (t as usize) & 255;
            loop {
                if dedup[slot].0 != epoch {
                    dedup[slot] = (epoch, t);
                    *counts.entry(t).or_insert(0) += 1;
                    break;
                } else if dedup[slot].1 == t {
                    break; // already counted for this entry
                }
                slot = (slot + 1) & 255;
            }
        }
    }
    // pass 2 (prefix): trig_offs layout + per-trigram fill cursors
    let mut trigs: Vec<u32> = counts.keys().copied().collect();
    trigs.sort_unstable();
    let mut cursor: HashMap<u32, u32> = HashMap::with_capacity(trigs.len());
    let mut offs: Vec<u32> = Vec::with_capacity(trigs.len() + 1);
    offs.push(0);
    for &t in &trigs {
        cursor.insert(t, offs.last().copied().unwrap_or(0));
        offs.push(offs.last().copied().unwrap_or(0) + counts[&t]);
    }
    let mut posts: Vec<u32> = vec![0; offs.last().copied().unwrap_or(0) as usize];
    // pass 3: fill postings in entry order (ascending per trigram by design)
    for (i, e) in entries.iter().enumerate() {
        epoch = epoch.wrapping_add(1);
        let name = &names[e.name_off as usize..e.name_off as usize + e.name_len as usize];
        for w in name.windows(3) {
            let t = trigram(w);
            let mut slot = (t as usize) & 255;
            loop {
                if dedup[slot].0 != epoch {
                    dedup[slot] = (epoch, t);
                    let c = cursor.get_mut(&t).expect("trigram counted in pass 1");
                    posts[*c as usize] = i as u32;
                    *c += 1;
                    break;
                } else if dedup[slot].1 == t {
                    break;
                }
                slot = (slot + 1) & 255;
            }
        }
    }
    (trigs, offs, posts)
}

impl MemIndex {
    /// Publish owned sections as views. The Vec heap buffers are stable across
    /// moves, so the captured pointers stay valid after this — provided the
    /// Vecs are never mutated again (MemIndex is read-only by contract).
    fn from_owned(o: OwnedData) -> MemIndex {
        let sec = Sections {
            entries: View::from_slice(&o.entries),
            paths: View::from_slice(&o.paths),
            names: View::from_slice(&o.names),
            revs: View::from_slice(&o.revs),
            by_path: View::from_slice(&o.by_path),
            by_name: View::from_slice(&o.by_name),
            by_rev: View::from_slice(&o.by_rev),
            by_size: View::from_slice(&o.by_size),
            by_mtime: View::from_slice(&o.by_mtime),
            by_ctime: View::from_slice(&o.by_ctime),
            dir_ids: View::from_slice(&o.dir_ids),
            file_ids: View::from_slice(&o.file_ids),
            hidden_ids: View::from_slice(&o.hidden_ids),
            system_ids: View::from_slice(&o.system_ids),
            readonly_ids: View::from_slice(&o.readonly_ids),
            reparse_ids: View::from_slice(&o.reparse_ids),
            by_frn: View::from_slice(&o.by_frn),
            name_offs: View::from_slice(&o.name_offs),
            path_offs: View::from_slice(&o.path_offs),
            trigrams: View::from_slice(&o.trigrams),
            trig_offs: View::from_slice(&o.trig_offs),
            trig_posts: View::from_slice(&o.trig_posts),
            alloc: Some(View::from_slice(&o.alloc)),
        };
        MemIndex {
            _keep: Keep::Owned(o),
            sec,
            name_freq: OnceLock::new(),
            path_freq: OnceLock::new(),
            name_order_exceptions: OnceLock::new(),
        }
    }
}

/// Byte view of a POD slice — Entry/u32/u8 are plain integers with no invalid
/// bit patterns and no padding hazards, so raw sections are dump-stable.
fn pod_bytes<T>(v: &[T]) -> &[u8] {
    // SAFETY: any byte pattern is a valid value of these integer types; the
    // length is scaled by size_of::<T>.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), std::mem::size_of_val(v)) }
}

/// Dump file path companion to the index base path ("index.db" → "index.db.feridx").
pub fn dump_path(db: &Path) -> PathBuf {
    let mut p = std::ffi::OsString::from(db.as_os_str());
    p.push(".feridx");
    PathBuf::from(p)
}

fn name_of<'a>(entries: &'a [Entry], names: &'a [u8], i: u32) -> &'a [u8] {
    let e = &entries[i as usize];
    &names[e.name_off as usize..e.name_off as usize + e.name_len as usize]
}

fn rev_of<'a>(entries: &'a [Entry], revs: &'a [u8], i: u32) -> &'a [u8] {
    let e = &entries[i as usize];
    &revs[e.rev_off as usize..e.rev_off as usize + e.rev_len as usize]
}

fn path_of<'a>(entries: &'a [Entry], paths: &'a [u8], i: u32) -> &'a [u8] {
    let e = &entries[i as usize];
    &paths[e.path_off as usize..e.path_off as usize + e.path_len as usize]
}

/// Bytes after the last separator of an arena path. The sort keys need the
/// basename without building a `String` (the CLI/server variants of this
/// helper work on `str`; this one is allocation-free on raw arena bytes).
fn basename_bytes(p: &[u8]) -> &[u8] {
    match p.iter().rposition(|&b| b == b'\\' || b == b'/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

/// A big-endian prefix has the same ordering as its bytes. Equal prefixes
/// (including padding) are always resolved with the complete sort key.
fn sort_prefix(bytes: &[u8], fold_case: bool) -> u64 {
    let mut prefix = [0; 8];
    for (dest, &src) in prefix.iter_mut().zip(bytes) {
        *dest = if fold_case { fold(src) } else { src };
    }
    u64::from_be_bytes(prefix)
}

fn sift_down<T>(heap: &mut [T], mut root: usize, cmp: &impl Fn(&T, &T) -> Ordering) {
    loop {
        let mut child = root * 2 + 1;
        if child >= heap.len() {
            return;
        }
        if child + 1 < heap.len() && cmp(&heap[child], &heap[child + 1]) == Ordering::Less {
            child += 1;
        }
        if cmp(&heap[root], &heap[child]) != Ordering::Less {
            return;
        }
        heap.swap(root, child);
        root = child;
    }
}

fn select_top<T>(items: &mut Vec<T>, limit: usize, cmp: impl Fn(&T, &T) -> Ordering) {
    if limit == 0 {
        items.clear();
        return;
    }
    if items.len() > limit {
        items.select_nth_unstable_by(limit - 1, &cmp);
        items.truncate(limit);
    }
    items.sort_unstable_by(cmp);
}

#[inline]
fn fold(b: u8) -> u8 {
    if b.is_ascii_uppercase() { b + 32 } else { b }
}

fn trigram(w: &[u8]) -> u32 {
    ((w[0] as u32) << 16) | ((w[1] as u32) << 8) | w[2] as u32
}

/// Candidate-side counterpart of the arena path scan. Boundary and ASCII
/// folding checks are shared with the whole-index evaluator.
fn path_contains(path: &[u8], needle: &[u8], boundary: bool) -> bool {
    if needle.is_empty() {
        return true;
    }
    let mut from = 0;
    while from < path.len() {
        let rel = ci_literal_candidate(&path[from..], needle);
        let Some(rel) = rel else { break };
        let pos = from + rel;
        if pos + needle.len() <= path.len()
            && ci_eq_at(path, pos, needle)
            && (!boundary || path_component_at(path, pos, needle.len(), 0, path.len()))
        {
            return true;
        }
        from = pos + 1;
    }
    false
}

/// Find a possible literal start. The caller verifies the complete needle.
/// Only ASCII letters are folded; punctuation and UTF-8 bytes compare raw.
fn ci_literal_candidate(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let starts = hay.len().checked_sub(needle.len())? + 1;
    #[cfg(target_arch = "x86_64")]
    if needle.len() > 1 && starts >= 32 && std::is_x86_feature_detected!("avx2") {
        // SAFETY: runtime feature detection above, nonempty needle fitting
        // inside hay. The AVX2 function bounds both loads by `starts`.
        return unsafe { ci_literal_candidate_avx2(hay, needle) };
    }
    ci_first_byte(&hay[..starts], needle[0])
}

#[inline]
fn ci_first_byte(hay: &[u8], byte: u8) -> Option<usize> {
    let first = fold(byte);
    if first.is_ascii_lowercase() {
        memchr::memchr2(first, first - 32, hay)
    } else {
        memchr::memchr(first, hay)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn ci_literal_candidate_avx2(hay: &[u8], needle: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;
    let last = needle.len() - 1;
    let starts = hay.len() - last;
    let first_byte = fold(needle[0]);
    let last_byte = fold(needle[last]);
    let first_mask = _mm256_set1_epi8(if first_byte.is_ascii_lowercase() {
        32
    } else {
        0
    });
    let last_mask = _mm256_set1_epi8(if last_byte.is_ascii_lowercase() {
        32
    } else {
        0
    });
    let first_key = _mm256_set1_epi8(first_byte as i8);
    let last_key = _mm256_set1_epi8(last_byte as i8);
    let mut from = 0;
    while starts - from >= 32 {
        // SAFETY: from + 32 <= starts <= hay.len(), and the second load
        // ends at from + last + 32 <= starts + last == hay.len().
        let (head, tail) = unsafe {
            (
                _mm256_loadu_si256(hay.as_ptr().add(from).cast()),
                _mm256_loadu_si256(hay.as_ptr().add(from + last).cast()),
            )
        };
        let head = _mm256_cmpeq_epi8(_mm256_or_si256(head, first_mask), first_key);
        let tail = _mm256_cmpeq_epi8(_mm256_or_si256(tail, last_mask), last_key);
        let mask = _mm256_movemask_epi8(_mm256_and_si256(head, tail)) as u32;
        if mask != 0 {
            return Some(from + mask.trailing_zeros() as usize);
        }
        from += 32;
    }
    ci_first_byte(&hay[from..starts], first_byte).map(|pos| from + pos)
}

/// Folded comparison of `hay[pos..pos+len]` against the (lowercased) needle.
#[inline]
fn ci_eq_at(hay: &[u8], pos: usize, needle: &[u8]) -> bool {
    hay[pos..pos + needle.len()]
        .iter()
        .zip(needle)
        .all(|(h, n)| fold(*h) == *n)
}

/// True when a CI match at `[pos, pos+len)` inside the path span
/// `[start, end)` is delimited by path separators (or the span edges) on both
/// sides — i.e. the match covers a whole path component.
#[inline]
fn path_component_at(hay: &[u8], pos: usize, len: usize, start: usize, end: usize) -> bool {
    let left_ok = pos == start || matches!(hay[pos - 1], b'\\' | b'/');
    let right = pos + len;
    let right_ok = right >= end || matches!(hay[right], b'\\' | b'/');
    left_ok && right_ok
}

/// ASCII-case-insensitive byte comparison (non-ASCII compares raw).
fn ci_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let n = a.len().min(b.len());
    for i in 0..n {
        let c = fold(a[i]).cmp(&fold(b[i]));
        if c != Ordering::Equal {
            return c;
        }
    }
    a.len().cmp(&b.len())
}

fn ci_starts_with(hay: &[u8], needle: &[u8]) -> bool {
    hay.len() >= needle.len() && ci_cmp(&hay[..needle.len()], needle) == Ordering::Equal
}

/// Strip trailing path separators from a byte slice (`D:\` → `D:`).
fn trim_seps(mut s: &[u8]) -> &[u8] {
    while matches!(s.last(), Some(b'\\') | Some(b'/')) {
        s = &s[..s.len() - 1];
    }
    s
}

/// Term-evaluation result: borrowed when the term maps directly onto a
/// precomputed id list (no copy), owned when computed, or a dense bitmap for
/// high-cardinality sets (attribute ranges, complements, big intersections).
enum IdSet<'a> {
    Borrowed(&'a [u32]),
    Owned(Vec<u32>),
    Bits(Bitset),
}

impl IdSet<'_> {
    fn cardinality(&self) -> usize {
        match self {
            IdSet::Borrowed(s) => s.len(),
            IdSet::Owned(v) => v.len(),
            IdSet::Bits(b) => b.ones as usize,
        }
    }
    fn is_empty(&self) -> bool {
        match self {
            IdSet::Borrowed(s) => s.is_empty(),
            IdSet::Owned(v) => v.is_empty(),
            IdSet::Bits(b) => b.ones == 0,
        }
    }
    fn into_owned(self) -> Vec<u32> {
        match self {
            IdSet::Borrowed(s) => s.to_vec(),
            IdSet::Owned(v) => v,
            IdSet::Bits(b) => b.to_vec(),
        }
    }
}

/// Dense bitmap over entry ids — 512KB per 4.17M entries. High-cardinality
/// intermediates live as bitmaps: O(1) set/test, cheap invert/AND/NOT, and
/// materialization allocates only the survivors.
pub(crate) struct Bitset {
    words: Vec<u64>,
    /// Bit capacity (entry count); the tail word is masked beyond this.
    cap: u32,
    ones: u64,
}

impl Bitset {
    pub(crate) fn new(cap: u32) -> Self {
        Bitset {
            words: vec![0u64; cap.div_ceil(64) as usize],
            cap,
            ones: 0,
        }
    }

    fn full(cap: u32) -> Self {
        let w = cap.div_ceil(64) as usize;
        let mut words = vec![u64::MAX; w];
        let rem = cap as usize % 64;
        if rem != 0 {
            words[w - 1] = (1u64 << rem) - 1;
        }
        let ones = if rem != 0 {
            ((w - 1) as u64) * 64 + rem as u64
        } else {
            (w as u64) * 64
        };
        Bitset { words, cap, ones }
    }

    #[inline]
    pub(crate) fn set(&mut self, id: u32) {
        let w = (id >> 6) as usize;
        let m = 1u64 << (id & 63);
        if self.words[w] & m == 0 {
            self.ones += 1;
        }
        self.words[w] |= m;
    }

    #[inline]
    fn clear(&mut self, id: u32) {
        let w = (id >> 6) as usize;
        let m = 1u64 << (id & 63);
        if self.words[w] & m != 0 {
            self.ones -= 1;
        }
        self.words[w] &= !m;
    }

    #[inline]
    pub(crate) fn test(&self, id: u32) -> bool {
        let w = (id >> 6) as usize;
        self.words[w] & (1u64 << (id & 63)) != 0
    }

    pub(crate) fn ones(&self) -> u64 {
        self.ones
    }

    fn and_with(&mut self, other: &Bitset) {
        debug_assert_eq!(self.cap, other.cap);
        let mut ones = 0u64;
        for (a, b) in self.words.iter_mut().zip(other.words.iter()) {
            *a &= *b;
            ones += a.count_ones() as u64;
        }
        self.ones = ones;
    }

    fn and_not(&mut self, other: &Bitset) {
        debug_assert_eq!(self.cap, other.cap);
        let mut ones = 0u64;
        for (a, b) in self.words.iter_mut().zip(other.words.iter()) {
            *a &= !*b;
            ones += a.count_ones() as u64;
        }
        self.ones = ones;
    }

    /// Keep only ids present in this bitmap; `ids` is already ascending, so
    /// the result stays ascending with no re-sort.
    fn filter_sorted(&self, ids: &[u32]) -> Vec<u32> {
        let mut out = Vec::new();
        for &id in ids {
            if self.test(id) {
                out.push(id);
            }
        }
        out
    }

    fn clear_ids(&mut self, ids: &[u32]) {
        for &id in ids {
            self.clear(id);
        }
    }

    fn to_vec(&self) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.ones as usize);
        for (wi, &w) in self.words.iter().enumerate() {
            if w == 0 {
                continue;
            }
            let base = (wi as u32) << 6;
            let mut bits = w;
            while bits != 0 {
                let b = bits.trailing_zeros();
                out.push(base + b);
                bits &= bits - 1;
            }
        }
        out
    }
}

/// Cardinality above which sorted-list intersection is beaten by bitmap
/// conversion (promote the smaller side to a bitmap, filter the larger one).
const BIG_SET: usize = 1 << 19;

/// AND-combine two id sets, choosing the cheapest representation per step.
/// Results are always ascending.
fn combine_and(a: IdSet<'_>, b: IdSet<'_>, n: u32) -> IdSet<'static> {
    use IdSet::*;
    match (a, b) {
        (Borrowed(x), Borrowed(y)) => and_sorted(x, y, n),
        (Owned(x), Borrowed(y)) => and_sorted(&x, y, n),
        (Borrowed(x), Owned(y)) => and_sorted(x, &y, n),
        (Owned(x), Owned(y)) => and_sorted(&x, &y, n),
        (Bits(bits), Borrowed(y)) | (Borrowed(y), Bits(bits)) => Owned(bits.filter_sorted(y)),
        (Bits(bits), Owned(y)) | (Owned(y), Bits(bits)) => Owned(bits.filter_sorted(&y)),
        (Bits(mut a), Bits(b)) => {
            a.and_with(&b);
            Bits(a)
        }
    }
}

/// Sorted×sorted AND: galloping merge for small sides; for two big sides,
/// promote the smaller one to a bitmap and filter the larger — no O(n+m)
/// sweep over multi-million-id arrays.
fn and_sorted(a: &[u32], b: &[u32], n: u32) -> IdSet<'static> {
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if small.len() >= BIG_SET {
        let mut bits = Bitset::new(n);
        for &x in small {
            bits.set(x);
        }
        IdSet::Owned(bits.filter_sorted(large))
    } else {
        IdSet::Owned(intersect(a, b))
    }
}

/// Subtract `ids` from `acc` in the cheapest representation.
fn combine_subtract(acc: IdSet<'_>, ids: IdSet<'_>) -> IdSet<'static> {
    use IdSet::*;
    match (acc, ids) {
        (Bits(mut a), Borrowed(b)) => {
            a.clear_ids(b);
            Bits(a)
        }
        (Bits(mut a), Owned(b)) => {
            a.clear_ids(&b);
            Bits(a)
        }
        (Bits(mut a), Bits(b)) => {
            a.and_not(&b);
            Bits(a)
        }
        (Owned(a), Borrowed(b)) => Owned(subtract(&a, b)),
        (Borrowed(a), Borrowed(b)) => Owned(subtract(a, b)),
        (Owned(a), Owned(b)) => Owned(subtract(&a, &b)),
        (Borrowed(a), Owned(b)) => Owned(subtract(a, &b)),
        (Borrowed(a), Bits(b)) => Owned(a.iter().copied().filter(|id| !b.test(*id)).collect()),
        (Owned(a), Bits(b)) => Owned(a.iter().copied().filter(|id| !b.test(*id)).collect()),
    }
}

/// Sorted-intersection of two ascending id slices. When the size ratio is
/// large (>= 8x) it iterates the smaller side and gallops (exponential probe
/// plus binary search) into the larger one — O(|small| · log |large|) instead
/// of an O(|small| + |large|) sweep over a multi-million-id set. Both inputs
/// stay untouched; the caller owns the result.
fn intersect(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if large.len() >= small.len().saturating_mul(8) {
        let mut out = Vec::with_capacity(small.len());
        let mut base = 0usize;
        for &x in small {
            // Exponential probe while large[lo + step] < x; the guard
            // `step < large.len() - lo` also prevents usize overflow.
            let mut lo = base;
            let mut step = 1usize;
            while step < large.len() - lo && large[lo + step] < x {
                step <<= 1;
            }
            // lower_bound of x in large[lo .. lo+step]
            let mut hi = (lo + step).min(large.len());
            while lo < hi {
                let mid = (lo + hi) >> 1;
                if large[mid] < x {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            base = lo;
            if base < large.len() && large[base] == x {
                out.push(x);
                base += 1;
            }
        }
        out
    } else {
        let mut out = Vec::with_capacity(small.len());
        let (mut i, mut j) = (0usize, 0usize);
        while i < small.len() && j < large.len() {
            match small[i].cmp(&large[j]) {
                Ordering::Less => i += 1,
                Ordering::Greater => j += 1,
                Ordering::Equal => {
                    out.push(small[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
        out
    }
}

fn union(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            Ordering::Greater => {
                out.push(b[j]);
                j += 1;
            }
            Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

fn subtract(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len());
    let mut j = 0;
    for &x in a {
        while j < b.len() && b[j] < x {
            j += 1;
        }
        if j < b.len() && b[j] == x {
            continue;
        }
        out.push(x);
    }
    out
}

/// Glob tokens, lowercased, consecutive stars collapsed; implicit leading star
/// for substring semantics (consistent with the SQL LIKE path).
#[derive(Debug, Clone, Copy, PartialEq)]
enum GTok {
    Lit(u8),
    Any,
    Star,
}

fn glob_prefix(pattern: &str) -> Vec<u8> {
    pattern.chars()
        .take_while(|c| *c != '*' && *c != '?')
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .into_bytes()
}

fn glob_tokens(p: &str) -> Vec<GTok> {
    let mut out: Vec<GTok> = Vec::new();
    for c in p.chars().flat_map(char::to_lowercase) {
        match c {
            '*' => {
                if out.last() != Some(&GTok::Star) {
                    out.push(GTok::Star);
                }
            }
            '?' => out.push(GTok::Any),
            c => {
                let mut buf = [0u8; 4];
                for &b in c.encode_utf8(&mut buf).as_bytes() {
                    out.push(GTok::Lit(b));
                }
            }
        }
    }
    if out.first() != Some(&GTok::Star) {
        out.insert(0, GTok::Star);
    }
    out
}

/// Compiled glob matcher: literal segments between `Star`s, each compiled to
/// a Shift-And mask table (or a naive matcher for pathological >64-token
/// segments). Compiled ONCE per query; matching is per-candidate and
/// zero-allocation. Byte-level `?` semantics and ASCII case folding are
/// preserved exactly (same contract as the old DP matcher).
struct GlobProg {
    segs: Vec<GlobSeg>,
    /// No trailing `*` → the last segment must end exactly at hay.len()
    /// (full-string match, same as the old DP: `*.rs` must not match
    /// "main.rss", while the implicit leading star keeps the prefix free).
    anchored_end: bool,
}

#[allow(clippy::large_enum_variant)]
enum GlobSeg {
    /// Shift-And: `n` tokens, 2 KB on-stack mask table (both case variants of
    /// each literal folded in, so one table serves lowercase names AND
    /// original-case paths). Large-variant lint muted: the Bit variant is the
    /// overwhelmingly common case and lives on the caller's stack, not the heap.
    Bit {
        n: u8,
        masks: [u64; 256],
    },
    Naive(Vec<GTok>),
}

impl GlobProg {
    fn compile(tokens: &[GTok]) -> GlobProg {
        let anchored_end = tokens.last() != Some(&GTok::Star);
        let segs = tokens
            .split(|t| *t == GTok::Star)
            .flat_map(|seg| {
                if seg.is_empty() {
                    None
                } else if seg.len() <= 64 {
                    let mut masks = [0u64; 256];
                    for (j, t) in seg.iter().enumerate() {
                        match t {
                            GTok::Lit(c) => {
                                let c = *c; // already lowercased by glob_tokens
                                masks[c as usize] |= 1 << j;
                                if c.is_ascii_lowercase() {
                                    masks[(c - 32) as usize] |= 1 << j;
                                }
                            }
                            GTok::Any => {
                                for m in masks.iter_mut() {
                                    *m |= 1 << j;
                                }
                            }
                            GTok::Star => unreachable!("segments contain no stars"),
                        }
                    }
                    Some(GlobSeg::Bit {
                        n: seg.len() as u8,
                        masks,
                    })
                } else {
                    Some(GlobSeg::Naive(seg.to_vec()))
                }
            })
            .collect();
        GlobProg { segs, anchored_end }
    }

    /// Greedy earliest-match per segment is safe: an earlier segment end
    /// leaves a superset of valid starts for every later segment (a `*`
    /// matches any run, including empty). The anchored-end contract applies
    /// to the final segment only.
    fn matches(&self, hay: &[u8]) -> bool {
        let mut pos = 0usize;
        let last = self.segs.len();
        for (i, seg) in self.segs.iter().enumerate() {
            let anchored = i == last - 1 && self.anchored_end;
            let (found, end) = match seg {
                GlobSeg::Bit { n, masks } => bit_seg_match(*n as usize, masks, hay, pos, anchored),
                GlobSeg::Naive(tokens) => naive_seg_match(tokens, hay, pos, anchored),
            };
            if !found {
                return false;
            }
            pos = end;
        }
        true
    }
}

/// Shift-And segment match. Earliest position in hay[start..] where the
/// segment's literal bytes and `?` wildcards line up; with `anchored`, the
/// match must end exactly at hay.len() (the scan runs to the end and the
/// final automaton state answers "some suffix ends here").
fn bit_seg_match(
    n: usize,
    masks: &[u64; 256],
    hay: &[u8],
    start: usize,
    anchored: bool,
) -> (bool, usize) {
    if start + n > hay.len() {
        return (false, start);
    }
    let target = 1u64 << (n - 1);
    let mut state: u64 = 0;
    if anchored {
        // A fixed-length final segment has exactly one possible start.
        // Earlier segments already checked that start + n <= hay.len().
        for &b in &hay[hay.len() - n..] {
            // compile() includes both ASCII cases in each literal mask.
            state = ((state << 1) | 1) & masks[b as usize];
        }
        (state & target != 0, hay.len())
    } else {
        for (k, &b) in hay[start..].iter().enumerate() {
            state = ((state << 1) | 1) & masks[b as usize];
            if state & target != 0 {
                return (true, start + k + 1);
            }
        }
        (false, start)
    }
}

/// Fallback for >64-token segments (pathological: names are ≤ 255 bytes).
fn naive_seg_match(tokens: &[GTok], hay: &[u8], start: usize, anchored: bool) -> (bool, usize) {
    let n = tokens.len();
    if start + n > hay.len() {
        return (false, start);
    }
    if anchored {
        let pos = hay.len() - n;
        let ok = tokens.iter().enumerate().all(|(j, t)| match t {
            GTok::Lit(c) => fold(hay[pos + j]) == *c,
            GTok::Any => true,
            GTok::Star => unreachable!(),
        });
        return (ok, hay.len());
    }
    for pos in start..=hay.len() - n {
        let ok = tokens.iter().enumerate().all(|(j, t)| match t {
            GTok::Lit(c) => fold(hay[pos + j]) == *c,
            GTok::Any => true,
            GTok::Star => unreachable!(),
        });
        if ok {
            return (true, pos + n);
        }
    }
    (false, start)
}

/// Longest contiguous run of literal bytes in the token list — the SIMD
/// prefilter seed for the full-scan glob path. Glob has no alternation, so
/// every literal run must appear in any match: a sound superset filter.
fn longest_literal_run(tokens: &[GTok]) -> Vec<u8> {
    let mut best: Vec<u8> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    for t in tokens {
        match t {
            GTok::Lit(c) => cur.push(*c),
            _ => {
                if cur.len() > best.len() {
                    best = cur.clone();
                }
                cur.clear();
            }
        }
    }
    if cur.len() > best.len() {
        best = cur;
    }
    best
}

/// Byte histogram of an arena — computed lazily once per process, used by the
/// glob prefilter to pick the rarest literal byte as its 1-byte seed.
fn arena_byte_freq(arena: &[u8]) -> [u32; 256] {
    let mut f = [0u32; 256];
    for &b in arena {
        f[b as usize] += 1;
    }
    f
}

/// Bit-parallel glob match over bytes with ASCII case folding (no allocation).
/// Test-only convenience wrapper (the engine uses `GlobProg` directly).
#[cfg(test)]
fn glob_match(tokens: &[GTok], hay: &[u8]) -> bool {
    GlobProg::compile(tokens).matches(hay)
}

/// Extract exact literals from a (pre-lowercased) regex pattern for SIMD
/// prefiltering. regex-syntax guarantees every match contains at least one
/// extracted literal, so "entry contains any of these" is a sound superset
/// filter; candidates are verified with the full regex afterwards. Returns
/// None when the pattern has no usable literal (pure classes/quantifiers).
/// Capped at a few seeds so alternation-heavy patterns stay cheap.
fn regex_literal_seeds(pattern: &str) -> Option<Vec<Vec<u8>>> {
    use regex_syntax::hir::literal::Extractor;
    let hir = regex_syntax::Parser::new().parse(pattern).ok()?;
    let seq = Extractor::new().extract(&hir);
    let lits = seq.literals()?;
    const MAX_SEEDS: usize = 8;
    let mut out: Vec<Vec<u8>> = Vec::new();
    for lit in lits {
        if !lit.is_exact() || lit.as_bytes().is_empty() {
            continue;
        }
        out.push(lit.as_bytes().to_vec());
        if out.len() >= MAX_SEEDS {
            break;
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EntryMeta;

    fn rows() -> Vec<(&'static str, EntryMeta)> {
        let now = 1_700_000_000i64;
        vec![
            (
                r"D:\docs\年度报告.md",
                EntryMeta {
                    size: 100,
                    mtime: now,
                    ctime: now,
                    flags: 0,
                    ..Default::default()
                },
            ),
            (
                r"D:\docs\readme.txt",
                EntryMeta {
                    size: 500,
                    mtime: now - 10_000_000,
                    ctime: now,
                    flags: 0,
                    ..Default::default()
                },
            ),
            (
                r"D:\proj\src\main.rs",
                EntryMeta {
                    size: 2 << 20,
                    mtime: now,
                    ctime: now,
                    flags: 0,
                    frn: Some(42),
                    ..Default::default()
                },
            ),
            (
                r"D:\proj\src\lib.rs",
                EntryMeta {
                    size: 3 << 20,
                    mtime: now - 100,
                    ctime: now,
                    flags: EntryMeta::FLAG_HIDDEN,
                    ..Default::default()
                },
            ),
            (
                r"D:\media\rs.jpg",
                EntryMeta {
                    size: 9 << 20,
                    mtime: now,
                    ctime: now,
                    flags: 0,
                    ..Default::default()
                },
            ),
            (
                r"D:\media\sub",
                EntryMeta {
                    is_dir: true,
                    size: 0,
                    mtime: now,
                    ctime: now,
                    flags: 0,
                    ..Default::default()
                },
            ),
        ]
    }

    fn build_mem() -> MemIndex {
        let mut b = MemBuilder::default();
        for (path, meta) in rows() {
            b.push(path, meta);
        }
        b.finish()
    }

    #[test]
    fn builder_folds_and_reverses_ascii_names_in_place() {
        let mut b = MemBuilder::default();
        b.push(r"D:\docs\ReadMe.TXT", EntryMeta::default());
        b.push(r"D:\docs\年度报告.md", EntryMeta::default());
        let mem = b.finish();

        assert_eq!(mem.name_l_bytes(0), b"readme.txt");
        assert_eq!(mem.rev_bytes(0), b"txt.emdaer");
        assert_eq!(mem.name_l_bytes(1), "年度报告.md".as_bytes());
    }

    #[test]
    fn candidate_filters_match_full_evaluation() {
        let mut b = MemBuilder::default();
        for (i, path) in [
            r"D:\fixture\MAIN.RS",
            r"d:\fixture\main.rss",
            r"D:\fixture\a.gitb\lib.rs",
            r"D:\fixture\.Git\lib.rs",
            r"D:\fixture\node_modules\readme.txt",
            r"D:\fixture\node_modules_old\ReadMe.TXT",
            r"D:\fixture2\main.rs",
            r"D:\fixture\子目录\报告.RS",
            r"D:\fixture\ÄÖÉ.txt",
            r"D:\fixture\a/foo/bar",
            r"D:\fixture\bfooBAR.txt",
            r"D:\fixture\foo\bar",
            r"D:\fixture\İ.rs",
            r"D:\fixture\nested\.git",
            r"D:\fixture",
            r"D:\other\",
        ]
        .iter()
        .enumerate()
        {
            b.push(
                path,
                EntryMeta {
                    is_dir: i % 5 == 0,
                    size: [0, 1, 1024, u64::MAX][i % 4],
                    mtime: [i64::MIN, 0, 1, i64::MAX][i % 4],
                    ctime: i as i64,
                    flags: i as u8,
                    ..EntryMeta::default()
                },
            );
        }
        let mem = b.finish();
        let terms = [
            "main",
            "m",
            "missing",
            "报告",
            "äöé",
            "*.rs",
            "*.报告",
            "ext:rs,txt,rs",
            "ext:missing",
            "size:0",
            "size:>1kb",
            "size:<1kb",
            "dm:1970-01-01",
            "dc:1970-01-01",
            "type:file",
            "type:dir",
            "hidden:true",
            "hidden:false",
            "system:true",
            "readonly:false",
            "reparse:true",
            r"parent:D:\fixture",
            r"parent:D:\fixture\",
            r"path:D:\missing",
            r"fixture\a",
            "skip:.git,node_modules",
            "skip:foo/bar",
            "skip:报告.rs",
            "regex:.*\\.rs$",
            "a?c",
            "ma*",
            "m*",
            "*foo*bar",
            r"D:\fixture\*",
            "*",
            "???",
        ];
        let all = mem.all_ids();
        for raw in terms {
            let q = Query::parse(raw).unwrap();
            let term = q.include.first().or_else(|| q.exclude.first()).unwrap();
            let expected = mem.eval(term).into_owned();
            for exclude in [false, true] {
                let mut ids = all.clone();
                mem.filter_term(&mut ids, term, exclude);
                assert_eq!(
                    ids,
                    if exclude {
                        subtract(&all, &expected)
                    } else {
                        expected.clone()
                    },
                    "{raw} exclude={exclude}"
                );
            }
            for seed in [
                r"parent:D:\fixture",
                "ext:rs",
                "main",
                "size:0",
                "hidden:true",
                "type:dir",
                "missing",
            ] {
                for combined in [
                    format!("{seed} {raw}"),
                    format!("{raw} {seed}"),
                    format!("{seed} !{raw}"),
                ] {
                    let q = Query::parse(&combined).unwrap();
                    assert_eq!(mem.search(&q), mem.search_eager(&q), "{combined}");
                }
            }
        }
        for raw in [
            "",
            "!main !hidden:true",
            "type:file type:dir",
            "missing skip:.git",
        ] {
            let q = Query::parse(raw).unwrap();
            assert_eq!(mem.search(&q), mem.search_eager(&q), "{raw}");
            assert!(MemBuilder::default().finish().search(&q).is_empty());
        }
    }

    #[test]
    fn sorted_permutation_page_matches_full_sort() {
        let mut b = MemBuilder::default();
        for i in 0..4096 {
            b.push(
                &format!(
                    r"D:\sort\{:04}\{}.txt",
                    (4095 - i) / 3,
                    ["ÉFILE", "ÉFile", "éfile"][i as usize % 3]
                ),
                EntryMeta {
                    size: (i / 7) as u64,
                    mtime: i / 5,
                    ctime: 0,
                    ..EntryMeta::default()
                },
            );
        }
        let mem = b.finish();
        let all = mem.all_ids();
        let mut shuffled = all.clone();
        shuffled.reverse();
        shuffled.extend([u32::MAX, 0, 7]);
        let sparse: Vec<_> = all.iter().copied().filter(|i| i % 3 == 0).collect();
        for ids in [&all, &shuffled, &sparse] {
            for key in SortKey::ALL {
                for desc in [false, true] {
                    let mut expected = mem.hits(ids, usize::MAX);
                    expected.sort_by(|a, b| key.cmp_hits(a, b, desc));
                    for limit in [0, 1, 17, 100, usize::MAX] {
                        let got = mem.hits_sorted(ids, limit, key, desc);
                        assert_eq!(
                            got.iter().map(|h| &h.path).collect::<Vec<_>>(),
                            expected
                                .iter()
                                .take(limit)
                                .map(|h| &h.path)
                                .collect::<Vec<_>>(),
                            "{key:?} desc={desc} limit={limit}"
                        );
                    }
                }
            }
        }
        assert!(
            mem.sorted_index_page(&all, 17, SortKey::Size, true)
                .is_some()
        );
        assert!(
            mem.sorted_index_page(&all, 17, SortKey::Ctime, true)
                .is_none()
        );
    }

    #[test]
    fn trigram_pruning_matches_naive_substrings() {
        let mut b = MemBuilder::default();
        for i in 0..1000 {
            b.push(
                &format!(r"D:\names\readme_{:04}_abcabc_报告.txt", i * 7919 % 1000),
                EntryMeta::default(),
            );
        }
        let mem = b.finish();
        for needle in [
            "readme",
            "readme_0001",
            "999_abc",
            "abcabc",
            "cabca",
            "abcabca",
            "报告",
            "报告.txt",
            "missing",
        ] {
            let expected: Vec<_> = (0..mem.len())
                .filter(|&i| {
                    mem.name_l_bytes(i)
                        .windows(needle.len())
                        .any(|w| w == needle.as_bytes())
                })
                .map(|i| i as u32)
                .collect();
            assert_eq!(mem.scan_names(needle.as_bytes()), expected, "{needle}");
        }
    }

    #[test]
    fn attribute_ranges_match_entry_scan_at_list_bitmap_boundary() {
        let mut b = MemBuilder::default();
        for i in 0..200 {
            b.push(
                &format!(r"D:\range\file{i}"),
                EntryMeta {
                    size: (199 - i) as u64,
                    mtime: i - 100,
                    ctime: 100 - i,
                    ..EntryMeta::default()
                },
            );
        }
        let mem = b.finish();
        for count in [0, 1, 63, 64, 65, 200] {
            let ids = mem
                .range_set(&mem.by_size, |e| e.size, 0, count)
                .into_owned();
            assert_eq!(
                ids,
                mem.entries
                    .iter()
                    .filter(|e| e.size < count)
                    .map(|e| e.id)
                    .collect::<Vec<_>>()
            );
            let ids = mem
                .range_set(&mem.by_mtime, |e| e.mtime, -100, count as i64 - 100)
                .into_owned();
            assert_eq!(
                ids,
                mem.entries
                    .iter()
                    .filter(|e| e.mtime < count as i64 - 100)
                    .map(|e| e.id)
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn exact_path_lookup_rejects_longer_prefix_matches() {
        let mut b = MemBuilder::default();
        for path in [r"D:\proj2", r"D:\proj\child", r"D:\PROJ", r"D:\proj3"] {
            b.push(path, EntryMeta::default());
        }
        let mem = b.finish();
        assert_eq!(mem.find_path_idx(r"d:\proj"), Some(2));
        assert_eq!(mem.find_path_idx(r"d:\pro"), None);
        assert_eq!(mem.find_path_idx(r"d:\proj0"), None);
        assert_eq!(mem.subtree_ids(br"d:\proj"), vec![1, 2]);
        assert_eq!(
            mem.subtree_path_order(br"d:\proj\").collect::<Vec<_>>(),
            vec![2, 1]
        );
        assert!(mem.subtree_ids(b"").is_empty());
        assert!(mem.subtree_ids(br"\/").is_empty());
    }

    #[test]
    fn bitset_roundtrip_and_ops() {
        let n = 130u32; // spans 3 words with a masked tail
        let mut b = Bitset::new(n);
        assert_eq!(b.ones, 0);
        b.set(0);
        b.set(63);
        b.set(64);
        b.set(129);
        b.set(64); // duplicate set must not double-count
        assert_eq!(b.ones, 4);
        assert!(b.test(0) && b.test(63) && b.test(64) && b.test(129));
        assert!(!b.test(1) && !b.test(65) && !b.test(128));
        b.clear(63);
        assert_eq!(b.ones, 3);
        assert!(!b.test(63));
        assert_eq!(b.to_vec(), vec![0, 64, 129]);

        let f = Bitset::full(n);
        assert_eq!(f.ones, n as u64);
        assert_eq!(f.to_vec().len(), n as usize);
        // Bit 130 is the first masked bit beyond cap: never set, and its word
        // exists (130 < 3*64) so test() stays in bounds by the id < cap
        // contract.
        assert!(!f.test(130));

        let mut c = Bitset::full(n);
        c.and_with(&b);
        assert_eq!(c.to_vec(), vec![0, 64, 129]);
        c.and_not(&b);
        assert!(c.ones == 0);

        let mut d = Bitset::new(n);
        d.clear_ids(&[2, 5, 129]);
        assert_eq!(d.ones, 0);
        d.set(129);
        d.clear_ids(&[129]);
        assert_eq!(d.ones, 0);

        // filter_sorted preserves ascending order
        let keep = Bitset::full(n);
        let ids = vec![1u32, 2, 3, 64, 65, 100];
        assert_eq!(keep.filter_sorted(&ids), ids);
    }

    #[test]
    fn big_set_intersection_matches_sorted_path() {
        // Two > BIG_SET sides must produce the same result as the small-side
        // galloping merge — exercises the bitmap promotion branch.
        let n = 2 * BIG_SET as u32;
        let a: Vec<u32> = (0..n).step_by(2).collect();
        let b: Vec<u32> = (0..n).step_by(3).collect();
        let via_bits = and_sorted(&a, &b, n);
        let expect = intersect(&a, &b);
        let IdSet::Owned(got) = via_bits else {
            panic!("expected Owned result")
        };
        assert_eq!(got, expect);
    }

    #[test]
    fn glob_tokens_and_match() {
        let t = glob_tokens("*.rs");
        assert!(glob_match(&t, b"main.rs"));
        assert!(!glob_match(&t, b"main.rss"));
        let t = glob_tokens("a?c");
        assert!(glob_match(&t, b"xxabc"));
        assert!(!glob_match(&t, b"xxabbc"));
        // case-insensitive, wildcard pattern
        let t = glob_tokens("READme*");
        assert!(glob_match(&t, b"readme.txt"));
    }

    /// Reference DP glob matcher (the pre-bit-parallel implementation),
    /// retained as the correctness oracle for the compiled matcher.
    fn glob_match_dp(tokens: &[GTok], hay: &[u8]) -> bool {
        let n = hay.len();
        let mut prev = vec![false; n + 1];
        let mut cur = vec![false; n + 1];
        prev[0] = true;
        for &t in tokens {
            match t {
                GTok::Star => {
                    cur.fill(false);
                    let mut run = prev[0];
                    cur[0] = run;
                    for j in 1..=n {
                        if prev[j] {
                            run = true;
                        }
                        cur[j] = run;
                    }
                }
                _ => {
                    cur.fill(false);
                    for j in 1..=n {
                        if prev[j - 1] {
                            cur[j] = match t {
                                GTok::Any => true,
                                GTok::Lit(c) => fold(hay[j - 1]) == c,
                                GTok::Star => unreachable!(),
                            };
                        }
                    }
                }
            }
            std::mem::swap(&mut prev, &mut cur);
        }
        prev[n]
    }

    #[test]
    fn glob_bitparallel_cases() {
        let gm = |p: &str, h: &str| glob_match(&glob_tokens(p), h.as_bytes());
        assert!(gm("*.rs", "main.rs"));
        assert!(!gm("*.rs", "main.rss"));
        assert!(gm("a?c", "abc"));
        assert!(gm("a?c", "axc"));
        assert!(gm("a?c", "xabc")); // implicit leading star: substring semantics
        assert!(!gm("a?c", "ac"));
        assert!(gm("*foo*bar*", "xfooybarz"));
        assert!(!gm("*foo*bar*", "barfoo")); // order matters across stars
        assert!(gm("???", "abc"));
        assert!(!gm("???", "ab"));
        // byte-level `?` semantics over UTF-8, end-anchored without trailing star
        assert!(gm("报???", "报告"));
        assert!(gm("报???", "报道"));
        assert!(!gm("报?", "报告")); // 4-byte pattern vs 6-byte hay: cannot end-anchor
        assert!(!gm("报?", "报")); // hay shorter than the 4-token segment
        // case folding against original-case hay
        assert!(gm("MAIN*", "main.rs"));
        assert!(!gm("MAIN*", "sub.rs"));
        // >64-token segment: naive fallback path
        let long = "a".repeat(70) + "z";
        let hay = "x".repeat(10) + &"a".repeat(70) + "z";
        assert!(gm(&format!("*{long}*"), &hay));
        assert!(!gm(&format!("*{long}*"), &"a".repeat(69)));
        assert!(!gm(&format!("*{long}*"), &"a".repeat(71)));
    }

    #[test]
    fn glob_bitparallel_matches_dp_random() {
        // Deterministic pseudo-random patterns over {a,b,A,B,?,*} vs hays over
        // {a,b,A,B}; the compiled matcher must agree with the DP oracle in every
        // case (greedy earliest-match per segment is safe).
        let mut seed = 0x9E37_79B9u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        const ALPHA: &[u8] = b"abAB?*";
        for _ in 0..800 {
            let plen = (rnd() % 8 + 1) as usize;
            let hlen = (rnd() % 14) as usize;
            let p: String = (0..plen)
                .map(|_| ALPHA[(rnd() as usize) % ALPHA.len()] as char)
                .collect();
            let h: String = (0..hlen)
                .map(|_| {
                    let c = b'a' + (rnd() % 2) as u8;
                    (if rnd() % 2 == 0 { c } else { c - 32 }) as char
                })
                .collect();
            let tokens = glob_tokens(&p);
            assert_eq!(
                glob_match(&tokens, h.as_bytes()),
                glob_match_dp(&tokens, h.as_bytes()),
                "pattern={p} hay={h}"
            );
        }
    }

    #[test]
    fn glob_trigram_fragments_match_dp_and_arena_fallback() {
        let mut b = MemBuilder::default();
        for i in 0..600 {
            b.push(&format!(r"D:\glob\file_{i:04}.txt"), EntryMeta::default());
        }
        for name in [
            "xaczz", "aBc", "axc", "abc", "acc", "ab", "c", "zabcabc", "报告", "a\0c",
        ] {
            b.push(&format!(r"D:\glob\{name}"), EntryMeta::default());
        }
        let mut mem = b.finish();
        assert!(mem.glob_trigram_candidates(&glob_tokens("a?c*")).is_some());
        let patterns = [
            "a?c*", "*a?c*", "*ab?*", "*?bc*", "*?ac*", "*a?c*z*", "*a?c*ab*", "*??ab*", "*a?c??*",
            "*zzz?z*", "*报?*", "*?告*", "*a?c*?*", "f?l*", "*???*", "*a??*", "a?c", "*a?c",
        ];
        for p in patterns {
            let tokens = glob_tokens(p);
            let expected: Vec<_> = (0..mem.len())
                .filter(|&i| glob_match_dp(&tokens, mem.name_l_bytes(i)))
                .map(|i| i as u32)
                .collect();
            let actual = mem.scan_glob(&mem.names, p, true);
            assert_eq!(actual, expected, "{p}");
            let trigrams = mem.sec.trigrams;
            mem.sec.trigrams = View::from_slice(&[]);
            assert_eq!(mem.scan_glob(&mem.names, p, true), expected, "v3/v4 {p}");
            mem.sec.trigrams = trigrams;
        }
    }

    #[test]
    fn zero_size_pages_preserve_raw_path_ties_and_fallbacks() {
        let mut b = MemBuilder::default();
        for i in 0..8192 {
            b.push(
                &format!(r"D:\ties\{}\{:05}.txt", ["Z", "a", "A", "z", "报告"][i % 5], 8191 - i),
                EntryMeta {
                    size: if i % 37 == 0 { 0 } else { i as u64 },
                    allocated: if i % 5 == 0 { 0 } else { u64::MAX },
                    ..EntryMeta::default()
                },
            );
        }
        let mut mem = b.finish();
        let all = mem.all_ids();
        let sparse: Vec<_> = all.iter().copied().filter(|id| id % 6 == 1).collect();
        let mut shuffled = all.clone();
        shuffled.reverse();
        shuffled.extend([0, 0, 7, u32::MAX]);
        for legacy in [false, true] {
            if legacy {
                mem.sec.alloc = None;
            }
            for ids in [&all, &sparse, &shuffled] {
                for key in [SortKey::Size, SortKey::Allocated] {
                    for desc in [false, true] {
                        let mut expected = mem.hits(ids, usize::MAX);
                        expected.sort_by(|a, b| key.cmp_hits(a, b, desc));
                        for limit in [0, 1, 100, 1024, 8193] {
                            assert_eq!(
                                mem.hits_sorted(ids, limit, key, desc).iter().map(|h| &h.path).collect::<Vec<_>>(),
                                expected.iter().take(limit).map(|h| &h.path).collect::<Vec<_>>(),
                                "{key:?} desc={desc} limit={limit} legacy={legacy}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn raw_path_pages_handle_prefix_boundaries_and_short_keys() {
        let mut b = MemBuilder::default();
        for i in 0..4096 {
            let name = ["", "a", "a\0", "a\0\0", "A", "a-long-prefix-000", "报告"][i % 7];
            b.push(&format!(r"D:\ties\{name}"), EntryMeta::default());
        }
        let mem = b.finish();
        let ids = mem.all_ids();
        let mut expected: Vec<_> = ids.iter().map(|&i| mem.path_bytes(i as usize)).collect();
        expected.sort_unstable();
        for limit in [1, 100, 600, 4096] {
            let actual = mem.raw_path_page(ids.clone(), limit);
            assert_eq!(
                actual.iter().map(|&i| mem.path_bytes(i as usize)).collect::<Vec<_>>(),
                expected[..limit],
                "limit={limit}"
            );
        }
    }

    #[test]
    fn small_page_heap_matches_hit_comparator() {
        let mut b = MemBuilder::default();
        let names = [
            "abcdefgh0",
            "abcdefgh1",
            "ABCDefgh2",
            "a",
            "a\0",
            "a\0b",
            "É",
            "é",
            "İ",
            "报告",
        ];
        for i in 0..4096 {
            b.push(
                &format!(r"D:\heap\{:04}\{}", 4095 - i, names[i % names.len()]),
                EntryMeta {
                    size: [0, 1, u64::MAX][i % 3],
                    allocated: [u64::MAX, 0, 1][i % 3],
                    mtime: [i64::MIN, 0, i64::MAX][i % 3],
                    ctime: 0,
                    ..EntryMeta::default()
                },
            );
        }
        let mem = b.finish();
        let mut ids = mem.all_ids();
        ids.reverse();
        ids.extend([0, 9, u32::MAX]);
        for key in SortKey::ALL {
            for desc in [false, true] {
                let mut expected = mem.hits(&ids, usize::MAX);
                expected.sort_by(|a, b| key.cmp_hits(a, b, desc));
                for limit in [1, 17, 100, 1024, 8192] {
                    let actual = mem.hits_sorted(&ids, limit, key, desc);
                    assert_eq!(
                        actual.iter().map(|h| &h.path).collect::<Vec<_>>(),
                        expected
                            .iter()
                            .take(limit)
                            .map(|h| &h.path)
                            .collect::<Vec<_>>(),
                        "{key:?} {desc} {limit}"
                    );
                }
                assert!(mem.hits_sorted(&[u32::MAX; 100], 1, key, desc).is_empty());
            }
        }
    }

    #[test]
    fn heap_page_bounds_monotone_replacements() {
        let mut b = MemBuilder::default();
        for i in 0..4096 {
            b.push(&format!(r"D:\heap\{i:04}"), EntryMeta::default());
        }
        let mem = b.finish();
        let ids = mem.all_ids();
        assert!(mem.heap_page(&ids, 100, SortKey::Name, true).is_none());
        assert!(mem.heap_page(&ids, 100, SortKey::Name, false).is_some());
        let hits = mem.hits_sorted(&ids, 100, SortKey::Name, true);
        assert_eq!(hits.first().unwrap().path, r"D:\heap\4095");
        assert_eq!(hits.last().unwrap().path, r"D:\heap\3996");
    }

    #[test]
    fn name_index_merges_unicode_order_exceptions() {
        let mut b = MemBuilder::default();
        for i in 0..4096 {
            b.push(&format!(r"D:\name\file{i:04}"), EntryMeta::default());
        }
        for name in [
            "Ä", "ä", "Z", "z", "K", "K", "İ", "I", "Σ", "σ", "ς", "Я", "я", "报告", "É", "é",
        ] {
            b.push(&format!(r"D:\name\{name}"), EntryMeta::default());
        }
        let mem = b.finish();
        let all = mem.all_ids();
        let filtered: Vec<_> = all.iter().copied().filter(|id| id % 2 == 0).collect();
        for ids in [&all, &filtered] {
            for desc in [false, true] {
                for limit in [1, 17, 100] {
                    let page = mem
                        .sorted_index_page(ids, limit, SortKey::Name, desc)
                        .unwrap();
                    let mut expected = mem.hits(ids, usize::MAX);
                    expected.sort_by(|a, b| SortKey::Name.cmp_hits(a, b, desc));
                    assert_eq!(
                        mem.hits(&page, limit)
                            .iter()
                            .map(|h| &h.path)
                            .collect::<Vec<_>>(),
                        expected
                            .iter()
                            .take(limit)
                            .map(|h| &h.path)
                            .collect::<Vec<_>>(),
                        "{desc} {limit}"
                    );
                }
            }
        }
        assert!(mem.name_order_exceptions.get().unwrap().contains(&4100)); // Kelvin sign
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("name.feridx");
        mem.save(&path).unwrap();
        let mapped = MemIndex::load_dump(&path).unwrap();
        assert_eq!(
            mapped
                .hits_sorted(&all, 100, SortKey::Name, true)
                .iter()
                .map(|h| &h.path)
                .collect::<Vec<_>>(),
            mem.hits_sorted(&all, 100, SortKey::Name, true)
                .iter()
                .map(|h| &h.path)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn glob_trigram_dump_padding_does_not_add_a_posting() {
        for n in [1, 2, 3, 4] {
            let mut b = MemBuilder::default();
            for i in 0..n {
                b.push(&format!(r"D:\t\a{i}c"), EntryMeta::default());
            }
            let mem = b.finish();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("index.feridx");
            mem.save(&path).unwrap();
            let loaded = MemIndex::load_dump(&path).unwrap();
            for pattern in ["a?c*", "*?\0\0*", "*\0?\0*", "*\0\0?*"] {
                let tokens = glob_tokens(pattern);
                assert_eq!(
                    loaded.glob_trigram_candidates(&tokens),
                    mem.glob_trigram_candidates(&tokens),
                    "{pattern:?}"
                );
            }
        }
    }

    #[test]
    fn glob_search_and_candidate_filters_match_dp() {
        let mut b = MemBuilder::default();
        for name in [
            "monitor.rs", "api.rs", "xmonitor.rs", "abfoo.rs", "xabfoo.rs",
            "abc", "axc", "bc", "aaa", "报告", "a报告", "报告.rs",
            "ÉFILE.rs", "éfile.rs", "xK.rs", "x报告", "AbC.txt",
        ] {
            b.push(&format!(r"D:\Scope\{name}"), EntryMeta::default());
        }
        b.push(&format!(r"D:\Scope\{}z.rs", "a".repeat(70)), EntryMeta::default());
        let scoped = b.entries.len() as u32;
        for i in 0..600 {
            b.push(&format!(r"D:\other\file_{i:04}.rs"), EntryMeta::default());
        }
        let mut mem = b.finish();
        let tmp = tempfile::tempdir().unwrap();
        let dump = tmp.path().join("glob.feridx");
        mem.save(&dump).unwrap();
        let mut mapped = MemIndex::load_dump(&dump).unwrap();
        let mut patterns: Vec<String> = [
            "*monitor*.rs", "*missing*.rs", "a*c", "*a*b*c", "*a?c",
            "*m?*", "*r?", "???", "ab*", "a*", "*", "**",
            "*?告", "*报?告", "报???", "*?É*.rs", "*K*.rs", "*a?c*",
            r"*\*monitor*.rs", r"D:\scope\ab*", r"*\*?告", r"*\m?*",
        ].into_iter().map(str::to_string).collect();
        patterns.push(format!("*{}?.rs", "a".repeat(70)));
        let mut seed = 0x9e37_79b9u64;
        for _ in 0..128 {
            let mut p = String::from("?");
            for _ in 0..7 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                p.push(b"abcmr.*?"[seed as usize % 8] as char);
            }
            patterns.push(p);
        }
        for mem in [&mut mem, &mut mapped] {
            let trigrams = mem.sec.trigrams;
            for indexed in [true, false] {
                mem.sec.trigrams = if indexed { trigrams } else { View::from_slice(&[]) };
                for pattern in &patterns {
                    let q = Query::parse(pattern).unwrap();
                    let (p, names) = match &q.include[0] {
                        Term::NameWild(p) => (p, true),
                        Term::PathWild(p) => (p, false),
                        other => panic!("expected wildcard, got {other:?}"),
                    };
                    let tokens = glob_tokens(p);
                    let prefix = p.split(['*', '?']).next().unwrap().as_bytes();
                    let expected: Vec<_> = (0..mem.len() as u32)
                        .filter(|&id| {
                            let hay = if names {
                                mem.name_l_bytes(id as usize)
                            } else {
                                mem.path_bytes(id as usize)
                            };
                            (!names || prefix.len() < 2 || hay.starts_with(prefix))
                                && glob_match_dp(&tokens, hay)
                        })
                        .collect();
                    assert_eq!(mem.search(&q), expected, "global {pattern} indexed={indexed}");
                    for exclude in [false, true] {
                        let expected: Vec<_> = (0..scoped)
                            .filter(|id| expected.contains(id) != exclude)
                            .collect();
                        let term = format!("{}{pattern}", if exclude { "!" } else { "" });
                        for combined in [
                            format!(r"parent:D:\scope\ {term}"),
                            format!(r"{term} parent:D:\scope\"),
                        ] {
                            assert_eq!(
                                mem.search(&Query::parse(&combined).unwrap()), expected,
                                "{combined} indexed={indexed}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn glob_scan_prefilter() {
        let mut b = MemBuilder::default();
        let meta = EntryMeta {
            size: 0,
            mtime: 0,
            ctime: 0,
            flags: 0,
            ..Default::default()
        };
        b.push(r"D:\p\foo_bar.rs", meta); // id 0: "*foo*bar*" match
        b.push(r"D:\p\bar_foo.txt", meta); // id 1: order wrong
        b.push(r"D:\p\xabc", meta); // id 2: "a?c" match (ends abc)
        b.push(r"D:\p\axc", meta); // id 3: "a?c" match (ends axc)
        b.push(r"D:\p\abc.txt", meta); // id 4: "a?c" no match (ends txt)
        let mem = b.finish();

        let q = Query::parse("*foo*bar*").unwrap();
        assert_eq!(mem.search(&q), vec![0]);
        // no ≥2 literal run → memchr prefilter + bit-parallel verification;
        // no trailing star → end-anchored (full-string) semantics
        let q = Query::parse("a?c").unwrap();
        assert_eq!(mem.search(&q), vec![2, 3]);
        // 1-byte prefix: legacy contains-semantics (the by_name fast path only
        // engages for ≥2-byte prefixes) — every name containing 'a' matches
        let q = Query::parse("a*").unwrap();
        assert_eq!(mem.search(&q), vec![0, 1, 2, 3, 4]);
        // ≥2-byte prefix keeps the by_name fast path
        let q = Query::parse("ax*").unwrap();
        assert_eq!(mem.search(&q), vec![3]);
        let q = Query::parse("x*").unwrap();
        // contains-x semantics: "txt" also has an x
        assert_eq!(mem.search(&q), vec![1, 2, 3, 4]);
        // pure star = everything
        let q = Query::parse("*").unwrap();
        assert_eq!(mem.search(&q), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn mem_hits_fields() {
        let mem = build_mem();
        let q = Query::parse("lib.rs").unwrap();
        let ids = mem.search(&q);
        let hits = mem.hits(&ids, 10);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].flags & EntryMeta::FLAG_HIDDEN != 0);
        assert_eq!(hits[0].size, 3 << 20);
        assert!(hits[0].path.ends_with("lib.rs"));
    }

    #[test]
    fn empty_query_matches_all() {
        let mem = build_mem();
        let q = Query::parse("").unwrap();
        assert_eq!(mem.search(&q).len(), 6);
    }

    #[test]
    fn find_frn_binary_search() {
        let mem = build_mem();
        let idx = mem.find_frn(42).expect("frn 42 present");
        assert_eq!(mem.path_at(idx as usize), r"D:\proj\src\main.rs");
        assert!(mem.find_frn(43).is_none());
        assert!(mem.find_frn(0).is_none()); // 0 = "no FRN"
    }

    #[test]
    fn find_frn_all_returns_every_alias() {
        // Hard links: one FILE record, several $FILE_NAME aliases. A delete has
        // to retire the record as a whole, which needs every alias — find_frn
        // alone only ever sees the first one.
        let mut b = MemBuilder::default();
        let alias = |size: u64, frn: Option<u64>| EntryMeta {
            size,
            frn,
            ..Default::default()
        };
        b.push(r"D:\links\h1.bin", alias(7, Some(70)));
        b.push(r"D:\links\h2.bin", alias(7, Some(70)));
        b.push(r"D:\links\h3.bin", alias(7, Some(70)));
        b.push(r"D:\links\solo.bin", alias(8, Some(71)));
        b.push(r"D:\links\nofrn.bin", alias(9, None));
        let mem = b.finish();
        assert_eq!(mem.find_frn_all(70), vec![0, 1, 2]); // ascending id
        assert_eq!(mem.find_frn_all(71), vec![3]);
        assert!(mem.find_frn_all(72).is_empty());
        assert!(mem.find_frn_all(0).is_empty()); // 0 = "no FRN"
        // the single-hit lookup keeps its old contract
        assert_eq!(mem.find_frn(70), Some(0));
    }

    #[test]
    fn dump_roundtrip_v3() {
        let mem = build_mem();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.feridx");
        mem.save(&path).unwrap();
        let loaded = MemIndex::load_dump(&path).unwrap();
        assert_eq!(loaded.len(), mem.len());
        assert_eq!(loaded.dir_count(), mem.dir_count());
        assert_eq!(loaded.file_count(), mem.file_count());
        let idx = loaded.find_frn(42).expect("frn survives roundtrip");
        assert_eq!(loaded.path_at(idx as usize), r"D:\proj\src\main.rs");
        let q = Query::parse("ext:rs").unwrap();
        assert_eq!(loaded.search(&q), mem.search(&q));
    }

    #[test]
    fn corrupt_arena_spans_rejected() {
        // A dump whose entry arena offsets/lengths point outside their arena
        // must be refused at load: the monitor's flush would otherwise copy
        // tens of GB into a fresh arena and abort on allocation failure.
        let mut b = MemBuilder::default();
        b.push(
            r"D:\a.txt",
            EntryMeta {
                size: 1,
                frn: Some(1),
                ..Default::default()
            },
        );
        let idx = b.finish();
        let dir = std::env::temp_dir().join(format!("fer-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dump = dir.join("index.db.feridx");
        idx.save(&dump).unwrap();
        let mut bytes = std::fs::read(&dump).unwrap();
        // Entry layout: path_len at +48 (u16). Blow it past the paths arena.
        bytes[HDR_LEN + 48] = 0xFF;
        bytes[HDR_LEN + 49] = 0xFF;
        std::fs::write(&dump, &bytes).unwrap();
        let err = match MemIndex::load_dump(&dump) {
            Ok(_) => panic!("corrupt dump was accepted"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("arena spans corrupt"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_creates_missing_parent_dirs() {
        // Regression: fresh machines have no %LOCALAPPDATA%\file-engine-rust —
        // save() must create the (nested) directory instead of failing with
        // "The system cannot find the path specified" after a full scan.
        let mem = build_mem();
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a").join("b").join("c").join("index.db");
        let dump = dump_path(&deep);
        mem.save(&dump).unwrap();
        assert!(dump.exists());
        // roundtrip still works through the freshly created dir
        let loaded = MemIndex::load_dump(&dump).unwrap();
        assert_eq!(loaded.len(), mem.len());
        // and the stray .tmp file is gone (renamed into place)
        let mut tmp = std::ffi::OsString::from(dump.as_os_str());
        tmp.push(".tmp");
        assert!(!PathBuf::from(tmp).exists());
    }

    #[test]
    fn regex_scan() {
        let mem = build_mem();
        // anchored exact match: main.rs only
        let q = Query::parse("regex:^main\\.rs$").unwrap();
        let hits = mem.hits(&mem.search(&q), 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, r"D:\proj\src\main.rs");
        // unanchored + class + quantifier: both .rs files
        let q = Query::parse("regex:^.*\\.rs$").unwrap();
        let ids = mem.search(&q);
        assert_eq!(ids.len(), 2);
        // negation composes with regex
        let q = Query::parse("ext:rs !regex:lib").unwrap();
        let hits = mem.hits(&mem.search(&q), 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, r"D:\proj\src\main.rs");
    }

    #[test]
    fn arena_scan_boundary_artifacts() {
        // Adjacent names in the arena concatenate into "xab"+"bbc"+"ab" =
        // "xabbbcab". Boundary-straddling hits must be rejected, and a real
        // match that OVERLAPS an earlier artifact must still be found
        // (a non-overlapping iterator would silently drop it).
        let mut b = MemBuilder::default();
        let meta = EntryMeta {
            size: 0,
            mtime: 0,
            ctime: 0,
            flags: 0,
            ..Default::default()
        };
        b.push(r"D:\a\xab", meta); // id 0
        b.push(r"D:\a\bbc", meta); // id 1
        b.push(r"D:\a\ab", meta); // id 2
        let mem = b.finish();

        // "bb": first hit at abs=2 straddles entry0/entry1 (artifact), the
        // real hit at abs=3 sits fully inside entry1 → must return [1].
        let q = Query::parse("bb").unwrap();
        assert_eq!(mem.search(&q), vec![1]);

        // "ab": real hits in entry0 (pos 1) and entry2 (pos 0) → [0, 2].
        let q = Query::parse("ab").unwrap();
        assert_eq!(mem.search(&q), vec![0, 2]);

        // single-byte needle: only entry1 contains 'c'.
        let q = Query::parse("c").unwrap();
        assert_eq!(mem.search(&q), vec![1]);

        // long needle spanning multiple entries: nothing.
        let q = Query::parse("bbca").unwrap();
        assert!(mem.search(&q).is_empty());
    }

    #[test]
    fn path_ci_arena_scan() {
        let mut b = MemBuilder::default();
        let meta = EntryMeta {
            size: 0,
            mtime: 0,
            ctime: 0,
            flags: 0,
            ..Default::default()
        };
        b.push(r"D:\KitA\File", meta); // id 0: path contains "kita\file" (CI)
        b.push(r"D:\Other\kita", meta); // id 1: path contains "other\kita"
        b.push(r"D:\Other\KITB", meta); // id 2: "other\kitb", not "kita"
        let mem = b.finish();

        let q = Query::parse(r"kita\file").unwrap();
        assert_eq!(mem.search(&q), vec![0]);
        let q = Query::parse(r"other\kita").unwrap();
        assert_eq!(mem.search(&q), vec![1]);
        // bare token WITHOUT a separator is a basename term by contract; the
        // full-path substring form carries a separator:
        let q = Query::parse(r"d:\other").unwrap();
        assert_eq!(mem.search(&q), vec![1, 2]);
    }

    #[test]
    fn file_id_dedup_matches_tagged_frn_oracle() {
        let mut b = MemBuilder::default();
        for i in 0..10_000 {
            b.push(
                &format!(r"D:\dedup\file{i}"),
                EntryMeta {
                    frn: (i % 17 != 0).then_some(i % 3300 + 1),
                    ..EntryMeta::default()
                },
            );
        }
        let verify = |mem: &MemIndex| {
            for (start, stride) in [(0, 1), (800, 1), (17, 2), (9000, 1), (15, 17)] {
                let mut ids: Vec<_> = (start..mem.len() as u32).step_by(stride).collect();
                let mut seen = std::collections::HashSet::new();
                let expected: Vec<_> = ids
                    .iter()
                    .copied()
                    .filter(|&id| {
                        let key = mem
                            .meta_at(id as usize)
                            .frn
                            .map(|frn| frn | (1 << 63))
                            .unwrap_or(id as u64);
                        seen.insert(key)
                    })
                    .collect();
                let mut selected = Bitset::new(mem.len() as u32);
                for &id in &ids {
                    selected.set(id);
                }
                mem.dedup_file_ids(&mut ids);
                assert_eq!(ids, expected, "start={start}, stride={stride}");
                mem.dedup_file_bitmap(&mut selected);
                assert_eq!(
                    selected.to_vec(),
                    expected,
                    "bitmap start={start}, stride={stride}"
                );
            }
        };
        let mem = b.finish();
        verify(&mem);
        let tmp = tempfile::tempdir().unwrap();
        let dump = tmp.path().join("dedup.feridx");
        mem.save(&dump).unwrap();
        verify(&MemIndex::load_dump(&dump).unwrap());

        let mut tagged = MemBuilder::default();
        for frn in [1, 1 << 63 | 1, 0, 0, 2] {
            tagged.push(
                &format!(r"D:\tagged\{frn}"),
                EntryMeta {
                    frn: Some(frn),
                    ..EntryMeta::default()
                },
            );
        }
        let mut ids = vec![0, 1, 2, 3, 4];
        let tagged = tagged.finish();
        tagged.dedup_file_ids(&mut ids);
        assert_eq!(ids, vec![0, 2, 3, 4]);
        let mut selected = Bitset::new(tagged.len() as u32);
        for id in 0..tagged.len() as u32 {
            selected.set(id);
        }
        tagged.dedup_file_bitmap(&mut selected);
        assert_eq!(selected.to_vec(), vec![0, 2, 3, 4]);
    }

    #[test]
    fn path_literal_prefilter_vector_edges_and_raw_bytes() {
        for byte in 0_u8..=255 {
            let needle = [
                byte.to_ascii_lowercase(),
                0,
                byte.wrapping_add(1).to_ascii_lowercase(),
            ];
            for offset in [0, 1, 15, 16, 31, 32, 33, 63, 64, 65] {
                for padding in [0, 1, 31, 32, 33] {
                    let mut hay = vec![b'#'; offset + needle.len() + padding];
                    hay[offset..offset + needle.len()].copy_from_slice(&needle);
                    hay[offset] = hay[offset].to_ascii_uppercase();
                    assert!(
                        path_contains(&hay, &needle, false),
                        "byte={byte}, offset={offset}, padding={padding}"
                    );
                    // A two-probe hit is not enough: the middle byte differs.
                    hay[offset + 1] = 1;
                    assert!(!path_contains(&hay, &needle, false));
                }
            }
        }
        for len in [1, 2, 17, 31, 32, 33, 65, 129] {
            let needle = vec![b'a'; len];
            for hay_len in 0..len + 65 {
                let hay = vec![b'A'; hay_len];
                assert_eq!(path_contains(&hay, &needle, false), hay_len >= len);
            }
        }
    }

    #[test]
    fn path_arena_literal_matches_independent_byte_oracle() {
        let mut b = MemBuilder::default();
        let meta = EntryMeta::default();
        for path in [
            "xab",
            "bbc",
            "aa",
            "a/b",
            "aa/a",
            "D:\\a.b\\[x]",
            "D:\\工具\\KΣ",
            "d:/工具/kσ",
            "",
        ] {
            b.push(path, meta);
        }
        // Exercise the dense-candidate switch, then continue across sparse
        // paths so switching strategy cannot change ordering or membership.
        for i in 0..128 {
            b.push(&format!(r"D:\ab\q{i}"), meta);
        }
        let mut state = 43_u64;
        for _ in 0..80 {
            let mut path = String::new();
            for _ in 0..50 {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                path.push(b"abAB\\/012.[]"[(state >> 32) as usize % 12] as char);
            }
            b.push(&path, meta);
        }
        let mem = b.finish();
        let mut needles: Vec<Vec<u8>> = [
            "ab", "bb", "aaa", "a", "a/b", ".b", "[x]", "工具", "K", "Σ", "σ", "\\", "/", "\0",
        ]
        .iter()
        .map(|s| s.as_bytes().to_vec())
        .collect();
        for i in 0..mem.len() {
            let raw = mem.path_bytes(i);
            if raw.len() >= 7 {
                needles.push(raw[2..7].to_ascii_lowercase());
            }
        }
        let check = |index: &MemIndex| {
            for needle in &needles {
                for boundary in [false, true] {
                    let expected: Vec<_> = (0..index.len())
                        .filter(|&i| {
                            let path = index.path_bytes(i);
                            path.windows(needle.len()).enumerate().any(|(pos, bytes)| {
                                bytes.eq_ignore_ascii_case(needle)
                                    && (!boundary
                                        || ((pos == 0 || matches!(path[pos - 1], b'\\' | b'/'))
                                            && (pos + needle.len() == path.len()
                                                || matches!(
                                                    path[pos + needle.len()],
                                                    b'\\' | b'/'
                                                ))))
                            })
                        })
                        .map(|i| i as u32)
                        .collect();
                    assert_eq!(
                        index.scan_paths_hits_bounded(needle, boundary),
                        expected,
                        "needle={needle:?}, boundary={boundary}"
                    );
                }
            }
        };
        check(&mem);
        let tmp = tempfile::tempdir().unwrap();
        let dump = tmp.path().join("paths.feridx");
        mem.save(&dump).unwrap();
        check(&MemIndex::load_dump(&dump).unwrap());
    }

    #[test]
    fn regex_arena_prefilter() {
        let mut b = MemBuilder::default();
        let meta = EntryMeta {
            size: 0,
            mtime: 0,
            ctime: 0,
            flags: 0,
            ..Default::default()
        };
        b.push(r"D:\p\main.rs", meta); // id 0
        b.push(r"D:\p\lib.rs", meta); // id 1
        b.push(r"D:\p\README.md", meta); // id 2
        b.push(r"D:\p\m.rs", meta); // id 3
        let mem = b.finish();

        // literal prefilter: ".rs" candidates {0,1,3} → anchored ^m narrows to 0,3
        let q = Query::parse("regex:^m").unwrap();
        assert_eq!(mem.search(&q), vec![0, 3]);
        // literal "main" (exact) → only 0
        let q = Query::parse("regex:main").unwrap();
        assert_eq!(mem.search(&q), vec![0]);
        // suffix literal: all .rs files
        let q = Query::parse("regex:\\.rs$").unwrap();
        assert_eq!(mem.search(&q), vec![0, 1, 3]);
        // no usable literal → fallback per-entry scan still correct
        let q = Query::parse("regex:[a-z]+").unwrap();
        assert_eq!(mem.search(&q), vec![0, 1, 2, 3]);
        // alternation: prefilter must not drop matches that lack one branch
        let q = Query::parse("regex:main|readme").unwrap();
        assert_eq!(mem.search(&q), vec![0, 2]);
    }

    #[test]
    fn trigram_fast_path_correctness() {
        let mut b = MemBuilder::default();
        let meta = EntryMeta {
            size: 0,
            mtime: 0,
            ctime: 0,
            flags: 0,
            ..Default::default()
        };
        b.push(r"D:\t\aaaa", meta); // id 0: "aaa" with duplicate trigram
        b.push(r"D:\t\abababa", meta); // id 1: "aba" twice, non-adjacent
        b.push(r"D:\t\abcabc", meta); // id 2
        b.push(r"D:\t\x", meta); // id 3: name < 3 bytes, no trigrams
        b.push(r"D:\t\bca", meta); // id 4: shares "bca" with id 2
        let mem = b.finish();

        // ≥3-byte needles take the trigram fast path (owned index has it)
        assert_eq!(mem.search(&Query::parse("aaa").unwrap()), vec![0]);
        assert_eq!(mem.search(&Query::parse("aba").unwrap()), vec![1]);
        assert_eq!(mem.search(&Query::parse("bca").unwrap()), vec![2, 4]);
        // intersection of three trigrams narrows to id 2
        assert_eq!(mem.search(&Query::parse("abcabc").unwrap()), vec![2]);
        // trigram absent from the whole index → empty
        assert!(mem.search(&Query::parse("zzz").unwrap()).is_empty());
        // trigram hit but verification fails (needle longer than name)
        assert!(mem.search(&Query::parse("aaaaa").unwrap()).is_empty());
        // <3-byte needles keep the whole-arena scan
        assert_eq!(mem.search(&Query::parse("ab").unwrap()), vec![1, 2]);
        assert_eq!(mem.search(&Query::parse("x").unwrap()), vec![3]);
    }

    #[test]
    fn v4_dump_compat_load() {
        let mem = build_mem();
        let dir = tempfile::tempdir().unwrap();
        let v5path = dir.path().join("t.feridx");
        mem.save(&v5path).unwrap();
        // Rebuild a genuine v4-layout file from the v5 one: first 19 sections,
        // 216-byte v4 header (v4 has accelerators but no trigram index).
        let v5 = std::fs::read(&v5path).unwrap();
        let mut offs5 = [0u64; SEC + 1];
        for (i, o) in offs5.iter_mut().enumerate() {
            *o = u64::from_le_bytes(v5[32 + i * 8..40 + i * 8].try_into().unwrap());
        }
        let counts5: Vec<u32> = (0..6)
            .map(|i| {
                u32::from_le_bytes(
                    v5[32 + (SEC + 1) * 8 + i * 4..32 + (SEC + 1) * 8 + (i + 1) * 4]
                        .try_into()
                        .unwrap(),
                )
            })
            .collect();
        let payload = v5[offs5[0] as usize..offs5[SEC_V4] as usize].to_vec();
        let mut hdr = Vec::with_capacity(HDR_LEN_V4);
        hdr.extend_from_slice(MAGIC);
        hdr.extend_from_slice(&4u32.to_le_bytes());
        hdr.extend_from_slice(&(mem.len() as u32).to_le_bytes());
        hdr.extend_from_slice(&0i64.to_le_bytes());
        hdr.extend_from_slice(&0i64.to_le_bytes());
        let mut offs4 = [0u64; SEC_V4 + 1];
        offs4[0] = HDR_LEN_V4 as u64;
        for i in 1..=SEC_V4 {
            offs4[i] = HDR_LEN_V4 as u64 + (offs5[i] - offs5[0]);
        }
        for o in offs4 {
            hdr.extend_from_slice(&o.to_le_bytes());
        }
        for c in counts5 {
            hdr.extend_from_slice(&c.to_le_bytes());
        }
        let mut v4file = hdr;
        v4file.extend_from_slice(&payload);
        let v4path = dir.path().join("t4.feridx");
        std::fs::write(&v4path, &v4file).unwrap();

        let loaded = MemIndex::load_dump(&v4path).unwrap();
        assert_eq!(loaded.len(), mem.len());
        assert!(
            loaded.trigrams.is_empty(),
            "v4 loads without a trigram index"
        );
        // ≥3-byte needles fall back to the arena scan with identical results
        for q in [
            "report",
            "rs",
            "*.rs",
            "ext:rs",
            "regex:rs",
            "!hidden:true",
            r"parent:D:\proj ext:rs !hidden:true",
            "ext:rs size:>0 skip:src",
            "ext:rs regex:.*rs$",
        ] {
            assert_eq!(
                loaded.search(&Query::parse(q).unwrap()),
                mem.search(&Query::parse(q).unwrap()),
                "query {q}: v4-compat load vs owned mismatch"
            );
        }
    }

    #[test]
    fn v5_dump_roundtrip_trigram() {
        // The trigram index and the alloc section must survive a dump
        // roundtrip (mapped views) and serve the fast path identically to
        // the owned index.
        let mut b = MemBuilder::default();
        let meta = EntryMeta {
            size: 0,
            mtime: 0,
            ctime: 0,
            flags: 0,
            ..Default::default()
        };
        let big = EntryMeta {
            size: 100,
            allocated: 400,
            mtime: 0,
            ctime: 0,
            flags: 0,
            ..Default::default()
        };
        b.push(r"D:\t\report.md", meta);
        b.push(r"D:\t\年度报告.md", meta);
        b.push(r"D:\t\main.rs", big);
        let mem = b.finish();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.feridx");
        mem.save(&path).unwrap();
        let loaded = MemIndex::load_dump(&path).unwrap();
        assert!(!loaded.trigrams.is_empty());
        for i in 0..mem.len() {
            assert_eq!(loaded.meta_at(i).allocated, mem.meta_at(i).allocated);
        }
        for q in [
            "rep",
            "report",
            "报告",
            "年度",
            "main",
            "rs",
            "zzz",
            r"parent:D:\proj ext:rs !hidden:true",
            "ext:rs size:>0 skip:src",
            "ext:rs regex:.*rs$",
        ] {
            assert_eq!(
                loaded.search(&Query::parse(q).unwrap()),
                mem.search(&Query::parse(q).unwrap()),
                "query {q}: v6 roundtrip mismatch"
            );
        }
    }

    #[test]
    fn v5_dump_compat_allocated_fallback() {
        // A genuine v5-layout file (no alloc section) must load zero-copy and
        // report allocated = size (approximation), while queries stay
        // identical to the owned index.
        let mut b = MemBuilder::default();
        b.push(
            r"D:\t\big.bin",
            EntryMeta {
                size: 100,
                allocated: 400,
                frn: Some(1),
                ..Default::default()
            },
        );
        b.push(
            r"D:\t\dir",
            EntryMeta {
                is_dir: true,
                ..Default::default()
            },
        );
        let mem = b.finish();
        let dir = tempfile::tempdir().unwrap();
        let v6path = dir.path().join("v6.feridx");
        mem.save(&v6path).unwrap();
        // Rebuild a genuine v5 file: same section payloads minus the trailing
        // alloc section, 240-byte v5 header.
        let v6 = std::fs::read(&v6path).unwrap();
        let mut offs6 = [0u64; SEC + 1];
        for (i, o) in offs6.iter_mut().enumerate() {
            *o = u64::from_le_bytes(v6[32 + i * 8..40 + i * 8].try_into().unwrap());
        }
        let counts6: Vec<u32> = (0..6)
            .map(|i| {
                u32::from_le_bytes(
                    v6[32 + (SEC + 1) * 8 + i * 4..32 + (SEC + 1) * 8 + (i + 1) * 4]
                        .try_into()
                        .unwrap(),
                )
            })
            .collect();
        let payload = v6[offs6[0] as usize..offs6[SEC_V5] as usize].to_vec();
        let mut hdr = Vec::with_capacity(HDR_LEN_V5);
        hdr.extend_from_slice(MAGIC);
        hdr.extend_from_slice(&5u32.to_le_bytes());
        hdr.extend_from_slice(&(mem.len() as u32).to_le_bytes());
        hdr.extend_from_slice(&0i64.to_le_bytes()); // created
        hdr.extend_from_slice(&0i64.to_le_bytes()); // reserved
        let mut offs5 = [0u64; SEC_V5 + 1];
        offs5[0] = HDR_LEN_V5 as u64;
        for i in 1..=SEC_V5 {
            offs5[i] = HDR_LEN_V5 as u64 + (offs6[i] - offs6[0]);
        }
        for o in offs5 {
            hdr.extend_from_slice(&o.to_le_bytes());
        }
        for c in counts6 {
            hdr.extend_from_slice(&c.to_le_bytes());
        }
        let mut v5file = hdr;
        v5file.extend_from_slice(&payload);
        let v5path = dir.path().join("v5.feridx");
        std::fs::write(&v5path, &v5file).unwrap();

        let loaded = MemIndex::load_dump(&v5path).unwrap();
        assert_eq!(loaded.len(), mem.len());
        // pre-v6: allocated falls back to the logical size
        assert_eq!(loaded.meta_at(0).allocated, 100);
        assert_eq!(loaded.meta_at(0).size, 100);
        assert_eq!(
            loaded.search(&Query::parse("big.bin").unwrap()),
            mem.search(&Query::parse("big.bin").unwrap())
        );
    }

    #[test]
    fn v3_dump_compat_load() {
        let mem = build_mem();
        let dir = tempfile::tempdir().unwrap();
        let v4path = dir.path().join("t.feridx");
        mem.save(&v4path).unwrap();
        // Rebuild a GENUINE v3-layout file from the v4 one: identical section
        // payloads (same order), but a 200-byte v3 header. (Simply patching
        // the version field would not work — v3/v4 headers have different
        // sizes and offset-table layouts.)
        let v4 = std::fs::read(&v4path).unwrap();
        let mut offs4 = [0u64; SEC + 1];
        for (i, o) in offs4.iter_mut().enumerate() {
            *o = u64::from_le_bytes(v4[32 + i * 8..40 + i * 8].try_into().unwrap());
        }
        let counts4: Vec<u32> = (0..6)
            .map(|i| {
                u32::from_le_bytes(
                    v4[32 + (SEC + 1) * 8 + i * 4..32 + (SEC + 1) * 8 + (i + 1) * 4]
                        .try_into()
                        .unwrap(),
                )
            })
            .collect();
        let payload = v4[offs4[0] as usize..offs4[SEC_V3] as usize].to_vec();
        let mut v3hdr = Vec::with_capacity(HDR_LEN_V3);
        v3hdr.extend_from_slice(MAGIC);
        v3hdr.extend_from_slice(&3u32.to_le_bytes());
        v3hdr.extend_from_slice(&(mem.len() as u32).to_le_bytes());
        v3hdr.extend_from_slice(&0i64.to_le_bytes()); // created
        v3hdr.extend_from_slice(&0i64.to_le_bytes()); // reserved
        let mut offs3 = [0u64; SEC_V3 + 1];
        offs3[0] = HDR_LEN_V3 as u64;
        for i in 1..=SEC_V3 {
            offs3[i] = HDR_LEN_V3 as u64 + (offs4[i] - offs4[0]);
        }
        for o in offs3 {
            v3hdr.extend_from_slice(&o.to_le_bytes());
        }
        for c in counts4 {
            v3hdr.extend_from_slice(&c.to_le_bytes());
        }
        let mut v3file = v3hdr;
        v3file.extend_from_slice(&payload);
        let v3path = dir.path().join("t3.feridx");
        std::fs::write(&v3path, &v3file).unwrap();

        let loaded = MemIndex::load_dump(&v3path).unwrap();
        assert_eq!(loaded.len(), mem.len());
        for q in [
            "rs",
            "report",
            "*.rs",
            "ext:rs",
            "a?c",
            "regex:rs",
            "!hidden:true",
            r"parent:D:\proj ext:rs !hidden:true",
            "ext:rs size:>0 skip:src",
            "ext:rs regex:.*rs$",
        ] {
            assert_eq!(
                loaded.search(&Query::parse(q).unwrap()),
                mem.search(&Query::parse(q).unwrap()),
                "query {q}: v3-compat load vs owned mismatch"
            );
        }
        // v4 roundtrip keeps the accelerator sections mapped (no aux rebuild).
        let v4b = MemIndex::load_dump(&v4path).unwrap();
        assert_eq!(
            v4b.search(&Query::parse("rs").unwrap()),
            mem.search(&Query::parse("rs").unwrap())
        );
    }
}
