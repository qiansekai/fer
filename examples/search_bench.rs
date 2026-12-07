//! Reproducible search benchmark: cargo run --release --example search_bench -- <dump>
//! Without a dump, builds a deterministic million-entry fixture.
use std::hint::black_box;
use std::path::Path;
use std::time::Instant;

use file_engine_rust::{
    EntryMeta,
    mem::{MemBuilder, MemIndex, SortKey},
    query::Query,
};

fn measure<T>(mut run: impl FnMut() -> T) -> f64 {
    black_box(run());
    let mut samples = Vec::new();
    for _ in 0..9 {
        let start = Instant::now();
        let mut iterations = 0;
        while start.elapsed().as_millis() < 25 {
            black_box(run());
            iterations += 1;
        }
        samples.push(start.elapsed().as_secs_f64() * 1e6 / iterations as f64);
    }
    samples.sort_by(f64::total_cmp);
    samples[4]
}

fn fingerprint(bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes.into_iter().fold(0xcbf29ce484222325, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    })
}

fn main() -> anyhow::Result<()> {
    let dump = std::env::args().nth(1);
    let mem = if let Some(path) = &dump {
        MemIndex::load_dump(Path::new(path))?
    } else {
        let mut builder = MemBuilder::default();
        for i in 0..1_000_000 {
            let ext = if i % 3 == 0 { "rs" } else { "txt" };
            builder.push(
                &format!(r"D:\bench\project{:04}\file{i:07}.{ext}", i / 1000),
                EntryMeta {
                    size: i as u64,
                    mtime: i,
                    ctime: i / 2,
                    flags: (i % 16) as u8,
                    ..EntryMeta::default()
                },
            );
        }
        builder.finish()
    };
    mem.warm();
    let queries = if dump.is_some() {
        vec![
            r"parent:D:\Kita-Tools\Coding\fer\src ext:rs",
            r"parent:D:\Kita-Tools\Coding\fer\src size:>1kb type:file !hidden:true",
            r"parent:D:\Kita-Tools\Coding\fer\src skip:.git,node_modules",
            r"parent:D:\Kita-Tools\Coding\fer\src regex:.*\.rs$",
            r"parent:D:\Kita-Tools\Coding\fer\src *m?*",
            r"parent:D:\Kita-Tools\Coding\fer\src *r?",
            r"parent:D:\Kita-Tools\Coding\fer\src ???",
            r"parent:D:\Kita-Tools\Coding\fer\src *\m?*",
            r"parent:D:\Kita-Tools\Coding\fer\src !*m?*",
            r"parent:D:\Kita-Tools\Coding\fer\src *monitor*.rs",
            r"parent:D:\Kita-Tools\Coding\fer\src *missing*.rs",
            "cargo.toml type:file !hidden:true",
            "ext:rs size:>1kb skip:node_modules,.git",
            "ext:rs",
            "type:file",
            "size:>1mb",
            "readme",
            "a?c*",
            r"kita\coding",
            r"Coding\fer",
            r"Kita-Tools\DevEnv",
            r"node_modules\",
            r"src\mem.rs",
            r"missing\not-found",
            r"工具\",
            "",
        ]
    } else {
        vec![
            r"parent:D:\bench\project0500 ext:rs",
            r"parent:D:\bench\project0500 size:>1kb type:file !hidden:true",
            r"parent:D:\bench\project0500 skip:.git,node_modules",
            r"parent:D:\bench\project0500 regex:.*\.rs$",
            r"parent:D:\bench\project0500 *f?*",
            r"parent:D:\bench\project0500 ???",
            r"parent:D:\bench\project0500 *\f?*",
            r"parent:D:\bench\project0500 !*f?*",
            r"parent:D:\bench\project0500 *missing*.rs",
            "file0500000 type:file !hidden:true",
            "ext:rs size:>1kb skip:node_modules,.git",
            "ext:rs",
            "type:file",
            "size:>1mb",
            "file0500000",
            "f?l*",
            r"bench\project",
            r"project0500\file",
            "",
        ]
    };
    let mut results = Vec::new();
    for raw in queries {
        let query = Query::parse(raw)?;
        let first = Instant::now();
        let ids = mem.search(&query);
        let first_us = first.elapsed().as_secs_f64() * 1e6;
        results.push(serde_json::json!({
            "query": raw, "count": ids.len(),
            "first_us": first_us,
            "fingerprint": format!("{:016x}", fingerprint(ids.iter().flat_map(|id| id.to_le_bytes()))),
            "median_us": measure(|| mem.search(black_box(&query)))
        }));
    }
    let ids = mem.search(&Query::parse("type:file")?);
    let mut sorts = Vec::new();
    for key in [
        SortKey::Name,
        SortKey::Path,
        SortKey::Size,
        SortKey::Allocated,
        SortKey::Mtime,
        SortKey::Ctime,
    ] {
        for desc in [false, true] {
            let first = Instant::now();
            let hits = mem.hits_sorted(&ids, 100, key, desc);
            let first_us = first.elapsed().as_secs_f64() * 1e6;
            sorts.push(serde_json::json!({
                "sort": key.as_str(), "desc": desc,
                "first_us": first_us,
                "fingerprint": format!("{:016x}", fingerprint(serde_json::to_vec(&hits)?)),
                "median_us": measure(|| mem.hits_sorted(black_box(&ids), 100, key, desc))
            }));
        }
    }
    let mut disk_usage = Vec::new();
    let roots = if dump.is_some() {
        vec![r"D:\Kita-Tools\Coding\fer", r"D:\Kita-Tools\Coding", r"D:\"]
    } else {
        vec![r"D:\bench\project0500", r"D:\bench"]
    };
    for root in roots {
        for depth in [Some(0), Some(1), None] {
            let first = Instant::now();
            let report = file_engine_rust::du::scan(&mem, root, depth, 20, false)?;
            let first_us = first.elapsed().as_secs_f64() * 1e6;
            disk_usage.push(serde_json::json!({
                "root":root, "depth":depth, "first_us":first_us,
                "fingerprint": format!("{:016x}", fingerprint(serde_json::to_vec(&report)?)),
                "median_us":measure(|| file_engine_rust::du::scan(&mem,root,depth,20,false).unwrap())
            }));
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "entries": mem.len(), "queries": results, "sorts": sorts, "du":disk_usage
        }))?
    );
    Ok(())
}
