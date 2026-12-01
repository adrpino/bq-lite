use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::error::{BqError, BqResult};

use super::chunk_codec::{decode_chunk, encode_chunk, estimate_chunk_bytes};
use super::RowChunk;

/// Default decoded-chunk LRU cache size for [`MemoryCompressedStore`] (32 MiB).
pub const DEFAULT_COMPRESSED_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// Default decoded-chunk LRU cache size for `RedbSpillStore` (64 MiB).
pub const DEFAULT_DISK_CACHE_BYTES: usize = 64 * 1024 * 1024;

static NEXT_CHUNK_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_chunk_id() -> ChunkId {
    ChunkId(NEXT_CHUNK_ID.fetch_add(1, Ordering::Relaxed))
}

pub(crate) fn advance_chunk_id_past(max_seen: u64) {
    let target = max_seen.saturating_add(1);
    let _ = NEXT_CHUNK_ID.fetch_max(target, Ordering::Relaxed);
}

/// Unique identifier for an immutable [`RowChunk`] stored inside a [`ChunkStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ChunkId(pub u64);

/// Compact metadata handle stored inside [`super::TableSnapshot`] instead of inline row buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkHandle {
    pub id: ChunkId,
    pub row_count: usize,
    pub ingested_at: DateTime<Utc>,
}

/// Runtime memory and storage statistics reported by a [`ChunkStore`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChunkStoreStats {
    pub chunk_count: usize,
    pub compressed_bytes: usize,
    pub cached_decoded_bytes: usize,
    pub disk_backed: bool,
}

/// Pluggable storage backend for immutable [`RowChunk`] batches.
pub trait ChunkStore: Send + Sync + fmt::Debug {
    fn put_chunk(&self, chunk: RowChunk) -> BqResult<ChunkHandle>;

    fn put_chunks(&self, chunks: Vec<RowChunk>) -> BqResult<Vec<ChunkHandle>> {
        let mut out = Vec::with_capacity(chunks.len());
        for ch in chunks {
            out.push(self.put_chunk(ch)?);
        }
        Ok(out)
    }

    fn get_chunk(&self, id: ChunkId) -> BqResult<Arc<RowChunk>>;

    fn get_encoded(&self, id: ChunkId) -> BqResult<Vec<u8>> {
        let chunk = self.get_chunk(id)?;
        encode_chunk(&chunk)
    }

    fn put_encoded(
        &self,
        id: ChunkId,
        row_count: usize,
        ingested_at: DateTime<Utc>,
        bytes: Vec<u8>,
    ) -> BqResult<ChunkHandle> {
        let chunk = decode_chunk(&bytes)?;
        let handle = self.put_chunk(chunk)?;
        let _ = (id, row_count, ingested_at);
        Ok(handle)
    }

    fn retain_chunks(&self, live: &HashSet<ChunkId>);

    fn remove_chunks(&self, ids: &[ChunkId]);

    fn stats(&self) -> ChunkStoreStats;

    /// Returns `true` when this store persists chunks directly into the `redb::Database` at `db_ptr`.
    fn shares_db_with(&self, _db_ptr: usize) -> bool {
        false
    }
}

/// Bounded FIFO/LRU cache of decoded [`Arc<RowChunk>`] batches.
#[derive(Debug)]
struct DecodedChunkCache {
    max_bytes: usize,
    cur_bytes: usize,
    entries: HashMap<ChunkId, (Arc<RowChunk>, usize)>,
    order: VecDeque<ChunkId>,
}

