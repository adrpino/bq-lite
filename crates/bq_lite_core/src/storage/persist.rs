use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::catalog::Catalog;
use crate::error::{BqError, BqResult};
use crate::storage::chunk_store::{
    advance_chunk_id_past, ChunkHandle, ChunkId, ChunkStore, MemoryCompressedStore, RedbSpillStore,
    CHUNKS_V3_TABLE, DEFAULT_COMPRESSED_CACHE_BYTES, DEFAULT_DISK_CACHE_BYTES,
};
use crate::storage::persist_jobs;
use crate::storage::{Row, RowChunk, StorageEngine, TableSnapshot, TableStorage, TableVersion};

const SNAPSHOT_TABLE: TableDefinition<'_, &str, &[u8]> = TableDefinition::new("bq_lite_snapshot");
const SNAPSHOT_KEY: &str = "state_v1";

const CATALOG_V2_TABLE: TableDefinition<'_, &str, &[u8]> =
    TableDefinition::new("bq_lite_catalog_v2");
const CATALOG_V2_KEY: &str = "catalog";
const TABLES_V2_TABLE: TableDefinition<'_, &str, &[u8]> = TableDefinition::new("bq_lite_tables_v2");
const TABLES_V3_TABLE: TableDefinition<'_, &str, &[u8]> = TableDefinition::new("bq_lite_tables_v3");

const REDB_CACHE_SIZE_BYTES: usize = 4 * 1024 * 1024;
const COMPACT_EVERY_WRITES: usize = 256;

type TableKey = (String, String, String);
pub(crate) type TableEntry = (TableKey, TableStorage);
type DirtyManifest = (TableKey, u64, Vec<u8>);
type RawTableBlob = (TableKey, Vec<u8>);
type LegacyTableEntry = (TableKey, LegacyTableStorage);

#[derive(Debug, Default)]
pub struct PersistCache {
    saved: BTreeMap<(String, String, String), u64>,
    saved_chunks: HashSet<ChunkId>,
}

impl PersistCache {
    pub fn seed_from_storage(&mut self, storage: &StorageEngine) {
        self.saved.clear();
        self.saved_chunks.clear();
        for (k, arc) in storage.tables_map() {
            self.saved.insert(k.clone(), arc.version());
            collect_table_chunk_ids(arc.as_ref(), &mut self.saved_chunks);
        }
    }

    pub fn clear(&mut self) {
        self.saved.clear();
        self.saved_chunks.clear();
    }
}

/// Long-lived `redb` persistence handle sharing its database with a disk-backed [`RedbSpillStore`].
#[derive(Debug)]
pub struct PersistHandle {
    db: Arc<Database>,
    cache: PersistCache,
    writes_since_compact: usize,
    chunk_cache_bytes: usize,
}

impl PersistHandle {
    pub fn open(path: &Path) -> BqResult<Self> {
        Self::open_with_cache(path, DEFAULT_DISK_CACHE_BYTES)
    }

    pub fn open_with_cache(path: &Path, chunk_cache_bytes: usize) -> BqResult<Self> {
        let db = Arc::new(open_redb_with_retry(path)?);
        Ok(Self {
            db,
            cache: PersistCache::default(),
            writes_since_compact: 0,
            chunk_cache_bytes,
        })
    }

    /// Creates a disk-backed [`RedbSpillStore`] sharing this handle's `redb::Database`.
    #[must_use]
    pub fn make_chunk_store(&self) -> Arc<dyn ChunkStore> {
        Arc::new(RedbSpillStore::new(
            Arc::clone(&self.db),
            self.chunk_cache_bytes,
        ))
    }

    pub fn load_snapshot(&mut self) -> BqResult<Option<(Catalog, StorageEngine)>> {
        let store = self.make_chunk_store();
        let loaded = load_from_db(&self.db, store, false)?;
        if let Some((_, ref storage)) = loaded {
            self.cache.seed_from_storage(storage);
        }
        Ok(loaded)
    }

