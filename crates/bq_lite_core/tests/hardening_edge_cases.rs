use bq_lite_core::{BqErrorKind, BqType, BqValue, Engine};

#[test]
fn null_valued_expressions_preserve_declared_schema_types() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA sch;
         CREATE FUNCTION sch.null_num() RETURNS NUMERIC AS (NULL);",
    )
    .unwrap();

    let qr = eng
        .query(
            "SELECT
               SAFE_CAST('bad' AS INT64) AS safe_i,
               CAST(NULL AS NUMERIC) AS cast_n,
               CAST(NULL AS DATE) AS cast_d,
               ARRAY<INT64>[] AS empty_arr,
               IFNULL(NULL, 42) AS ifnull_i,
               NULLIF(NULL, 42) AS nullif_i,
               sch.null_num() AS udf_n",
        )
        .unwrap();

    assert_eq!(qr.columns[0].ty, BqType::Int64);
    assert_eq!(qr.columns[1].ty, BqType::Numeric);
    assert_eq!(qr.columns[2].ty, BqType::Date);
    assert_eq!(qr.columns[3].ty, BqType::array(BqType::Int64).unwrap());
    assert_eq!(qr.columns[4].ty, BqType::Int64);
    assert_eq!(qr.columns[5].ty, BqType::Int64);
    assert_eq!(qr.columns[6].ty, BqType::Numeric);
    assert_eq!(qr.rows[0][0], BqValue::Null);
    assert_eq!(qr.rows[0][1], BqValue::Null);
    assert_eq!(qr.rows[0][4], BqValue::Int64(42));
    assert_eq!(qr.rows[0][5], BqValue::Null);

    let multi = eng
        .query(
            "SELECT CASE WHEN x = 1 THEN NULL ELSE x END AS v FROM UNNEST([1, 2]) AS x ORDER BY x",
        )
        .unwrap();
    assert_eq!(multi.columns[0].ty, BqType::Int64);
    assert_eq!(multi.rows[0][0], BqValue::Null);
    assert_eq!(multi.rows[1][0], BqValue::Int64(2));
}

#[test]
fn sub_microsecond_temporal_literals_are_rejected() {
    let eng = Engine::new();

    for sql in [
        "SELECT TIMESTAMP '2024-01-01 00:00:00.1234567 UTC'",
        "SELECT DATETIME '2024-01-01 00:00:00.1234567'",
        "SELECT TIME '12:30:45.1234567'",
    ] {
        let err = eng.query(sql).unwrap_err();
        assert_eq!(err.kind, BqErrorKind::Semantic, "failed for: {sql}");
    }

    let ok = eng
        .query(
            "SELECT
               TIMESTAMP '2024-01-01 00:00:00.123456 UTC',
               DATETIME '2024-01-01 00:00:00.123456',
               TIME '12:30:45.123456'",
        )
        .unwrap();
    assert_eq!(ok.rows.len(), 1);
}

#[cfg(feature = "js-udf")]
#[test]
fn js_udf_isolates_globals_preserves_return_type_and_caches() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA jiso;
         CREATE FUNCTION jiso.leak() RETURNS INT64 LANGUAGE js AS 'globalThis.c = (globalThis.c || 0) + 1; return globalThis.c;';
         CREATE FUNCTION jiso.dirty_err() RETURNS INT64 LANGUAGE js AS 'globalThis.c = 999; throw new Error(\"boom\");';
         CREATE FUNCTION jiso.undef() RETURNS INT64 LANGUAGE js AS 'let a = 1;';
         CREATE FUNCTION jiso.inc(x INT64) RETURNS INT64 LANGUAGE js AS 'return Number(x) + 1;';",
    )
    .unwrap();

    let qr = eng
        .query("SELECT jiso.leak() AS a, SAFE.jiso.dirty_err() AS b, jiso.leak() AS c, jiso.undef() AS d")
        .unwrap();
    assert_eq!(qr.columns[0].ty, BqType::Int64);
    assert_eq!(qr.columns[1].ty, BqType::Int64);
    assert_eq!(qr.columns[2].ty, BqType::Int64);
    assert_eq!(qr.columns[3].ty, BqType::Int64);
    assert_eq!(qr.rows[0][0], BqValue::Int64(1));
    assert_eq!(qr.rows[0][1], BqValue::Null);
    assert_eq!(qr.rows[0][2], BqValue::Int64(1));
    assert_eq!(qr.rows[0][3], BqValue::Null);

    let sum_qr = eng
        .query("SELECT SUM(jiso.inc(x)) FROM UNNEST(GENERATE_ARRAY(1, 500)) AS x")
        .unwrap();
    assert_eq!(sum_qr.rows[0][0], BqValue::Int64(125_750));
}

