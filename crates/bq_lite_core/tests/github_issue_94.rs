//! Regression tests for GitHub issue #94:
//! `UPDATE`, `DELETE`, and `MERGE` must use chunk-level copy-on-write so untouched chunks
//! keep their existing `ChunkHandle`s without re-encoding or writing, and 0-row DML
//! skips snapshot replacement completely.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bq_lite_core::catalog::TableRef;
use bq_lite_core::storage::{
    ChunkHandle, ChunkId, ChunkStore, ChunkStoreStats, MemoryRawStore, RowChunk,
};
use bq_lite_core::{BqResult, BqValue, Engine};
use chrono::{Duration, TimeZone, Utc};

#[derive(Debug)]
struct CountingChunkStore {
    inner: MemoryRawStore,
    put_calls: AtomicUsize,
    put_rows: AtomicUsize,
    remove_calls: AtomicUsize,
}

impl CountingChunkStore {
    fn new() -> Self {
        Self {
            inner: MemoryRawStore::new(),
            put_calls: AtomicUsize::new(0),
            put_rows: AtomicUsize::new(0),
            remove_calls: AtomicUsize::new(0),
        }
    }

    fn reset_counts(&self) {
        self.put_calls.store(0, Ordering::SeqCst);
        self.put_rows.store(0, Ordering::SeqCst);
        self.remove_calls.store(0, Ordering::SeqCst);
    }

    fn puts(&self) -> usize {
        self.put_calls.load(Ordering::SeqCst)
    }

    fn rows_written(&self) -> usize {
        self.put_rows.load(Ordering::SeqCst)
    }

    fn removals(&self) -> usize {
        self.remove_calls.load(Ordering::SeqCst)
    }
}

impl ChunkStore for CountingChunkStore {
    fn put_chunk(&self, chunk: RowChunk) -> BqResult<ChunkHandle> {
        self.put_calls.fetch_add(1, Ordering::SeqCst);
        self.put_rows.fetch_add(chunk.rows.len(), Ordering::SeqCst);
        self.inner.put_chunk(chunk)
    }

    fn get_chunk(&self, id: ChunkId) -> BqResult<Arc<RowChunk>> {
        self.inner.get_chunk(id)
    }

    fn retain_chunks(&self, live: &HashSet<ChunkId>) {
        self.inner.retain_chunks(live);
    }

    fn remove_chunks(&self, ids: &[ChunkId]) {
        self.remove_calls.fetch_add(ids.len(), Ordering::SeqCst);
        self.inner.remove_chunks(ids);
    }

    fn stats(&self) -> ChunkStoreStats {
        self.inner.stats()
    }
}

const CHUNKS: i64 = 10;
const PER_CHUNK: i64 = 600;

struct TestEnv {
    store: Arc<CountingChunkStore>,
    engine: Engine,
    tref: TableRef,
}

fn setup_multi_chunk_table() -> Result<TestEnv, Box<dyn std::error::Error>> {
    let store = Arc::new(CountingChunkStore::new());
    let mut engine = Engine::with_chunk_store("local", store.clone());
    engine.exec("CREATE SCHEMA ds")?;
    engine.exec("CREATE TABLE ds.t (id INT64, v INT64)")?;

    let tref = TableRef::new("local", "ds", "t");
    let base_ts = Utc
        .with_ymd_and_hms(2026, 4, 15, 12, 0, 0)
        .single()
        .ok_or("invalid timestamp")?;
    for c in 0..CHUNKS {
        let rows: Vec<Vec<BqValue>> = (0..PER_CHUNK)
            .map(|j| {
                let id = c * PER_CHUNK + j + 1;
                vec![BqValue::Int64(id), BqValue::Int64(id * 10)]
            })
            .collect();
        engine.insert_rows_at(&tref, rows, base_ts + Duration::minutes(c))?;
    }
    Ok(TestEnv {
        store,
        engine,
        tref,
    })
}

fn chunk_ids(engine: &Engine, tref: &TableRef) -> Vec<ChunkId> {
    engine
        .storage()
        .current_snapshot(tref)
        .chunks
        .iter()
        .map(|h| h.id)
        .collect()
}