    pub fn save_incremental(&mut self, catalog: &Catalog, storage: &StorageEngine) -> BqResult<()> {
        save_to_db(&self.db, catalog, storage, &mut self.cache)?;
        self.writes_since_compact = self.writes_since_compact.saturating_add(1);
        if self.writes_since_compact >= COMPACT_EVERY_WRITES {
            self.writes_since_compact = 0;
            if let Some(db_mut) = Arc::get_mut(&mut self.db) {
                let _ = db_mut.compact();
            }
        }
        Ok(())
    }

    pub fn clear_cache(&mut self) {
        self.cache.clear();
        self.writes_since_compact = 0;
    }

    /// Persists one finished job record by monotonic sequence key and deletes evicted keys.
    pub fn put_job(&self, seq: u64, payload: &[u8], evict_seqs: &[u64]) -> BqResult<()> {
        persist_jobs::put_job(&self.db, seq, payload, evict_seqs)
    }

    /// Migrates legacy V1 job records into V2 per-job keys and drops the legacy V1 table.
    pub fn migrate_jobs_to_v2(&self, entries: &[(u64, Vec<u8>)]) -> BqResult<()> {
        persist_jobs::migrate_jobs_to_v2(&self.db, entries)
    }

    /// Loads all persisted V2 job records in ascending sequence order.
    pub fn load_jobs_v2(&self) -> BqResult<Vec<(u64, Vec<u8>)>> {
        persist_jobs::load_jobs_v2(&self.db)
    }

    /// Returns the total compressed bytes stored across all entries in the V2 jobs table.
    pub fn persisted_jobs_bytes(&self) -> BqResult<u64> {
        persist_jobs::persisted_jobs_bytes(&self.db)
    }

    /// Loads the legacy V1 single-blob job-history payload, if present (for migration).
    pub fn load_jobs_blob(&self) -> BqResult<Option<Vec<u8>>> {
        persist_jobs::load_jobs_v1_blob(&self.db)
    }

    /// Writes a legacy V1 single-blob job payload (for migration compatibility tests).
    #[doc(hidden)]
    pub fn save_legacy_jobs_v1_blob(&self, bytes: &[u8]) -> BqResult<()> {
        persist_jobs::save_jobs_v1_blob(&self.db, bytes)
    }

    /// Deletes all persisted job history (both V2 and any legacy V1 table).
    pub fn clear_jobs(&self) -> BqResult<()> {
        persist_jobs::clear_jobs(&self.db)
    }
}

fn open_redb(path: &Path) -> Result<Database, redb::DatabaseError> {
    Database::builder()
        .set_cache_size(REDB_CACHE_SIZE_BYTES)
        .create(path)
}

