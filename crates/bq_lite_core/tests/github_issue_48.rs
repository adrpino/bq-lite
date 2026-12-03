use std::time::{Duration, Instant};

use bq_lite_core::{BqError, BqResult, BqValue, Engine};

fn scalar_i64(eng: &mut Engine, sql: &str) -> BqResult<i64> {
    let res = eng.exec(sql)?;
    match res.rows.first().and_then(|r| r.first()) {
        Some(BqValue::Int64(n)) => Ok(*n),
        other => Err(BqError::internal(format!(
            "expected Int64 for `{sql}`, got {other:?}"
        ))),
    }
}

#[test]
fn issue_48_many_conditional_array_agg_and_max_parity_and_speed() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").unwrap();
    eng.exec(
        "CREATE TABLE ds.rows AS
         SELECT DIV(n, 5) AS group_id,
                MOD(n, 7) AS kind,
                n * 0.5 AS v,
                TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL n MINUTE) AS ts
         FROM UNNEST(GENERATE_ARRAY(1, 5000)) AS n",
    )
    .unwrap();

    let n_aggs = 40;
    let array_agg_limit1_cols: String = (0..n_aggs)
        .map(|i| {
            format!(
                "(ARRAY_AGG(IF(kind != {}, STRUCT(ts AS ts, v > 0 AS matched), NULL) IGNORE NULLS ORDER BY ts DESC LIMIT 1))[SAFE_OFFSET(0)].matched AS a{i}",
                i % 7
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let array_agg_full_cols: String = (0..n_aggs)
        .map(|i| {
            format!(
                "(ARRAY_AGG(IF(kind != {}, STRUCT(ts AS ts, v > 0 AS matched), NULL) IGNORE NULLS ORDER BY ts DESC))[SAFE_OFFSET(0)].matched AS a{i}",
                i % 7
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let max_cols: String = (0..n_aggs)
        .map(|i| format!("MAX(IF(kind != {}, v, NULL)) AS m{i}", i % 7))
        .collect::<Vec<_>>()
        .join(", ");

    let t0 = Instant::now();
    let res_limit1 = eng
        .exec(&format!(
            "SELECT group_id, {array_agg_limit1_cols} FROM ds.rows GROUP BY group_id ORDER BY group_id"
        ))
        .unwrap();
    let dt_limit1 = t0.elapsed();

    let res_full = eng
        .exec(&format!(
            "SELECT group_id, {array_agg_full_cols} FROM ds.rows GROUP BY group_id ORDER BY group_id"
        ))
        .unwrap();
    assert_eq!(res_limit1.columns, res_full.columns);
    assert_eq!(res_limit1.rows, res_full.rows);
    assert_eq!(res_limit1.rows.len(), 1001);

    let res_max = eng
        .exec(&format!(
            "SELECT group_id, {max_cols} FROM ds.rows GROUP BY group_id ORDER BY group_id"
        ))
        .unwrap();
    assert_eq!(res_max.rows.len(), 1001);

    // Non-streaming fallback path (HAVING + ORDER BY on aggregate) must match streaming results.
    let res_having = eng
        .exec(&format!(
            "SELECT group_id, {array_agg_limit1_cols}
             FROM ds.rows
             GROUP BY group_id
             HAVING COUNT(*) > 0
             ORDER BY group_id"
        ))
        .unwrap();
    assert_eq!(res_having.rows, res_limit1.rows);

    assert!(
        dt_limit1 < Duration::from_secs(5),
        "40 ARRAY_AGG LIMIT 1 columns over 5k rows took too long: {dt_limit1:?}"
    );
}

#[test]
fn issue_48_array_agg_top_k_tie_breaking_nulls_distinct_and_errors() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").unwrap();
    eng.exec("CREATE TABLE ds.t (g STRING, val STRING, k1 INT64, k2 INT64)")
        .unwrap();
    eng.exec(
        "INSERT INTO ds.t VALUES
           ('g1', 'first_tie', 10, 2),
           ('g1', 'second_tie', 10, 2),
           ('g1', 'smaller_k1', 5, 1),
           ('g1', NULL, 99, 1),
           ('g2', NULL, 1, 1),
           ('g2', NULL, 2, 1)",
    )
    .unwrap();

    // LIMIT 1 with IGNORE NULLS keeps first-seen winner on tie, skips NULL k1=99.
    let r = eng
        .exec(
            "SELECT g,
                    ARRAY_AGG(val IGNORE NULLS ORDER BY k1 DESC, k2 ASC LIMIT 1) AS top1,
                    ARRAY_AGG(val RESPECT NULLS ORDER BY k1 DESC LIMIT 1) AS top1_null,
                    ARRAY_AGG(val IGNORE NULLS ORDER BY k1 DESC LIMIT 2) AS top2,
                    ARRAY_AGG(val ORDER BY k1 DESC LIMIT 0) AS top0,
                    ARRAY_AGG(DISTINCT val IGNORE NULLS ORDER BY k1 DESC LIMIT 2) AS dist2
             FROM ds.t
             GROUP BY g
             ORDER BY g",
        )
        .unwrap();
    assert_eq!(r.rows.len(), 2);
    assert_eq!(
        r.rows[0][1],
        BqValue::Array(vec![BqValue::String("first_tie".to_owned())])
    );
    assert_eq!(r.rows[0][2], BqValue::Array(vec![BqValue::Null]));
    assert_eq!(
        r.rows[0][3],
        BqValue::Array(vec![
            BqValue::String("first_tie".to_owned()),
            BqValue::String("second_tie".to_owned()),
        ])
    );
    assert_eq!(r.rows[0][4], BqValue::Null);
    assert_eq!(
        r.rows[0][5],
        BqValue::Array(vec![
            BqValue::String("first_tie".to_owned()),
            BqValue::String("second_tie".to_owned()),
        ])
    );
    // g2 had only NULLs with IGNORE NULLS -> NULL
    assert_eq!(r.rows[1][1], BqValue::Null);
}

#[test]
fn issue_48_array_agg_heap_nan_and_empty_validation() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").unwrap();

    // Unordered LIMIT n (FirstN path) and empty table without GROUP BY.
    eng.exec("CREATE TABLE ds.empty (x INT64, arr ARRAY<INT64>)")
        .unwrap();
    let empty_agg = eng
        .exec("SELECT COUNT(*) AS c, ARRAY_AGG(x IGNORE NULLS ORDER BY x DESC LIMIT 1) AS a FROM ds.empty")
        .unwrap();
    assert_eq!(empty_agg.rows[0][0], BqValue::Int64(0));
    assert_eq!(empty_agg.rows[0][1], BqValue::Null);

    // ARRAY_AGG(array_col) must fail even on empty table (schema validation once per query).
    let arr_err = eng.exec("SELECT ARRAY_AGG(arr) FROM ds.empty").unwrap_err();
    assert!(arr_err.to_string().contains("must not be an array type"));

    // Top-K heap path (cap=3 across many elements + NULLs first/last + NaN).
    eng.exec("CREATE TABLE ds.nums (g INT64, x FLOAT64)")
        .unwrap();
    eng.exec(
        "INSERT INTO ds.nums
         SELECT MOD(n, 3) AS g,
                CASE WHEN n = 1 THEN IEEE_DIVIDE(0, 0) WHEN MOD(n, 10) = 0 THEN NULL ELSE CAST(n AS FLOAT64) END AS x
         FROM UNNEST(GENERATE_ARRAY(1, 200)) AS n",
    )
    .unwrap();
    let top3 = eng
        .exec("SELECT g, ARRAY_AGG(x ORDER BY x ASC NULLS FIRST LIMIT 3) FROM ds.nums GROUP BY g ORDER BY g")
        .unwrap();
    let full3 = eng
        .exec(
            "SELECT g, ARRAY_AGG(x ORDER BY x ASC NULLS FIRST)[SAFE_OFFSET(0)] FROM ds.nums GROUP BY g ORDER BY g",
        )
        .unwrap();
    for (r_top, r_full) in top3.rows.iter().zip(&full3.rows) {
        let BqValue::Array(items) = &r_top[1] else {
            panic!("expected ARRAY");
        };
        assert_eq!(items.len(), 3);
        assert_eq!(items[0], r_full[1]);
    }
}

#[test]
fn issue_48_wrapped_streaming_aggs_and_with_recursive_unused_cte_pruning() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").unwrap();
    eng.exec("CREATE TABLE ds.items (g INT64, a INT64, b FLOAT64)")
        .unwrap();
    eng.exec("INSERT INTO ds.items VALUES (1, 10, 1.5), (1, 20, NULL), (2, NULL, 2.5)")
        .unwrap();

    // Wrapped expressions (IF, COALESCE, CASE, arithmetic, STRUCT) in streaming GROUP BY.
    let res = eng
        .exec(
            "SELECT g,
                    COALESCE(SUM(a), 0) + COUNT(*) AS s,
                    IF(COUNT(*) > 1, MAX(a), 2.5) AS m,
                    CASE WHEN COUNT(*) > 1 THEN 1 ELSE 2.5 END AS c,
                    STRUCT(MIN(b) AS min_b, COUNTIF(a IS NOT NULL) AS non_null_a).min_b AS mb
             FROM ds.items
             GROUP BY g
             ORDER BY g",
        )
        .unwrap();
    assert_eq!(res.rows.len(), 2);
    assert_eq!(res.rows[0][1], BqValue::Int64(32));
    assert_eq!(res.rows[0][2], BqValue::Float64(20.0));
    assert_eq!(res.rows[0][3], BqValue::Float64(1.0));
    assert_eq!(res.rows[0][4], BqValue::Float64(1.5));
    assert_eq!(res.rows[1][1], BqValue::Int64(1));
    assert_eq!(res.rows[1][2], BqValue::Float64(2.5));
    assert_eq!(res.rows[1][3], BqValue::Float64(2.5));
    assert_eq!(res.rows[1][4], BqValue::Float64(2.5));

    // WITH RECURSIVE must prune unused CTEs (including unused self-recursive & forward-ref CTEs).
    let n = scalar_i64(
        &mut eng,
        "WITH RECURSIVE
           unused_bad AS (SELECT 1 / 0 AS boom FROM ds.items),
           unused_rec AS (
             SELECT 1 AS n
             UNION ALL
             SELECT n + 1 FROM unused_rec WHERE n < 200
           ),
           fwd_a AS (SELECT a FROM fwd_b),
           fwd_b AS (SELECT 42 AS a)
         SELECT a FROM fwd_a",
    )
    .unwrap();
    assert_eq!(n, 42);

    // Unused CTE in WITH RECURSIVE still validates missing single-part table references.
    let err = eng
        .exec(
            "WITH RECURSIVE
               unused_missing AS (SELECT * FROM does_not_exist),
               ok AS (SELECT 1 AS x)
             SELECT x FROM ok",
        )
        .unwrap_err();
    assert!(err.to_string().contains("does_not_exist"));
}

#[test]
fn repro_high_1_batch_agg_evaluates_select_aggs_before_having_filters_group() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").unwrap();
    eng.exec("CREATE TABLE ds.t (g INT64, y INT64)").unwrap();
    eng.exec("INSERT INTO ds.t VALUES (1, 0), (2, 1), (2, 2)")
        .unwrap();

    // Baseline: 1 aggregate total -> BatchAggPlan inactive -> HAVING filters g=1
    // BEFORE SELECT runs, so DIV(10, 0) is never evaluated. Passes.
    let baseline = eng
        .exec("SELECT g, SUM(DIV(10, y)) FROM ds.t GROUP BY g HAVING g > 1")
        .unwrap();
    assert_eq!(
        baseline.rows,
        vec![vec![BqValue::Int64(2), BqValue::Int64(15)]]
    );

    // Bug: adding a second aggregate (COUNT(*)) activates BatchAggPlan (`specs.len() >= 2`).
    // build_grouped_bucket runs eval_batch_aggs BEFORE HAVING, so g=1 evaluates DIV(10, 0)
    // and fails the query with division by zero instead of returning [(2, 15, 2)].
    let with_two_aggs = eng
        .exec("SELECT g, SUM(DIV(10, y)), COUNT(*) FROM ds.t GROUP BY g HAVING g > 1")
        .unwrap();
    assert_eq!(
        with_two_aggs.rows,
        vec![vec![
            BqValue::Int64(2),
            BqValue::Int64(15),
            BqValue::Int64(2)
        ]]
    );
}

#[test]
fn repro_high_2_scalar_deferred_suppresses_runtime_type_errors_in_struct_fields() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").unwrap();
    eng.exec("CREATE TABLE ds.t (g INT64, ts INT64, s STRING)")
        .unwrap();
    eng.exec("INSERT INTO ds.t VALUES (1, 100, 'abc'), (1, 200, 'abc')")
        .unwrap();

    // 1) Cross-type comparison `s = 1` (STRING = INT64) is a runtime error.
    // Non-streaming (HAVING COUNT(*) > 0) properly errors:
    assert!(eng
        .exec(
            "SELECT g, (ARRAY_AGG(STRUCT(ts AS ts, s = 1 AS bad) IGNORE NULLS ORDER BY ts DESC LIMIT 1))[SAFE_OFFSET(0)].ts
             FROM ds.t GROUP BY g HAVING COUNT(*) > 0"
        )
        .is_err());

    // Bug: streaming ScalarDeferred calls expr_is_infallible(`s = 1`) -> true,
    // skips evaluating `bad`, and silently returns Ok([(1, 200)]) instead of Err.
    assert!(eng
        .exec(
            "SELECT g, (ARRAY_AGG(STRUCT(ts AS ts, s = 1 AS bad) IGNORE NULLS ORDER BY ts DESC LIMIT 1))[SAFE_OFFSET(0)].ts
             FROM ds.t GROUP BY g"
        )
        .is_err());

    // 2) Same bug for `NOT s` (UnaryOp::Not on STRING):
    assert!(eng
        .exec(
            "SELECT g, (ARRAY_AGG(STRUCT(ts AS ts, NOT s AS bad) IGNORE NULLS ORDER BY ts DESC LIMIT 1))[SAFE_OFFSET(0)].ts
             FROM ds.t GROUP BY g"
        )
        .is_err());

    // 3) Temporal vs invalid string literal comparison must also fail instead of being deferred away:
    eng.exec("CREATE TABLE ds.td (g INT64, ts INT64, d DATE)")
        .unwrap();
    eng.exec("INSERT INTO ds.td VALUES (1, 100, DATE '2026-01-01')")
        .unwrap();
    assert!(eng
        .exec(
            "SELECT g, (ARRAY_AGG(STRUCT(ts AS ts, d = 'not-a-date' AS bad) IGNORE NULLS ORDER BY ts DESC LIMIT 1))[SAFE_OFFSET(0)].ts
             FROM ds.td GROUP BY g"
        )
        .is_err());
}

