use std::time::Instant;

use bq_lite_core::{BqValue, Engine};

#[test]
fn issue_73_hash_join_on_computed_keys_if_case_in_between_like() {
    let mut engine = Engine::new();
    engine.exec("CREATE SCHEMA d").unwrap();
    engine
        .exec(
            "CREATE TABLE d.a AS \
             SELECT CAST(n AS STRING) AS k, \
                    IF(MOD(n, 2) = 0, CAST(n AS STRING), NULL) AS k2, \
                    n \
             FROM UNNEST(GENERATE_ARRAY(1, 50000)) AS n",
        )
        .unwrap();
    engine
        .exec(
            "CREATE TABLE d.b AS \
             SELECT CAST(n AS STRING) AS k, n AS v \
             FROM UNNEST(GENERATE_ARRAY(1, 50000)) AS n",
        )
        .unwrap();

    // Exact issue #73 repro: IF(a.k2 IS NULL, a.k, a.k2)
    let t0 = Instant::now();
    let res = engine
        .exec(
            "SELECT COUNT(*), SUM(b.v) FROM d.a LEFT JOIN d.b ON b.k = IF(a.k2 IS NULL, a.k, a.k2)",
        )
        .unwrap();
    let elapsed_if = t0.elapsed();
    assert_eq!(
        res.rows,
        vec![vec![BqValue::Int64(50_000), BqValue::Int64(1_250_025_000)]]
    );
    assert!(
        elapsed_if.as_secs() < 5,
        "LEFT JOIN on IF(... IS NULL ...) took {elapsed_if:?} (expected < 5s)"
    );

    // CASE WHEN + BETWEEN + IN + LIKE computed join key
    let t1 = Instant::now();
    let res_case = engine
        .exec(
            "SELECT COUNT(*) FROM d.a JOIN d.b ON b.k = \
             CASE WHEN a.n BETWEEN 1 AND 10000 THEN a.k \
                  WHEN a.n IN (10001, 10002) THEN a.k \
                  WHEN a.k LIKE '2%' THEN a.k \
                  ELSE a.k END",
        )
        .unwrap();
    let elapsed_case = t1.elapsed();
    assert_eq!(res_case.rows, vec![vec![BqValue::Int64(50_000)]]);
    assert!(
        elapsed_case.as_secs() < 5,
        "JOIN on CASE/BETWEEN/IN/LIKE key took {elapsed_case:?} (expected < 5s)"
    );
}

#[test]
fn issue_73_computed_key_mixed_sides_still_correct() {
    // When an expression references BOTH sides, it must safely fall back to nested loop
    // without misclassifying or producing wrong results.
    let mut engine = Engine::new();
    engine.exec("CREATE SCHEMA d").unwrap();
    engine.exec("CREATE TABLE d.a (id INT64, x INT64)").unwrap();
    engine
        .exec("INSERT INTO d.a VALUES (1, 10), (2, 20), (3, 30)")
        .unwrap();
    engine.exec("CREATE TABLE d.b (id INT64, y INT64)").unwrap();
    engine
        .exec("INSERT INTO d.b VALUES (1, 10), (2, 25), (3, 30)")
        .unwrap();

    let res = engine
        .exec("SELECT a.id FROM d.a JOIN d.b ON a.id = IF(b.y = a.x, b.id, -1) ORDER BY a.id")
        .unwrap();
    assert_eq!(
        res.rows,
        vec![vec![BqValue::Int64(1)], vec![BqValue::Int64(3)]]
    );
}
