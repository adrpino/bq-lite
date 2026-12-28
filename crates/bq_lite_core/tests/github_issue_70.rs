use std::time::Instant;

use bq_lite_core::{BqValue, Engine};

#[test]
fn issue_70_update_from_single_and_multi_key_correctness() {
    let mut engine = Engine::new();
    engine.exec("CREATE SCHEMA d").unwrap();
    engine
        .exec("CREATE TABLE d.target (k1 INT64, k2 STRING, v INT64)")
        .unwrap();
    engine
        .exec(
            "INSERT INTO d.target VALUES \
             (1, 'a', 10), (1, 'b', 20), (2, 'a', 30), (NULL, 'a', 40), (3, NULL, 50)",
        )
        .unwrap();
    engine
        .exec("CREATE TABLE d.src (k1 INT64, k2 STRING, v INT64, active BOOL)")
        .unwrap();
    engine
        .exec(
            "INSERT INTO d.src VALUES \
             (1, 'a', 100, TRUE), (1, 'b', 200, FALSE), (2, 'a', 300, TRUE), \
             (NULL, 'a', 400, TRUE), (3, NULL, 500, TRUE)",
        )
        .unwrap();

    // Multi-key equi-join with extra non-equi AND predicate + NULL keys must not match.
    let res = engine
        .exec(
            "UPDATE d.target t SET v = s.v \
             FROM d.src s \
             WHERE t.k1 = s.k1 AND t.k2 = s.k2 AND s.active = TRUE",
        )
        .unwrap();
    assert_eq!(res.rows_affected, 2);

    let rows = engine
        .exec("SELECT k1, k2, v FROM d.target ORDER BY k1 NULLS LAST, k2 NULLS LAST")
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        vec![
            vec![
                BqValue::Int64(1),
                BqValue::String("a".into()),
                BqValue::Int64(100)
            ],
            vec![
                BqValue::Int64(1),
                BqValue::String("b".into()),
                BqValue::Int64(20)
            ],
            vec![
                BqValue::Int64(2),
                BqValue::String("a".into()),
                BqValue::Int64(300)
            ],
            vec![BqValue::Int64(3), BqValue::Null, BqValue::Int64(50)],
            vec![
                BqValue::Null,
                BqValue::String("a".into()),
                BqValue::Int64(40)
            ],
        ]
    );
}

#[test]
fn issue_70_update_from_multi_match_error_and_returning() {
    let mut engine = Engine::new();
    engine.exec("CREATE SCHEMA d").unwrap();
    engine.exec("CREATE TABLE d.t (k INT64, v INT64)").unwrap();
    engine
        .exec("INSERT INTO d.t VALUES (1, 10), (2, 20)")
        .unwrap();
    engine
        .exec("CREATE TABLE d.s_dup (k INT64, v INT64)")
        .unwrap();
    engine
        .exec("INSERT INTO d.s_dup VALUES (1, 100), (1, 101)")
        .unwrap();

    // Multiple source rows matching the same target key must still fail with BigQuery's error.
    let err = engine
        .exec("UPDATE d.t t SET v = s.v FROM d.s_dup s WHERE t.k = s.k")
        .unwrap_err();
    assert!(
        err.to_string().contains("at most one joined row"),
        "unexpected error: {err}"
    );

    // Non-equi predicate fallback (<) works.
    engine
        .exec("CREATE TABLE d.s_one (k INT64, v INT64)")
        .unwrap();
    engine.exec("INSERT INTO d.s_one VALUES (2, 200)").unwrap();
    let updated = engine
        .exec("UPDATE d.t t SET v = s.v FROM d.s_one s WHERE t.k < s.k")
        .unwrap();
    assert_eq!(updated.rows_affected, 1);
    let ret = engine.query("SELECT k, v FROM d.t WHERE v = 200").unwrap();
    assert_eq!(ret.rows, vec![vec![BqValue::Int64(1), BqValue::Int64(200)]]);
}

#[test]
fn issue_70_delete_using_and_merge_hash_match() {
    let mut engine = Engine::new();
    engine.exec("CREATE SCHEMA d").unwrap();
    engine
        .exec("CREATE TABLE d.big AS SELECT n AS k, n * 10 AS v FROM UNNEST(GENERATE_ARRAY(1, 5000)) AS n")
        .unwrap();
    engine
        .exec("CREATE TABLE d.del AS SELECT n AS k FROM UNNEST(GENERATE_ARRAY(1, 2000)) AS n")
        .unwrap();

    let del_res = engine
        .exec("DELETE FROM d.big b USING d.del s WHERE b.k = s.k")
        .unwrap();
    assert_eq!(del_res.rows_affected, 2000);

    let cnt = engine.exec("SELECT COUNT(*) FROM d.big").unwrap().rows;
    assert_eq!(cnt, vec![vec![BqValue::Int64(3000)]]);

    engine
        .exec("CREATE TABLE d.m_src AS SELECT n AS k, -n AS v FROM UNNEST(GENERATE_ARRAY(2001, 4000)) AS n")
        .unwrap();
    let merge_res = engine
        .exec(
            "MERGE d.big b USING d.m_src s ON b.k = s.k \
             WHEN MATCHED THEN UPDATE SET v = s.v \
             WHEN NOT MATCHED THEN INSERT (k, v) VALUES (s.k, s.v)",
        )
        .unwrap();
    assert_eq!(merge_res.rows_affected, 2000);

    let check = engine
        .exec("SELECT MIN(v), MAX(v), COUNT(*) FROM d.big")
        .unwrap()
        .rows;
    assert_eq!(
        check,
        vec![vec![
            BqValue::Int64(-4000),
            BqValue::Int64(50000),
            BqValue::Int64(3000),
        ]]
    );
}

#[test]
fn issue_70_update_from_large_join_is_not_nested_loop() {
    // 50,000 target rows x 5,000 source rows = 250,000,000 pairs if nested-looped.
    // With hash matching this completes in a fraction of a second even in debug mode.
    let mut engine = Engine::new();
    engine.exec("CREATE SCHEMA d").unwrap();
    engine
        .exec(
            "CREATE TABLE d.big AS SELECT n AS k, 0 AS v FROM UNNEST(GENERATE_ARRAY(1, 50000)) AS n",
        )
        .unwrap();
    engine
        .exec(
            "CREATE TABLE d.small AS SELECT n AS k, n * 3 AS v FROM UNNEST(GENERATE_ARRAY(1, 5000)) AS n",
        )
        .unwrap();

    let t0 = Instant::now();
    let res = engine
        .exec("UPDATE d.big b SET v = s.v FROM d.small s WHERE b.k = s.k")
        .unwrap();
    let elapsed = t0.elapsed();

    assert_eq!(res.rows_affected, 5000);
    assert!(
        elapsed.as_secs() < 5,
        "UPDATE ... FROM 50k x 5k took {elapsed:?} (expected < 5s)"
    );

    let sum = engine.exec("SELECT SUM(v) FROM d.big").unwrap().rows;
    // sum(1..=5000) * 3 = 12_502_500 * 3 = 37_507_500
    assert_eq!(sum, vec![vec![BqValue::Int64(37_507_500)]]);
}
