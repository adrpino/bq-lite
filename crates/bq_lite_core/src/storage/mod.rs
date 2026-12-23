mod chunk_bin;
pub mod chunk_codec;
pub mod chunk_store;
#[cfg(feature = "persistence")]
pub mod persist;
#[cfg(feature = "persistence")]
mod persist_jobs;
mod table;
pub mod temp_arena;
pub mod writer;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::catalog::TableRef;
use crate::error::{BqError, BqResult};
use crate::types::BqValue;

#[cfg(feature = "persistence")]
pub use chunk_store::RedbSpillStore;
pub use chunk_store::{
    ChunkHandle, ChunkId, ChunkStore, ChunkStoreStats, MemoryCompressedStore, MemoryRawStore,
    DEFAULT_COMPRESSED_CACHE_BYTES, DEFAULT_DISK_CACHE_BYTES,
};
pub use table::{TableChunkIter, TableSnapshot, TableStorage, TableVersion};
pub use temp_arena::TempChunkArena;
pub use writer::TableChunkWriter;

pub type Row = Vec<BqValue>;

const MAX_GLOBAL_HISTORY_EXTRA_ROWS: usize = 25_000;

/// An immutable batch of rows ingested together, stored in a [`ChunkStore`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RowChunk {
    pub rows: Vec<Row>,
    pub ingested_at: DateTime<Utc>,
}

const APPEND_GC_EVICTION_THRESHOLD: usize = 64;

/// Copy-on-write storage engine keyed by `(project, dataset, table)` backed by a [`ChunkStore`].
#[derive(Debug, Clone)]
pub struct StorageEngine {
    tables: BTreeMap<(String, String, String), Arc<TableStorage>>,
    store: Arc<dyn ChunkStore>,
    gc_token: Arc<()>,
    pending_gc_evictions: usize,
}

impl Default for StorageEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl StorageEngine {
    #[must_use]
    pub fn new() -> Self {
        Self::with_chunk_store(Arc::new(MemoryRawStore::new()))
    }

    #[must_use]
    pub fn with_compressed_memory(cache_max_bytes: usize) -> Self {
        Self::with_chunk_store(Arc::new(MemoryCompressedStore::new(cache_max_bytes)))
    }

    #[must_use]
    pub fn with_chunk_store(store: Arc<dyn ChunkStore>) -> Self {
        Self {
            tables: BTreeMap::new(),
            store,
            gc_token: Arc::new(()),
            pending_gc_evictions: 0,
        }
    }

    #[must_use]
    pub fn chunk_store(&self) -> Arc<dyn ChunkStore> {
        Arc::clone(&self.store)
    }

    #[must_use]
    pub fn chunk_store_stats(&self) -> ChunkStoreStats {
        self.store.stats()
    }

    #[must_use]
    pub fn begin_chunk_writer(&self, ingested_at: DateTime<Utc>) -> TableChunkWriter {
        TableChunkWriter::new(Arc::clone(&self.store), ingested_at)
    }

    /// Creates a query-scoped [`TempChunkArena`] pinned to this engine's GC token so concurrent
    /// garbage collection cannot evict temporary spill chunks while the arena is alive.
    #[must_use]
    pub fn begin_temp_arena(&self) -> Arc<TempChunkArena> {
        TempChunkArena::with_gc_token(Arc::clone(&self.store), Arc::clone(&self.gc_token))
    }

    #[must_use]
    pub(crate) fn clone_gc_token(&self) -> Arc<()> {
        Arc::clone(&self.gc_token)
    }

    pub fn create_table(&mut self, tref: &TableRef) {
        self.tables
            .insert(tref.storage_key(), Arc::new(TableStorage::new()));
        self.gc_orphaned_chunks();
    }

    pub fn insert_rows(&mut self, tref: &TableRef, rows: Vec<Row>) -> BqResult<()> {
        self.insert_rows_at(tref, rows, Utc::now())
    }

    pub fn insert_rows_at(
        &mut self,
        tref: &TableRef,
        rows: Vec<Row>,
        at: DateTime<Utc>,
    ) -> BqResult<()> {
        let storage_arc = self
            .tables
            .entry(tref.storage_key())
            .or_insert_with(|| Arc::new(TableStorage::new()));
        let evicted = Arc::make_mut(storage_arc).append_at(self.store.as_ref(), rows, at)?;
        let global_evicted = self.enforce_global_history_budget();
        if evicted || global_evicted {
            self.pending_gc_evictions = self.pending_gc_evictions.saturating_add(1);
            if self.pending_gc_evictions >= APPEND_GC_EVICTION_THRESHOLD {
                self.gc_orphaned_chunks();
            }
        }
        Ok(())
    }