#[test]
fn issue_48_streaming_coalesce_and_json_extract_path_validation() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").unwrap();
    eng.exec("CREATE TABLE ds.j (g INT64, a INT64, doc STRING, path STRING)")
        .unwrap();
    eng.exec("INSERT INTO ds.j VALUES (1, NULL, '{\"k\":1}', '$.k'), (2, 10, '{\"k\":2}', '$.k')")
        .unwrap();

    // COALESCE(SUM(a), 0) + COUNT(*) and IFNULL(SUM(a), -1) stay on the streaming path.
    let res = eng
        .exec(
            "SELECT g,
                    COALESCE(SUM(a), 0) + COUNT(*) AS s,
                    IFNULL(SUM(a), -1) AS n,
                    CASE WHEN COUNT(*) > 0 THEN 1 ELSE 2.5 END AS c,
                    STRUCT(COUNT(*) AS cnt).cnt AS st
             FROM ds.j
             GROUP BY g
             ORDER BY g",
        )
        .unwrap();
    assert_eq!(
        res.rows,
        vec![
            vec![
                BqValue::Int64(1),
                BqValue::Int64(1),
                BqValue::Int64(-1),
                BqValue::Float64(1.0),
                BqValue::Int64(1),
            ],
            vec![
                BqValue::Int64(2),
                BqValue::Int64(11),
                BqValue::Int64(10),
                BqValue::Float64(1.0),
                BqValue::Int64(1),
            ],
        ]
    );

    // JSON_EXTRACT with non-constant path must fail on the streaming path just like non-streaming.
    let err = eng
        .exec("SELECT g, JSON_EXTRACT(MAX(doc), path) FROM ds.j GROUP BY g, path")
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("must be a literal or query parameter"));
}
