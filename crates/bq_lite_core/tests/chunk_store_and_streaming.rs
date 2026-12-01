use std::sync::Arc;

use bq_lite_core::storage::{ChunkStore, MemoryCompressedStore};
use bq_lite_core::{BqValue, Engine};

fn seed_nested_json_docs(eng: &mut Engine, n_docs: usize) {
    assert!(eng.exec("CREATE SCHEMA IF NOT EXISTS s").is_ok());
    let sql = format!(
        "CREATE OR REPLACE TABLE s.docs AS
         SELECT
           CAST(id AS STRING) AS message_id,
           TO_JSON(STRUCT('production' AS environment)) AS attributes,
           TO_JSON(STRUCT(
             CAST(id AS STRING) AS doc_id,
             CONCAT('u', CAST(id AS STRING)) AS upload_id,
             '2026-01-01T00:00:00Z' AS created_at,
             ARRAY(
               SELECT AS STRUCT
                 k AS idx,
                 CONCAT('item_', CAST(k AS STRING)) AS item_id,
                 REPEAT('lorem ipsum ', 60) AS note
               FROM UNNEST(GENERATE_ARRAY(1, 20)) AS k
             ) AS items
           )) AS data
         FROM UNNEST(GENERATE_ARRAY(1, {n_docs})) AS id"
    );
    assert!(eng.exec(&sql).is_ok());
}

#[test]
fn memory_compressed_store_shrinks_resting_tables_and_enforces_lru_cap() {
    let cache_cap = 256 * 1024;
    let mut eng = Engine::with_compressed_memory("local", cache_cap);
    seed_nested_json_docs(&mut eng, 120);

    let stats_after_seed = eng.storage().chunk_store_stats();
    assert!(!stats_after_seed.disk_backed);
    assert!(stats_after_seed.chunk_count >= 1);
    assert!(stats_after_seed.compressed_bytes > 0);
    assert!(
        stats_after_seed.cached_decoded_bytes <= cache_cap,
        "decoded cache {} exceeded cap {}",
        stats_after_seed.cached_decoded_bytes,
        cache_cap
    );

    // Streaming CTAS flattening through UNNEST into multiple chunks.
    eng.exec(
        "CREATE OR REPLACE TABLE s.flat AS
         SELECT
           JSON_VALUE(data, '$.doc_id') AS doc_id,
           JSON_VALUE(attributes, '$.environment') AS env,
           SAFE_CAST(JSON_VALUE(data, '$.created_at') AS TIMESTAMP) AS created_at,
           JSON_VALUE(item, '$.item_id') AS item_id,
           JSON_VALUE(item, '$.note') AS note
         FROM s.docs LEFT JOIN UNNEST(JSON_QUERY_ARRAY(data, '$.items')) AS item
         WHERE item IS NOT NULL",
    )
    .unwrap();

    let qr = eng
        .query("SELECT COUNT(*), COUNT(DISTINCT doc_id) FROM s.flat")
        .unwrap();
    assert_eq!(qr.rows[0][0], BqValue::Int64(2_400));
    assert_eq!(qr.rows[0][1], BqValue::Int64(120));
    assert!(eng.storage().chunk_store_stats().cached_decoded_bytes <= cache_cap);

    // Dropping both tables must GC every compressed chunk.
    eng.exec("DROP TABLE s.flat").unwrap();
    eng.exec("DROP TABLE s.docs").unwrap();
    assert_eq!(eng.storage().chunk_store_stats().chunk_count, 0);
    assert_eq!(eng.storage().chunk_store_stats().compressed_bytes, 0);
}