#[test]
fn noop_dml_writes_zero_chunks_and_preserves_handles() -> Result<(), Box<dyn std::error::Error>> {
    let TestEnv {
        store,
        mut engine,
        tref,
    } = setup_multi_chunk_table()?;
    let before_ids = chunk_ids(&engine, &tref);
    assert_eq!(before_ids.len(), usize::try_from(CHUNKS)?);

    store.reset_counts();
    let res = engine.exec("UPDATE ds.t SET v = v + 1 WHERE id = -1")?;
    assert_eq!(res.rows_affected, 0);
    assert_eq!(store.puts(), 0);
    assert_eq!(store.rows_written(), 0);
    assert_eq!(chunk_ids(&engine, &tref), before_ids);

    let res = engine.exec("DELETE FROM ds.t WHERE id = -1")?;
    assert_eq!(res.rows_affected, 0);
    assert_eq!(store.puts(), 0);
    assert_eq!(store.rows_written(), 0);
    assert_eq!(chunk_ids(&engine, &tref), before_ids);

    let res = engine.exec(
        "MERGE ds.t T USING (SELECT -1 AS id, 99 AS v) S ON T.id = S.id \
         WHEN MATCHED THEN UPDATE SET v = S.v",
    )?;
    assert_eq!(res.rows_affected, 0);
    assert_eq!(store.puts(), 0);
    assert_eq!(store.rows_written(), 0);
    assert_eq!(chunk_ids(&engine, &tref), before_ids);

    Ok(())
}

#[test]
fn single_row_update_rewrites_only_one_chunk() -> Result<(), Box<dyn std::error::Error>> {
    let TestEnv {
        store,
        mut engine,
        tref,
    } = setup_multi_chunk_table()?;
    let before_ids = chunk_ids(&engine, &tref);
    let before_ts0 = engine
        .storage()
        .current_snapshot(&tref)
        .chunks
        .first()
        .map(|h| h.ingested_at);

    store.reset_counts();
    let res = engine.exec("UPDATE ds.t SET v = v + 100 WHERE id = 1")?;
    assert_eq!(res.rows_affected, 1);
    assert_eq!(store.puts(), 1);
    assert_eq!(store.rows_written(), usize::try_from(PER_CHUNK)?);

    let after_ids = chunk_ids(&engine, &tref);
    assert_eq!(after_ids.len(), before_ids.len());
    assert_ne!(after_ids.first(), before_ids.first());
    assert_eq!(after_ids.get(1..), before_ids.get(1..));

    let after_ts0 = engine
        .storage()
        .current_snapshot(&tref)
        .chunks
        .first()
        .map(|h| h.ingested_at);
    assert_eq!(after_ts0, before_ts0);

    let check = engine.query("SELECT v FROM ds.t WHERE id = 1")?;
    assert_eq!(check.rows, vec![vec![BqValue::Int64(110)]]);

    // UPDATE ... FROM hitting only chunk 2
    let mid_ids = chunk_ids(&engine, &tref);
    store.reset_counts();
    let res = engine.exec(
        "UPDATE ds.t T SET v = S.new_v FROM (SELECT 1201 AS id, 9999 AS new_v) S WHERE T.id = S.id",
    )?;
    assert_eq!(res.rows_affected, 1);
    assert_eq!(store.puts(), 1);
    assert_eq!(store.rows_written(), usize::try_from(PER_CHUNK)?);

    let after_from_ids = chunk_ids(&engine, &tref);
    assert_eq!(after_from_ids.get(0..2), mid_ids.get(0..2));
    assert_ne!(after_from_ids.get(2), mid_ids.get(2));
    assert_eq!(after_from_ids.get(3..), mid_ids.get(3..));

    Ok(())
}