    pub fn append_snapshot(&mut self, tref: &TableRef, snapshot: TableSnapshot) {
        let storage_arc = self
            .tables
            .entry(tref.storage_key())
            .or_insert_with(|| Arc::new(TableStorage::new()));
        let evicted = Arc::make_mut(storage_arc).append_snapshot(snapshot);
        let global_evicted = self.enforce_global_history_budget();
        if evicted || global_evicted {
            self.pending_gc_evictions = self.pending_gc_evictions.saturating_add(1);
            if self.pending_gc_evictions >= APPEND_GC_EVICTION_THRESHOLD {
                self.gc_orphaned_chunks();
            }
        }
    }

    pub fn replace_rows(&mut self, tref: &TableRef, rows: Vec<Row>) {
        let storage_arc = self
            .tables
            .entry(tref.storage_key())
            .or_insert_with(|| Arc::new(TableStorage::new()));
        let _ = Arc::make_mut(storage_arc).replace(self.store.as_ref(), rows);
        self.enforce_global_history_budget();
        self.gc_orphaned_chunks();
    }

    pub fn replace_table_snapshot(&mut self, tref: &TableRef, snapshot: TableSnapshot) {
        let storage_arc = self
            .tables
            .entry(tref.storage_key())
            .or_insert_with(|| Arc::new(TableStorage::new()));
        Arc::make_mut(storage_arc).replace_snapshot(snapshot);
        self.enforce_global_history_budget();
        self.gc_orphaned_chunks();
    }

    /// Replaces the table with a fresh single-version snapshot, dropping prior history.
    pub fn reset_table_rows(&mut self, tref: &TableRef, rows: Vec<Row>) {
        let mut snap = TableSnapshot::default();
        let _ = snap.push_rows(self.store.as_ref(), rows, Utc::now());
        self.reset_table_snapshot(tref, snap);
    }

    /// Replaces the table with an already-materialized [`TableSnapshot`], dropping prior history.
    pub fn reset_table_snapshot(&mut self, tref: &TableRef, snapshot: TableSnapshot) {
        self.tables.insert(
            tref.storage_key(),
            Arc::new(TableStorage::with_snapshot(snapshot)),
        );
        self.gc_orphaned_chunks();
    }

    #[must_use]
    pub fn row_count(&self, tref: &TableRef) -> usize {
        self.tables
            .get(&tref.storage_key())
            .map_or(0, |s| s.current.len())
    }

    /// Garbage-collects unreferenced chunks from the [`ChunkStore`] when no forks,
    /// prepared CTAS snapshots, or transaction snapshots share this engine.
    ///
    /// Takes `&mut self` so callers must hold exclusive access to the root engine (preventing a
    /// concurrent `fork_isolated()` from writing chunks between the `strong_count` check and
    /// `retain_chunks`).
    pub fn gc_orphaned_chunks(&mut self) {
        if Arc::strong_count(&self.gc_token) != 1 {
            return;
        }
        self.pending_gc_evictions = 0;
        let mut live = HashSet::new();
        for ts in self.tables.values() {
            for h in &ts.current.chunks {
                live.insert(h.id);
            }
            for ver in &ts.history {
                for h in &ver.snapshot.chunks {
                    live.insert(h.id);
                }
            }
        }
        self.store.retain_chunks(&live);
    }