#[test]
fn streaming_ctas_insert_union_all_and_error_gc_parity() {
    let store: Arc<dyn ChunkStore> = Arc::new(MemoryCompressedStore::new(512 * 1024));
    let mut eng = Engine::with_chunk_store("local", store);
    seed_nested_json_docs(&mut eng, 25);

    // 1. Streaming UNION ALL of two UNNEST branches into CTAS.
    eng.exec(
        "CREATE OR REPLACE TABLE s.flat_u AS
         SELECT JSON_VALUE(data, '$.doc_id') AS doc_id, JSON_VALUE(item, '$.item_id') AS item_id
         FROM s.docs LEFT JOIN UNNEST(JSON_QUERY_ARRAY(data, '$.items')) AS item
         WHERE item IS NOT NULL
         UNION ALL
         SELECT JSON_VALUE(data, '$.doc_id') AS doc_id, JSON_VALUE(item, '$.item_id') AS item_id
         FROM s.docs LEFT JOIN UNNEST(JSON_QUERY_ARRAY(data, '$.items')) AS item
         WHERE item IS NOT NULL",
    )
    .unwrap();
    let cnt = eng.query("SELECT COUNT(*) FROM s.flat_u").unwrap();
    assert_eq!(cnt.rows[0][0], BqValue::Int64(25 * 20 * 2));

    // 2. Streaming CTAS with explicit schema implicit coercion (INT64 -> FLOAT64) and LIMIT/OFFSET.
    eng.exec(
        "CREATE OR REPLACE TABLE s.typed (id FLOAT64, env STRING) AS
         SELECT CAST(message_id AS INT64), JSON_VALUE(attributes, '$.environment')
         FROM s.docs
         LIMIT 10 OFFSET 5",
    )
    .unwrap();
    let typed = eng
        .query("SELECT COUNT(*), MIN(id), MAX(id) FROM s.typed")
        .unwrap();
    assert_eq!(typed.rows[0][0], BqValue::Int64(10));
    assert_eq!(typed.rows[0][1], BqValue::Float64(6.0));
    assert_eq!(typed.rows[0][2], BqValue::Float64(15.0));

    // Invalid coercion in streaming CTAS must error and leave 0 orphaned chunks.
    let chunks_before_bad_ctas = eng.storage().chunk_store_stats().chunk_count;
    assert!(eng
        .exec("CREATE OR REPLACE TABLE s.bad (id INT64) AS SELECT message_id FROM s.docs")
        .is_err());
    assert_eq!(
        eng.storage().chunk_store_stats().chunk_count,
        chunks_before_bad_ctas
    );

    // 3. Streaming INSERT INTO ... SELECT ... with LIMIT.
    let ins = eng
        .exec(
            "INSERT INTO s.typed
             SELECT CAST(message_id AS INT64), 'staging'
             FROM s.docs
             WHERE CAST(message_id AS INT64) <= 4",
        )
        .unwrap();
    assert_eq!(ins.rows_affected, 4);
    let cnt2 = eng.query("SELECT COUNT(*) FROM s.typed").unwrap();
    assert_eq!(cnt2.rows[0][0], BqValue::Int64(14));

    // 4. Failed streaming INSERT (ASSERT_ROWS_MODIFIED) leaves table unchanged and GCs chunks.
    let chunks_before = eng.storage().chunk_store_stats().chunk_count;
    let err = eng.exec(
        "INSERT INTO s.typed
         SELECT CAST(message_id AS INT64), 'bad'
         FROM s.docs
         LIMIT 3
         ASSERT_ROWS_MODIFIED 99",
    );
    assert!(err.is_err());
    assert_eq!(
        eng.query("SELECT COUNT(*) FROM s.typed").unwrap().rows[0][0],
        BqValue::Int64(14)
    );
    assert_eq!(eng.storage().chunk_store_stats().chunk_count, chunks_before);

    // 5. CREATE TABLE IF NOT EXISTS does not overwrite and GCs unused streamed chunks.
    eng.exec("CREATE TABLE IF NOT EXISTS s.typed AS SELECT 999 AS id, 'x' AS env")
        .unwrap();
    assert_eq!(
        eng.query("SELECT COUNT(*) FROM s.typed").unwrap().rows[0][0],
        BqValue::Int64(14)
    );
    assert_eq!(eng.storage().chunk_store_stats().chunk_count, chunks_before);
}

