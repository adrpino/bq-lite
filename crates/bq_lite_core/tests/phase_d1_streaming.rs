use bq_lite_core::{BqValue, Engine};

fn seed_d1_events(eng: &mut Engine) {
    assert!(eng.exec("CREATE SCHEMA IF NOT EXISTS d1").is_ok());
    assert!(eng
        .exec(
            "CREATE TABLE d1.events AS
             SELECT
               MOD(id, 25) AS grp,
               id,
               CAST(id AS FLOAT64) * 0.5 AS score,
               MOD(id, 2) = 0 AS flag,
               CONCAT('payload_', CAST(id AS STRING)) AS label
             FROM UNNEST(GENERATE_ARRAY(1, 500)) AS id",
        )
        .is_ok());
}

#[test]
fn d1_qualify_row_number_dedup_matches_general_window_on_ties_nulls_and_desc() {
    let mut eng = Engine::with_compressed_memory("local", 512 * 1024);
    eng.exec("CREATE SCHEMA IF NOT EXISTS q").unwrap();
    eng.exec(
        "CREATE TABLE q.raw AS
         SELECT 1 AS k, 10 AS ts, 'a1' AS v UNION ALL
         SELECT 1, 30, 'a3_first' UNION ALL
         SELECT 1, 30, 'a3_second' UNION ALL
         SELECT 2, 5, 'b1' UNION ALL
         SELECT CAST(NULL AS INT64), 20, 'null_high' UNION ALL
         SELECT CAST(NULL AS INT64), 10, 'null_low' UNION ALL
         SELECT 3, CAST(NULL AS INT64), 'c_null' UNION ALL
         SELECT 3, 1, 'c_one'",
    )
    .unwrap();

    // Streaming fast path (`ROW_NUMBER() = 1`) vs general window path (`ROW_NUMBER() <= 1`).
    let fast = eng
        .query(
            "SELECT k, ts, v FROM q.raw
             QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY ts DESC NULLS LAST) = 1",
        )
        .unwrap();
    let general = eng
        .query(
            "SELECT k, ts, v FROM q.raw
             QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY ts DESC NULLS LAST) <= 1",
        )
        .unwrap();

    let mut fast_rows = fast.rows;
    let mut gen_rows = general.rows;
    fast_rows.sort_by_key(|r| format!("{r:?}"));
    gen_rows.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(fast_rows, gen_rows);
    assert_eq!(fast_rows.len(), 4);

    // Reversed operand (`1 = ROW_NUMBER()`) and WHERE filter before dedupe.
    let rev = eng
        .query(
            "SELECT k, v FROM q.raw
             WHERE k IS NOT NULL
             QUALIFY 1 = ROW_NUMBER() OVER (PARTITION BY k ORDER BY ts ASC NULLS FIRST)",
        )
        .unwrap();
    assert_eq!(rev.rows.len(), 3);
}

