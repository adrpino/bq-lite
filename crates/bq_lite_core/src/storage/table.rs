use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::BqResult;

use super::chunk_store::{ChunkHandle, ChunkId, ChunkStore};
use super::writer::split_rows_into_chunks;
use super::{Row, RowChunk};

const MAX_TABLE_HISTORY: usize = 16;
pub(super) const MAX_HISTORY_EXTRA_ROWS: usize = 50_000;

static NEXT_TABLE_VERSION: AtomicU64 = AtomicU64::new(1);

fn next_table_version() -> u64 {
    NEXT_TABLE_VERSION.fetch_add(1, Ordering::Relaxed)
}

/// Chunked table snapshot referencing immutable chunks in a [`ChunkStore`] via compact handles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSnapshot {
    pub chunks: Vec<ChunkHandle>,
    pub total_rows: usize,
}

impl TableSnapshot {
    #[must_use]
    pub const fn len(&self) -> usize {
        self.total_rows
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.total_rows == 0
    }

    pub fn push_handle(&mut self, handle: ChunkHandle) {
        if handle.row_count == 0 {
            return;
        }
        self.total_rows = self.total_rows.saturating_add(handle.row_count);
        self.chunks.push(handle);
    }

    pub fn extend_snapshot(&mut self, other: Self) {
        self.total_rows = self.total_rows.saturating_add(other.total_rows);
        self.chunks.extend(other.chunks);
    }

    pub fn push_rows(
        &mut self,
        store: &dyn ChunkStore,
        rows: Vec<Row>,
        ingested_at: DateTime<Utc>,
    ) -> BqResult<()> {
        let batches = split_rows_into_chunks(rows, ingested_at);
        if batches.is_empty() {
            return Ok(());
        }
        let handles = store.put_chunks(batches)?;
        for h in handles {
            self.push_handle(h);
        }
        Ok(())
    }

    #[must_use]
    pub fn scan_chunks<'a>(&'a self, store: &'a dyn ChunkStore) -> TableChunkIter<'a> {
        TableChunkIter {
            store: Some(store),
            handles: &self.chunks,
            idx: 0,
        }
    }

    #[must_use]
    pub fn to_rows(&self, store: &dyn ChunkStore) -> Vec<Row> {
        let mut out = Vec::with_capacity(self.total_rows);
        for chunk in self.scan_chunks(store).flatten() {
            out.extend(chunk.rows.iter().cloned());
        }
        out
    }
}

/// Streaming chunk iterator yielding one [`Arc<RowChunk>`] at a time from a [`ChunkStore`].
#[derive(Debug, Clone)]
pub struct TableChunkIter<'a> {
    store: Option<&'a dyn ChunkStore>,
    handles: &'a [ChunkHandle],
    idx: usize,
}

impl TableChunkIter<'_> {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            store: None,
            handles: &[],
            idx: 0,
        }
    }
}

impl Iterator for TableChunkIter<'_> {
    type Item = BqResult<Arc<RowChunk>>;

    fn next(&mut self) -> Option<Self::Item> {
        let store = self.store?;
        let handle = self.handles.get(self.idx)?;
        self.idx += 1;
        Some(store.get_chunk(handle.id))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableVersion {
    pub timestamp: DateTime<Utc>,
    pub snapshot: TableSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableStorage {
    pub current: TableSnapshot,
    pub history: Vec<TableVersion>,
    #[serde(skip, default = "next_table_version")]
    version: u64,
}

impl PartialEq for TableStorage {
    fn eq(&self, other: &Self) -> bool {
        self.current == other.current && self.history == other.history
    }
}

impl Default for TableStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl TableStorage {
    #[must_use]
    pub fn new() -> Self {
        let snap = TableSnapshot::default();
        Self {
            current: snap.clone(),
            history: vec![TableVersion {
                timestamp: Utc::now(),
                snapshot: snap,
            }],
            version: next_table_version(),
        }
    }

    #[must_use]
    pub fn with_snapshot(snap: TableSnapshot) -> Self {
        let now = Utc::now();
        Self {
            current: snap.clone(),
            history: vec![TableVersion {
                timestamp: now,
                snapshot: snap,
            }],
            version: next_table_version(),
        }
    }

    #[cfg(feature = "persistence")]
    #[must_use]
    pub(crate) fn from_parts(current: TableSnapshot, history: Vec<TableVersion>) -> Self {
        Self {
            current,
            history,
            version: next_table_version(),
        }
    }

    #[cfg(feature = "persistence")]
    #[must_use]
    pub(crate) const fn version(&self) -> u64 {
        self.version
    }

    pub fn append_at(
        &mut self,
        store: &dyn ChunkStore,
        new_rows: Vec<Row>,
        at: DateTime<Utc>,
    ) -> BqResult<()> {
        if new_rows.is_empty() {
            return Ok(());
        }
        self.current.push_rows(store, new_rows, at)?;
        self.record_version();
        Ok(())
    }

    pub fn append_snapshot(&mut self, snap: TableSnapshot) {
        if snap.is_empty() {
            return;
        }
        self.current.extend_snapshot(snap);
        self.record_version();
    }

    pub fn replace(&mut self, store: &dyn ChunkStore, rows: Vec<Row>) -> BqResult<()> {
        let mut snap = TableSnapshot::default();
        snap.push_rows(store, rows, Utc::now())?;
        self.current = snap;
        self.record_version();
        Ok(())
    }

    pub fn replace_snapshot(&mut self, snapshot: TableSnapshot) {
        self.current = snapshot;
        self.record_version();
    }

    #[must_use]
    pub fn snapshot_at(&self, ts: DateTime<Utc>) -> Option<TableSnapshot> {
        self.history
            .iter()
            .rev()
            .find(|v| v.timestamp <= ts)
            .map(|v| v.snapshot.clone())
    }

    fn record_version(&mut self) {
        self.version = next_table_version();
        self.history.push(TableVersion {
            timestamp: Utc::now(),
            snapshot: self.current.clone(),
        });
        while self.history.len() > MAX_TABLE_HISTORY {
            self.history.remove(1);
        }
        while self.history.len() > 2
            && history_extra_rows(&self.history, &self.current) > MAX_HISTORY_EXTRA_ROWS
        {
            self.history.remove(1);
        }
        while self.history.len() > 1
            && self.history.first().is_some_and(|v| !v.snapshot.is_empty())
            && history_extra_rows(&self.history, &self.current) > MAX_HISTORY_EXTRA_ROWS
        {
            self.history.remove(0);
        }
    }

    pub(super) fn evict_one_unshared_history(&mut self) -> bool {
        if self.history.len() > 2 {
            self.history.remove(1);
            self.version = next_table_version();
            return true;
        }
        if self.history.len() == 2 && history_extra_rows(&self.history, &self.current) > 0 {
            self.history.remove(0);
            self.version = next_table_version();
            return true;
        }
        false
    }
}

pub(super) fn history_extra_rows(history: &[TableVersion], current: &TableSnapshot) -> usize {
    let mut seen: HashSet<ChunkId> = current.chunks.iter().map(|h| h.id).collect();
    let mut extra = 0_usize;
    for ver in history {
        for handle in &ver.snapshot.chunks {
            if seen.insert(handle.id) {
                extra = extra.saturating_add(handle.row_count);
            }
        }
    }
    extra
}