fn open_redb_with_retry(path: &Path) -> BqResult<Database> {
    for attempt in 0..10_u8 {
        match open_redb(path) {
            Ok(db) => return Ok(db),
            Err(redb::DatabaseError::DatabaseAlreadyOpen) if attempt < 9 => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => {
                return Err(BqError::internal(format!(
                    "Failed to open redb database: {e}"
                )))
            }
        }
    }
    Err(BqError::internal("Failed to open redb database"))
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedTableV3 {
    current: Vec<ChunkHandle>,
    history: Vec<(DateTime<Utc>, Vec<ChunkHandle>)>,
}

#[derive(Debug, Deserialize)]
struct PersistedTableV2 {
    chunks: Vec<RowChunk>,
    current_chunks: Vec<usize>,
    history: Vec<(DateTime<Utc>, Vec<usize>)>,
}

#[derive(Debug, Deserialize)]
struct LegacyTableVersion {
    timestamp: DateTime<Utc>,
    rows: Vec<Row>,
}

#[derive(Debug, Deserialize)]
struct LegacyTableStorage {
    current: Vec<Row>,
    #[serde(default)]
    ingestion_times: Vec<DateTime<Utc>>,
    #[serde(default)]
    history: Vec<LegacyTableVersion>,
}

#[derive(Debug, Deserialize)]
struct LegacyEngineSnapshot {
    catalog: Catalog,
    tables: Vec<LegacyTableEntry>,
}

fn collect_table_chunk_ids(ts: &TableStorage, out: &mut HashSet<ChunkId>) {
    for h in &ts.current.chunks {
        out.insert(h.id);
    }
    for ver in &ts.history {
        for h in &ver.snapshot.chunks {
            out.insert(h.id);
        }
    }
}

fn encode_manifest_v3(ts: &TableStorage) -> PersistedTableV3 {
    PersistedTableV3 {
        current: ts.current.chunks.clone(),
        history: ts
            .history
            .iter()
            .map(|v| (v.timestamp, v.snapshot.chunks.clone()))
            .collect(),
    }
}

fn rebuild_snapshot_from_handles(handles: Vec<ChunkHandle>) -> TableSnapshot {
    let total_rows = handles
        .iter()
        .fold(0_usize, |acc, h| acc.saturating_add(h.row_count));
    TableSnapshot {
        chunks: handles,
        total_rows,
    }
}

fn decode_manifest_v3(raw: &[u8]) -> BqResult<(TableStorage, u64)> {
    let v3: PersistedTableV3 = serde_json::from_slice(raw)
        .map_err(|e| BqError::internal(format!("Failed to deserialize V3 table manifest: {e}")))?;
    let mut max_id = 0_u64;
    for h in &v3.current {
        max_id = max_id.max(h.id.0);
    }
    for (_, hs) in &v3.history {
        for h in hs {
            max_id = max_id.max(h.id.0);
        }
    }
    let current = rebuild_snapshot_from_handles(v3.current);
    let history = v3
        .history
        .into_iter()
        .map(|(timestamp, hs)| TableVersion {
            timestamp,
            snapshot: rebuild_snapshot_from_handles(hs),
        })
        .collect();
    Ok((TableStorage::from_parts(current, history), max_id))
}

fn decode_legacy_table_into_store(raw: &[u8], store: &dyn ChunkStore) -> BqResult<TableStorage> {
    if let Ok(v2) = serde_json::from_slice::<PersistedTableV2>(raw) {
        let handles = store.put_chunks(v2.chunks)?;
        let rebuild = |idxs: &[usize]| -> TableSnapshot {
            let mut snap = TableSnapshot::default();
            for &i in idxs {
                if let Some(&h) = handles.get(i) {
                    snap.push_handle(h);
                }
            }
            snap
        };
        let current = rebuild(&v2.current_chunks);
        let history = v2
            .history
            .into_iter()
            .map(|(timestamp, idxs)| TableVersion {
                timestamp,
                snapshot: rebuild(&idxs),
            })
            .collect();
        return Ok(TableStorage::from_parts(current, history));
    }
    let legacy: LegacyTableStorage = serde_json::from_slice(raw)
        .map_err(|e| BqError::internal(format!("Failed to deserialize legacy table: {e}")))?;
    migrate_legacy_table(legacy, store)
}

fn migrate_legacy_table(
    legacy: LegacyTableStorage,
    store: &dyn ChunkStore,
) -> BqResult<TableStorage> {
    let default_ts = legacy
        .ingestion_times
        .first()
        .copied()
        .unwrap_or_else(Utc::now);
    let mut current = TableSnapshot::default();
    current.push_rows(store, legacy.current, default_ts)?;
    let history = if legacy.history.is_empty() {
        vec![TableVersion {
            timestamp: default_ts,
            snapshot: current.clone(),
        }]
    } else {
        let mut out = Vec::with_capacity(legacy.history.len());
        for v in legacy.history {
            let mut snap = TableSnapshot::default();
            snap.push_rows(store, v.rows, v.timestamp)?;
            out.push(TableVersion {
                timestamp: v.timestamp,
                snapshot: snap,
            });
        }
        out
    };
    Ok(TableStorage::from_parts(current, history))
}

fn encode_table_key((p, d, t): &(String, String, String)) -> String {
    format!("{p}\0{d}\0{t}")
}

fn decode_table_key(raw: &str) -> Option<(String, String, String)> {
    let mut parts = raw.splitn(3, '\0');
    let p = parts.next()?.to_owned();
    let d = parts.next()?.to_owned();
    let t = parts.next()?.to_owned();
    Some((p, d, t))
}

/// Saves `catalog` and `storage` atomically to a `redb` database file.
pub fn save_snapshot(path: &Path, catalog: &Catalog, storage: &StorageEngine) -> BqResult<()> {
    let mut cache = PersistCache::default();
    save_snapshot_incremental(path, catalog, storage, &mut cache)
}

/// Incrementally saves `catalog`, dirty table manifests, and any missing compressed chunks to `redb`.
pub fn save_snapshot_incremental(
    path: &Path,
    catalog: &Catalog,
    storage: &StorageEngine,
    cache: &mut PersistCache,
) -> BqResult<()> {
    let db = Arc::new(open_redb_with_retry(path)?);
    save_to_db(&db, catalog, storage, cache)
}

struct PendingSave {
    removed_keys: Vec<TableKey>,
    dirty_manifests: Vec<DirtyManifest>,
    missing_chunks: Vec<(ChunkId, Vec<u8>)>,
    live_chunk_ids: HashSet<ChunkId>,
    already_in_db: bool,
}

fn collect_pending_save(
    db: &Arc<Database>,
    storage: &StorageEngine,
    cache: &PersistCache,
) -> BqResult<PendingSave> {
    let live_tables = storage.tables_map();
    let removed_keys: Vec<TableKey> = cache
        .saved
        .keys()
        .filter(|k| !live_tables.contains_key(*k))
        .cloned()
        .collect();
    let already_in_db = storage
        .chunk_store()
        .shares_db_with(Arc::as_ptr(db) as usize);
    let mut dirty_manifests: Vec<DirtyManifest> = Vec::new();
    let mut missing_chunks: Vec<(ChunkId, Vec<u8>)> = Vec::new();
    let mut live_chunk_ids: HashSet<ChunkId> = HashSet::new();
    let store = storage.chunk_store();

    for (k, arc) in live_tables {
        collect_table_chunk_ids(arc.as_ref(), &mut live_chunk_ids);
        let ver = arc.version();
        if cache.saved.get(k).is_none_or(|&prev| prev != ver) {
            let manifest = encode_manifest_v3(arc.as_ref());
            let bytes = serde_json::to_vec(&manifest).map_err(|e| {
                BqError::internal(format!("Failed to serialize table manifest: {e}"))
            })?;
            dirty_manifests.push((k.clone(), ver, bytes));
        }
    }
    if !already_in_db {
        for &cid in &live_chunk_ids {
            if !cache.saved_chunks.contains(&cid) {
                missing_chunks.push((cid, store.get_encoded(cid)?));
            }
        }
    }
    Ok(PendingSave {
        removed_keys,
        dirty_manifests,
        missing_chunks,
        live_chunk_ids,
        already_in_db,
    })
}

fn save_to_db(
    db: &Arc<Database>,
    catalog: &Catalog,
    storage: &StorageEngine,
    cache: &mut PersistCache,
) -> BqResult<()> {
    let cat_bytes = serde_json::to_vec(catalog)
        .map_err(|e| BqError::internal(format!("Failed to serialize catalog: {e}")))?;
    let pending = collect_pending_save(db, storage, cache)?;
    let write_txn = db
        .begin_write()
        .map_err(|e| BqError::internal(format!("redb write txn failed: {e}")))?;
    {
        let mut cat_tbl = write_txn
            .open_table(CATALOG_V2_TABLE)
            .map_err(|e| BqError::internal(format!("redb open catalog table failed: {e}")))?;
        cat_tbl
            .insert(CATALOG_V2_KEY, cat_bytes.as_slice())
            .map_err(|e| BqError::internal(format!("redb catalog insert failed: {e}")))?;

        let mut chunks_tbl = write_txn
            .open_table(CHUNKS_V3_TABLE)
            .map_err(|e| BqError::internal(format!("redb open chunks table failed: {e}")))?;
        for (cid, bytes) in &pending.missing_chunks {
            chunks_tbl
                .insert(cid.0, bytes.as_slice())
                .map_err(|e| BqError::internal(format!("redb chunk insert failed: {e}")))?;
            cache.saved_chunks.insert(*cid);
        }
        if !pending.already_in_db {
            let stale: Vec<ChunkId> = cache
                .saved_chunks
                .iter()
                .filter(|id| !pending.live_chunk_ids.contains(id))
                .copied()
                .collect();
            for cid in stale {
                let _ = chunks_tbl.remove(cid.0);
                cache.saved_chunks.remove(&cid);
            }
        }

        let mut data_tbl = write_txn
            .open_table(TABLES_V3_TABLE)
            .map_err(|e| BqError::internal(format!("redb open V3 tables failed: {e}")))?;
        for rk in &pending.removed_keys {
            let _ = data_tbl.remove(encode_table_key(rk).as_str());
            cache.saved.remove(rk);
        }
        for (k, ver, bytes) in pending.dirty_manifests {
            data_tbl
                .insert(encode_table_key(&k).as_str(), bytes.as_slice())
                .map_err(|e| BqError::internal(format!("redb manifest insert failed: {e}")))?;
            cache.saved.insert(k, ver);
        }
    }
    write_txn
        .commit()
        .map_err(|e| BqError::internal(format!("redb commit failed: {e}")))?;
    Ok(())
}

/// Loads `catalog` and a compressed in-memory `StorageEngine` from an existing `redb` file.
///
/// Closes the file immediately so later `save_snapshot(path, ...)` calls never contend on the
/// lock. Use [`PersistHandle`] for live disk-backed [`RedbSpillStore`] mode.
pub fn load_snapshot(path: &Path) -> BqResult<Option<(Catalog, StorageEngine)>> {
    if !path.exists() {
        return Ok(None);
    }
    let db = Arc::new(open_redb_with_retry(path)?);
    let store: Arc<dyn ChunkStore> =
        Arc::new(MemoryCompressedStore::new(DEFAULT_COMPRESSED_CACHE_BYTES));
    load_from_db(&db, store, true)
}

fn load_v3_tables(
    read_txn: &redb::ReadTransaction,
    v3_tbl: &redb::ReadOnlyTable<&str, &[u8]>,
    store: &dyn ChunkStore,
    copy_v3_chunks_into_store: bool,
) -> BqResult<Vec<TableEntry>> {
    let mut entries: Vec<TableEntry> = Vec::new();
    let mut max_chunk_id = 0_u64;
    let iter = v3_tbl
        .iter()
        .map_err(|e| BqError::internal(format!("redb V3 table iter failed: {e}")))?;
    for item in iter {
        let (k_guard, v_guard) =
            item.map_err(|e| BqError::internal(format!("redb V3 entry failed: {e}")))?;
        if let Some(key) = decode_table_key(k_guard.value()) {
            let (ts, tbl_max) = decode_manifest_v3(v_guard.value())?;
            max_chunk_id = max_chunk_id.max(tbl_max);
            entries.push((key, ts));
        }
    }
    if copy_v3_chunks_into_store {
        if let Ok(chunks_tbl) = read_txn.open_table(CHUNKS_V3_TABLE) {
            let mut copied = HashSet::new();
            for (_, ts) in &entries {
                for h in ts
                    .current
                    .chunks
                    .iter()
                    .chain(ts.history.iter().flat_map(|v| v.snapshot.chunks.iter()))
                {
                    if copied.insert(h.id) {
                        if let Some(raw_guard) = chunks_tbl
                            .get(h.id.0)
                            .map_err(|e| BqError::internal(format!("redb chunk get failed: {e}")))?
                        {
                            store.put_encoded(
                                h.id,
                                h.row_count,
                                h.ingested_at,
                                raw_guard.value().to_vec(),
                            )?;
                        }
                    }
                }
            }
        }
    }
    advance_chunk_id_past(max_chunk_id);
    Ok(entries)
}

fn load_from_db(
    db: &Arc<Database>,
    store: Arc<dyn ChunkStore>,
    copy_v3_chunks_into_store: bool,
) -> BqResult<Option<(Catalog, StorageEngine)>> {
    let read_txn = db
        .begin_read()
        .map_err(|e| BqError::internal(format!("redb read txn failed: {e}")))?;

    if let Ok(cat_tbl) = read_txn.open_table(CATALOG_V2_TABLE) {
        if let Some(cat_val) = cat_tbl
            .get(CATALOG_V2_KEY)
            .map_err(|e| BqError::internal(format!("redb catalog get failed: {e}")))?
        {
            let catalog: Catalog = serde_json::from_slice(cat_val.value())
                .map_err(|e| BqError::internal(format!("Failed to deserialize catalog: {e}")))?;
            if let Ok(v3_tbl) = read_txn.open_table(TABLES_V3_TABLE) {
                let entries = load_v3_tables(
                    &read_txn,
                    &v3_tbl,
                    store.as_ref(),
                    copy_v3_chunks_into_store,
                )?;
                return Ok(Some((
                    catalog,
                    StorageEngine::from_entries_with_store(entries, store),
                )));
            }
            if let Ok(v2_tbl) = read_txn.open_table(TABLES_V2_TABLE) {
                let mut raw_entries: Vec<RawTableBlob> = Vec::new();
                let iter = v2_tbl
                    .iter()
                    .map_err(|e| BqError::internal(format!("redb V2 table iter failed: {e}")))?;
                for item in iter {
                    let (k_guard, v_guard) =
                        item.map_err(|e| BqError::internal(format!("redb V2 entry failed: {e}")))?;
                    if let Some(key) = decode_table_key(k_guard.value()) {
                        raw_entries.push((key, v_guard.value().to_vec()));
                    }
                }
                drop(v2_tbl);
                drop(cat_tbl);
                drop(read_txn);
                let mut entries: Vec<TableEntry> = Vec::with_capacity(raw_entries.len());
                for (key, bytes) in raw_entries {
                    let ts = decode_legacy_table_into_store(&bytes, store.as_ref())?;
                    entries.push((key, ts));
                }
                return Ok(Some((
                    catalog,
                    StorageEngine::from_entries_with_store(entries, store),
                )));
            }
            return Ok(Some((
                catalog,
                StorageEngine::from_entries_with_store(Vec::new(), store),
            )));
        }
    }

    let Ok(tbl) = read_txn.open_table(SNAPSHOT_TABLE) else {
        return Ok(None);
    };
    let Some(bytes) = tbl
        .get(SNAPSHOT_KEY)
        .map_err(|e| BqError::internal(format!("redb read failed: {e}")))?
    else {
        return Ok(None);
    };
    let snap: LegacyEngineSnapshot = serde_json::from_slice(bytes.value())
        .map_err(|e| BqError::internal(format!("Failed to deserialize snapshot: {e}")))?;
    drop(bytes);
    drop(tbl);
    drop(read_txn);
    let mut entries = Vec::with_capacity(snap.tables.len());
    for (k, legacy) in snap.tables {
        entries.push((k, migrate_legacy_table(legacy, store.as_ref())?));
    }
    Ok(Some((
        snap.catalog,
        StorageEngine::from_entries_with_store(entries, store),
    )))
}

#[cfg(test)]
mod tests {
    use crate::catalog::TableRef;
    use crate::types::BqValue;

    use super::*;

    #[test]
    fn persist_handle_reuses_redb_spill_store_and_reloads_cold_without_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.redb");
        let tref = TableRef::new("local", "ds", "t");
        {
            let mut handle = PersistHandle::open(&db_path).unwrap();
            let mut storage = StorageEngine::with_chunk_store(handle.make_chunk_store());
            let catalog = Catalog::new("local");
            storage.create_table(&tref);
            storage
                .insert_rows(
                    &tref,
                    vec![vec![BqValue::Int64(1)], vec![BqValue::Int64(2)]],
                )
                .unwrap();
            handle.save_incremental(&catalog, &storage).unwrap();
        }
        let mut handle = PersistHandle::open(&db_path).unwrap();
        let (_, loaded) = handle.load_snapshot().unwrap().unwrap();
        // Cold table reload reads only tiny manifests; 0 decoded bytes are loaded into RAM!
        assert_eq!(loaded.chunk_store_stats().cached_decoded_bytes, 0);
        assert!(loaded.chunk_store_stats().disk_backed);
        assert_eq!(loaded.row_count(&tref), 2);
        assert_eq!(loaded.read_rows(&tref).len(), 2);
        assert!(loaded.chunk_store_stats().cached_decoded_bytes > 0);
    }
}
