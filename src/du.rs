//! Directory size aggregation (`du`): sums unique file sizes per directory
//! subtree straight from the in-memory index. No disk access — everything is
//! derived from the dump the same way WizTree derives its tree from the MFT.
//!
//! Semantics:
//! * only file entries contribute size (NTFS directory records carry no
//!   meaningful size of their own);
//! * hard links are counted once, by FRN (`by_frn` aliases dedupe);
//! * every file contributes to *all* its ancestor directories, so a parent's
//!   total always equals its own files plus its children;
//! * subtree membership is boundary-aware (`d:\proj` never matches
//!   `d:\proj2`), case-insensitive like the rest of the engine.
//!
//! Performance design:
//! * FRN deduplication reuses the FRN permutation for broad subtrees;
//! * the path permutation orders a single directory-stack traversal;
//! * each file credits its nearest indexed ancestor, each directory rolls
//!   up once, without a global directory lookup table.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::fold_lower;
use crate::mem::{Bitset, MemIndex};

/// One directory's aggregated size (descendant of the measured root).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuEntry {
    pub path: String,
    pub size: u64,
    /// Sum of allocated cluster bytes (v6 dumps; equals `size` on pre-v6
    /// dumps and for resident files).
    pub allocated: u64,
    pub files: u64,
    /// Levels below the root (root's direct children = 1).
    pub depth: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuReport {
    /// Root as measured (display casing).
    pub root: String,
    /// Sum of unique file sizes in the subtree.
    pub total_bytes: u64,
    /// Sum of unique allocated cluster bytes in the subtree.
    pub total_allocated: u64,
    /// Unique files counted (hard links once).
    pub files: u64,
    /// Distinct directories below the root.
    pub dirs: u64,
    /// Raw index entries matched (includes hard-link aliases).
    pub entries: u64,
    /// Subdirectories sorted most-space first, capped at `top`.
    pub children: Vec<DuEntry>,
    /// True when more subdirectories existed than `top` allowed.
    pub truncated: bool,
}

/// Aggregate sizes for `root` (a directory, volume root like `D:\`, or a
/// single file). `max_depth` limits reported subdirectories to that many
/// levels below the root (`None` = unlimited, `0` = total only); `top` caps
/// how many are reported (most space first). With `by_allocated`, children
/// sort by allocated cluster bytes instead of logical size (both totals are
/// always reported).
pub fn scan(
    mem: &MemIndex,
    root: &str,
    max_depth: Option<usize>,
    top: usize,
    by_allocated: bool,
) -> Result<DuReport> {
    let norm = root.trim_end_matches(['\\', '/']);
    if norm.is_empty() {
        bail!("du: empty root path");
    }
    let root_lc = fold_lower(norm);
    let root_bytes = root_lc.as_bytes();

    let (entries, files) =
        if mem.subtree_path_candidate_count(root_bytes) >= (mem.len() / 8).max(4096) {
            let (entries, mut files) = mem.subtree_file_bitmap(root_bytes);
            mem.dedup_file_bitmap(&mut files);
            (entries, FileSelection::Dense(files))
        } else {
            let mut files = mem.subtree_ids(root_bytes);
            let entries = files.len() as u64;
            files.retain(|&id| !mem.meta_at(id as usize).is_dir);
            mem.dedup_file_ids(&mut files);
            (entries, FileSelection::Sparse(files))
        };
    let file_count = files.len() as u64;
    let aggregate = aggregate_paths(mem, root_bytes, &files, max_depth);
    // Preserve the public flag's pre-depth-filter meaning.
    let truncated = aggregate.populated_dirs > top;
    let children = rank_children(aggregate.children, top, by_allocated);

    Ok(DuReport {
        root: norm.to_string(),
        total_bytes: aggregate.total,
        total_allocated: aggregate.total_allocated,
        files: file_count,
        dirs: aggregate.dirs_seen - aggregate.root_present as u64,
        entries,
        children,
        truncated,
    })
}

