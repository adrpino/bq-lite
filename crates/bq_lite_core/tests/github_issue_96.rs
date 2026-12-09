//! Regression tests for GitHub issue #96:
//! `read_row_range` and `read_row_range_for_date` must skip non-overlapping chunks using
//! `ChunkHandle` metadata and decode only the chunks covering `[start, start + limit)`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bq_lite_core::catalog::TableRef;
use bq_lite_core::storage::{
    ChunkHandle, ChunkId, ChunkStore, ChunkStoreStats, MemoryRawStore, RowChunk, StorageEngine,
};
use bq_lite_core::{BqResult, BqValue};
use chrono::{NaiveDate, TimeZone, Utc};

#[derive(Debug)]
struct CountingChunkStore {
    inner: MemoryRawStore,
    get_calls: AtomicUsize,
}

impl CountingChunkStore {
    fn new() -> Self {
        Self {
            inner: MemoryRawStore::new(),
            get_calls: AtomicUsize::new(0),
        }
    }

    fn reset_reads(&self) {
        self.get_calls.store(0, Ordering::SeqCst);
    }

    fn read_count(&self) -> usize {
        self.get_calls.load(Ordering::SeqCst)
    }
}

impl ChunkStore for CountingChunkStore {
    fn put_chunk(&self, chunk: RowChunk) -> BqResult<ChunkHandle> {
        self.inner.put_chunk(chunk)
    }

    fn get_chunk(&self, id: ChunkId) -> BqResult<Arc<RowChunk>> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get_chunk(id)
    }

    fn retain_chunks(&self, live: &HashSet<ChunkId>) {
        self.inner.retain_chunks(live);
    }

    fn remove_chunks(&self, ids: &[ChunkId]) {
        self.inner.remove_chunks(ids);
    }

    fn stats(&self) -> ChunkStoreStats {
        self.inner.stats()
    }
}

struct PageCheck {
    start: usize,
    limit: usize,
    expected_total: usize,
    expected_range: Option<(i64, i64)>,
    expected_reads: usize,
}

fn assert_page(
    store: &CountingChunkStore,
    storage: &StorageEngine,
    tref: &TableRef,
    check: &PageCheck,
) {
    store.reset_reads();
    let (total, page) = storage.read_row_range(tref, check.start, check.limit);
    assert_eq!(total, check.expected_total);
    match check.expected_range {
        Some((first, last)) => {
            let expected_len = usize::try_from(last - first + 1).unwrap_or(0);
            assert_eq!(page.len(), expected_len);
            assert_eq!(page.first(), Some(&vec![BqValue::Int64(first)]));
            assert_eq!(page.last(), Some(&vec![BqValue::Int64(last)]));
        }
        None => assert_eq!(page.len(), 0),
    }
    assert_eq!(store.read_count(), check.expected_reads);
}

#[test]
fn read_row_range_decodes_only_overlapping_chunks() -> Result<(), Box<dyn std::error::Error>> {
    let store = Arc::new(CountingChunkStore::new());
    let mut storage = StorageEngine::with_chunk_store(store.clone());
    let tref = TableRef::new("local", "ds", "t");

    // Insert 20 distinct chunks of 600 rows each (> TAIL_COALESCE_MAX_ROWS so chunks stay separate).
    let base_ts = Utc
        .with_ymd_and_hms(2026, 4, 15, 12, 0, 0)
        .single()
        .ok_or("invalid timestamp")?;
    let chunks = 20_i64;
    let per_chunk = 600_i64;
    for c in 0..chunks {
        let rows: Vec<Vec<BqValue>> = (0..per_chunk)
            .map(|j| vec![BqValue::Int64(c * per_chunk + j + 1)])
            .collect();
        storage.insert_rows_at(&tref, rows, base_ts)?;
    }

    let expected_total = usize::try_from(chunks * per_chunk)?;
    let cases = [
        PageCheck {
            start: 0,
            limit: 100,
            expected_total,
            expected_range: Some((1, 100)),
            expected_reads: 1,
        },
        PageCheck {
            start: expected_total - 100,
            limit: 100,
            expected_total,
            expected_range: Some((11_901, 12_000)),
            expected_reads: 1,
        },
        PageCheck {
            start: 590,
            limit: 20,
            expected_total,
            expected_range: Some((591, 610)),
            expected_reads: 2,
        },
        PageCheck {
            start: expected_total,
            limit: 50,
            expected_total,
            expected_range: None,
            expected_reads: 0,
        },
        PageCheck {
            start: 0,
            limit: 0,
            expected_total,
            expected_range: None,
            expected_reads: 0,
        },
    ];
    for check in &cases {
        assert_page(&store, &storage, &tref, check);
    }
    Ok(())
}

#[test]
fn read_row_range_for_date_skips_other_partitions() -> Result<(), Box<dyn std::error::Error>> {
    let store = Arc::new(CountingChunkStore::new());
    let mut storage = StorageEngine::with_chunk_store(store.clone());
    let tref = TableRef::new("local", "ds", "parted");

    let d1 = Utc
        .with_ymd_and_hms(2026, 4, 14, 10, 0, 0)
        .single()
        .ok_or("invalid d1")?;
    let d2 = Utc
        .with_ymd_and_hms(2026, 4, 15, 10, 0, 0)
        .single()
        .ok_or("invalid d2")?;
    let d3 = Utc
        .with_ymd_and_hms(2026, 4, 16, 10, 0, 0)
        .single()
        .ok_or("invalid d3")?;

    for (day_idx, ts) in [(1_i64, d1), (2_i64, d2), (3_i64, d3)] {
        for batch in 0..3_i64 {
            let rows: Vec<Vec<BqValue>> = (0..600_i64)
                .map(|j| vec![BqValue::Int64(day_idx * 10_000 + batch * 600 + j + 1)])
                .collect();
            storage.insert_rows_at(&tref, rows, ts)?;
        }
    }

    let target_date = NaiveDate::from_ymd_opt(2026, 4, 15).ok_or("invalid target date")?;
    store.reset_reads();
    let (total, page) = storage.read_row_range_for_date(&tref, target_date, 1_200, 10);
    assert_eq!(total, 1_800);
    assert_eq!(page.len(), 10);
    assert_eq!(page.first(), Some(&vec![BqValue::Int64(21_201)]));
    assert_eq!(page.last(), Some(&vec![BqValue::Int64(21_210)]));
    // Only the 3rd chunk of d2 should be decoded; d1, d3, and earlier d2 chunks are skipped.
    assert_eq!(store.read_count(), 1);
    Ok(())
}