#[test]
fn delete_preserves_untouched_chunks_and_drops_empty_chunks(
) -> Result<(), Box<dyn std::error::Error>> {
    let TestEnv {
        store,
        mut engine,
        tref,
    } = setup_multi_chunk_table()?;
    let before_ids = chunk_ids(&engine, &tref);

    // Delete 1 row in chunk 1 (ids 601..=1200).
    store.reset_counts();
    let res = engine.exec("DELETE FROM ds.t WHERE id = 601")?;
    assert_eq!(res.rows_affected, 1);
    assert_eq!(store.puts(), 1);
    assert_eq!(store.rows_written(), usize::try_from(PER_CHUNK - 1)?);

    let after_one_ids = chunk_ids(&engine, &tref);
    assert_eq!(after_one_ids.len(), before_ids.len());
    assert_eq!(after_one_ids.first(), before_ids.first());
    assert_ne!(after_one_ids.get(1), before_ids.get(1));
    assert_eq!(after_one_ids.get(2..), before_ids.get(2..));

    // Delete all 600 rows of the last chunk (chunk 9: ids 5401..=6000) -> 0 chunks written.
    store.reset_counts();
    let res = engine.exec("DELETE FROM ds.t WHERE id > 5400")?;
    assert_eq!(res.rows_affected, 600);
    assert_eq!(store.puts(), 0);
    assert_eq!(store.rows_written(), 0);

    let after_drop_ids = chunk_ids(&engine, &tref);
    assert_eq!(after_drop_ids.len(), before_ids.len() - 1);
    assert_eq!(
        after_drop_ids.as_slice(),
        after_one_ids.get(0..9).unwrap_or(&[])
    );

    Ok(())
}

#[test]
fn merge_rewrites_only_modified_chunks_and_appends_inserts(
) -> Result<(), Box<dyn std::error::Error>> {
    let TestEnv {
        store,
        mut engine,
        tref,
    } = setup_multi_chunk_table()?;
    let before_ids = chunk_ids(&engine, &tref);

    // Update 1 row in chunk 2 (id=1205), delete 1 row in chunk 5 (id=3005), insert 2 new rows.
    store.reset_counts();
    let res = engine.exec(
        "MERGE ds.t T \
         USING ( \
           SELECT 1205 AS id, 42 AS v, 'u' AS op \
           UNION ALL SELECT 3005, 0, 'd' \
           UNION ALL SELECT 9001, 1, 'i' \
           UNION ALL SELECT 9002, 2, 'i' \
         ) S ON T.id = S.id \
         WHEN MATCHED AND S.op = 'u' THEN UPDATE SET v = S.v \
         WHEN MATCHED AND S.op = 'd' THEN DELETE \
         WHEN NOT MATCHED THEN INSERT (id, v) VALUES (S.id, S.v)",
    )?;
    assert_eq!(res.rows_affected, 4);
    assert_eq!(store.puts(), 3);
    assert_eq!(
        store.rows_written(),
        usize::try_from(PER_CHUNK + (PER_CHUNK - 1) + 2)?
    );

    let after_ids = chunk_ids(&engine, &tref);
    assert_eq!(after_ids.len(), before_ids.len() + 1);
    for idx in [0, 1, 3, 4, 6, 7, 8, 9] {
        assert_eq!(after_ids.get(idx), before_ids.get(idx));
    }
    assert_ne!(after_ids.get(2), before_ids.get(2));
    assert_ne!(after_ids.get(5), before_ids.get(5));

    let check =
        engine.query("SELECT id, v FROM ds.t WHERE id IN (1205, 3005, 9001, 9002) ORDER BY id")?;
    assert_eq!(
        check.rows,
        vec![
            vec![BqValue::Int64(1205), BqValue::Int64(42)],
            vec![BqValue::Int64(9001), BqValue::Int64(1)],
            vec![BqValue::Int64(9002), BqValue::Int64(2)],
        ]
    );

    Ok(())
}

#[test]
fn failed_dml_cleans_up_tentative_chunks() -> Result<(), Box<dyn std::error::Error>> {
    let TestEnv {
        store,
        mut engine,
        tref,
    } = setup_multi_chunk_table()?;
    let before_ids = chunk_ids(&engine, &tref);
    let before_stats = store.stats();

    store.reset_counts();
    let err = engine.exec("UPDATE ds.t SET v = v + 1 WHERE id IN (1, 1201) ASSERT_ROWS_MODIFIED 1");
    assert!(err.is_err());
    // 2 tentative chunks were written before ASSERT_ROWS_MODIFIED failed, and both were removed.
    assert_eq!(store.puts(), 2);
    assert_eq!(store.removals(), 2);
    assert_eq!(chunk_ids(&engine, &tref), before_ids);
    assert_eq!(store.stats().chunk_count, before_stats.chunk_count);

    Ok(())
}