#[test]
fn hash_join_handles_outer_null_cross_type_and_residual_predicates() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA hj;
         CREATE TABLE hj.l AS
           SELECT x AS id, CAST(x AS FLOAT64) AS fkey, x * 10 AS score FROM UNNEST(GENERATE_ARRAY(1, 50)) AS x
           UNION ALL SELECT NULL, NULL, 999
           UNION ALL SELECT 1, 1.0, 5;
         CREATE TABLE hj.r AS
           SELECT x AS id, CAST(x AS FLOAT64) AS fkey, x * 5 AS min_score FROM UNNEST(GENERATE_ARRAY(25, 75)) AS x
           UNION ALL SELECT NULL, NULL, 0;",
    )
    .unwrap();

    let inner = eng
        .query("SELECT COUNT(*) FROM hj.l a JOIN hj.r b ON a.id = b.id")
        .unwrap();
    assert_eq!(inner.rows[0][0], BqValue::Int64(26));

    let using_full = eng
        .query("SELECT COUNT(*) FROM hj.l FULL JOIN hj.r USING (id)")
        .unwrap();
    // 26 matched (25..=50) + 26 unmatched left (1..=24, dup id=1, NULL) + 26 unmatched right (51..=75, NULL) = 78
    assert_eq!(using_full.rows[0][0], BqValue::Int64(78));

    let cross_ty = eng
        .query("SELECT COUNT(*) FROM hj.l a JOIN hj.r b ON a.id = b.fkey AND a.score > b.min_score")
        .unwrap();
    assert_eq!(cross_ty.rows[0][0], BqValue::Int64(26));

    let date_join = eng
        .query(
            "WITH a AS (SELECT DATE '2026-01-01' AS d FROM UNNEST(GENERATE_ARRAY(1, 20)) AS x),
                  b AS (SELECT DATETIME '2026-01-01 00:00:00' AS dt FROM UNNEST(GENERATE_ARRAY(1, 10)) AS y)
             SELECT COUNT(*) FROM a JOIN b ON a.d = b.dt",
        )
        .unwrap();
    assert_eq!(date_join.rows[0][0], BqValue::Int64(200));
}

#[test]
fn using_hash_join_coalesce_precision_and_error_parity() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA ujh;
         CREATE TABLE ujh.l AS
           SELECT x AS id, x * 10 AS score FROM UNNEST(GENERATE_ARRAY(1, 50)) AS x;
         CREATE TABLE ujh.r AS
           SELECT x AS id, x * 5 AS min_score FROM UNNEST(GENERATE_ARRAY(25, 75)) AS x;",
    )
    .unwrap();

    // USING hash join preserves pre-coalesce qualified cols and coalesces outer USING key
    let using_star = eng
        .query(
            "SELECT id, a.id AS lid, b.id AS rid, a.score, b.min_score
             FROM ujh.l a FULL JOIN ujh.r b USING (id)
             WHERE id IN (2, 30, 70)
             ORDER BY id",
        )
        .unwrap();
    assert_eq!(
        using_star.rows,
        vec![
            vec![
                BqValue::Int64(2),
                BqValue::Int64(2),
                BqValue::Null,
                BqValue::Int64(20),
                BqValue::Null,
            ],
            vec![
                BqValue::Int64(30),
                BqValue::Int64(30),
                BqValue::Int64(30),
                BqValue::Int64(300),
                BqValue::Int64(150),
            ],
            vec![
                BqValue::Int64(70),
                BqValue::Null,
                BqValue::Int64(70),
                BqValue::Null,
                BqValue::Int64(350),
            ],
        ]
    );

    // Large INT64 keys (> 2^53) that collide in IEEE-754 f64 hash buckets must stay distinct
    let big_int_join = eng
        .query(
            "WITH a AS (SELECT 9007199254740992 + MOD(x, 3) AS k FROM UNNEST(GENERATE_ARRAY(1, 30)) AS x),
                  b AS (SELECT 9007199254740993 AS k FROM UNNEST(GENERATE_ARRAY(1, 5)) AS y)
             SELECT COUNT(*) FROM a JOIN b USING (k)",
        )
        .unwrap();
    assert_eq!(big_int_join.rows[0][0], BqValue::Int64(50));

    let err = eng
        .query("SELECT * FROM ujh.l JOIN ujh.r USING (no_such_col)")
        .unwrap_err();
    assert!(err.message.contains("USING column"), "got: {}", err.message);
}