impl DecodedChunkCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            cur_bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, id: ChunkId) -> Option<Arc<RowChunk>> {
        let arc = self.entries.get(&id).map(|(c, _)| Arc::clone(c))?;
        if self.order.back().copied() != Some(id) {
            if let Some(pos) = self.order.iter().position(|&k| k == id) {
                self.order.remove(pos);
            }
            self.order.push_back(id);
        }
        Some(arc)
    }

    fn insert(&mut self, id: ChunkId, chunk: Arc<RowChunk>) {
        if self.max_bytes == 0 {
            return;
        }
        let est = estimate_chunk_bytes(&chunk);
        if est > self.max_bytes {
            return;
        }
        if let Some((_, old_est)) = self.entries.remove(&id) {
            self.cur_bytes = self.cur_bytes.saturating_sub(old_est);
            if let Some(pos) = self.order.iter().position(|&k| k == id) {
                self.order.remove(pos);
            }
        }
        while self.cur_bytes.saturating_add(est) > self.max_bytes {
            let Some(victim) = self.order.pop_front() else {
                break;
            };
            if let Some((_, v_est)) = self.entries.remove(&victim) {
                self.cur_bytes = self.cur_bytes.saturating_sub(v_est);
            }
        }
        self.entries.insert(id, (chunk, est));
        self.order.push_back(id);
        self.cur_bytes = self.cur_bytes.saturating_add(est);
    }

    fn retain(&mut self, live: &HashSet<ChunkId>) {
        self.entries.retain(|id, (_, est)| {
            let keep = live.contains(id);
            if !keep {
                self.cur_bytes = self.cur_bytes.saturating_sub(*est);
            }
            keep
        });
        self.order.retain(|id| live.contains(id));
    }

    fn remove_ids(&mut self, ids: &[ChunkId]) {
        if ids.is_empty() {
            return;
        }
        let mut removed_any = false;
        for id in ids {
            if let Some((_, est)) = self.entries.remove(id) {
                self.cur_bytes = self.cur_bytes.saturating_sub(est);
                removed_any = true;
            }
        }
        if removed_any {
            self.order.retain(|id| self.entries.contains_key(id));
        }
    }
}

/// Uncompressed in-memory [`ChunkStore`] keeping `Arc<RowChunk>` directly in RAM.
#[derive(Debug, Default)]
pub struct MemoryRawStore {
    chunks: RwLock<HashMap<ChunkId, Arc<RowChunk>>>,
}

impl MemoryRawStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl ChunkStore for MemoryRawStore {
    fn put_chunk(&self, chunk: RowChunk) -> BqResult<ChunkHandle> {
        let id = next_chunk_id();
        let handle = ChunkHandle {
            id,
            row_count: chunk.rows.len(),
            ingested_at: chunk.ingested_at,
        };
        self.chunks.write().insert(id, Arc::new(chunk));
        Ok(handle)
    }

    fn get_chunk(&self, id: ChunkId) -> BqResult<Arc<RowChunk>> {
        self.chunks
            .read()
            .get(&id)
            .cloned()
            .ok_or_else(|| BqError::internal(format!("Missing chunk {}", id.0)))
    }

    fn retain_chunks(&self, live: &HashSet<ChunkId>) {
        self.chunks.write().retain(|id, _| live.contains(id));
    }

    fn remove_chunks(&self, ids: &[ChunkId]) {
        if ids.is_empty() {
            return;
        }
        let mut guard = self.chunks.write();
        for id in ids {
            guard.remove(id);
        }
    }

    fn stats(&self) -> ChunkStoreStats {
        let guard = self.chunks.read();
        let cached_decoded_bytes = guard.values().fold(0_usize, |acc, c| {
            acc.saturating_add(estimate_chunk_bytes(c))
        });
        ChunkStoreStats {
            chunk_count: guard.len(),
            compressed_bytes: 0,
            cached_decoded_bytes,
            disk_backed: false,
        }
    }
}

/// Snappy-compressed in-memory [`ChunkStore`] with a bounded decoded-chunk LRU cache.
#[derive(Debug)]
pub struct MemoryCompressedStore {
    blobs: RwLock<HashMap<ChunkId, Arc<[u8]>>>,
    cache: Mutex<DecodedChunkCache>,
}

impl MemoryCompressedStore {
    #[must_use]
    pub fn new(cache_max_bytes: usize) -> Self {
        Self {
            blobs: RwLock::new(HashMap::new()),
            cache: Mutex::new(DecodedChunkCache::new(cache_max_bytes)),
        }
    }
}

impl Default for MemoryCompressedStore {
    fn default() -> Self {
        Self::new(DEFAULT_COMPRESSED_CACHE_BYTES)
    }
}

