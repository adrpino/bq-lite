use std::time::Instant;

use bq_lite_core::types::BqValue;
use bq_lite_core::Engine;

fn exec(engine: &mut Engine, sql: &str) {
    let res = engine.exec(sql);
    assert!(res.is_ok(), "SQL failed ({sql}): {:?}", res.err());
}

fn query_one_i64(engine: &Engine, sql: &str) -> i64 {
    let res = engine.query(sql);
    assert!(res.is_ok(), "query failed ({sql}): {:?}", res.err());
    if let Ok(qr) = res {
        if let Some(BqValue::Int64(n)) = qr.rows.first().and_then(|r| r.first()) {
            return *n;
        }
    }
    0
}

#[test]
fn issue_132_correlated_scalar_and_array_subqueries_at_4k_rows() {
    let mut engine = Engine::new();
    exec(&mut engine, "CREATE SCHEMA d");
    exec(
        &mut engine,
        "CREATE TABLE d.t4000 AS
         SELECT
           x AS id,
           MOD(x, 1000) AS g,
           CAST(x AS STRING) AS s,
           MOD(x * 7919, 4000) AS r,
           IF(MOD(x, 10) = 0, NULL, MOD(x * 31, 4000)) AS k
         FROM UNNEST(GENERATE_ARRAY(1, 4000)) x",
    );

    let start = Instant::now();

    // 1. Repro SELECT MAX(...) correlated scalar subquery vs LEFT JOIN + GROUP BY.
    let sub_max = query_one_i64(
        &engine,
        "SELECT COUNT(m) FROM (
           SELECT (SELECT MAX(b.id) FROM d.t4000 b WHERE b.r = a.id) AS m
           FROM d.t4000 a
         )",
    );
    let join_max = query_one_i64(
        &engine,
        "SELECT COUNT(m.x)
         FROM d.t4000 a
         LEFT JOIN (SELECT r, MAX(id) AS x FROM d.t4000 GROUP BY r) m
           ON m.r = a.id",
    );
    assert_eq!(sub_max, join_max);

    // 2. Correlated scalar subquery in WHERE.
    let where_sub = query_one_i64(
        &engine,
        "SELECT COUNT(*) FROM d.t4000 a
         WHERE a.r = (SELECT MAX(b.r) FROM d.t4000 b WHERE b.g = a.g)",
    );
    let where_join = query_one_i64(
        &engine,
        "SELECT COUNT(*) FROM d.t4000 a
         JOIN (SELECT g, MAX(r) AS mr FROM d.t4000 GROUP BY g) m
           ON m.g = a.g AND a.r = m.mr",
    );
    assert_eq!(where_sub, where_join);

    // 3. Correlated ARRAY(SELECT ...) subquery.
    let arr_sub = query_one_i64(
        &engine,
        "SELECT SUM(ARRAY_LENGTH(ARRAY(SELECT b.id FROM d.t4000 b WHERE b.g = a.g)))
         FROM d.t4000 a",
    );
    assert_eq!(arr_sub, 16_000);

    // 4. Correlated COUNT(*) subquery (including NULL keys returning 0).
    let cnt_sub = query_one_i64(
        &engine,
        "SELECT SUM((SELECT COUNT(*) FROM d.t4000 b WHERE b.r = a.k))
         FROM d.t4000 a",
    );
    let cnt_join = query_one_i64(
        &engine,
        "SELECT SUM(COALESCE(m.c, 0))
         FROM d.t4000 a
         LEFT JOIN (SELECT r, COUNT(*) AS c FROM d.t4000 GROUP BY r) m
           ON m.r = a.k",
    );
    assert_eq!(cnt_sub, cnt_join);

    // 5. Latest-value-per-row with ORDER BY ... DESC LIMIT 1 and residual predicate.
    let latest_sub = query_one_i64(
        &engine,
        "SELECT SUM(COALESCE(
           (SELECT b.id FROM d.t4000 b WHERE b.g = a.g AND b.id <= a.id ORDER BY b.id DESC LIMIT 1),
           0
         )) FROM d.t4000 a",
    );
    assert_eq!(latest_sub, 4000 * 4001 / 2);

    assert!(
        start.elapsed().as_secs_f64() < 5.0,
        "4k-row correlated scalar/ARRAY subqueries should stay O(n), took {:?}",
        start.elapsed()
    );
}

fn setup_edge_engine() -> Engine {
    let mut engine = Engine::new();
    exec(&mut engine, "CREATE SCHEMA e");
    exec(
        &mut engine,
        "CREATE TABLE e.outer_t (id INT64, g INT64, s INT64, f FLOAT64)",
    );
    exec(
        &mut engine,
        "INSERT INTO e.outer_t VALUES
           (1, 10, 1, 10.0),
           (2, 20, 2, 20.0),
           (3, 99, 3, 99.0),
           (4, NULL, NULL, NULL)",
    );
    exec(
        &mut engine,
        "CREATE TABLE e.inner_t (g INT64, s INT64, v STRING, ord INT64)",
    );
    exec(
        &mut engine,
        "INSERT INTO e.inner_t VALUES
           (10, 1, 'a', 1),
           (10, 1, NULL, 2),
           (20, 2, 'b', 5),
           (20, 2, 'b', 6),
           (500, 500, 'dup1', 1),
           (500, 500, 'dup2', 2)",
    );
    exec(&mut engine, "CREATE TABLE e.empty_t (g INT64, v INT64)");
    engine
}

