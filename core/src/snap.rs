//! Encrypted, zstd-compressed file-index snapshots (`base` + incremental `deltas`) stored in
//! Kosha's packs on teldrive, pointed to by one `HeadRow` per `(root, device)` in Brahma.
//!
//! A one-file delta is a few hundred bytes and travels inside the file's own pack, so Brahma holds
//! O(devices * folders) rows instead of O(files).

use std::io::{BufRead, BufReader, Write};

use crate::hub::FileRow;
use crate::local::Local;
use crate::{Error, Result};

/// Chunk size for snapshot blobs (4 MiB compressed).
pub const SNAP_CHUNK: usize = 4 << 20;
/// Once a device has published this many deltas, they are merged into one.
pub const MERGE_DELTAS: usize = 32;
/// A device publishes a fresh full list once at least this many files, and a quarter of the
/// list, changed since its last one.
pub const COMPACT_ENTRIES: u64 = 50_000;
/// Batch size when streaming decoded rows into SQLite.
const APPLY_BATCH: usize = 5_000;

/// Encode an incremental delta of changed/deleted `FileRow`s into zstd-compressed NDJSON.
pub fn encode_delta(rows: &[FileRow]) -> Result<Vec<u8>> {
    let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 1)
        .map_err(|e| Error::Message(format!("snapshot encoder: {e}")))?;
    for r in rows {
        serde_json::to_writer(&mut enc, r).map_err(|e| Error::Message(e.to_string()))?;
        enc.write_all(b"\n")?;
    }
    enc.finish()
        .map_err(|e| Error::Message(format!("snapshot finish: {e}")))
}

/// Stream every `FileRow` for `root` from the local SQLite index directly into zstd-compressed
/// NDJSON, keeping RAM proportional to the compressed output (~90 MB for 1.5M rows).
pub fn encode_base(local: &Local, root: &str) -> Result<(Vec<u8>, u64)> {
    let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 1)
        .map_err(|e| Error::Message(format!("snapshot encoder: {e}")))?;
    let mut count = 0u64;
    local.for_each_index_row(Some(root), |r| {
        serde_json::to_writer(&mut enc, &r).map_err(|e| Error::Message(e.to_string()))?;
        enc.write_all(b"\n")?;
        count += 1;
        Ok(())
    })?;
    let bytes = enc
        .finish()
        .map_err(|e| Error::Message(format!("snapshot finish: {e}")))?;
    Ok((bytes, count))
}

/// Stream-decode a zstd-compressed NDJSON snapshot into `local.db`'s `index_files` using
/// Last-Write-Wins in `APPLY_BATCH`-sized SQLite transactions.
pub fn decode_into_local(zstd_bytes: &[u8], local: &mut Local, me: &str) -> Result<usize> {
    let dec = zstd::stream::read::Decoder::new(zstd_bytes)
        .map_err(|e| Error::Integrity(format!("snapshot decode: {e}")))?;
    let mut reader = BufReader::new(dec);
    let mut line = String::new();
    let mut batch = Vec::with_capacity(APPLY_BATCH);
    let mut total = 0usize;
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| Error::Integrity(format!("snapshot read: {e}")))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: FileRow = serde_json::from_str(trimmed)
            .map_err(|e| Error::Integrity(format!("snapshot row: {e}")))?;
        batch.push(row);
        if batch.len() >= APPLY_BATCH {
            total += local.apply_index_rows(me, &batch)?;
            batch.clear();
        }
    }
    if !batch.is_empty() {
        total += local.apply_index_rows(me, &batch)?;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::ChunkRef;

    fn sample_row(i: usize, updated: u64, device: &str) -> FileRow {
        FileRow {
            root: "work".into(),
            path: format!("proj{}/src/file_{i}.rs", i % 20),
            size: (i as u64) * 100,
            mtime_ns: 1_700_000_000_000_000_000,
            exec: false,
            hash: format!("{i:064x}"),
            chunks: vec![ChunkRef(format!("{i:032x}"), "p1".into(), 0, 128)],
            manifest: None,
            deleted: None,
            updated,
            prev: 0,
            device: device.into(),
        }
    }

    #[test]
    fn snapshot_round_trip_and_lww_merge() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = Local::open(dir.path()).unwrap();
        let rows: Vec<FileRow> = (0..10_000).map(|i| sample_row(i, 100, "devA")).collect();
        a.put_index_rows(&rows).unwrap();

        let (base_bytes, count) = encode_base(&a, "work").unwrap();
        assert_eq!(count, 10_000);
        // Compressed size should be a small fraction of raw JSON.
        assert!(
            base_bytes.len() < 500_000,
            "compressed size {}",
            base_bytes.len()
        );

        let dir_b = tempfile::tempdir().unwrap();
        let mut b = Local::open(dir_b.path()).unwrap();
        decode_into_local(&base_bytes, &mut b, "devC").unwrap();
        assert_eq!(b.index_live_counts().unwrap()["work"].0, 10_000);

        // Apply a newer delta on file_0 and an older stale delta on file_1.
        let mut newer = sample_row(0, 200, "devB");
        newer.size = 999_999;
        let mut stale = sample_row(1, 50, "devB");
        stale.size = 1;
        let delta = encode_delta(&[newer, stale]).unwrap();
        decode_into_local(&delta, &mut b, "devC").unwrap();

        assert_eq!(
            b.index_row("work", "proj0/src/file_0.rs")
                .unwrap()
                .unwrap()
                .size,
            999_999
        );
        assert_eq!(
            b.index_row("work", "proj1/src/file_1.rs")
                .unwrap()
                .unwrap()
                .size,
            100
        );
    }
}
