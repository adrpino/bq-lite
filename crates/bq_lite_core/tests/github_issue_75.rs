use std::time::Instant;

use bq_lite_core::{BqValue, Engine};

#[test]
fn issue_75_except_and_intersect_50k_rows_are_linear() {
    let mut engine = Engine::new();
    engine.exec("CREATE SCHEMA d").unwrap();
    engine
        .exec(
            "CREATE TABLE d.a AS \
             SELECT n, CAST(n AS STRING) AS s FROM UNNEST(GENERATE_ARRAY(1, 50000)) AS n",
        )
        .unwrap();

    let start = Instant::now();
    let res = engine
        .exec("SELECT COUNT(*) FROM (SELECT * FROM d.a EXCEPT DISTINCT SELECT * FROM d.a WHERE n > 10)")
        .unwrap();
    assert_eq!(res.rows, vec![vec![BqValue::Int64(10)]]);

    let res = engine
        .exec("SELECT COUNT(*) FROM (SELECT * FROM d.a INTERSECT DISTINCT SELECT * FROM d.a WHERE n <= 25000)")
        .unwrap();
    assert_eq!(res.rows, vec![vec![BqValue::Int64(25_000)]]);

    let res = engine
        .exec("SELECT COUNT(*) FROM (SELECT * FROM d.a EXCEPT ALL SELECT * FROM d.a WHERE n > 10)")
        .unwrap();
    assert_eq!(res.rows, vec![vec![BqValue::Int64(10)]]);

    let res = engine
        .exec("SELECT COUNT(*) FROM (SELECT * FROM d.a INTERSECT ALL SELECT * FROM d.a WHERE n <= 25000)")
        .unwrap();
    assert_eq!(res.rows, vec![vec![BqValue::Int64(25_000)]]);

    assert!(
        start.elapsed().as_secs() < 5,
        "four 50k set-op queries took {:?} (expected < 5s with hash multiset)",
        start.elapsed()
    );
}

#[test]
fn issue_75_except_and_intersect_multiplicity_and_nulls() {
    let mut engine = Engine::new();

    // EXCEPT DISTINCT deduplicates left and treats NULL = NULL
    let res = engine
        .exec(
            "SELECT x FROM ( \
                SELECT x FROM UNNEST([1, 1, 2, 3, NULL, NULL]) AS x \
                EXCEPT DISTINCT \
                SELECT x FROM UNNEST([2, NULL]) AS x \
             ) ORDER BY x",
        )
        .unwrap();
    assert_eq!(
        res.rows,
        vec![vec![BqValue::Int64(1)], vec![BqValue::Int64(3)]]
    );

    // EXCEPT ALL subtracts multiplicity (3 copies - 1 copy = 2 copies; 2 NULLs - 1 NULL = 1 NULL)
    let res = engine
        .exec(
            "SELECT x FROM ( \
                SELECT x FROM UNNEST([1, 1, 1, 2, NULL, NULL]) AS x \
                EXCEPT ALL \
                SELECT x FROM UNNEST([1, 2, 2, NULL]) AS x \
             ) ORDER BY x NULLS FIRST",
        )
        .unwrap();
    assert_eq!(
        res.rows,
        vec![
            vec![BqValue::Null],
            vec![BqValue::Int64(1)],
            vec![BqValue::Int64(1)],
        ]
    );

    // INTERSECT DISTINCT keeps one copy of each common value including NULL
    let res = engine
        .exec(
            "SELECT x FROM ( \
                SELECT x FROM UNNEST([1, 1, 2, NULL, NULL]) AS x \
                INTERSECT DISTINCT \
                SELECT x FROM UNNEST([1, 3, NULL]) AS x \
             ) ORDER BY x NULLS FIRST",
        )
        .unwrap();
    assert_eq!(res.rows, vec![vec![BqValue::Null], vec![BqValue::Int64(1)]]);

    // INTERSECT ALL keeps min(left_count, right_count) copies
    let res = engine
        .exec(
            "SELECT x FROM ( \
                SELECT x FROM UNNEST([1, 1, 1, 2, NULL, NULL]) AS x \
                INTERSECT ALL \
                SELECT x FROM UNNEST([1, 1, NULL]) AS x \
             ) ORDER BY x NULLS FIRST",
        )
        .unwrap();
    assert_eq!(
        res.rows,
        vec![
            vec![BqValue::Null],
            vec![BqValue::Int64(1)],
            vec![BqValue::Int64(1)],
        ]
    );

    // Empty inputs
    let res = engine
        .exec(
            "SELECT x FROM UNNEST([1]) AS x WHERE FALSE \
             EXCEPT DISTINCT SELECT 1 AS x",
        )
        .unwrap();
    assert_eq!(res.rows, Vec::<Vec<BqValue>>::new());

    let res = engine
        .exec(
            "SELECT 1 AS x INTERSECT DISTINCT \
             SELECT x FROM UNNEST([1]) AS x WHERE FALSE",
        )
        .unwrap();
    assert_eq!(res.rows, Vec::<Vec<BqValue>>::new());
}