    /// Atomically computes a 3-way per-table merge of `fork` (which diverged from `base`) onto
    /// `self`. Returns `Some((merged, changed))` or `None` if both `self` and `fork` mutated the
    /// same table storage key.
    #[must_use]
    pub fn try_merge_fork(&self, base: &Self, fork: &Self) -> Option<(Self, bool)> {
        let mut next = self.clone();
        let mut changed = false;
        let all_keys: std::collections::BTreeSet<&(String, String, String)> =
            base.tables.keys().chain(fork.tables.keys()).collect();
        for key in all_keys {
            let bv = base.tables.get(key);
            let fv = fork.tables.get(key);
            let same_bf = match (bv, fv) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, Some(_)) | (Some(_), None) => false,
            };
            if same_bf {
                continue;
            }
            let cv = next.tables.get(key);
            let same_cb = match (cv, bv) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, Some(_)) | (Some(_), None) => false,
            };
            if !same_cb {
                return None;
            }
            changed = true;
            if let Some(new_ts) = fv {
                next.tables.insert(key.clone(), Arc::clone(new_ts));
            } else {
                next.tables.remove(key);
            }
        }
        Some((next, changed))
    }

    fn enforce_global_history_budget(&mut self) -> bool {
        let mut total_extra = 0_usize;
        for ts in self.tables.values() {
            total_extra = total_extra.saturating_add(ts.extra_rows());
        }
        let mut evicted_any = false;
        while total_extra > MAX_GLOBAL_HISTORY_EXTRA_ROWS {
            let victim = self
                .tables
                .iter()
                .filter_map(|(k, ts)| {
                    if ts.history.len() <= 1 || ts.extra_rows() == 0 {
                        return None;
                    }
                    let oldest_ts = ts.history.get(1).or_else(|| ts.history.first())?.timestamp;
                    Some((oldest_ts, ts.extra_rows(), k.clone()))
                })
                .min_by_key(|(ts, _, _)| *ts);
            let Some((_, before_extra, key)) = victim else {
                break;
            };
            let Some(arc) = self.tables.get_mut(&key) else {
                break;
            };
            let tbl = Arc::make_mut(arc);
            if !tbl.evict_one_unshared_history() {
                break;
            }
            evicted_any = true;
            let after_extra = tbl.extra_rows();
            total_extra = total_extra.saturating_sub(before_extra.saturating_sub(after_extra));
        }
        evicted_any
    }

    #[must_use]
    pub fn current_snapshot(&self, tref: &TableRef) -> TableSnapshot {
        self.tables
            .get(&tref.storage_key())
            .map_or_else(TableSnapshot::default, |s| s.current.clone())
    }

    #[must_use]
    pub fn read_rows(&self, tref: &TableRef) -> Vec<Row> {
        self.tables
            .get(&tref.storage_key())
            .map_or_else(Vec::new, |s| s.current.to_rows(self.store.as_ref()))
    }

    #[must_use]
    pub fn read_row_range(&self, tref: &TableRef, start: usize, limit: usize) -> (usize, Vec<Row>) {
        self.tables
            .get(&tref.storage_key())
            .map_or((0, Vec::new()), |s| {
                s.current.read_row_range(self.store.as_ref(), start, limit)
            })
    }

    #[must_use]
    pub fn read_row_range_for_date(
        &self,
        tref: &TableRef,
        date: chrono::NaiveDate,
        start: usize,
        limit: usize,
    ) -> (usize, Vec<Row>) {
        self.tables
            .get(&tref.storage_key())
            .map_or((0, Vec::new()), |s| {
                s.current
                    .read_row_range_for_date(self.store.as_ref(), date, start, limit)
            })
    }

    #[must_use]
    pub fn scan_chunks(&self, tref: &TableRef) -> (usize, TableChunkIter<'_>) {
        self.tables
            .get(&tref.storage_key())
            .map_or((0, TableChunkIter::empty()), |s| {
                (s.current.len(), s.current.scan_chunks(self.store.as_ref()))
            })
    }

    #[must_use]
    pub fn read_rows_with_times(
        &self,
        tref: &TableRef,
        _fallback: DateTime<Utc>,
    ) -> Vec<(Row, DateTime<Utc>)> {
        let Some(s) = self.tables.get(&tref.storage_key()) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(s.current.len());
        for chunk in s.current.scan_chunks(self.store.as_ref()).flatten() {
            for row in &chunk.rows {
                out.push((row.clone(), chunk.ingested_at));
            }
        }
        out
    }

    pub fn ensure_snapshot_at(&self, tref: &TableRef, ts: DateTime<Utc>) -> BqResult<()> {
        let storage = self.tables.get(&tref.storage_key()).ok_or_else(|| {
            BqError::not_found(format!(
                "Not found: Table {}:{}.{}",
                tref.project, tref.dataset, tref.table
            ))
        })?;
        if storage.snapshot_at(ts).is_none() {
            return Err(BqError::invalid_argument(format!(
                "No snapshot available for {}:{}.{} at {ts}",
                tref.project, tref.dataset, tref.table
            )));
        }
        Ok(())
    }

    pub fn read_rows_as_of(&self, tref: &TableRef, ts: DateTime<Utc>) -> BqResult<Vec<Row>> {
        let storage = self.tables.get(&tref.storage_key()).ok_or_else(|| {
            BqError::not_found(format!(
                "Not found: Table {}:{}.{}",
                tref.project, tref.dataset, tref.table
            ))
        })?;
        storage
            .snapshot_at(ts)
            .map(|snap| snap.to_rows(self.store.as_ref()))
            .ok_or_else(|| {
                BqError::invalid_argument(format!(
                    "No snapshot available for {}:{}.{} at {ts}",
                    tref.project, tref.dataset, tref.table
                ))
            })
    }

    pub fn clone_table_data(
        &mut self,
        src: &TableRef,
        dst: &TableRef,
        as_of: Option<DateTime<Utc>>,
    ) -> BqResult<()> {
        let snap = match as_of {
            Some(ts) => {
                let storage = self.tables.get(&src.storage_key()).ok_or_else(|| {
                    BqError::not_found(format!(
                        "Not found: Table {}:{}.{}",
                        src.project, src.dataset, src.table
                    ))
                })?;
                storage.snapshot_at(ts).ok_or_else(|| {
                    BqError::invalid_argument(format!(
                        "No snapshot available for {}:{}.{} at {ts}",
                        src.project, src.dataset, src.table
                    ))
                })?
            }
            None => self
                .tables
                .get(&src.storage_key())
                .map_or_else(TableSnapshot::default, |s| s.current.clone()),
        };
        let storage_arc = self
            .tables
            .entry(dst.storage_key())
            .or_insert_with(|| Arc::new(TableStorage::new()));
        Arc::make_mut(storage_arc).replace_snapshot(snap);
        self.enforce_global_history_budget();
        self.gc_orphaned_chunks();
        Ok(())
    }

    pub fn drop_table(&mut self, tref: &TableRef) {
        self.tables.remove(&tref.storage_key());
        self.gc_orphaned_chunks();
    }

    pub fn drop_dataset(&mut self, project: &str, dataset: &str) {
        self.tables
            .retain(|(p, d, _), _| !(p == project && d == dataset));
        self.gc_orphaned_chunks();
    }

    #[cfg(feature = "persistence")]
    pub(crate) const fn tables_map(
        &self,
    ) -> &BTreeMap<(String, String, String), Arc<TableStorage>> {
        &self.tables
    }

    #[cfg(feature = "persistence")]
    pub(crate) fn from_entries_with_store(
        entries: Vec<persist::TableEntry>,
        store: Arc<dyn ChunkStore>,
    ) -> Self {
        let tables = entries.into_iter().map(|(k, v)| (k, Arc::new(v))).collect();
        Self {
            tables,
            store,
            gc_token: Arc::new(()),
            pending_gc_evictions: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::table::{history_extra_rows, MAX_HISTORY_EXTRA_ROWS};
    use super::*;

    #[test]
    fn cow_fork_and_time_travel_work_independently() {
        let mut store = StorageEngine::new();
        let tref = TableRef::new("local", "ds", "t");
        store.create_table(&tref);
        store
            .insert_rows(&tref, vec![vec![BqValue::Int64(1)]])
            .unwrap();
        let t1 = Utc::now();

        let mut fork = store.clone();
        fork.insert_rows(&tref, vec![vec![BqValue::Int64(2)]])
            .unwrap();
        fork.drop_table(&tref);
        assert_eq!(store.read_rows(&tref).len(), 1);
        assert_eq!(store.read_rows_as_of(&tref, t1).unwrap().len(), 1);
    }

    #[test]
    fn chunked_appends_and_clones_share_chunk_ids_and_gc_on_drop() {
        let mut store = StorageEngine::with_compressed_memory(DEFAULT_COMPRESSED_CACHE_BYTES);
        let src = TableRef::new("local", "ds", "src");
        let dst = TableRef::new("local", "ds", "dst");
        store.create_table(&src);

        for i in 0..5_i64 {
            store
                .insert_rows(&src, vec![vec![BqValue::Int64(i)]])
                .unwrap();
        }
        let ts = store.tables.get(&src.storage_key()).unwrap();
        assert_eq!(ts.current.len(), 5);
        assert_eq!(ts.current.chunks.len(), 1);

        store.clone_table_data(&src, &dst, None).unwrap();
        {
            let src_ts = store.tables.get(&src.storage_key()).unwrap();
            let dst_ts = store.tables.get(&dst.storage_key()).unwrap();
            assert_eq!(src_ts.current.chunks, dst_ts.current.chunks);
        }
        store
            .insert_rows(&dst, vec![vec![BqValue::Int64(99)]])
            .unwrap();
        assert_eq!(store.read_rows(&src).len(), 5);
        assert_eq!(store.read_rows(&dst).len(), 6);
        assert_eq!(store.chunk_store_stats().chunk_count, 6);

        store.drop_table(&src);
        store.drop_table(&dst);
        assert_eq!(store.chunk_store_stats().chunk_count, 0);
    }

    #[test]
    fn repeated_replaces_evict_old_unshared_history_chunks_under_row_cap() {
        let mut store = StorageEngine::new();
        let tref = TableRef::new("local", "ds", "big_dml");
        store.create_table(&tref);
        for version in 0..10_i64 {
            let batch: Vec<Row> = (0..100_000_i64)
                .map(|i| vec![BqValue::Int64(version * 1_000_000 + i)])
                .collect();
            store.replace_rows(&tref, batch);
        }
        let ts = store.tables.get(&tref.storage_key()).unwrap();
        assert_eq!(ts.current.len(), 100_000);
        assert!(ts.current.chunks.len() > 1);
        assert!(history_extra_rows(&ts.history, &ts.current) <= MAX_HISTORY_EXTRA_ROWS);
        assert_eq!(ts.history[0].snapshot.len(), 0);
        assert_eq!(ts.history.last().unwrap().snapshot.len(), 100_000);
    }
}
