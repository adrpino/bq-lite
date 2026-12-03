use redb::{Database, ReadableTable, TableDefinition};

use crate::error::{BqError, BqResult};

const JOBS_V1_TABLE: TableDefinition<'_, &str, &[u8]> = TableDefinition::new("bq_lite_jobs_v1");
const JOBS_V1_KEY: &str = "jobs";
const JOBS_V2_TABLE: TableDefinition<'_, u64, &[u8]> = TableDefinition::new("bq_lite_jobs_v2");

/// Inserts or updates one Snappy-compressed job record by sequence key and deletes evicted keys.
pub(super) fn put_job(db: &Database, seq: u64, payload: &[u8], evict_seqs: &[u64]) -> BqResult<()> {
    let compressed = snap::raw::Encoder::new()
        .compress_vec(payload)
        .map_err(|e| BqError::internal(format!("Failed to compress job record: {e}")))?;
    let write_txn = db
        .begin_write()
        .map_err(|e| BqError::internal(format!("redb jobs write txn failed: {e}")))?;
    {
        let mut tbl = write_txn
            .open_table(JOBS_V2_TABLE)
            .map_err(|e| BqError::internal(format!("redb open jobs v2 table failed: {e}")))?;
        tbl.insert(seq, compressed.as_slice())
            .map_err(|e| BqError::internal(format!("redb jobs v2 insert failed: {e}")))?;
        for &evicted in evict_seqs {
            if evicted != seq {
                let _ = tbl.remove(evicted);
            }
        }
    }
    write_txn
        .commit()
        .map_err(|e| BqError::internal(format!("redb jobs v2 commit failed: {e}")))?;
    Ok(())
}

/// Migrates a batch of legacy V1 job payloads into V2 per-job keys and deletes the V1 blob.
pub(super) fn migrate_jobs_to_v2(db: &Database, entries: &[(u64, Vec<u8>)]) -> BqResult<()> {
    let mut encoder = snap::raw::Encoder::new();
    let mut compressed_entries = Vec::with_capacity(entries.len());
    for (seq, raw) in entries {
        let compressed = encoder
            .compress_vec(raw)
            .map_err(|e| BqError::internal(format!("Failed to compress migrated job: {e}")))?;
        compressed_entries.push((*seq, compressed));
    }
    let write_txn = db
        .begin_write()
        .map_err(|e| BqError::internal(format!("redb jobs migration write txn failed: {e}")))?;
    {
        let mut tbl = write_txn
            .open_table(JOBS_V2_TABLE)
            .map_err(|e| BqError::internal(format!("redb open jobs v2 table failed: {e}")))?;
        for (seq, compressed) in &compressed_entries {
            tbl.insert(*seq, compressed.as_slice()).map_err(|e| {
                BqError::internal(format!("redb jobs v2 migrate insert failed: {e}"))
            })?;
        }
    }
    let _ = write_txn.delete_table(JOBS_V1_TABLE);
    write_txn
        .commit()
        .map_err(|e| BqError::internal(format!("redb jobs migration commit failed: {e}")))?;
    Ok(())
}

/// Loads all persisted V2 job payloads in ascending sequence order (FIFO).
pub(super) fn load_jobs_v2(db: &Database) -> BqResult<Vec<(u64, Vec<u8>)>> {
    let read_txn = db
        .begin_read()
        .map_err(|e| BqError::internal(format!("redb jobs v2 read txn failed: {e}")))?;
    let Ok(tbl) = read_txn.open_table(JOBS_V2_TABLE) else {
        return Ok(Vec::new());
    };
    let iter = tbl
        .iter()
        .map_err(|e| BqError::internal(format!("redb jobs v2 iter failed: {e}")))?;
    let mut decoder = snap::raw::Decoder::new();
    let mut out = Vec::new();
    for item in iter {
        let (k_guard, v_guard) =
            item.map_err(|e| BqError::internal(format!("redb jobs v2 entry failed: {e}")))?;
        let seq = k_guard.value();
        let raw = decoder
            .decompress_vec(v_guard.value())
            .map_err(|e| BqError::internal(format!("Failed to decompress job record: {e}")))?;
        out.push((seq, raw));
    }
    Ok(out)
}