impl ChunkStore for MemoryCompressedStore {
    fn put_chunk(&self, chunk: RowChunk) -> BqResult<ChunkHandle> {
        let id = next_chunk_id();
        let handle = ChunkHandle {
            id,
            row_count: chunk.rows.len(),
            ingested_at: chunk.ingested_at,
        };
        let compressed: Arc<[u8]> = encode_chunk(&chunk)?.into();
        self.blobs.write().insert(id, compressed);
        let est = estimate_chunk_bytes(&chunk);
        let mut cache = self.cache.lock();
        if cache.cur_bytes.saturating_add(est) <= cache.max_bytes {
            cache.insert(id, Arc::new(chunk));
        }
        drop(cache);
        Ok(handle)
    }

    fn get_chunk(&self, id: ChunkId) -> BqResult<Arc<RowChunk>> {
        let cached = self.cache.lock().get(id);
        if let Some(hit) = cached {
            return Ok(hit);
        }
        let blob = self
            .blobs
            .read()
            .get(&id)
            .cloned()
            .ok_or_else(|| BqError::internal(format!("Missing compressed chunk {}", id.0)))?;
        let decoded = Arc::new(decode_chunk(&blob)?);
        self.cache.lock().insert(id, Arc::clone(&decoded));
        Ok(decoded)
    }

    fn get_encoded(&self, id: ChunkId) -> BqResult<Vec<u8>> {
        self.blobs
            .read()
            .get(&id)
            .map(|b| b.to_vec())
            .ok_or_else(|| BqError::internal(format!("Missing compressed chunk {}", id.0)))
    }

    fn put_encoded(
        &self,
        id: ChunkId,
        row_count: usize,
        ingested_at: DateTime<Utc>,
        bytes: Vec<u8>,
    ) -> BqResult<ChunkHandle> {
        advance_chunk_id_past(id.0);
        self.blobs.write().insert(id, bytes.into());
        Ok(ChunkHandle {
            id,
            row_count,
            ingested_at,
        })
    }

    fn retain_chunks(&self, live: &HashSet<ChunkId>) {
        self.blobs.write().retain(|id, _| live.contains(id));
        self.cache.lock().retain(live);
    }

    fn remove_chunks(&self, ids: &[ChunkId]) {
        if ids.is_empty() {
            return;
        }
        let mut blobs = self.blobs.write();
        for id in ids {
            blobs.remove(id);
        }
        drop(blobs);
        self.cache.lock().remove_ids(ids);
    }

    fn stats(&self) -> ChunkStoreStats {
        let (chunk_count, compressed_bytes) = {
            let guard = self.blobs.read();
            let bytes = guard
                .values()
                .fold(0_usize, |acc, b| acc.saturating_add(b.len()));
            (guard.len(), bytes)
        };
        let cached_decoded_bytes = self.cache.lock().cur_bytes;
        ChunkStoreStats {
            chunk_count,
            compressed_bytes,
            cached_decoded_bytes,
            disk_backed: false,
        }
    }
}

#[cfg(feature = "persistence")]
pub(crate) const CHUNKS_V3_TABLE: redb::TableDefinition<'_, u64, &[u8]> =
    redb::TableDefinition::new("bq_lite_chunks_v3");

/// Disk-backed [`ChunkStore`] persisting compressed chunks in `redb` with a bounded RAM LRU cache.
#[cfg(feature = "persistence")]
#[derive(Debug)]
pub struct RedbSpillStore {
    db: Arc<redb::Database>,
    cache: Mutex<DecodedChunkCache>,
}

#[cfg(feature = "persistence")]
impl RedbSpillStore {
    #[must_use]
    pub fn new(db: Arc<redb::Database>, cache_max_bytes: usize) -> Self {
        Self {
            db,
            cache: Mutex::new(DecodedChunkCache::new(cache_max_bytes)),
        }
    }
}

#[cfg(feature = "persistence")]
impl ChunkStore for RedbSpillStore {
    fn put_chunk(&self, chunk: RowChunk) -> BqResult<ChunkHandle> {
        let mut handles = self.put_chunks(vec![chunk])?;
        handles.pop().ok_or_else(|| {
            BqError::internal("Empty batch returned from RedbSpillStore::put_chunks")
        })
    }