#[derive(Default)]
struct Directory<'a> {
    id: u32,
    path: &'a [u8],
    parent: Option<usize>,
    size: u64,
    allocated: u64,
    files: u64,
}

#[derive(Default)]
struct PathAggregate {
    total: u64,
    total_allocated: u64,
    dirs_seen: u64,
    root_present: bool,
    populated_dirs: usize,
    children: Vec<DuEntry>,
}

enum FileSelection {
    Sparse(Vec<u32>),
    Dense(Bitset),
}

impl FileSelection {
    fn len(&self) -> usize {
        match self {
            Self::Sparse(ids) => ids.len(),
            Self::Dense(bits) => bits.ones() as usize,
        }
    }

    fn contains(&self, id: u32) -> bool {
        match self {
            Self::Sparse(ids) => ids.binary_search(&id).is_ok(),
            Self::Dense(bits) => bits.test(id),
        }
    }
}

struct PathTraversal<'a> {
    mem: &'a MemIndex,
    root_bytes: &'a [u8],
    max_depth: Option<usize>,
    files: &'a FileSelection,
    stack: Vec<Directory<'a>>,
    aggregate: PathAggregate,
}

impl<'a> PathTraversal<'a> {
    fn new(
        mem: &'a MemIndex,
        root_bytes: &'a [u8],
        files: &'a FileSelection,
        max_depth: Option<usize>,
    ) -> Self {
        Self {
            mem,
            root_bytes,
            max_depth,
            files,
            stack: Vec::new(),
            aggregate: PathAggregate::default(),
        }
    }

    fn visit(&mut self, id: u32) {
        let mem = self.mem;
        let raw = mem.path_bytes(id as usize);
        // Raw-prefix ancestors remain open even across lexical neighbours:
        // a, a-child, a/child. Component boundaries are checked on credit.
        while self.stack.last().is_some_and(|dir| {
            raw.len() < dir.path.len() || !ci_eq(&raw[..dir.path.len()], dir.path)
        }) {
            self.finish_directory();
        }
        let meta = mem.meta_at(id as usize);
        if meta.is_dir {
            self.add_directory(id, raw);
        } else if self.is_selected(id) {
            self.add_file(meta, raw);
        }
    }

    fn add_directory(&mut self, id: u32, raw: &'a [u8]) {
        self.aggregate.dirs_seen += 1;
        self.aggregate.root_present |= ci_eq(raw, self.root_bytes);
        if let Some(dir) = self.stack.last_mut()
            && ci_eq(dir.path, raw)
        {
            // by_path is unstable for equal keys; original lookup used
            // the first entry ID, including its display casing.
            dir.id = dir.id.min(id);
        } else {
            let parent = self
                .stack
                .iter()
                .rposition(|dir| is_ancestor(dir.path, raw));
            self.stack.push(Directory {
                id,
                path: raw,
                parent,
                ..Directory::default()
            });
        }
    }

    fn add_file(&mut self, meta: crate::EntryMeta, raw: &[u8]) {
        self.aggregate.total = self.aggregate.total.saturating_add(meta.size);
        self.aggregate.total_allocated = self
            .aggregate
            .total_allocated
            .saturating_add(meta.allocated);
        if let Some(parent) = self
            .stack
            .iter_mut()
            .rev()
            .find(|dir| is_ancestor(dir.path, raw))
        {
            parent.size = parent.size.wrapping_add(meta.size);
            parent.allocated = parent.allocated.wrapping_add(meta.allocated);
            parent.files += 1;
        }
    }

    fn is_selected(&self, id: u32) -> bool {
        self.files.contains(id)
    }

    fn finish_directory(&mut self) {
        finish_directory(
            &mut self.stack,
            self.mem,
            self.root_bytes.len(),
            self.max_depth,
            &mut self.aggregate,
        );
    }

    fn finish(mut self) -> PathAggregate {
        while !self.stack.is_empty() {
            self.finish_directory();
        }
        self.aggregate
    }
}

