use bq_lite_core::types::BqValue;
use bq_lite_core::Engine;

fn exec(engine: &mut Engine, sql: &str) {
    let res = engine.exec(sql);
    assert!(res.is_ok(), "SQL failed ({sql}): {:?}", res.err());
}

fn i64_scalar(engine: &Engine, sql: &str) -> i64 {
    let res = engine.query(sql);
    assert!(res.is_ok(), "query failed ({sql}): {:?}", res.err());
    if let Ok(qr) = res {
        if let Some(BqValue::Int64(n)) = qr.rows.first().and_then(|r| r.first()) {
            return *n;
        }
    }
    0
}

fn setup_t4000(engine: &mut Engine) {
    exec(engine, "CREATE SCHEMA IF NOT EXISTS d");
    exec(
        engine,
        "CREATE OR REPLACE TABLE d.t4000 AS \
         SELECT x AS id, MOD(x, 1000) AS g, CAST(x AS STRING) AS s, \
                MOD(x * 7919, 4000) AS r, \
                IF(MOD(x, 10) = 0, NULL, MOD(x * 31, 4000)) AS k \
         FROM UNNEST(GENERATE_ARRAY(1, 4000)) x",
    );
}

#[test]
fn issue_133_4k_streaming_and_materialized_joins_match_expected() {
    let mut engine = Engine::new();
    setup_t4000(&mut engine);

    let baseline_null_safe = i64_scalar(
        &engine,
        "SELECT COUNT(*) FROM d.t4000 a JOIN d.t4000 b ON IFNULL(a.k, -1) = IFNULL(b.k, -1)",
    );
    assert_eq!(baseline_null_safe, 163_600);

    // Streaming path (base tables)
    let not_distinct = i64_scalar(
        &engine,
        "SELECT COUNT(*) FROM d.t4000 a JOIN d.t4000 b ON a.k IS NOT DISTINCT FROM b.k",
    );
    assert_eq!(not_distinct, baseline_null_safe);

    let eq_or_both_null = i64_scalar(
        &engine,
        "SELECT COUNT(*) FROM d.t4000 a JOIN d.t4000 b \
         ON a.k = b.k OR (a.k IS NULL AND b.k IS NULL)",
    );
    assert_eq!(eq_or_both_null, baseline_null_safe);

    // a.s = b.s matches 4000 pairs (a.id = b.id).
    // a.id = b.r matches 3999 pairs (r = MOD(x*7919, 4000) is a bijection on 0..3999,
    // so r in 1..3999 each hits one a.id, while r=0 hits none).
    // Overlap where a.id = b.id AND a.id = MOD(a.id * 7919, 4000) => 7918*x = 0 mod 4000
    // => 3959*x = 0 mod 2000 => x in {2000, 4000}, but r(4000)=0 != 4000, so only x=2000 overlaps.
    // Total distinct pairs = 4000 + 3999 - 1 = 7998.
    let or_equi = i64_scalar(
        &engine,
        "SELECT COUNT(*) FROM d.t4000 a JOIN d.t4000 b ON a.id = b.r OR a.s = b.s",
    );
    assert_eq!(or_equi, 7_998);

    // Materialized hash-join path (subqueries bypass streaming ChunkSource)
    let mat_not_distinct = i64_scalar(
        &engine,
        "WITH t AS (SELECT * FROM d.t4000) \
         SELECT COUNT(*) FROM t a JOIN t b ON a.k IS NOT DISTINCT FROM b.k",
    );
    assert_eq!(mat_not_distinct, baseline_null_safe);

    let mat_eq_or_null = i64_scalar(
        &engine,
        "WITH t AS (SELECT * FROM d.t4000) \
         SELECT COUNT(*) FROM t a JOIN t b ON (b.k IS NULL AND a.k IS NULL) OR b.k = a.k",
    );
    assert_eq!(mat_eq_or_null, baseline_null_safe);

    let mat_or_equi = i64_scalar(
        &engine,
        "WITH t AS (SELECT * FROM d.t4000) \
         SELECT COUNT(*) FROM t a JOIN t b ON a.id = b.r OR a.s = b.s",
    );
    assert_eq!(mat_or_equi, 7_998);
}

#[test]
fn issue_133_nan_semantics_not_distinct_vs_eq_or_null() {
    let mut engine = Engine::new();
    exec(&mut engine, "CREATE SCHEMA IF NOT EXISTS d");
    // >8 rows per side so 12*12 = 144 > 64 triggers materialized hash join as well as streaming.
    exec(
        &mut engine,
        "CREATE OR REPLACE TABLE d.floats AS \
         SELECT id, CASE \
           WHEN id IN (1, 2) THEN CAST('NaN' AS FLOAT64) \
           WHEN id IN (3, 4) THEN NULL \
           ELSE CAST(id AS FLOAT64) END AS f \
         FROM UNNEST(GENERATE_ARRAY(1, 12)) id",
    );

    // IS NOT DISTINCT FROM: 2 NaNs match (2*2=4), 2 NULLs match (2*2=4), 8 distinct numbers (8) => 16
    assert_eq!(
        i64_scalar(
            &engine,
            "SELECT COUNT(*) FROM d.floats a JOIN d.floats b ON a.f IS NOT DISTINCT FROM b.f"
        ),
        16
    );
    assert_eq!(
        i64_scalar(
            &engine,
            "WITH t AS (SELECT * FROM d.floats) \
             SELECT COUNT(*) FROM t a JOIN t b ON a.f IS NOT DISTINCT FROM b.f"
        ),
        16
    );

    // x = y OR (x IS NULL AND y IS NULL): NaN does NOT match NaN (0), 2 NULLs match (4), 8 numbers (8) => 12
    assert_eq!(
        i64_scalar(
            &engine,
            "SELECT COUNT(*) FROM d.floats a JOIN d.floats b \
             ON a.f = b.f OR (a.f IS NULL AND b.f IS NULL)"
        ),
        12
    );
    assert_eq!(
        i64_scalar(
            &engine,
            "WITH t AS (SELECT * FROM d.floats) \
             SELECT COUNT(*) FROM t a JOIN t b \
             ON a.f = b.f OR (a.f IS NULL AND b.f IS NULL)"
        ),
        12
    );
}

