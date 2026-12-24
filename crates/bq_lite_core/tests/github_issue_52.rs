use std::time::Instant;

use bq_lite_core::{BqValue, Engine};

fn issue_52_array_self_join_sql(n: usize) -> String {
    format!(
        "SELECT ( \
           SELECT COUNT(*) \
           FROM UNNEST(s.items) a \
           JOIN UNNEST(s.items) b ON a.k = b.k AND a.d < b.d \
         ) AS cnt \
         FROM ( \
           SELECT ARRAY_AGG(STRUCT(MOD(i, DIV({n}, 6)) AS k, MOD(i, 6) AS d)) AS items \
           FROM UNNEST(GENERATE_ARRAY(0, {n} - 1)) AS i \
         ) s"
    )
}

fn issue_52_table_self_join_sql(n: usize) -> String {
    format!(
        "WITH t AS ( \
           SELECT MOD(i, DIV({n}, 6)) AS k, MOD(i, 6) AS d \
           FROM UNNEST(GENERATE_ARRAY(0, {n} - 1)) AS i \
         ) \
         SELECT COUNT(*) AS cnt FROM t a JOIN t b ON a.k = b.k AND a.d < b.d"
    )
}

#[test]
fn issue_52_correlated_unnest_self_join_uses_hash_join() {
    let eng = Engine::new();
    for (n, expected) in [
        (600_usize, 1_200_i64),
        (3_000, 6_000),
        (6_000, 12_000),
        (18_000, 0),
        (18_006, 45_015),
    ] {
        let t0 = Instant::now();
        let qr_arr = eng
            .query(&issue_52_array_self_join_sql(n))
            .expect("array self-join failed");
        let elapsed_arr = t0.elapsed();

        let t1 = Instant::now();
        let qr_tbl = eng
            .query(&issue_52_table_self_join_sql(n))
            .expect("table self-join failed");
        let elapsed_tbl = t1.elapsed();

        assert_eq!(qr_arr.rows, vec![vec![BqValue::Int64(expected)]]);
        assert_eq!(qr_tbl.rows, qr_arr.rows);
        eprintln!(
            "n={n}: array_self_join={elapsed_arr:?}, table_self_join={elapsed_tbl:?}, result={expected}"
        );
    }
}

#[test]
fn issue_52_scalar_unnest_join_and_left_join_and_using() {
    let eng = Engine::new();

    // Scalar UNNEST equi-join
    let qr = eng
        .query(
            "SELECT COUNT(*) FROM UNNEST(GENERATE_ARRAY(1, 500)) a \
             JOIN UNNEST(GENERATE_ARRAY(251, 750)) b ON a = b",
        )
        .expect("scalar unnest join failed");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(250)]]);

    // Non-aggregate SELECT (hits try_stream_unnest_select if not skipped for hash join)
    let qr = eng
        .query(
            "SELECT a.k, a.d, b.d AS bd \
             FROM UNNEST([STRUCT(1 AS k, 1 AS d), STRUCT(1 AS k, 2 AS d), STRUCT(2 AS k, 1 AS d)]) a \
             JOIN UNNEST([STRUCT(1 AS k, 2 AS d), STRUCT(1 AS k, 3 AS d)]) b \
             ON a.k = b.k AND a.d < b.d \
             ORDER BY a.k, a.d, bd",
        )
        .expect("non-agg struct unnest join failed");
    assert_eq!(
        qr.rows,
        vec![
            vec![BqValue::Int64(1), BqValue::Int64(1), BqValue::Int64(2)],
            vec![BqValue::Int64(1), BqValue::Int64(1), BqValue::Int64(3)],
            vec![BqValue::Int64(1), BqValue::Int64(2), BqValue::Int64(3)],
        ]
    );

    // LEFT JOIN with outer-correlated UNNEST (preserves unmatched left rows)
    let qr = eng
        .query(
            "SELECT ( \
               SELECT COUNT(*) \
               FROM UNNEST(s.lhs) a \
               LEFT JOIN UNNEST(s.rhs) b ON a.k = b.k AND a.d < b.d \
               WHERE b.k IS NULL \
             ) \
             FROM ( \
               SELECT \
                 [STRUCT(1 AS k, 1 AS d), STRUCT(2 AS k, 5 AS d), STRUCT(3 AS k, 1 AS d)] AS lhs, \
                 [STRUCT(1 AS k, 2 AS d), STRUCT(2 AS k, 1 AS d)] AS rhs \
             ) s",
        )
        .expect("left join outer unnest failed");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(2)]]);

    // USING clause on independent UNNEST
    let qr = eng
        .query(
            "SELECT k, a.d, b.d \
             FROM UNNEST([STRUCT(1 AS k, 10 AS d), STRUCT(2 AS k, 20 AS d)]) a \
             JOIN UNNEST([STRUCT(2 AS k, 200 AS d), STRUCT(3 AS k, 300 AS d)]) b \
             USING (k)",
        )
        .expect("using unnest join failed");
    assert_eq!(
        qr.rows,
        vec![vec![
            BqValue::Int64(2),
            BqValue::Int64(20),
            BqValue::Int64(200)
        ]]
    );
}