fn aggregate_paths(
    mem: &MemIndex,
    root_bytes: &[u8],
    files: &FileSelection,
    max_depth: Option<usize>,
) -> PathAggregate {
    let mut traversal = PathTraversal::new(mem, root_bytes, files, max_depth);
    for id in mem.subtree_path_order(root_bytes) {
        traversal.visit(id);
    }
    traversal.finish()
}

fn rank_children(mut children: Vec<DuEntry>, top: usize, by_allocated: bool) -> Vec<DuEntry> {
    let compare = |a: &DuEntry, b: &DuEntry| {
        let (ka, kb) = if by_allocated {
            (a.allocated, b.allocated)
        } else {
            (a.size, b.size)
        };
        kb.cmp(&ka).then_with(|| a.path.cmp(&b.path))
    };
    if children.len() > top {
        children.select_nth_unstable_by(top, compare);
        children.truncate(top);
    }
    children.sort_unstable_by(compare);
    children
}

/// Both paths are already on the raw-prefix stack, so only strict length
/// and the next byte distinguish actual ancestors from lexical neighbours.
fn is_ancestor(parent: &[u8], path: &[u8]) -> bool {
    path.len() > parent.len() && matches!(path[parent.len()], b'\\' | b'/')
}

fn finish_directory(
    stack: &mut Vec<Directory<'_>>,
    mem: &MemIndex,
    root_len: usize,
    max_depth: Option<usize>,
    aggregate: &mut PathAggregate,
) {
    let dir = stack.pop().expect("nonempty directory stack");
    if dir.files == 0 {
        return;
    }
    let raw = dir.path;
    if let Some(parent) = dir.parent {
        let parent = &mut stack[parent];
        parent.size = parent.size.wrapping_add(dir.size);
        parent.allocated = parent.allocated.wrapping_add(dir.allocated);
        parent.files += dir.files;
    }
    let depth = raw[root_len..]
        .iter()
        .filter(|&&b| matches!(b, b'\\' | b'/'))
        .count();
    if depth == 0 {
        return;
    }
    aggregate.populated_dirs += 1;
    if max_depth.is_none_or(|max| depth <= max) {
        aggregate.children.push(DuEntry {
            path: mem.path_at(dir.id as usize),
            size: dir.size,
            allocated: dir.allocated,
            files: dir.files,
            depth,
        });
    }
}