fn seed_subquery_schema(eng: &mut Engine) {
    assert!(eng
        .exec_script(
            "CREATE SCHEMA sq;
             CREATE TABLE sq.a AS
               SELECT id, MOD(id, 20) AS k, CONCAT('s', CAST(MOD(id, 10) AS STRING)) AS s
               FROM UNNEST(GENERATE_ARRAY(1, 100)) AS id
               UNION ALL SELECT 101, NULL, NULL;
             CREATE TABLE sq.b AS
               SELECT k, CONCAT('s', CAST(k AS STRING)) AS s FROM UNNEST(GENERATE_ARRAY(0, 4)) AS k;",
        )
        .is_ok());
}

#[test]
fn subquery_in_cache_preserves_null_cross_type_and_error_semantics() {
    let mut eng = Engine::new();
    seed_subquery_schema(&mut eng);

    let cases = [
        (
            "SELECT COUNT(*) FROM sq.a WHERE k IN (SELECT k FROM sq.b)",
            25_i64,
        ),
        (
            "SELECT COUNT(*) FROM sq.a WHERE s IN (SELECT s FROM sq.b)",
            50,
        ),
        (
            "SELECT COUNT(*) FROM sq.a WHERE k NOT IN (SELECT k FROM sq.b)",
            75,
        ),
        (
            "SELECT COUNT(*) FROM sq.a WHERE k NOT IN (SELECT k FROM sq.b UNION ALL SELECT NULL)",
            0,
        ),
        (
            "SELECT COUNT(*) FROM sq.a WHERE k IN (SELECT k FROM sq.b UNION ALL SELECT NULL)",
            25,
        ),
        (
            "SELECT COUNT(*) FROM sq.a WHERE k NOT IN (SELECT k FROM sq.b WHERE k < 0)",
            101,
        ),
    ];
    for (sql, expected) in cases {
        let qr = eng.query(sql).unwrap();
        assert_eq!(qr.rows[0][0], BqValue::Int64(expected), "failed for: {sql}");
    }

    let nan_in = eng
        .query(
            "SELECT
               CAST('NaN' AS FLOAT64) IN (SELECT CAST('NaN' AS FLOAT64)) AS nan_eq,
               1.0 IN (SELECT k FROM sq.b) AS cross_num",
        )
        .unwrap();
    assert_eq!(
        nan_in.rows[0],
        vec![BqValue::Bool(false), BqValue::Bool(true)]
    );

    assert!(eng
        .query("SELECT COUNT(*) FROM sq.a WHERE s IN (SELECT k FROM sq.b)")
        .is_err());
    assert!(eng
        .query("SELECT COUNT(*) FROM sq.a WHERE k IN (SELECT k, s FROM sq.b)")
        .is_err());
}

#[test]
fn subquery_cache_skips_correlated_and_impure_subqueries() {
    let mut eng = Engine::new();
    seed_subquery_schema(&mut eng);

    let corr = eng
        .query(
            "SELECT a.id FROM sq.a a
             WHERE a.id <= 10 AND a.k IN (SELECT b.k FROM sq.b b WHERE b.k = a.id)
             ORDER BY a.id",
        )
        .unwrap();
    assert_eq!(
        corr.rows,
        vec![
            vec![BqValue::Int64(1)],
            vec![BqValue::Int64(2)],
            vec![BqValue::Int64(3)],
            vec![BqValue::Int64(4)],
        ]
    );

    let nested_corr = eng
        .query(
            "SELECT a.id FROM sq.a a
             WHERE a.id <= 6 AND EXISTS (SELECT 1 FROM sq.b b WHERE b.k IN (SELECT a.id))
             ORDER BY a.id",
        )
        .unwrap();
    assert_eq!(nested_corr.rows, corr.rows);

    let uuids = eng
        .query(
            "SELECT COUNT(DISTINCT u) FROM (
               SELECT (SELECT GENERATE_UUID()) AS u FROM UNNEST(GENERATE_ARRAY(1, 10)) AS x
             )",
        )
        .unwrap();
    assert_eq!(uuids.rows[0][0], BqValue::Int64(10));

    let rands = eng
        .query(
            "SELECT COUNT(DISTINCT r) FROM (
               SELECT (SELECT RAND()) AS r FROM UNNEST(GENERATE_ARRAY(1, 10)) AS x
             )",
        )
        .unwrap();
    assert!(matches!(rands.rows[0][0], BqValue::Int64(n) if n > 1));
}

