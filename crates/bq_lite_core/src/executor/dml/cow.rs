use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::error::BqResult;
use crate::storage::writer::split_rows_into_chunks;
use crate::storage::{ChunkHandle, ChunkId, ChunkStore, Row, TableSnapshot};

/// Copy-on-write snapshot builder for chunk-level DML (`UPDATE`, `DELETE`, `MERGE`).
///
/// Untouched chunks are retained via their existing [`ChunkHandle`] without re-encoding or
/// writing to disk. Newly written chunks are automatically removed on drop if the statement
/// fails before committing.
pub(super) struct CowSnapshotBuilder {
    store: Arc<dyn ChunkStore>,
    snapshot: TableSnapshot,
    written_ids: Vec<ChunkId>,
    committed: bool,
}

impl CowSnapshotBuilder {
    pub(super) fn new(store: Arc<dyn ChunkStore>) -> Self {
        Self {
            store,
            snapshot: TableSnapshot::default(),
            written_ids: Vec::new(),
            committed: false,
        }
    }

    pub(super) fn keep_handle(&mut self, handle: ChunkHandle) {
        self.snapshot.push_handle(handle);
    }

    pub(super) fn write_chunk_rows(
        &mut self,
        rows: Vec<Row>,
        ingested_at: DateTime<Utc>,
    ) -> BqResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let batches = split_rows_into_chunks(rows, ingested_at);
        if batches.is_empty() {
            return Ok(());
        }
        let handles = self.store.put_chunks(batches)?;
        for h in handles {
            self.written_ids.push(h.id);
            self.snapshot.push_handle(h);
        }
        Ok(())
    }

    pub(super) const fn snapshot(&self) -> &TableSnapshot {
        &self.snapshot
    }

    pub(super) fn finish(mut self) -> TableSnapshot {
        self.committed = true;
        std::mem::take(&mut self.snapshot)
    }
}

impl Drop for CowSnapshotBuilder {
    fn drop(&mut self) {
        if !self.committed && !self.written_ids.is_empty() {
            self.store.remove_chunks(&self.written_ids);
        }
    }
}
