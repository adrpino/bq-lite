use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::error::BqResult;

use super::chunk_codec::{estimate_row_bytes, MAX_CHUNK_BYTES, MAX_CHUNK_ROWS};
use super::chunk_store::{ChunkHandle, ChunkStore};
use super::{Row, RowChunk, TableSnapshot};

/// Streaming chunk writer that flushes fixed-size batches directly into a [`ChunkStore`] so
/// large CTAS, `INSERT ... SELECT`, and load jobs never accumulate the full output table in RAM.
#[derive(Debug)]
pub struct TableChunkWriter {
    store: Arc<dyn ChunkStore>,
    ingested_at: DateTime<Utc>,
    buf: Vec<Row>,
    buf_bytes: usize,
    handles: Vec<ChunkHandle>,
    total_rows: usize,
    max_chunk_rows: usize,
    max_chunk_bytes: usize,
}

impl TableChunkWriter {
    #[must_use]
    pub fn new(store: Arc<dyn ChunkStore>, ingested_at: DateTime<Utc>) -> Self {
        Self::with_limits(store, ingested_at, MAX_CHUNK_ROWS, MAX_CHUNK_BYTES)
    }

    #[must_use]
    pub fn with_limits(
        store: Arc<dyn ChunkStore>,
        ingested_at: DateTime<Utc>,
        max_chunk_rows: usize,
        max_chunk_bytes: usize,
    ) -> Self {
        Self {
            store,
            ingested_at,
            buf: Vec::new(),
            buf_bytes: 0,
            handles: Vec::new(),
            total_rows: 0,
            max_chunk_rows: max_chunk_rows.max(1),
            max_chunk_bytes: max_chunk_bytes.max(1),
        }
    }

    pub fn push_row(&mut self, row: Row) -> BqResult<()> {
        let est = estimate_row_bytes(&row);
        self.buf.push(row);
        self.buf_bytes = self.buf_bytes.saturating_add(est);
        self.total_rows = self.total_rows.saturating_add(1);
        if self.buf.len() >= self.max_chunk_rows || self.buf_bytes >= self.max_chunk_bytes {
            self.flush_buf()?;
        }
        Ok(())
    }

    #[must_use]
    pub const fn row_count(&self) -> usize {
        self.total_rows
    }

    #[must_use]
    pub fn flushed_chunk_count(&self) -> usize {
        self.handles.len()
    }

    fn flush_buf(&mut self) -> BqResult<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let rows = std::mem::take(&mut self.buf);
        self.buf_bytes = 0;
        let handle = self.store.put_chunk(RowChunk {
            rows,
            ingested_at: self.ingested_at,
        })?;
        self.handles.push(handle);
        Ok(())
    }

    pub fn finish(mut self) -> BqResult<TableSnapshot> {
        self.flush_buf()?;
        Ok(TableSnapshot {
            chunks: self.handles,
            total_rows: self.total_rows,
        })
    }

    /// If no chunks have been flushed to the [`ChunkStore`] yet, returns the buffered rows
    /// directly without encoding or spilling (ideal for small CTEs).
    pub fn try_into_in_memory(self) -> Result<Vec<Row>, Self> {
        if self.handles.is_empty() {
            Ok(self.buf)
        } else {
            Err(self)
        }
    }
}

/// Splits a batch of rows into bounded [`RowChunk`]s respecting both row-count and byte caps.
pub(crate) fn split_rows_into_chunks(rows: Vec<Row>, ingested_at: DateTime<Utc>) -> Vec<RowChunk> {
    if rows.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut cur_bytes = 0_usize;
    for row in rows {
        let est = estimate_row_bytes(&row);
        if !cur.is_empty()
            && (cur.len() >= MAX_CHUNK_ROWS || cur_bytes.saturating_add(est) > MAX_CHUNK_BYTES)
        {
            out.push(RowChunk {
                rows: std::mem::take(&mut cur),
                ingested_at,
            });
            cur_bytes = 0;
        }
        cur.push(row);
        cur_bytes = cur_bytes.saturating_add(est);
    }
    if !cur.is_empty() {
        out.push(RowChunk {
            rows: cur,
            ingested_at,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::storage::chunk_store::MemoryCompressedStore;
    use crate::types::BqValue;

    use super::*;

    #[test]
    fn table_chunk_writer_flushes_incrementally_and_preserves_all_rows() {
        let store: Arc<dyn ChunkStore> = Arc::new(MemoryCompressedStore::new(64 * 1024));
        let mut writer =
            TableChunkWriter::with_limits(Arc::clone(&store), Utc::now(), 10, 1024 * 1024);
        for i in 0..35_i64 {
            writer
                .push_row(vec![BqValue::Int64(i), BqValue::String(format!("row_{i}"))])
                .unwrap();
        }
        assert_eq!(writer.row_count(), 35);
        assert_eq!(writer.flushed_chunk_count(), 3);
        let snap = writer.finish().unwrap();
        assert_eq!(snap.len(), 35);
        assert_eq!(snap.chunks.len(), 4);
        assert_eq!(store.stats().chunk_count, 4);

        let mut read_back = Vec::new();
        for handle in &snap.chunks {
            let chunk = store.get_chunk(handle.id).unwrap();
            read_back.extend(chunk.rows.iter().cloned());
        }
        assert_eq!(read_back.len(), 35);
        assert_eq!(read_back[0][0], BqValue::Int64(0));
        assert_eq!(read_back[34][0], BqValue::Int64(34));
    }
}