/// ASCII-case-insensitive byte equality (non-ASCII raw), engine contract.
fn ci_eq(a: &[u8], b: &[u8]) -> bool {
    a.eq_ignore_ascii_case(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EntryMeta;
    use crate::mem::MemBuilder;
    use std::collections::HashSet;

    fn file(size: u64, frn: u64) -> EntryMeta {
        EntryMeta {
            size,
            allocated: size,
            frn: Some(frn),
            ..Default::default()
        }
    }

    /// A file whose allocated clusters differ from its logical size (sparse
    /// or compressed): allocated = `alloc`.
    fn file_alloc(size: u64, alloc: u64, frn: u64) -> EntryMeta {
        EntryMeta {
            size,
            allocated: alloc,
            frn: Some(frn),
            ..Default::default()
        }
    }

    fn dir() -> EntryMeta {
        EntryMeta {
            is_dir: true,
            ..Default::default()
        }
    }

    fn idx() -> MemIndex {
        let mut b = MemBuilder::default();
        b.push(r"D:\proj", dir());
        b.push(r"D:\proj\src", dir());
        b.push(r"D:\proj\src\main.rs", file(100, 1));
        b.push(r"D:\proj\src\lib.rs", file(50, 2));
        b.push(r"D:\proj\alias.rs", file(100, 1)); // hard link to main.rs
        b.push(r"D:\proj2", dir());
        b.push(r"D:\proj2\x.txt", file(999, 3)); // boundary trap
        b.push(r"D:\proj\sub", dir()); // empty dir
        b.finish()
    }

    #[test]
    fn totals_dedupe_and_boundary() {
        let mem = idx();
        let r = scan(&mem, r"D:\proj", None, 100, false).unwrap();
        assert_eq!(r.total_bytes, 150); // hard link counted once: 100 + 50
        assert_eq!(r.total_allocated, 150); // allocated mirrors size in fixtures
        assert_eq!(r.files, 2);
        assert_eq!(r.entries, 6); // proj, src, main, lib, alias, sub
        assert_eq!(r.dirs, 2); // src + sub (root excluded)
        assert!(!r.truncated);
        // proj2 must not leak in
        assert!(
            !r.children
                .iter()
                .any(|c| c.path.to_lowercase().contains("proj2"))
        );
        // src aggregates everything below it
        let src = r.children.iter().find(|c| c.path.ends_with("src")).unwrap();
        assert_eq!(src.size, 150);
        assert_eq!(src.allocated, 150);
        assert_eq!(src.files, 2);
        assert_eq!(src.depth, 1);
    }

    #[test]
    fn case_insensitive_root() {
        let mem = idx();
        let a = scan(&mem, r"D:\PROJ", None, 100, false).unwrap();
        let b = scan(&mem, r"d:\proj", None, 100, false).unwrap();
        assert_eq!(a.total_bytes, b.total_bytes);
        assert_eq!(a.files, b.files);
        assert_eq!(a.children.len(), b.children.len());
    }

    #[test]
    fn volume_root_and_depth() {
        let mem = idx();
        let r = scan(&mem, r"D:\", None, 100, false).unwrap();
        assert_eq!(r.total_bytes, 1149); // 100 + 50 + 999
        assert_eq!(r.files, 3);
        // proj (150) sits at depth 1, src at depth 2
        let proj = r
            .children
            .iter()
            .find(|c| c.path.ends_with("proj"))
            .unwrap();
        assert_eq!(proj.size, 150);
        assert_eq!(proj.depth, 1);
        let src = r.children.iter().find(|c| c.path.ends_with("src")).unwrap();
        assert_eq!(src.depth, 2);

        let d1 = scan(&mem, r"D:\", Some(1), 100, false).unwrap();
        assert!(d1.children.iter().all(|c| c.depth <= 1));
        assert!(d1.children.iter().any(|c| c.path.ends_with("proj")));
        assert!(!d1.children.iter().any(|c| c.path.ends_with("src")));

        let d0 = scan(&mem, r"D:\", Some(0), 100, false).unwrap();
        assert!(d0.children.is_empty());
        assert_eq!(d0.total_bytes, 1149); // total survives depth 0
    }

    #[test]
    fn top_cap_and_truncation() {
        let mem = idx();
        let r = scan(&mem, r"D:\", None, 1, false).unwrap();
        assert_eq!(r.children.len(), 1);
        assert!(r.truncated);
        assert_eq!(r.children[0].path.to_lowercase(), "d:\\proj2"); // biggest first
    }

    #[test]
    fn allocated_sort_and_resident_files() {
        // A resident file (allocated = 0) and a sparse file (allocated < size)
        // exercise the dual-metric path.
        let mut b = MemBuilder::default();
        b.push(r"D:\s", dir());
        b.push(
            r"D:\s\resident.txt",
            EntryMeta {
                size: 30,
                allocated: 0,
                frn: Some(1),
                ..Default::default()
            },
        );
        b.push(r"D:\s\sparse.bin", file_alloc(1000, 400, 2));
        b.push(r"D:\t", dir());
        b.push(r"D:\t\plain.bin", file_alloc(500, 500, 3));
        let mem = b.finish();

        let by_size = scan(&mem, r"D:\", None, 100, false).unwrap();
        assert_eq!(by_size.total_bytes, 1530);
        assert_eq!(by_size.total_allocated, 900); // 0 + 400 + 500
        // logical size order: sparse.bin's dir (s) first
        assert_eq!(by_size.children[0].path.to_lowercase(), "d:\\s");

        let by_alloc = scan(&mem, r"D:\", None, 100, true).unwrap();
        // allocated order: t (500) beats s (400)
        assert_eq!(by_alloc.children[0].path.to_lowercase(), "d:\\t");
        assert_eq!(by_alloc.total_allocated, 900);
        assert_eq!(by_alloc.total_bytes, 1530); // totals identical either way
    }

    #[test]
    fn single_file_root() {
        let mem = idx();
        let r = scan(&mem, r"D:\proj\src\main.rs", None, 100, false).unwrap();
        assert_eq!(r.total_bytes, 100);
        assert_eq!(r.total_allocated, 100);
        assert_eq!(r.files, 1);
        assert_eq!(r.dirs, 0);
        assert_eq!(r.entries, 1);
        assert!(r.children.is_empty());
    }

    #[test]
    fn missing_root_is_empty() {
        let mem = idx();
        let r = scan(&mem, r"D:\nowhere", None, 100, false).unwrap();
        assert_eq!(r.total_bytes, 0);
        assert_eq!(r.entries, 0);
        assert!(r.children.is_empty());
    }

    #[test]
    fn trailing_separator_root() {
        let mem = idx();
        let a = scan(&mem, r"D:\proj\", None, 100, false).unwrap();
        let b = scan(&mem, r"D:\proj", None, 100, false).unwrap();
        assert_eq!(a.total_bytes, b.total_bytes);
        assert_eq!(a.children.len(), b.children.len());
    }

    #[test]
    fn hard_link_across_top_dirs() {
        // One FRN aliased under two top-level directories: counted once and
        // attributed to the first-seen alias's chain (id order).
        let mut b = MemBuilder::default();
        b.push(r"D:\a", dir());
        b.push(r"D:\a\f.txt", file(10, 7));
        b.push(r"D:\b", dir());
        b.push(r"D:\b\g.txt", file(10, 7)); // alias
        let mem = b.finish();
        let r = scan(&mem, r"D:\", None, 100, false).unwrap();
        assert_eq!(r.total_bytes, 10);
        assert_eq!(r.files, 1);
        assert_eq!(r.children.len(), 1); // only "a" holds the file
        assert!(r.children[0].path.ends_with("a"));
    }

    #[test]
    fn late_small_subtree_uses_sparse_global_ids() {
        const UNRELATED: usize = 25_000;
        let mut b = MemBuilder::default();
        for i in 0..UNRELATED {
            b.push(&format!(r"D:\unrelated\{i}.bin"), file(1, i as u64 + 1));
        }
        b.push(r"D:\target", dir());
        b.push(r"D:\target\sub", dir());
        b.push(r"D:\target\sub\payload.bin", file_alloc(7, 3, 99_999));
        let mem = b.finish();

        let report = scan(&mem, r"D:\target", None, 10, false).unwrap();
        assert_eq!(report.total_bytes, 7);
        assert_eq!(report.total_allocated, 3);
        assert_eq!(report.files, 1);
        assert_eq!(report.dirs, 1);
        assert_eq!(report.entries, 3);
        assert_eq!(report.children.len(), 1);
        assert_eq!(report.children[0].path, r"D:\target\sub");
        assert_eq!(report.children[0].size, 7);
        assert_eq!(report.children[0].allocated, 3);
        assert_eq!(report.children[0].files, 1);
        assert!(mem.find_path_idx(r"D:\target").unwrap() >= UNRELATED);
    }

    #[test]
    fn rollup_matches_per_directory_file_oracle() {
        let mut b = MemBuilder::default();
        // Parents deliberately follow their descendants in entry order.
        // Omitted middle records and mixed separators occur in walk/overlay
        // indexes too; the aggregate must still reach indexed ancestors.
        for i in 0..96 {
            b.push(&format!(r"D:\tree\group{}\missing/leaf{i}", i % 8), dir());
        }
        for i in 0..8 {
            b.push(&format!(r"d:\TREE\group{i}"), dir());
        }
        b.push(r"D:\tree", dir());
        b.push(r"D:\tree\empty", dir());
        for i in 0..5000 {
            let leaf = (i * 37) % 96;
            let mut meta = file_alloc((i % 97) as u64, (i % 31) as u64, (i % 4300) as u64);
            if i % 13 == 0 {
                meta.frn = None;
            }
            b.push(
                &format!(r"D:\tree\group{}\missing/leaf{leaf}\file{i}", leaf % 8),
                meta,
            );
        }
        // A parentless file contributes to the nearest known grandparent.
        b.push(r"D:\tree\absent\file", file_alloc(7, 3, 9000));
        // Duplicate directory records keep the original first-slot behavior.
        b.push(r"D:\tree\group0", dir());
        let mem = b.finish();

        let mut seen = HashSet::new();
        let files: Vec<_> = (0..mem.len())
            .filter_map(|id| {
                let meta = mem.meta_at(id);
                let key = meta.frn.map(|f| f | (1 << 63)).unwrap_or(id as u64);
                (!meta.is_dir && seen.insert(key)).then_some((id, meta))
            })
            .collect();
        let mut expected = Vec::new();
        let mut seen_dirs = HashSet::new();
        for id in 0..mem.len() {
            let raw = mem.path_bytes(id);
            if !mem.meta_at(id).is_dir || !seen_dirs.insert(fold_lower(&mem.path_at(id))) {
                continue;
            }
            let depth = raw[7..]
                .iter()
                .filter(|&&b| b == b'\\' || b == b'/')
                .count();
            if depth == 0 {
                continue;
            }
            let mut entry = DuEntry {
                path: mem.path_at(id),
                size: 0,
                allocated: 0,
                files: 0,
                depth,
            };
            for &(fid, meta) in &files {
                let path = mem.path_bytes(fid);
                if path.len() > raw.len()
                    && ci_eq(&path[..raw.len()], raw)
                    && matches!(path[raw.len()], b'\\' | b'/')
                {
                    entry.size = entry.size.wrapping_add(meta.size);
                    entry.allocated = entry.allocated.wrapping_add(meta.allocated);
                    entry.files += 1;
                }
            }
            if entry.files != 0 {
                expected.push(entry);
            }
        }
        for allocated in [false, true] {
            expected.sort_unstable_by(|a, b| {
                let key = |e: &DuEntry| if allocated { e.allocated } else { e.size };
                key(b).cmp(&key(a)).then_with(|| a.path.cmp(&b.path))
            });
            for depth in [None, Some(0), Some(1), Some(3)] {
                for top in [0, 3, 200] {
                    let r = scan(&mem, r"D:\tree", depth, top, allocated).unwrap();
                    assert_eq!(
                        r.total_bytes,
                        files.iter().map(|(_, m)| m.size).sum::<u64>()
                    );
                    assert_eq!(
                        r.total_allocated,
                        files.iter().map(|(_, m)| m.allocated).sum::<u64>()
                    );
                    assert_eq!(r.files, files.len() as u64);
                    assert_eq!(r.dirs, 106);
                    assert_eq!(r.truncated, expected.len() > top);
                    let children: Vec<_> = expected
                        .iter()
                        .filter(|e| depth.is_none_or(|d| e.depth <= d))
                        .take(top)
                        .collect();
                    assert_eq!(
                        serde_json::to_value(&r.children).unwrap(),
                        serde_json::to_value(children).unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn path_stack_keeps_lexical_neighbours_and_duplicate_casing_separate() {
        let mut b = MemBuilder::default();
        for path in [
            r"D:\root\a",
            r"D:\root\a-",
            r"D:\root\a.",
            r"D:\root\a0",
            r"D:\root\a/child",
            r"D:\root\a\child",
            r"D:\root\aa",
            r"D:\root\A",
            r"D:\root\a\\",
            r"D:\root\A-",
            r"D:\root\empty",
        ] {
            b.push(path, dir());
        }
        for (i, path) in [
            r"D:\root\a-\x",
            r"D:\root\a.\x",
            r"D:\root\a0\x",
            r"D:\root\a/missing/x",
            r"D:\root\a/child/x",
            r"D:\root\a\child\x",
            r"D:\root\a\missing\x",
            r"D:\root\aa\x",
            r"D:\root\a\\\x",
            r"D:\root\a",
            r"D:\root\a-sibling",
            r"D:\root\z\x",
        ]
        .iter()
        .enumerate()
        {
            b.push(path, file_alloc(10 + i as u64, i as u64, 1 + i as u64));
        }
        // Lower ID alias lives outside this query; the in-scope alias wins.
        b.push(r"D:\outside\alias", file(20, 100));
        b.push(r"D:\root\aa\alias", file(20, 100));
        b.push(r"D:\root\a\alias", file(20, 100));
        let mem = b.finish();
        let report = scan(&mem, r"D:\root", None, 100, false).unwrap();
        let expected = [
            (r"D:\root\a", 76, 26, 5),
            (r"D:\root\aa", 37, 27, 2),
            (r"D:\root\a\\", 18, 8, 1),
            (r"D:\root\a\child", 15, 5, 1),
            (r"D:\root\a/child", 14, 4, 1),
            (r"D:\root\a0", 12, 2, 1),
            (r"D:\root\a.", 11, 1, 1),
            (r"D:\root\a-", 10, 0, 1),
        ];
        let actual: Vec<_> = report
            .children
            .iter()
            .map(|e| (e.path.as_str(), e.size, e.allocated, e.files))
            .collect();
        assert_eq!(actual, expected);
        assert_eq!(
            (
                report.total_bytes,
                report.total_allocated,
                report.files,
                report.dirs,
                report.entries
            ),
            (206, 86, 13, 11, 25)
        );
        let tmp = tempfile::tempdir().unwrap();
        let dump = tmp.path().join("du.feridx");
        mem.save(&dump).unwrap();
        let mapped = scan(
            &MemIndex::load_dump(&dump).unwrap(),
            r"D:\root",
            None,
            100,
            false,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(report).unwrap(),
            serde_json::to_value(mapped).unwrap()
        );
    }

    #[test]
    fn prefix_collisions_use_sparse_frn_dedup_for_small_matches() {
        let mut b = MemBuilder::default();
        b.push(r"D:\root", dir());
        b.push(r"D:\root\dir", dir());
        for i in 0..12_000 {
            let root = if i < 3 { r"D:\root" } else { r"D:\rooted" };
            b.push(
                &format!(r"{root}\dir\file{i}"),
                file_alloc(10 + i as u64, i as u64 % 5_000, 2 + i as u64),
            );
        }
        let report = scan(&b.finish(), r"D:\root", None, 20, false).unwrap();
        assert_eq!((report.entries, report.files), (5, 3));
        assert_eq!(report.total_bytes, 33);
        assert_eq!(report.total_allocated, 3);
        assert_eq!(report.children[0].path, r"D:\root\dir");
        assert_eq!(report.children[0].files, 3);
    }

    #[test]
    fn rollup_preserves_wrapping_directory_and_saturating_report_totals() {
        let mut b = MemBuilder::default();
        b.push(r"D:\root\child\nested", dir());
        b.push(r"D:\root\child", dir());
        b.push(r"D:\root\child\nested\a", file_alloc(u64::MAX, u64::MAX, 1));
        b.push(r"D:\root\child\b", file_alloc(2, 3, 2));
        let r = scan(&b.finish(), r"D:\root", None, 20, false).unwrap();
        assert_eq!(r.total_bytes, u64::MAX);
        assert_eq!(r.total_allocated, u64::MAX);
        let child = r
            .children
            .iter()
            .find(|e| e.path.ends_with("child"))
            .unwrap();
        assert_eq!((child.size, child.allocated, child.files), (1, 2, 2));
    }
}
