use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::error::BqResult;

use super::chunk_codec::{estimate_chunk_bytes, estimate_row_bytes, MAX_CHUNK_BYTES};
use super::chunk_store::{ChunkHandle, ChunkId, ChunkStore};
use super::writer::split_rows_into_chunks;
use super::{Row, RowChunk};

const MAX_TABLE_HISTORY: usize = 16;
const TAIL_COALESCE_MAX_ROWS: usize = 512;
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
        if rows.is_empty() {
            return Ok(());
        }
        if let Some(remaining) = self.try_coalesce_tail(store, rows, ingested_at)? {
            let batches = split_rows_into_chunks(remaining, ingested_at);
            if batches.is_empty() {
                return Ok(());
            }
            let handles = store.put_chunks(batches)?;
            for h in handles {
                self.push_handle(h);
            }
        }
        Ok(())
    }

    fn try_coalesce_tail(
        &mut self,
        store: &dyn ChunkStore,
        rows: Vec<Row>,
        ingested_at: DateTime<Utc>,
    ) -> BqResult<Option<Vec<Row>>> {
        let Some(last) = self.chunks.last() else {
            return Ok(Some(rows));
        };
        let added = rows.len();
        if last.row_count >= TAIL_COALESCE_MAX_ROWS
            || last.row_count.saturating_add(added) > TAIL_COALESCE_MAX_ROWS
            || last.ingested_at.date_naive() != ingested_at.date_naive()
            || last.ingested_at.hour() != ingested_at.hour()
        {
            return Ok(Some(rows));
        }
        let last_chunk = store.get_chunk(last.id)?;
        let added_bytes = rows
            .iter()
            .fold(0_usize, |acc, r| acc.saturating_add(estimate_row_bytes(r)));
        if estimate_chunk_bytes(&last_chunk).saturating_add(added_bytes) > MAX_CHUNK_BYTES {
            return Ok(Some(rows));
        }
        let mut merged = Vec::with_capacity(last_chunk.rows.len().saturating_add(added));
        merged.extend(last_chunk.rows.iter().cloned());
        merged.extend(rows);
        let mut handles = store.put_chunks(vec![RowChunk {
            rows: merged,
            ingested_at: last_chunk.ingested_at,
        }])?;
        if let Some(new_handle) = handles.pop() {
            let _ = self.chunks.pop();
            self.chunks.push(new_handle);
            self.total_rows = self.total_rows.saturating_add(added);
        }
        Ok(None)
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

    #[must_use]
    pub fn read_row_range(
        &self,
        store: &dyn ChunkStore,
        start: usize,
        limit: usize,
    ) -> (usize, Vec<Row>) {
        let total = self.total_rows;
        if start >= total || limit == 0 {
            return (total, Vec::new());
        }
        let end = start.saturating_add(limit).min(total);
        let mut out = Vec::with_capacity(end.saturating_sub(start));
        let mut offset = 0_usize;
        for handle in &self.chunks {
            let chunk_end = offset.saturating_add(handle.row_count);
            if chunk_end <= start {
                offset = chunk_end;
                continue;
            }
            if offset >= end {
                break;
            }
            if let Ok(chunk) = store.get_chunk(handle.id) {
                let local_start = start.saturating_sub(offset);
                let local_end = end.saturating_sub(offset).min(chunk.rows.len());
                if let Some(slice) = chunk.rows.get(local_start..local_end) {
                    out.extend(slice.iter().cloned());
                }
            }
            offset = chunk_end;
        }
        (total, out)
    }

    #[must_use]
    pub fn read_row_range_for_date(
        &self,
        store: &dyn ChunkStore,
        date: NaiveDate,
        start: usize,
        limit: usize,
    ) -> (usize, Vec<Row>) {
        let mut total = 0_usize;
        for handle in &self.chunks {
            if handle.ingested_at.date_naive() == date {
                total = total.saturating_add(handle.row_count);
            }
        }
        if start >= total || limit == 0 {
            return (total, Vec::new());
        }
        let end = start.saturating_add(limit).min(total);
        let mut out = Vec::with_capacity(end.saturating_sub(start));
        let mut offset = 0_usize;
        for handle in &self.chunks {
            if handle.ingested_at.date_naive() != date {
                continue;
            }
            let chunk_end = offset.saturating_add(handle.row_count);
            if chunk_end <= start {
                offset = chunk_end;
                continue;
            }
            if offset >= end {
                break;
            }
            if let Ok(chunk) = store.get_chunk(handle.id) {
                let local_start = start.saturating_sub(offset);
                let local_end = end.saturating_sub(offset).min(chunk.rows.len());
                if let Some(slice) = chunk.rows.get(local_start..local_end) {
                    out.extend(slice.iter().cloned());
                }
            }
            offset = chunk_end;
        }
        (total, out)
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
    #[serde(skip)]
    extra_rows: usize,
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
            extra_rows: 0,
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
            extra_rows: 0,
        }
    }

    #[cfg(feature = "persistence")]
    #[must_use]
    pub(crate) fn from_parts(current: TableSnapshot, history: Vec<TableVersion>) -> Self {
        let extra_rows = if history.len() > 1 {
            history_extra_rows(&history, &current)
        } else {
            0
        };
        Self {
            current,
            history,
            version: next_table_version(),
            extra_rows,
        }
    }

    #[cfg(feature = "persistence")]
    #[must_use]
    pub(crate) const fn version(&self) -> u64 {
        self.version
    }

    #[must_use]
    pub(super) const fn extra_rows(&self) -> usize {
        self.extra_rows
    }

    pub fn append_at(
        &mut self,
        store: &dyn ChunkStore,
        new_rows: Vec<Row>,
        at: DateTime<Utc>,
    ) -> BqResult<bool> {
        if new_rows.is_empty() {
            return Ok(false);
        }
        self.current.push_rows(store, new_rows, at)?;
        Ok(self.record_version())
    }

    pub fn append_snapshot(&mut self, snap: TableSnapshot) -> bool {
        if snap.is_empty() {
            return false;
        }
        self.current.extend_snapshot(snap);
        self.record_version()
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

    fn record_version(&mut self) -> bool {
        self.version = next_table_version();
        self.history.push(TableVersion {
            timestamp: Utc::now(),
            snapshot: self.current.clone(),
        });
        let mut evicted = false;
        while self.history.len() > MAX_TABLE_HISTORY {
            self.history.remove(1);
            evicted = true;
        }
        let mut extra = history_extra_rows(&self.history, &self.current);
        while self.history.len() > 2 && extra > MAX_HISTORY_EXTRA_ROWS {
            self.history.remove(1);
            evicted = true;
            extra = history_extra_rows(&self.history, &self.current);
        }
        while self.history.len() > 1
            && self.history.first().is_some_and(|v| !v.snapshot.is_empty())
            && extra > MAX_HISTORY_EXTRA_ROWS
        {
            self.history.remove(0);
            evicted = true;
            extra = history_extra_rows(&self.history, &self.current);
        }
        self.extra_rows = extra;
        evicted
    }

    pub(super) fn evict_one_unshared_history(&mut self) -> bool {
        if self.history.len() > 2 {
            self.history.remove(1);
            self.version = next_table_version();
            self.extra_rows = history_extra_rows(&self.history, &self.current);
            return true;
        }
        if self.history.len() == 2 && self.extra_rows > 0 {
            self.history.remove(0);
            self.version = next_table_version();
            self.extra_rows = history_extra_rows(&self.history, &self.current);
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
