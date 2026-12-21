//! Scale benchmark for Kosha's 1.5M-file index target:
//!   cargo test --release -p kosha-core --test scale_index -- --ignored --nocapture
//!
//! Measures:
//! 1. Writing 1,500,000 FileRows into local.db (WAL mode, batched transactions)
//! 2. Streaming zstd snapshot compaction (`snap::encode_base`) + compressed byte size
//! 3. Second device materializing all 1,500,000 rows (`snap::decode_into_local`)
//! 4. UI overview count (`index_live_counts`) and directory listing (`index_list_dir`)
//! 5. 3-way diff summary load (`index_summary`) + `skip::depth` across all 1,500,000 paths
//! 6. 1-file incremental delta (`snap::encode_delta` + `decode_into_local`)

use std::time::Instant;

use kosha_core::hub::FileRow;
use kosha_core::local::Local;
use kosha_core::pack::ChunkRef;
use kosha_core::{skip, snap};

#[test]
#[ignore]
fn scale_1_5m_files_index_and_snapshot() {
    const TOTAL: usize = 1_500_000;
    const BATCH: usize = 50_000;

    let dir_a = tempfile::tempdir().unwrap();
    let mut a = Local::open(dir_a.path()).unwrap();

    let t0 = Instant::now();
    let mut batch = Vec::with_capacity(BATCH);
    for i in 0..TOTAL {
        let proj = i % 80;
        let sub = if i % 5 == 0 {
            "node_modules/pkg/lib"
        } else if i % 7 == 0 {
            "target/debug/deps"
        } else {
            "src/components"
        };
        batch.push(FileRow {
            root: "work".into(),
            path: format!("project_{proj:02}/{sub}/file_{i}.rs"),
            size: ((i % 4096) as u64) * 64 + 128,
            mtime_ns: 1_700_000_000_000_000_000,
            exec: false,
            hash: blake3::hash(&i.to_le_bytes()).to_hex().to_string(),
            chunks: vec![ChunkRef(
                blake3::hash(&(i as u64 + (1 << 40)).to_le_bytes()).to_hex()[..32].to_string(),
                format!("pack_{:04}", i / 200),
                0,
                1024,
            )],
            manifest: None,
            prev: 0,
            deleted: None,
            updated: 1_700_000_000,
            device: "pc-a".into(),
        });
        if batch.len() == BATCH {
            a.put_index_rows(&batch).unwrap();
            batch.clear();
        }
    }
    if !batch.is_empty() {
        a.put_index_rows(&batch).unwrap();
    }
    let write_s = t0.elapsed().as_secs_f64();
    println!("[scale 1.5M] local.db write {TOTAL} rows: {write_s:.2}s");

    let t1 = Instant::now();
    let (base_bytes, count) = snap::encode_base(&a, "work").unwrap();
    let encode_s = t1.elapsed().as_secs_f64();
    assert_eq!(count, TOTAL as u64);
    println!(
        "[scale 1.5M] encode_base: {encode_s:.2}s, compressed = {:.2} MiB ({} bytes)",
        base_bytes.len() as f64 / (1024.0 * 1024.0),
        base_bytes.len()
    );
    // Must fit comfortably in 1-2 64 MiB packs.
    assert!(
        base_bytes.len() < 96 * 1024 * 1024,
        "compressed snapshot too large: {} bytes",
        base_bytes.len()
    );

    let dir_b = tempfile::tempdir().unwrap();
    let mut b = Local::open(dir_b.path()).unwrap();
    let t2 = Instant::now();
    snap::decode_into_local(&base_bytes, &mut b, "pc-b").unwrap();
    let decode_s = t2.elapsed().as_secs_f64();
    println!("[scale 1.5M] 2nd PC decode_into_local {TOTAL} rows: {decode_s:.2}s");

    let t3 = Instant::now();
    let counts = b.index_live_counts().unwrap();
    let count_ms = t3.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(counts["work"].0, TOTAL as u64);
    println!("[scale 1.5M] index_live_counts (UI overview): {count_ms:.1} ms");

    let t4 = Instant::now();
    let (top_files, top_dirs) = b.index_list_dir("work", "").unwrap();
    let list_ms = t4.elapsed().as_secs_f64() * 1000.0;
    assert!(top_files.is_empty());
    assert_eq!(top_dirs.len(), 80);
    println!("[scale 1.5M] index_list_dir (browse root): {list_ms:.1} ms");

    let t5 = Instant::now();
    let summary = b.index_summary("work").unwrap();
    let summary_s = t5.elapsed().as_secs_f64();
    assert_eq!(summary.len(), TOTAL);
    println!("[scale 1.5M] index_summary (3-way diff load): {summary_s:.2}s");

    let patterns = skip::default_skip();
    let t6 = Instant::now();
    let mut skipped = 0usize;
    for path in summary.keys() {
        if skip::depth(&patterns, path).is_some() {
            skipped += 1;
        }
    }
    let skip_s = t6.elapsed().as_secs_f64();
    assert!(skipped > 0);
    println!("[scale 1.5M] skip::depth on {TOTAL} paths ({skipped} matched): {skip_s:.2}s");

    // 1-file incremental delta round-trip.
    let t7 = Instant::now();
    let one = FileRow {
        root: "work".into(),
        path: "project_00/src/components/file_0.rs".into(),
        size: 12_345,
        mtime_ns: 1_700_000_999_000_000_000,
        exec: false,
        hash: "f".repeat(64),
        chunks: vec![ChunkRef("e".repeat(32), "pack_new".into(), 0, 12_345)],
        manifest: None,
        prev: 0,
        deleted: None,
        updated: 1_700_000_999,
        device: "pc-a".into(),
    };
    let delta = snap::encode_delta(&[one]).unwrap();
    snap::decode_into_local(&delta, &mut b, "pc-b").unwrap();
    let delta_ms = t7.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        b.index_row("work", "project_00/src/components/file_0.rs")
            .unwrap()
            .unwrap()
            .size,
        12_345
    );
    println!(
        "[scale 1.5M] 1-file delta encode+apply: {delta_ms:.2} ms ({} bytes)",
        delta.len()
    );
}