#[test]
fn issue_133_outer_joins_dedup_and_residuals() {
    let mut engine = Engine::new();
    exec(&mut engine, "CREATE SCHEMA IF NOT EXISTS d");
    exec(
        &mut engine,
        "CREATE OR REPLACE TABLE d.l AS \
         SELECT x AS id, IF(x <= 3, NULL, x) AS k, MOD(x, 4) AS g \
         FROM UNNEST(GENERATE_ARRAY(1, 12)) x",
    );
    exec(
        &mut engine,
        "CREATE OR REPLACE TABLE d.r AS \
         SELECT x AS id, IF(x <= 2, NULL, x + 5) AS k, MOD(x, 4) + 10 AS g \
         FROM UNNEST(GENERATE_ARRAY(1, 12)) x",
    );

    // Compare streaming and materialized hash-join paths directly against nested-loop
    // (forcing nested-loop via an always-false non-equi OR branch `OR (a.id < 0 AND b.id < 0)`).
    for (join_type, on_clause) in [
        ("LEFT JOIN", "a.k IS NOT DISTINCT FROM b.k"),
        ("RIGHT JOIN", "a.k IS NOT DISTINCT FROM b.k"),
        ("FULL OUTER JOIN", "a.k IS NOT DISTINCT FROM b.k"),
        ("LEFT JOIN", "a.k = b.k OR (a.k IS NULL AND b.k IS NULL)"),
        ("LEFT JOIN", "a.id = b.id OR a.k = b.k"),
        ("RIGHT JOIN", "a.id = b.id OR a.k = b.k"),
        ("FULL OUTER JOIN", "a.id = b.id OR a.k = b.k"),
        ("JOIN", "(a.id = b.id OR a.k = b.k) AND a.id < 10"),
        (
            "JOIN",
            "(a.id = b.id AND a.id <= 5) OR a.k IS NOT DISTINCT FROM b.k",
        ),
        ("JOIN", "a.id = b.id OR a.k = b.k OR a.g = b.g - 10"),
    ] {
        let ref_sql = format!(
            "SELECT COUNT(*) FROM d.l a {join_type} d.r b \
             ON ({on_clause}) OR (a.id < 0 AND b.id < 0)"
        );
        let stream_sql = format!("SELECT COUNT(*) FROM d.l a {join_type} d.r b ON {on_clause}");
        let mat_sql = format!(
            "WITH l AS (SELECT * FROM d.l), r AS (SELECT * FROM d.r) \
             SELECT COUNT(*) FROM l a {join_type} r b ON {on_clause}"
        );
        let expected = i64_scalar(&engine, &ref_sql);
        assert_eq!(
            i64_scalar(&engine, &stream_sql),
            expected,
            "stream: {stream_sql}"
        );
        assert_eq!(i64_scalar(&engine, &mat_sql), expected, "mat: {mat_sql}");
    }
}

#[test]
fn issue_133_unhashable_array_not_distinct_and_dml_merge() {
    let mut engine = Engine::new();
    exec(&mut engine, "CREATE SCHEMA IF NOT EXISTS d");
    exec(
        &mut engine,
        "CREATE OR REPLACE TABLE d.arrs AS \
         SELECT id, IF(id <= 2, NULL, [id, id + 1]) AS a \
         FROM UNNEST(GENERATE_ARRAY(1, 10)) id",
    );
    // 2 NULLs match (2*2=4) + 8 distinct arrays (8) = 12
    assert_eq!(
        i64_scalar(
            &engine,
            "SELECT COUNT(*) FROM d.arrs x JOIN d.arrs y ON x.a IS NOT DISTINCT FROM y.a"
        ),
        12
    );

    // DML MERGE with IS NOT DISTINCT FROM
    exec(
        &mut engine,
        "CREATE OR REPLACE TABLE d.tgt AS \
         SELECT IF(x = 1, NULL, x) AS k, x AS v FROM UNNEST(GENERATE_ARRAY(1, 20)) x",
    );
    exec(
        &mut engine,
        "CREATE OR REPLACE TABLE d.src AS \
         SELECT IF(x = 1, NULL, x) AS k, x * 10 AS v FROM UNNEST(GENERATE_ARRAY(1, 5)) x",
    );
    exec(
        &mut engine,
        "MERGE d.tgt t USING d.src s ON t.k IS NOT DISTINCT FROM s.k \
         WHEN MATCHED THEN UPDATE SET v = s.v",
    );
    assert_eq!(
        i64_scalar(&engine, "SELECT v FROM d.tgt WHERE k IS NULL"),
        10
    );
}