#[test]
fn d1_streaming_group_by_and_distinct_parity_empty_nan_and_overflow() {
    let mut eng = Engine::with_compressed_memory("local", 512 * 1024);
    seed_d1_events(&mut eng);

    let grouped = eng
        .query(
            "SELECT grp, COUNT(*) AS cnt, COUNT(id) AS cnt_id, COUNTIF(flag) AS even_cnt,
                    SUM(id) AS sum_id, AVG(id) AS avg_id, MIN(id) AS min_id, MAX(id) AS max_id,
                    ANY_VALUE(label) AS any_l, LOGICAL_AND(flag) AS all_even,
                    LOGICAL_OR(flag) AS any_even, BIT_AND(grp) AS band, BIT_OR(grp) AS bor,
                    BIT_XOR(grp) AS bxor
             FROM d1.events
             GROUP BY grp",
        )
        .unwrap();
    assert_eq!(grouped.rows.len(), 25);

    // Whole-table aggregate on empty table emits 1 row: COUNT(*)=0, others=NULL.
    eng.exec("CREATE TABLE d1.empty (k INT64, v INT64, f FLOAT64)")
        .unwrap();
    let empty_agg = eng
        .query("SELECT COUNT(*), COUNT(v), SUM(v), AVG(v), MIN(v), MAX(v) FROM d1.empty")
        .unwrap();
    assert_eq!(
        empty_agg.rows,
        vec![vec![
            BqValue::Int64(0),
            BqValue::Int64(0),
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
        ]]
    );
    let empty_gb = eng
        .query("SELECT k, COUNT(*) FROM d1.empty GROUP BY k")
        .unwrap();
    assert_eq!(empty_gb.rows.len(), 0);

    // NaN propagation in MIN/MAX matches BigQuery.
    eng.exec(
        "CREATE TABLE d1.floats AS
         SELECT 1.0 AS x UNION ALL SELECT CAST('NaN' AS FLOAT64) UNION ALL SELECT 99.0",
    )
    .unwrap();
    let nan_mm = eng.query("SELECT MIN(x), MAX(x) FROM d1.floats").unwrap();
    assert!(matches!(nan_mm.rows[0][0], BqValue::Float64(f) if f.is_nan()));
    assert!(matches!(nan_mm.rows[0][1], BqValue::Float64(f) if f.is_nan()));

    // INT64 overflow in streaming SUM returns a semantic error.
    eng.exec("CREATE TABLE d1.big AS SELECT 9223372036854775800 AS x UNION ALL SELECT 100")
        .unwrap();
    assert!(eng.query("SELECT SUM(x) FROM d1.big").is_err());

    // Streaming SELECT DISTINCT with LIMIT/OFFSET.
    let dist = eng
        .query("SELECT DISTINCT grp FROM d1.events LIMIT 10 OFFSET 5")
        .unwrap();
    assert_eq!(dist.rows.len(), 10);
}

#[test]
fn d1_streaming_top_k_order_by_limit_offset_ties_nulls_and_ctas() {
    let mut eng = Engine::with_compressed_memory("local", 512 * 1024);
    seed_d1_events(&mut eng);

    let top = eng
        .query(
            "SELECT id, grp, score
             FROM d1.events
             WHERE grp < 10
             ORDER BY score DESC, id ASC
             LIMIT 5 OFFSET 2",
        )
        .unwrap();
    // Compare against an unstreamed subquery (ORDER BY without LIMIT outer).
    let expected = eng
        .query(
            "SELECT id, grp, score FROM (
               SELECT id, grp, score FROM d1.events WHERE grp < 10
             ) ORDER BY score DESC, id ASC LIMIT 5 OFFSET 2",
        )
        .unwrap();
    assert_eq!(top.rows, expected.rows);
    assert_eq!(top.rows.len(), 5);

    // Ordinal + SELECT alias + LIMIT 0 + CTAS top-K.
    let ord = eng
        .query("SELECT id, id * 2 AS dbl FROM d1.events ORDER BY 2 DESC LIMIT 3")
        .unwrap();
    assert_eq!(ord.rows[0][0], BqValue::Int64(500));
    assert_eq!(ord.rows[1][0], BqValue::Int64(499));
    assert_eq!(ord.rows[2][0], BqValue::Int64(498));

    let zero = eng
        .query("SELECT id FROM d1.events ORDER BY id DESC LIMIT 0")
        .unwrap();
    assert_eq!(zero.rows.len(), 0);

    eng.exec(
        "CREATE TABLE d1.top_saved AS
         SELECT id, grp FROM d1.events ORDER BY id DESC LIMIT 4",
    )
    .unwrap();
    let saved = eng.query("SELECT id FROM d1.top_saved").unwrap();
    assert_eq!(
        saved.rows,
        vec![
            vec![BqValue::Int64(500)],
            vec![BqValue::Int64(499)],
            vec![BqValue::Int64(498)],
            vec![BqValue::Int64(497)],
        ]
    );

    // Ordering by JSON after a NULL row must still error.
    eng.exec(
        "CREATE TABLE d1.jtbl AS
         SELECT CAST(NULL AS JSON) AS j UNION ALL SELECT JSON '{\"a\": 1}'",
    )
    .unwrap();
    assert!(eng
        .query("SELECT j FROM d1.jtbl ORDER BY j LIMIT 1")
        .is_err());
}