#[test]
fn cow_fork_and_transaction_rollback_preserve_chunks() {
    let mut eng = Engine::with_compressed_memory("local", 128 * 1024);
    eng.exec("CREATE SCHEMA IF NOT EXISTS tx").unwrap();
    eng.exec("CREATE TABLE tx.items AS SELECT id FROM UNNEST(GENERATE_ARRAY(1, 50)) AS id")
        .unwrap();

    let mut fork = eng.fork_isolated();
    fork.exec("DROP TABLE tx.items").unwrap();
    // Parent must still read all 50 rows even though fork dropped the table.
    let parent_cnt = eng.query("SELECT COUNT(*) FROM tx.items").unwrap();
    assert_eq!(parent_cnt.rows[0][0], BqValue::Int64(50));
    drop(fork);

    // Transaction rollback must restore pre-transaction chunks intact.
    eng.exec_script(
        "BEGIN TRANSACTION;
         INSERT INTO tx.items SELECT id FROM UNNEST(GENERATE_ARRAY(51, 100)) AS id;
         DROP TABLE tx.items;
         ROLLBACK TRANSACTION;",
    )
    .unwrap();
    let after_rb = eng.query("SELECT COUNT(*) FROM tx.items").unwrap();
    assert_eq!(after_rb.rows[0][0], BqValue::Int64(50));
}

#[cfg(feature = "persistence")]
#[test]
fn redb_spill_store_streams_ctas_reloads_cold_and_survives_restarts() {
    use bq_lite_core::storage::persist::PersistHandle;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("spill_e2e.redb");
    let tiny_cache = 256 * 1024;

    {
        let mut handle = PersistHandle::open_with_cache(&db_path, tiny_cache).unwrap();
        let mut eng = Engine::from_persist_handle(&mut handle, "local").unwrap();
        assert!(eng.storage().chunk_store_stats().disk_backed);

        seed_nested_json_docs(&mut eng, 80);
        eng.exec(
            "CREATE OR REPLACE TABLE s.flat AS
             SELECT
               JSON_VALUE(data, '$.doc_id') AS doc_id,
               JSON_VALUE(item, '$.item_id') AS item_id,
               JSON_VALUE(item, '$.note') AS note
             FROM s.docs LEFT JOIN UNNEST(JSON_QUERY_ARRAY(data, '$.items')) AS item
             WHERE item IS NOT NULL",
        )
        .unwrap();
        assert!(eng.storage().chunk_store_stats().cached_decoded_bytes <= tiny_cache);
        eng.save_to_persist_handle(&mut handle).unwrap();
    }

    // Reopen: cold reload keeps 0 decoded bytes in RAM until queried.
    {
        let mut handle = PersistHandle::open_with_cache(&db_path, tiny_cache).unwrap();
        let mut eng = Engine::from_persist_handle(&mut handle, "local").unwrap();
        assert!(eng.storage().chunk_store_stats().disk_backed);
        assert_eq!(eng.storage().chunk_store_stats().cached_decoded_bytes, 0);

        let qr = eng
            .query("SELECT COUNT(*), COUNT(DISTINCT doc_id) FROM s.flat")
            .unwrap();
        assert_eq!(qr.rows[0][0], BqValue::Int64(1_600));
        assert_eq!(qr.rows[0][1], BqValue::Int64(80));
        assert!(eng.storage().chunk_store_stats().cached_decoded_bytes <= tiny_cache);

        // Append more rows after restart to verify ChunkId continuity (no ID collision).
        eng.exec("INSERT INTO s.flat SELECT 'extra', 'item_extra', 'note_extra'")
            .unwrap();
        eng.save_to_persist_handle(&mut handle).unwrap();
    }

    // Third open: verify post-restart insert persisted and DROP reclaims disk chunks.
    {
        let mut handle = PersistHandle::open_with_cache(&db_path, tiny_cache).unwrap();
        let mut eng = Engine::from_persist_handle(&mut handle, "local").unwrap();
        let qr = eng.query("SELECT COUNT(*) FROM s.flat").unwrap();
        assert_eq!(qr.rows[0][0], BqValue::Int64(1_601));

        eng.exec("DROP TABLE s.flat").unwrap();
        eng.exec("DROP TABLE s.docs").unwrap();
        eng.save_to_persist_handle(&mut handle).unwrap();
        assert_eq!(eng.storage().chunk_store_stats().chunk_count, 0);
    }
}