#[test]
fn issue_132_empty_null_and_deferred_cardinality_errors() {
    let engine = setup_edge_engine();

    // Empty inner table: COUNT(*) -> 0, MAX -> NULL, non-agg -> NULL, ARRAY -> [].
    let empty_res = engine
        .query(
            "SELECT
               (SELECT COUNT(*) FROM e.empty_t b WHERE b.g = a.g),
               (SELECT MAX(b.v) FROM e.empty_t b WHERE b.g = a.g),
               (SELECT b.v FROM e.empty_t b WHERE b.g = a.g),
               ARRAY_LENGTH(ARRAY(SELECT b.v FROM e.empty_t b WHERE b.g = a.g))
             FROM e.outer_t a WHERE a.id = 1",
        )
        .expect("empty inner");
    assert_eq!(
        empty_res.rows[0],
        vec![
            BqValue::Int64(0),
            BqValue::Null,
            BqValue::Null,
            BqValue::Int64(0),
        ]
    );

    // NULL outer key: COUNT(*) -> 0, MAX -> NULL, ARRAY -> [].
    let null_res = engine
        .query(
            "SELECT
               (SELECT COUNT(*) FROM e.inner_t b WHERE b.g = a.g),
               (SELECT MAX(b.ord) FROM e.inner_t b WHERE b.g = a.g),
               ARRAY_LENGTH(ARRAY(SELECT b.v FROM e.inner_t b WHERE b.g = a.g))
             FROM e.outer_t a WHERE a.id = 4",
        )
        .expect("null outer key");
    assert_eq!(
        null_res.rows[0],
        vec![BqValue::Int64(0), BqValue::Null, BqValue::Int64(0)]
    );

    // Deferred TooManyRows: inner_t has duplicate g=500, but outer_t does not probe g=500;
    // g=20 has two identical 'b' rows so DISTINCT collapses it to 1 row.
    let ok_res = engine
        .query(
            "SELECT
               a.id,
               (SELECT DISTINCT b.v FROM e.inner_t b WHERE b.g = a.g)
             FROM e.outer_t a
             WHERE a.id IN (2, 3, 4)
             ORDER BY a.id",
        )
        .expect("unprobed dup should not fail");
    assert_eq!(
        ok_res.rows,
        vec![
            vec![BqValue::Int64(2), BqValue::String("b".to_string())],
            vec![BqValue::Int64(3), BqValue::Null],
            vec![BqValue::Int64(4), BqValue::Null],
        ]
    );

    // Probing a duplicate key without DISTINCT/LIMIT 1 must raise the semantic error.
    let err = engine
        .query(
            "SELECT (SELECT b.v FROM e.inner_t b WHERE b.g = a.g)
             FROM e.outer_t a WHERE a.id = 1",
        )
        .expect_err("duplicate scalar row must error");
    assert!(
        err.to_string().contains("more than one element"),
        "unexpected error: {err}"
    );
}

#[test]
fn issue_132_array_options_multi_key_alias_collision_and_type_errors() {
    let engine = setup_edge_engine();

    // ARRAY preserves NULL elements, supports ORDER BY + LIMIT + OFFSET, and SELECT AS STRUCT.
    let arr_res = engine
        .query(
            "SELECT
               ARRAY(SELECT b.v FROM e.inner_t b WHERE b.g = a.g ORDER BY b.ord ASC),
               ARRAY(SELECT b.ord FROM e.inner_t b WHERE b.g = a.g ORDER BY b.ord DESC LIMIT 1 OFFSET 1),
               ARRAY_LENGTH(ARRAY(SELECT AS STRUCT b.v, b.ord FROM e.inner_t b WHERE b.g = a.g))
             FROM e.outer_t a WHERE a.id = 1",
        )
        .expect("array options");
    assert_eq!(
        arr_res.rows[0],
        vec![
            BqValue::Array(vec![BqValue::String("a".to_string()), BqValue::Null]),
            BqValue::Array(vec![BqValue::Int64(1)]),
            BqValue::Int64(2),
        ]
    );

    // Multi-key, cross-type INT64 = FLOAT64, alias/column collision (`s.s = a.s`), LIMIT 0,
    // and outer reference inside projection (falls back safely).
    let misc_res = engine
        .query(
            "SELECT
               (SELECT MAX(b.ord) FROM e.inner_t b WHERE b.g = a.g AND b.s = a.s),
               (SELECT MAX(b.ord) FROM e.inner_t b WHERE b.g = a.f),
               (SELECT MAX(s.ord) FROM e.inner_t s WHERE s.s = a.s),
               (SELECT COUNT(*) FROM e.inner_t b WHERE b.g = a.g LIMIT 0),
               (SELECT MAX(b.ord) + a.id FROM e.inner_t b WHERE b.g = a.g)
             FROM e.outer_t a WHERE a.id = 2",
        )
        .expect("misc edge cases");
    assert_eq!(
        misc_res.rows[0],
        vec![
            BqValue::Int64(6),
            BqValue::Int64(6),
            BqValue::Int64(6),
            BqValue::Null,
            BqValue::Int64(8),
        ]
    );

    // Type mismatch STRING = INT64 on equi-correlated probe must still raise an error.
    let type_err = engine
        .query(
            "SELECT (SELECT MAX(b.ord) FROM e.inner_t b WHERE b.v = a.id)
             FROM e.outer_t a WHERE a.id = 1",
        )
        .expect_err("type mismatch must error");
    assert_ne!(type_err.to_string(), "");
}