#[cfg(feature = "persistence")]
#[test]
fn d1_spillable_cte_qualify_dedup_union_all_unnest_cleans_up_temp_chunks() {
    use bq_lite_core::storage::persist::PersistHandle;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("d1_spill.redb");
    let mut handle = PersistHandle::open_with_cache(&db_path, 512 * 1024).unwrap();
    let mut eng = Engine::from_persist_handle(&mut handle, "local").unwrap();

    eng.exec("CREATE SCHEMA IF NOT EXISTS prod").unwrap();
    // Create 160 docs (80 unique message_ids x 2 duplicates each) totaling > 5 MiB so the
    // `dedup` CTE spills into TempChunkArena on RedbSpillStore!
    eng.exec(
        "CREATE TABLE prod.raw_docs AS
         SELECT
           CAST(MOD(id, 80) AS STRING) AS message_id,
           id AS seq,
           TO_JSON(STRUCT(
             CAST(MOD(id, 80) AS STRING) AS doc_id,
             ARRAY(
               SELECT AS STRUCT k AS idx, CONCAT('item_', CAST(k AS STRING)) AS item_id,
                      REPEAT('lorem ipsum ', 100) AS note
               FROM UNNEST(GENERATE_ARRAY(1, 20)) AS k
             ) AS items
           )) AS data
         FROM UNNEST(GENERATE_ARRAY(1, 160)) AS id",
    )
    .unwrap();
    let chunks_before = eng.storage().chunk_store_stats().chunk_count;

    // Exact #34 prod pattern: QUALIFY dedupe CTE -> 2x LEFT JOIN UNNEST -> UNION ALL -> CTAS.
    eng.exec(
        "CREATE OR REPLACE TABLE prod.flat AS
         WITH dedup AS (
           SELECT * FROM prod.raw_docs
           QUALIFY ROW_NUMBER() OVER (PARTITION BY message_id ORDER BY seq DESC) = 1
         )
         SELECT JSON_VALUE(data, '$.doc_id') AS doc_id, seq, JSON_VALUE(item, '$.item_id') AS item_id
         FROM dedup LEFT JOIN UNNEST(JSON_QUERY_ARRAY(data, '$.items')) AS item
         WHERE item IS NOT NULL
         UNION ALL
         SELECT JSON_VALUE(data, '$.doc_id') AS doc_id, seq, JSON_VALUE(item, '$.item_id') AS item_id
         FROM dedup LEFT JOIN UNNEST(JSON_QUERY_ARRAY(data, '$.items')) AS item
         WHERE item IS NOT NULL",
    )
    .unwrap();

    let qr = eng
        .query("SELECT COUNT(*), COUNT(DISTINCT doc_id), MIN(seq) FROM prod.flat")
        .unwrap();
    assert_eq!(qr.rows[0][0], BqValue::Int64(80 * 20 * 2));
    assert_eq!(qr.rows[0][1], BqValue::Int64(80));
    // Every kept winner had seq in 81..=160 (latest duplicate won!).
    assert_eq!(qr.rows[0][2], BqValue::Int64(81));

    // Drop prod.flat -> temp CTE chunks were already dropped on query exit, so chunk_count
    // returns to exact `chunks_before`!
    eng.exec("DROP TABLE prod.flat").unwrap();
    assert_eq!(
        eng.storage().chunk_store_stats().chunk_count,
        chunks_before,
        "TempChunkArena leaked temporary CTE chunks in RedbSpillStore"
    );

    // Failed query with a spilled CTE must also leave zero leaked temp chunks.
    let err = eng.query(
        "WITH big AS (SELECT * FROM prod.raw_docs)
         SELECT DIV(1, 0) FROM big",
    );
    assert!(err.is_err());
    assert_eq!(
        eng.storage().chunk_store_stats().chunk_count,
        chunks_before,
        "TempChunkArena leaked temp chunks after query error"
    );
}