#[test]
fn create_view_static_schema_and_case_supertype_parity() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA vw;
         CREATE TABLE vw.t AS
           SELECT id, MOD(id, 10) AS k, CAST(id AS FLOAT64) / 2 AS v
           FROM UNNEST(GENERATE_ARRAY(1, 1000)) AS id;",
    )
    .unwrap();

    eng.exec(
        "CREATE OR REPLACE VIEW vw.v AS
         SELECT k, COUNT(*) AS cnt, SUM(v) AS total FROM vw.t GROUP BY k",
    )
    .unwrap();
    let qr = eng
        .query("SELECT k, cnt, total FROM vw.v ORDER BY k LIMIT 1")
        .unwrap();
    assert_eq!(qr.columns[0].ty, BqType::Int64);
    assert_eq!(qr.columns[1].ty, BqType::Int64);
    assert_eq!(qr.columns[2].ty, BqType::Float64);
    assert_eq!(qr.rows[0][0], BqValue::Int64(0));
    assert_eq!(qr.rows[0][1], BqValue::Int64(100));

    // Missing table or missing column must still fail at CREATE VIEW time
    assert!(eng
        .exec("CREATE VIEW vw.bad_tbl AS SELECT x FROM vw.does_not_exist")
        .is_err());
    assert!(eng
        .exec("CREATE VIEW vw.bad_col AS SELECT no_such_col FROM vw.t")
        .is_err());

    // CASE WHEN homogeneous literal fast path and mixed numeric supertype coercion
    let case_qr = eng
        .query(
            "SELECT
               CASE WHEN x < 2 THEN 'a' WHEN x < 4 THEN 'b' ELSE 'c' END AS s,
               CASE WHEN x = 1 THEN 1 ELSE 2.5 END AS f
             FROM UNNEST([1, 2, 5]) AS x ORDER BY x",
        )
        .unwrap();
    assert_eq!(case_qr.columns[0].ty, BqType::String);
    assert_eq!(case_qr.columns[1].ty, BqType::Float64);
    assert_eq!(
        case_qr.rows[0],
        vec![BqValue::String("a".to_owned()), BqValue::Float64(1.0)]
    );
    assert_eq!(
        case_qr.rows[2],
        vec![BqValue::String("c".to_owned()), BqValue::Float64(2.5)]
    );
}

#[test]
fn fused_scan_early_limit_and_order_by_projection_drop_parity() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA flt;
         CREATE TABLE flt.t AS
           SELECT id, MOD(id, 10) AS k, CONCAT('item_', CAST(id AS STRING)) AS label
           FROM UNNEST(GENERATE_ARRAY(1, 500)) AS id;",
    )
    .unwrap();

    // Early-stop LIMIT + OFFSET with WHERE on borrowed storage rows
    let lim = eng
        .query("SELECT id, label FROM flt.t WHERE k = 3 LIMIT 3 OFFSET 2")
        .unwrap();
    assert_eq!(
        lim.rows,
        vec![
            vec![BqValue::Int64(23), BqValue::String("item_23".to_owned())],
            vec![BqValue::Int64(33), BqValue::String("item_33".to_owned())],
            vec![BqValue::Int64(43), BqValue::String("item_43".to_owned())],
        ]
    );

    // LIMIT 0 returns 0 rows with full schema
    let lim0 = eng
        .query("SELECT id, k FROM flt.t WHERE k = 3 LIMIT 0")
        .unwrap();
    assert_eq!(lim0.rows.len(), 0);
    assert_eq!(lim0.columns.len(), 2);

    // ORDER BY projected columns (drops source rows) vs unprojected column (keeps source rows)
    let ob_proj = eng
        .query("SELECT id, k FROM flt.t WHERE k = 7 ORDER BY id DESC LIMIT 2")
        .unwrap();
    assert_eq!(
        ob_proj.rows,
        vec![
            vec![BqValue::Int64(497), BqValue::Int64(7)],
            vec![BqValue::Int64(487), BqValue::Int64(7)],
        ]
    );

    let ob_unproj = eng
        .query("SELECT label FROM flt.t WHERE k = 7 ORDER BY id DESC LIMIT 2")
        .unwrap();
    assert_eq!(
        ob_unproj.rows,
        vec![
            vec![BqValue::String("item_497".to_owned())],
            vec![BqValue::String("item_487".to_owned())],
        ]
    );

    // Grouped ORDER BY aggregate (must still resolve via grouped bucket, not projected schema)
    let grp_agg_ob = eng
        .query(
            "SELECT k FROM flt.t WHERE id <= 25 GROUP BY k ORDER BY COUNT(k) DESC, k ASC LIMIT 2",
        )
        .unwrap();
    assert_eq!(
        grp_agg_ob.rows,
        vec![vec![BqValue::Int64(1)], vec![BqValue::Int64(2)]]
    );
}