/// Returns the total compressed byte length of all entries currently in `bq_lite_jobs_v2`.
pub(super) fn persisted_jobs_bytes(db: &Database) -> BqResult<u64> {
    let read_txn = db
        .begin_read()
        .map_err(|e| BqError::internal(format!("redb jobs v2 stats read txn failed: {e}")))?;
    let Ok(tbl) = read_txn.open_table(JOBS_V2_TABLE) else {
        return Ok(0);
    };
    let iter = tbl
        .iter()
        .map_err(|e| BqError::internal(format!("redb jobs v2 stats iter failed: {e}")))?;
    let mut total = 0_u64;
    for item in iter {
        let (_, v_guard) =
            item.map_err(|e| BqError::internal(format!("redb jobs v2 stats entry failed: {e}")))?;
        total = total.saturating_add(v_guard.value().len() as u64);
    }
    Ok(total)
}

/// Loads the legacy V1 single-blob job history (for one-time migration from v0.2.46).
pub(super) fn load_jobs_v1_blob(db: &Database) -> BqResult<Option<Vec<u8>>> {
    let read_txn = db
        .begin_read()
        .map_err(|e| BqError::internal(format!("redb jobs v1 read txn failed: {e}")))?;
    let Ok(tbl) = read_txn.open_table(JOBS_V1_TABLE) else {
        return Ok(None);
    };
    tbl.get(JOBS_V1_KEY)
        .map_err(|e| BqError::internal(format!("redb jobs v1 get failed: {e}")))
        .map(|opt| opt.map(|g| g.value().to_vec()))
}

/// Clears all persisted job history (both V2 per-job records and any legacy V1 blob).
pub(super) fn clear_jobs(db: &Database) -> BqResult<()> {
    let write_txn = db
        .begin_write()
        .map_err(|e| BqError::internal(format!("redb clear jobs write txn failed: {e}")))?;
    let _ = write_txn.delete_table(JOBS_V2_TABLE);
    let _ = write_txn.delete_table(JOBS_V1_TABLE);
    write_txn
        .commit()
        .map_err(|e| BqError::internal(format!("redb clear jobs commit failed: {e}")))?;
    Ok(())
}

/// Persists a legacy V1 single-blob job history (used to test v0.2.46 -> v0.2.47 migration).
pub(super) fn save_jobs_v1_blob(db: &Database, bytes: &[u8]) -> BqResult<()> {
    let write_txn = db
        .begin_write()
        .map_err(|e| BqError::internal(format!("redb jobs v1 write txn failed: {e}")))?;
    {
        let mut tbl = write_txn
            .open_table(JOBS_V1_TABLE)
            .map_err(|e| BqError::internal(format!("redb open jobs v1 table failed: {e}")))?;
        tbl.insert(JOBS_V1_KEY, bytes)
            .map_err(|e| BqError::internal(format!("redb jobs v1 insert failed: {e}")))?;
    }
    write_txn
        .commit()
        .map_err(|e| BqError::internal(format!("redb jobs v1 commit failed: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_load_evict_and_clear_v2_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create(dir.path().join("jobs.redb")).unwrap();

        put_job(&db, 1, br#"{"job_id":"j1"}"#, &[]).unwrap();
        put_job(&db, 2, br#"{"job_id":"j2"}"#, &[]).unwrap();
        put_job(&db, 3, br#"{"job_id":"j3"}"#, &[1]).unwrap();

        let loaded = load_jobs_v2(&db).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0], (2, br#"{"job_id":"j2"}"#.to_vec()));
        assert_eq!(loaded[1], (3, br#"{"job_id":"j3"}"#.to_vec()));
        assert!(persisted_jobs_bytes(&db).unwrap() > 0);

        clear_jobs(&db).unwrap();
        assert_eq!(load_jobs_v2(&db).unwrap().len(), 0);
        assert_eq!(persisted_jobs_bytes(&db).unwrap(), 0);
    }

    #[test]
    fn migrate_v1_blob_moves_to_v2_and_deletes_v1() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create(dir.path().join("migrate.redb")).unwrap();

        save_jobs_v1_blob(&db, br#"[{"job_id":"legacy"}]"#).unwrap();
        assert!(load_jobs_v1_blob(&db).unwrap().is_some());

        migrate_jobs_to_v2(&db, &[(1, br#"{"job_id":"legacy"}"#.to_vec())]).unwrap();
        assert!(load_jobs_v1_blob(&db).unwrap().is_none());
        let loaded = load_jobs_v2(&db).unwrap();
        assert_eq!(loaded, vec![(1, br#"{"job_id":"legacy"}"#.to_vec())]);
    }
}
