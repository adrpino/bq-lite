use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;

use crate::error::BqResult;

use super::chunk_store::{ChunkHandle, ChunkId, ChunkStore, ChunkStoreStats};
use super::writer::TableChunkWriter;
use super::RowChunk;

/// Query-scoped temporary [`ChunkStore`] wrapper that tracks every chunk written through it and
/// removes them automatically from the backing store on [`Drop`].
#[derive(Debug)]
pub struct TempChunkArena {
    backing: Arc<dyn ChunkStore>,
    owned_ids: Mutex<Vec<ChunkId>>,
    _gc_token: Option<Arc<()>>,
}

impl TempChunkArena {
    #[must_use]
    pub fn new(backing: Arc<dyn ChunkStore>) -> Arc<Self> {
        Arc::new(Self {
            backing,
            owned_ids: Mutex::new(Vec::new()),
            _gc_token: None,
        })
    }

    #[must_use]
    pub(crate) fn with_gc_token(backing: Arc<dyn ChunkStore>, gc_token: Arc<()>) -> Arc<Self> {
        Arc::new(Self {
            backing,
            owned_ids: Mutex::new(Vec::new()),
            _gc_token: Some(gc_token),
        })
    }

    /// Creates a [`TableChunkWriter`] whose flushed chunks are owned by this arena.
    #[must_use]
    pub fn begin_writer(self: &Arc<Self>, ingested_at: DateTime<Utc>) -> TableChunkWriter {
        let store: Arc<dyn ChunkStore> = Arc::clone(self) as Arc<dyn ChunkStore>;
        TableChunkWriter::new(store, ingested_at)
    }

    #[must_use]
    pub fn owned_chunk_count(&self) -> usize {
        self.owned_ids.lock().len()
    }
}

impl ChunkStore for TempChunkArena {
    fn put_chunk(&self, chunk: RowChunk) -> BqResult<ChunkHandle> {
        let handle = self.backing.put_chunk(chunk)?;
        self.owned_ids.lock().push(handle.id);
        Ok(handle)
    }

    fn put_chunks(&self, chunks: Vec<RowChunk>) -> BqResult<Vec<ChunkHandle>> {
        let handles = self.backing.put_chunks(chunks)?;
        let mut owned = self.owned_ids.lock();
        for h in &handles {
            owned.push(h.id);
        }
        drop(owned);
        Ok(handles)
    }

    fn get_chunk(&self, id: ChunkId) -> BqResult<Arc<RowChunk>> {
        self.backing.get_chunk(id)
    }

    fn get_encoded(&self, id: ChunkId) -> BqResult<Vec<u8>> {
        self.backing.get_encoded(id)
    }

    fn put_encoded(
        &self,
        id: ChunkId,
        row_count: usize,
        ingested_at: DateTime<Utc>,
        bytes: Vec<u8>,
    ) -> BqResult<ChunkHandle> {
        let handle = self
            .backing
            .put_encoded(id, row_count, ingested_at, bytes)?;
        self.owned_ids.lock().push(handle.id);
        Ok(handle)
    }

    fn retain_chunks(&self, _live: &HashSet<ChunkId>) {}

    fn remove_chunks(&self, ids: &[ChunkId]) {
        self.backing.remove_chunks(ids);
        self.owned_ids.lock().retain(|id| !ids.contains(id));
    }

    fn stats(&self) -> ChunkStoreStats {
        self.backing.stats()
    }
}

impl Drop for TempChunkArena {
    fn drop(&mut self) {
        let ids = std::mem::take(self.owned_ids.get_mut());
        if !ids.is_empty() {
            self.backing.remove_chunks(&ids);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::storage::chunk_store::MemoryCompressedStore;
    use crate::types::BqValue;

    use super::*;

    #[test]
    fn temp_chunk_arena_removes_all_written_chunks_on_drop() {
        let backing: Arc<dyn ChunkStore> = Arc::new(MemoryCompressedStore::new(64 * 1024));
        let perm_handle = backing
            .put_chunk(RowChunk {
                rows: vec![vec![BqValue::Int64(999)]],
                ingested_at: Utc::now(),
            })
            .unwrap();
        assert_eq!(backing.stats().chunk_count, 1);

        {
            let arena = TempChunkArena::new(Arc::clone(&backing));
            let mut writer = arena.begin_writer(Utc::now());
            for i in 0..20_i64 {
                writer.push_row(vec![BqValue::Int64(i)]).unwrap();
            }
            let snap = writer.finish().unwrap();
            assert_eq!(snap.len(), 20);
            assert_eq!(arena.owned_chunk_count(), 1);
            assert_eq!(backing.stats().chunk_count, 2);
            let read = arena.get_chunk(snap.chunks[0].id).unwrap();
            assert_eq!(read.rows.len(), 20);
        }

        // Permanent chunk stays intact while temp chunk is cleaned up automatically.
        assert_eq!(backing.stats().chunk_count, 1);
        assert_eq!(
            backing.get_chunk(perm_handle.id).unwrap().rows[0][0],
            BqValue::Int64(999)
        );
    }
}