#[test]
fn create_or_replace_resets_history_and_global_history_budget_caps_tables() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA hist").unwrap();

    // Repeated CREATE OR REPLACE TABLE must reset table history to a single snapshot.
    for round in 0..5_i64 {
        eng.exec(&format!(
            "CREATE OR REPLACE TABLE hist.replaced AS \
             SELECT n + {round} AS id FROM UNNEST(GENERATE_ARRAY(1, 200)) AS n"
        ))
        .unwrap();
    }
    let replaced_ref = bq_lite_core::catalog::TableRef::new("local", "hist", "replaced");
    assert_eq!(eng.storage().row_count(&replaced_ref), 200);
    let qr = eng
        .query("SELECT MIN(id), MAX(id) FROM hist.replaced")
        .unwrap();
    assert_eq!(qr.rows[0], vec![BqValue::Int64(5), BqValue::Int64(204)]);

    // Many tables undergoing repeated replaces must stay bounded by the global history row budget.
    for t in 0..20_i64 {
        eng.exec(&format!(
            "CREATE TABLE hist.m_{t} AS SELECT n AS id FROM UNNEST(GENERATE_ARRAY(1, 2000)) AS n"
        ))
        .unwrap();
    }
    for t in 0..20_i64 {
        let tref = bq_lite_core::catalog::TableRef::new("local", "hist", format!("m_{t}"));
        let new_rows: Vec<Vec<BqValue>> = (1..=2000_i64)
            .map(|i| vec![BqValue::Int64(i + 10)])
            .collect();
        eng.storage_mut().replace_rows(&tref, new_rows);
    }
    // Current data for all 20 tables remains intact.
    for t in 0..20_i64 {
        let tref = bq_lite_core::catalog::TableRef::new("local", "hist", format!("m_{t}"));
        assert_eq!(eng.storage().row_count(&tref), 2000);
    }
}

#[test]
fn issue_30_if_case_coalesce_ifnull_reject_incompatible_branch_types() {
    let eng = Engine::new();
    for sql in [
        "SELECT IF(TRUE, 1, 'a') AS x",
        "SELECT IF(FALSE, 1, 'a') AS x",
        "SELECT IF(TRUE, CAST(NULL AS INT64), 'a') AS x",
        "SELECT CASE WHEN TRUE THEN 1 ELSE 'a' END AS x",
        "SELECT COALESCE(1, 'a') AS x",
        "SELECT IFNULL(1, 'a') AS x",
        "SELECT IF(COUNT(*) > 0, 1, 'a') AS x FROM UNNEST([1]) AS n",
        "SELECT COALESCE(MAX(n), 'a') AS x FROM UNNEST([1]) AS n",
    ] {
        let err = eng.query(sql).unwrap_err();
        assert_eq!(
            err.kind,
            BqErrorKind::Query,
            "expected query error for: {sql}"
        );
        assert!(
            err.message.to_ascii_lowercase().contains("supertype"),
            "expected common supertype error for '{sql}', got: {}",
            err.message
        );
    }

    // Compatible branches and untyped NULL still succeed with supertype promotion
    let ok = eng
        .query(
            "SELECT
               IF(TRUE, 1, 2.5) AS a,
               IF(TRUE, 1, NULL) AS b,
               CASE WHEN TRUE THEN 1 ELSE 2.5 END AS c,
               COALESCE(NULL, 1, 2.5) AS d,
               IFNULL(CAST(NULL AS INT64), 2.5) AS e",
        )
        .unwrap();
    assert_eq!(ok.rows[0][0], BqValue::Float64(1.0));
    assert_eq!(ok.rows[0][1], BqValue::Int64(1));
    assert_eq!(ok.rows[0][2], BqValue::Float64(1.0));
    assert_eq!(ok.rows[0][3], BqValue::Float64(1.0));
    assert_eq!(ok.rows[0][4], BqValue::Float64(2.5));
}