    fn put_chunks(&self, chunks: Vec<RowChunk>) -> BqResult<Vec<ChunkHandle>> {
        if chunks.is_empty() {
            return Ok(Vec::new());
        }
        let mut encoded_batch: Vec<(ChunkHandle, Vec<u8>)> = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let id = next_chunk_id();
            let handle = ChunkHandle {
                id,
                row_count: chunk.rows.len(),
                ingested_at: chunk.ingested_at,
            };
            let bytes = encode_chunk(&chunk)?;
            encoded_batch.push((handle, bytes));
        }
        let write_txn = self
            .db
            .begin_write()
            .map_err(|e| BqError::internal(format!("redb chunk write txn failed: {e}")))?;
        {
            let mut tbl = write_txn
                .open_table(CHUNKS_V3_TABLE)
                .map_err(|e| BqError::internal(format!("redb open chunks table failed: {e}")))?;
            for (handle, bytes) in &encoded_batch {
                tbl.insert(handle.id.0, bytes.as_slice())
                    .map_err(|e| BqError::internal(format!("redb chunk insert failed: {e}")))?;
            }
        }
        write_txn
            .commit()
            .map_err(|e| BqError::internal(format!("redb chunk commit failed: {e}")))?;
        Ok(encoded_batch.into_iter().map(|(h, _)| h).collect())
    }

    fn get_chunk(&self, id: ChunkId) -> BqResult<Arc<RowChunk>> {
        let cached = self.cache.lock().get(id);
        if let Some(hit) = cached {
            return Ok(hit);
        }
        let bytes = self.get_encoded(id)?;
        let decoded = Arc::new(decode_chunk(&bytes)?);
        self.cache.lock().insert(id, Arc::clone(&decoded));
        Ok(decoded)
    }

    fn get_encoded(&self, id: ChunkId) -> BqResult<Vec<u8>> {
        let read_txn = self
            .db
            .begin_read()
            .map_err(|e| BqError::internal(format!("redb chunk read txn failed: {e}")))?;
        let tbl = read_txn
            .open_table(CHUNKS_V3_TABLE)
            .map_err(|e| BqError::internal(format!("redb open chunks table failed: {e}")))?;
        let guard = tbl
            .get(id.0)
            .map_err(|e| BqError::internal(format!("redb chunk get failed: {e}")))?
            .ok_or_else(|| BqError::internal(format!("Missing redb chunk {}", id.0)))?;
        Ok(guard.value().to_vec())
    }

    fn put_encoded(
        &self,
        id: ChunkId,
        row_count: usize,
        ingested_at: DateTime<Utc>,
        bytes: Vec<u8>,
    ) -> BqResult<ChunkHandle> {
        advance_chunk_id_past(id.0);
        let write_txn = self
            .db
            .begin_write()
            .map_err(|e| BqError::internal(format!("redb chunk write txn failed: {e}")))?;
        {
            let mut tbl = write_txn
                .open_table(CHUNKS_V3_TABLE)
                .map_err(|e| BqError::internal(format!("redb open chunks table failed: {e}")))?;
            tbl.insert(id.0, bytes.as_slice())
                .map_err(|e| BqError::internal(format!("redb chunk insert failed: {e}")))?;
        }
        write_txn
            .commit()
            .map_err(|e| BqError::internal(format!("redb chunk commit failed: {e}")))?;
        Ok(ChunkHandle {
            id,
            row_count,
            ingested_at,
        })
    }

    fn retain_chunks(&self, live: &HashSet<ChunkId>) {
        self.cache.lock().retain(live);
        let Ok(write_txn) = self.db.begin_write() else {
            return;
        };
        let mut stale: Vec<u64> = Vec::new();
        {
            let Ok(tbl) = write_txn.open_table(CHUNKS_V3_TABLE) else {
                return;
            };
            if let Ok(iter) = redb::ReadableTable::iter(&tbl) {
                for item in iter.flatten() {
                    let cid = item.0.value();
                    if !live.contains(&ChunkId(cid)) {
                        stale.push(cid);
                    }
                }
            }
        }
        if stale.is_empty() {
            return;
        }
        {
            let Ok(mut tbl) = write_txn.open_table(CHUNKS_V3_TABLE) else {
                return;
            };
            for cid in stale {
                let _ = tbl.remove(cid);
            }
        }
        let _ = write_txn.commit();
    }

    fn remove_chunks(&self, ids: &[ChunkId]) {
        if ids.is_empty() {
            return;
        }
        self.cache.lock().remove_ids(ids);
        let Ok(write_txn) = self.db.begin_write() else {
            return;
        };
        {
            let Ok(mut tbl) = write_txn.open_table(CHUNKS_V3_TABLE) else {
                return;
            };
            for id in ids {
                let _ = tbl.remove(id.0);
            }
        }
        let _ = write_txn.commit();
    }

    fn stats(&self) -> ChunkStoreStats {
        let (chunk_count, compressed_bytes) = self.db.begin_read().ok().map_or((0, 0), |tx| {
            tx.open_table(CHUNKS_V3_TABLE).ok().map_or((0, 0), |tbl| {
                redb::ReadableTable::iter(&tbl).ok().map_or((0, 0), |it| {
                    let mut cnt = 0_usize;
                    let mut bytes = 0_usize;
                    for item in it.flatten() {
                        cnt = cnt.saturating_add(1);
                        bytes = bytes.saturating_add(item.1.value().len());
                    }
                    (cnt, bytes)
                })
            })
        });
        let cached_decoded_bytes = self.cache.lock().cur_bytes;
        ChunkStoreStats {
            chunk_count,
            compressed_bytes,
            cached_decoded_bytes,
            disk_backed: true,
        }
    }

    fn shares_db_with(&self, db_ptr: usize) -> bool {
        Arc::as_ptr(&self.db) as usize == db_ptr
    }
}