#[test]
fn issue_52_truly_correlated_unnest_still_works() {
    let eng = Engine::new();

    // RHS UNNEST references LHS column `t.arr`: MUST stay correlated!
    let qr = eng
        .query(
            "WITH t AS ( \
               SELECT 1 AS id, [10, 20] AS arr \
               UNION ALL \
               SELECT 2 AS id, [20, 30] AS arr \
             ) \
             SELECT t.id, x \
             FROM t JOIN UNNEST(t.arr) AS x ON x > 15 \
             ORDER BY t.id, x",
        )
        .expect("correlated table unnest failed");
    assert_eq!(
        qr.rows,
        vec![
            vec![BqValue::Int64(1), BqValue::Int64(20)],
            vec![BqValue::Int64(2), BqValue::Int64(20)],
            vec![BqValue::Int64(2), BqValue::Int64(30)],
        ]
    );

    // Shadowing: LHS has alias `s` which shadows an outer `s` — must stay correlated to LHS `s`!
    let qr = eng
        .query(
            "SELECT ( \
               SELECT COUNT(*) \
               FROM UNNEST([STRUCT([1, 2] AS items), STRUCT([3] AS items)]) s \
               JOIN UNNEST(s.items) x ON x >= 1 \
             ) \
             FROM (SELECT [99, 100, 101, 102] AS items) s",
        )
        .expect("shadowed correlated unnest failed");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(3)]]);

    // Empty / NULL array on RHS
    let qr = eng
        .query(
            "SELECT ( \
               SELECT COUNT(*) \
               FROM UNNEST(s.a) a \
               JOIN UNNEST(s.b) b ON a = b \
             ) \
             FROM (SELECT [1, 2, 3] AS a, CAST(NULL AS ARRAY<INT64>) AS b) s",
        )
        .expect("null array unnest join failed");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(0)]]);

    // Impure UNNEST([RAND()]) must NOT be hoisted once across left rows
    let qr = eng
        .query(
            "SELECT COUNT(DISTINCT r) \
             FROM UNNEST(GENERATE_ARRAY(1, 10)) a \
             JOIN UNNEST([RAND()]) r ON r >= 0",
        )
        .expect("impure rand unnest join failed");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(10)]]);
}

#[test]
fn issue_52_offset_and_outer_and_cross_unnest_joins() {
    let eng = Engine::new();

    // WITH OFFSET on both sides of outer-correlated UNNEST self-join
    let qr = eng
        .query(
            "SELECT ( \
               SELECT COUNT(*) \
               FROM UNNEST(s.items) a WITH OFFSET oa \
               JOIN UNNEST(s.items) b WITH OFFSET ob ON a.k = b.k AND oa < ob \
             ) \
             FROM ( \
               SELECT ARRAY_AGG(STRUCT(MOD(i, 100) AS k, i AS v)) AS items \
               FROM UNNEST(GENERATE_ARRAY(0, 599)) AS i \
             ) s",
        )
        .expect("with offset unnest self-join failed");
    // 100 groups of 6 items -> C(6, 2) = 15 pairs per group -> 1500
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(1_500)]]);

    // LEFT JOIN UNNEST without ON clause (implicit ON TRUE)
    let qr = eng
        .query(
            "SELECT a, b \
             FROM UNNEST([1, 2]) a \
             LEFT JOIN UNNEST(CAST([] AS ARRAY<INT64>)) b \
             ORDER BY a",
        )
        .expect("left join unnest without ON failed");
    assert_eq!(
        qr.rows,
        vec![
            vec![BqValue::Int64(1), BqValue::Null],
            vec![BqValue::Int64(2), BqValue::Null],
        ]
    );

    // FULL OUTER JOIN of an UNNEST with an UNNEST subquery
    let qr = eng
        .query(
            "SELECT a, b \
             FROM UNNEST([1, 2]) a \
             FULL OUTER JOIN (SELECT b FROM UNNEST([2, 3]) b) ON a = b \
             ORDER BY COALESCE(a, b)",
        )
        .expect("full outer unnest join failed");
    assert_eq!(
        qr.rows,
        vec![
            vec![BqValue::Int64(1), BqValue::Null],
            vec![BqValue::Int64(2), BqValue::Int64(2)],
            vec![BqValue::Null, BqValue::Int64(3)],
        ]
    );
}