#[test]
fn issue_31_date_add_sub_reject_time_parts_on_date() {
    let eng = Engine::new();
    for (sql, part) in [
        (
            "SELECT DATE_ADD(DATE '2026-01-01', INTERVAL 1 HOUR) AS x",
            "HOUR",
        ),
        (
            "SELECT DATE_SUB(DATE '2026-01-01', INTERVAL 2 MINUTE) AS x",
            "MINUTE",
        ),
        (
            "SELECT DATE_ADD(DATE '2026-01-01', INTERVAL 5 SECOND) AS x",
            "SECOND",
        ),
        (
            "SELECT DATE_SUB(DATE '2026-01-01', INTERVAL 10 MILLISECOND) AS x",
            "MILLISECOND",
        ),
        (
            "SELECT DATE_ADD(DATE '2026-01-01', INTERVAL 10 MICROSECOND) AS x",
            "MICROSECOND",
        ),
        (
            "SELECT DATE_ADD(DATE '2026-01-01', INTERVAL 0 HOUR) AS x",
            "HOUR",
        ),
        (
            "SELECT DATE_ADD(DATE '2026-01-01', MAKE_INTERVAL(hour => 1)) AS x",
            "Expected INTERVAL expression",
        ),
    ] {
        let err = eng.query(sql).unwrap_err();
        assert_eq!(
            err.kind,
            BqErrorKind::Query,
            "expected query error for: {sql}"
        );
        assert!(
            err.message.contains(part),
            "expected '{part}' in error for '{sql}', got: {}",
            err.message
        );
    }

    // Valid date parts on DATE and time parts on DATETIME still work
    let ok = eng
        .query(
            "SELECT
               DATE_ADD(DATE '2026-01-01', INTERVAL 1 DAY) AS d1,
               DATE_SUB(DATE '2026-01-15', INTERVAL 1 WEEK) AS d2,
               DATE_ADD(DATETIME '2026-01-01 00:00:00', INTERVAL 1 HOUR) AS dt1",
        )
        .unwrap();
    assert_eq!(ok.rows[0][0].to_string(), "2026-01-02");
    assert_eq!(ok.rows[0][1].to_string(), "2026-01-08");
    assert_eq!(ok.rows[0][2].to_string(), "2026-01-01 01:00:00");
}

#[test]
fn issue_32_timestamp_functions_accept_date_and_datetime_arguments() {
    let eng = Engine::new();
    let qr = eng
        .query(
            "SELECT
               TIMESTAMP_DIFF(DATE '2026-01-02', DATE '2026-01-01', DAY) AS diff_d,
               TIMESTAMP_DIFF(DATETIME '2026-01-02 00:00:00', DATETIME '2026-01-01 00:00:00', DAY) AS diff_dt,
               TIMESTAMP_ADD(DATE '2026-01-01', INTERVAL 1 DAY) AS add_d,
               TIMESTAMP_SUB(DATE '2026-01-02', INTERVAL 1 DAY) AS sub_d,
               TIMESTAMP_TRUNC(DATE '2026-01-15', MONTH) AS trunc_d,
               TIMESTAMP_TRUNC(DATETIME '2026-01-15 12:34:56', DAY) AS trunc_dt,
               TIMESTAMP_ADD(DATETIME '2026-01-01 01:00:00', INTERVAL 2 HOUR) AS add_dt,
               TIMESTAMP_DIFF(TIMESTAMP '2026-01-03 00:00:00 UTC', DATE '2026-01-01', DAY) AS diff_mix",
        )
        .unwrap();
    assert_eq!(qr.rows[0][0], BqValue::Int64(1));
    assert_eq!(qr.rows[0][1], BqValue::Int64(1));
    assert_eq!(qr.rows[0][2].to_string(), "2026-01-02 00:00:00+00");
    assert_eq!(qr.rows[0][3].to_string(), "2026-01-01 00:00:00+00");
    assert_eq!(qr.rows[0][4].to_string(), "2026-01-01 00:00:00+00");
    assert_eq!(qr.rows[0][5].to_string(), "2026-01-15 00:00:00+00");
    assert_eq!(qr.rows[0][6].to_string(), "2026-01-01 03:00:00+00");
    assert_eq!(qr.rows[0][7], BqValue::Int64(2));
}