#[cfg(test)]
mod tests {
    use crate::types::BqValue;

    use super::*;

    fn sample_chunk(base: i64, count: i64) -> RowChunk {
        RowChunk {
            rows: (base..base + count)
                .map(|i| vec![BqValue::Int64(i), BqValue::String("x".repeat(128))])
                .collect(),
            ingested_at: Utc::now(),
        }
    }

    #[test]
    fn memory_compressed_store_enforces_cache_budget_and_gc() {
        let store = MemoryCompressedStore::new(4 * 1024);
        let h1 = store.put_chunk(sample_chunk(0, 64)).unwrap();
        let h2 = store.put_chunk(sample_chunk(100, 64)).unwrap();
        let st = store.stats();
        assert_eq!(st.chunk_count, 2);
        assert!(st.compressed_bytes > 0);
        assert!(st.cached_decoded_bytes <= 4 * 1024);

        let c1 = store.get_chunk(h1.id).unwrap();
        assert_eq!(c1.rows.len(), 64);
        assert_eq!(c1.rows[0][0], BqValue::Int64(0));

        let mut live = HashSet::new();
        live.insert(h2.id);
        store.retain_chunks(&live);
        assert_eq!(store.stats().chunk_count, 1);
        assert!(store.get_chunk(h1.id).is_err());
        assert_eq!(store.get_chunk(h2.id).unwrap().rows.len(), 64);
    }

    #[cfg(feature = "persistence")]
    #[test]
    fn redb_spill_store_roundtrips_and_evicts_cache_and_gc() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            redb::Database::builder()
                .set_cache_size(1024 * 1024)
                .create(dir.path().join("spill.redb"))
                .unwrap(),
        );
        let store = RedbSpillStore::new(Arc::clone(&db), 2 * 1024);
        let handles = store
            .put_chunks(vec![sample_chunk(0, 50), sample_chunk(50, 50)])
            .unwrap();
        assert_eq!(handles.len(), 2);
        let st = store.stats();
        assert!(st.disk_backed);
        assert_eq!(st.chunk_count, 2);
        assert_eq!(st.cached_decoded_bytes, 0);

        let c0 = store.get_chunk(handles[0].id).unwrap();
        assert_eq!(c0.rows.len(), 50);
        assert!(store.stats().cached_decoded_bytes <= 2 * 1024);

        let mut live = HashSet::new();
        live.insert(handles[1].id);
        store.retain_chunks(&live);
        assert_eq!(store.stats().chunk_count, 1);
        assert!(store.get_chunk(handles[0].id).is_err());
        assert_eq!(store.get_chunk(handles[1].id).unwrap().rows.len(), 50);
    }
}
