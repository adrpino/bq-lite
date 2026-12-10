//! Regression tests for GitHub issue #111:
//! Window aggregates must run in O(n) (not O(n^2)) for:
//! - Suffix frames (`CURRENT ROW` / `N FOLLOWING` to `UNBOUNDED FOLLOWING`, `ROWS` and `RANGE`)
//! - Bounded sliding frames (`SUM`, `COUNT`, `AVG`, `MIN`, `MAX`, `COUNTIF`, `LOGICAL_OR`,
//!   `LOGICAL_AND`, `ANY_VALUE`)
//! - Prefix frames with `COUNTIF`, `LOGICAL_OR`, `LOGICAL_AND`, and `ANY_VALUE`.

use bq_lite_core::{BqValue, Engine};

#[test]
fn issue_111_suffix_rows_and_range_with_peers() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new();
    let res = engine.query(
        "WITH t AS (
           SELECT 1 AS k, 10 AS v UNION ALL
           SELECT 1, 20 UNION ALL
           SELECT 2, 30 UNION ALL
           SELECT 2, 40 UNION ALL
           SELECT 3, 50
         )
         SELECT
           k, v,
           SUM(v) OVER (ORDER BY k, v ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING),
           COUNT(*) OVER (ORDER BY k, v ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING),
           SUM(v) OVER (ORDER BY k RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING),
           COUNT(*) OVER (ORDER BY k RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING),
           MIN(v) OVER (ORDER BY k RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING),
           MAX(v) OVER (ORDER BY k RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING),
           AVG(v) OVER (ORDER BY k RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING)
         FROM t ORDER BY k, v",
    )?;
    let row = |a, b, c, d, e, f, g, h, avg| {
        vec![
            BqValue::Int64(a),
            BqValue::Int64(b),
            BqValue::Int64(c),
            BqValue::Int64(d),
            BqValue::Int64(e),
            BqValue::Int64(f),
            BqValue::Int64(g),
            BqValue::Int64(h),
            BqValue::Float64(avg),
        ]
    };
    assert_eq!(
        res.rows,
        vec![
            row(1, 10, 150, 5, 150, 5, 10, 50, 30.0),
            row(1, 20, 140, 4, 150, 5, 10, 50, 30.0),
            row(2, 30, 120, 3, 120, 3, 30, 50, 40.0),
            row(2, 40, 90, 2, 120, 3, 30, 50, 40.0),
            row(3, 50, 50, 1, 50, 1, 50, 50, 50.0),
        ]
    );
    Ok(())
}

#[test]
fn issue_111_empty_frames_and_offset_suffixes() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new();
    let res = engine.query(
        "WITH t AS (
           SELECT 1 AS id, 10 AS v, TRUE AS flag UNION ALL
           SELECT 2, NULL, FALSE UNION ALL
           SELECT 3, 30, NULL UNION ALL
           SELECT 4, 40, TRUE
         )
         SELECT
           id,
           COUNT(*) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND UNBOUNDED FOLLOWING),
           COUNT(v) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND UNBOUNDED FOLLOWING),
           COUNTIF(flag) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND UNBOUNDED FOLLOWING),
           SUM(v) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND UNBOUNDED FOLLOWING),
           AVG(v) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND UNBOUNDED FOLLOWING),
           MIN(v) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND UNBOUNDED FOLLOWING),
           MAX(v) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND UNBOUNDED FOLLOWING),
           LOGICAL_OR(flag) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND UNBOUNDED FOLLOWING),
           LOGICAL_AND(flag) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND UNBOUNDED FOLLOWING),
           ANY_VALUE(v) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND UNBOUNDED FOLLOWING)
         FROM t ORDER BY id",
    )?;
    let empty = |id| {
        vec![
            BqValue::Int64(id),
            BqValue::Int64(0),
            BqValue::Int64(0),
            BqValue::Int64(0),
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
        ]
    };
    assert_eq!(
        res.rows,
        vec![
            vec![
                BqValue::Int64(1),
                BqValue::Int64(2),
                BqValue::Int64(2),
                BqValue::Int64(1),
                BqValue::Int64(70),
                BqValue::Float64(35.0),
                BqValue::Int64(30),
                BqValue::Int64(40),
                BqValue::Bool(true),
                BqValue::Bool(true),
                BqValue::Int64(30),
            ],
            vec![
                BqValue::Int64(2),
                BqValue::Int64(1),
                BqValue::Int64(1),
                BqValue::Int64(1),
                BqValue::Int64(40),
                BqValue::Float64(40.0),
                BqValue::Int64(40),
                BqValue::Int64(40),
                BqValue::Bool(true),
                BqValue::Bool(true),
                BqValue::Int64(40),
            ],
            empty(3),
            empty(4),
        ]
    );
    Ok(())
}

#[test]
fn issue_111_sliding_int64_overflow_prefix_vs_window() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new();
    // Cumulative prefix exceeds i64::MAX, but each 2-row sliding window fits in i64.
    let res = engine.query(
        "WITH t AS (
           SELECT 1 AS id, 4611686018427387903 AS v UNION ALL
           SELECT 2, 4611686018427387903 UNION ALL
           SELECT 3, 4611686018427387903 UNION ALL
           SELECT 4, 4611686018427387903
         )
         SELECT id, SUM(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS s
         FROM t
         ORDER BY id",
    )?;
    assert_eq!(
        res.rows,
        vec![
            vec![BqValue::Int64(1), BqValue::Int64(4_611_686_018_427_387_903)],
            vec![BqValue::Int64(2), BqValue::Int64(9_223_372_036_854_775_806)],
            vec![BqValue::Int64(3), BqValue::Int64(9_223_372_036_854_775_806)],
            vec![BqValue::Int64(4), BqValue::Int64(9_223_372_036_854_775_806)],
        ]
    );

    // Actual window overflow must still error.
    let err = engine.query(
        "WITH t AS (
           SELECT 1 AS id, 9223372036854775807 AS v UNION ALL
           SELECT 2, 1
         )
         SELECT SUM(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)
         FROM t",
    );
    assert!(err.is_err(), "expected INT64 overflow in SUM");
    Ok(())
}

#[test]
fn issue_111_sliding_float64_nan_and_cancellation() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new();
    let res = engine.query(
        "WITH t AS (
           SELECT 1 AS id, 1e308 AS v UNION ALL
           SELECT 2, 1.0 UNION ALL
           SELECT 3, 2.0 UNION ALL
           SELECT 4, CAST('NaN' AS FLOAT64) UNION ALL
           SELECT 5, 4.0 UNION ALL
           SELECT 6, 5.0
         )
         SELECT
           id,
           SUM(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS s,
           AVG(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS a,
           MIN(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS mn,
           MAX(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS mx
         FROM t
         ORDER BY id",
    )?;
    // Row 3 (index 2): window [1.0, 2.0] -> exact 3.0, 1.5, 1.0, 2.0 (no 1e308 cancellation).
    assert_eq!(
        res.rows.get(2),
        Some(&vec![
            BqValue::Int64(3),
            BqValue::Float64(3.0),
            BqValue::Float64(1.5),
            BqValue::Float64(1.0),
            BqValue::Float64(2.0),
        ])
    );
    // Row 4 (index 3): window [2.0, NaN] -> all NaN.
    let row4 = res.rows.get(3).ok_or("missing row 4")?;
    for col in 1..=4 {
        assert!(
            matches!(row4.get(col), Some(BqValue::Float64(f)) if f.is_nan()),
            "row 4 col {col} should be NaN, got {:?}",
            row4.get(col)
        );
    }
    // Row 6 (index 5): window [4.0, 5.0] -> exact 9.0, 4.5, 4.0, 5.0 (no NaN leakage).
    assert_eq!(
        res.rows.get(5),
        Some(&vec![
            BqValue::Int64(6),
            BqValue::Float64(9.0),
            BqValue::Float64(4.5),
            BqValue::Float64(4.0),
            BqValue::Float64(5.0),
        ])
    );
    Ok(())
}

#[test]
fn issue_111_prefix_countif_logical_and_any_value_with_nulls(
) -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new();
    let res = engine.query(
        "WITH t AS (
           SELECT 1 AS id, CAST(NULL AS BOOL) AS b, CAST(NULL AS INT64) AS v UNION ALL
           SELECT 2, FALSE, NULL UNION ALL
           SELECT 3, TRUE, 30 UNION ALL
           SELECT 4, NULL, 40
         )
         SELECT
           id,
           COUNTIF(b) OVER (ORDER BY id) AS cif,
           LOGICAL_OR(b) OVER (ORDER BY id) AS lor,
           LOGICAL_AND(b) OVER (ORDER BY id) AS land,
           ANY_VALUE(v) OVER (ORDER BY id) AS av
         FROM t
         ORDER BY id",
    )?;
    assert_eq!(
        res.rows,
        vec![
            vec![
                BqValue::Int64(1),
                BqValue::Int64(0),
                BqValue::Null,
                BqValue::Null,
                BqValue::Null,
            ],
            vec![
                BqValue::Int64(2),
                BqValue::Int64(0),
                BqValue::Bool(false),
                BqValue::Bool(false),
                BqValue::Null,
            ],
            vec![
                BqValue::Int64(3),
                BqValue::Int64(1),
                BqValue::Bool(true),
                BqValue::Bool(false),
                BqValue::Int64(30),
            ],
            vec![
                BqValue::Int64(4),
                BqValue::Int64(1),
                BqValue::Bool(true),
                BqValue::Bool(false),
                BqValue::Int64(30),
            ],
        ]
    );

    // Non-BOOL argument to LOGICAL_OR/AND must still return an error.
    assert!(engine
        .query("SELECT LOGICAL_OR(x) OVER (ORDER BY x) FROM UNNEST([1, 2]) x")
        .is_err());
    Ok(())
}

#[test]
fn issue_111_large_n_linear_scaling_smoke() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new();

    // 1. Suffix ROWS frame (N = 5,000)
    let r1 = engine.query(
        "SELECT SUM(s) FROM (
           SELECT SUM(x) OVER (ORDER BY x ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) AS s
           FROM UNNEST(GENERATE_ARRAY(1, 5000)) x
         )",
    )?;
    assert_eq!(r1.rows, vec![vec![BqValue::Int64(41_679_167_500)]]);

    // 2. Sliding ROWS frame (K = 500, N = 5,000) for SUM, MIN, MAX, AVG
    let r2 = engine.query(
        "SELECT SUM(s), SUM(mn), SUM(mx) FROM (
           SELECT
             SUM(x) OVER (ORDER BY x ROWS BETWEEN 500 PRECEDING AND CURRENT ROW) AS s,
             MIN(x) OVER (ORDER BY x ROWS BETWEEN 500 PRECEDING AND CURRENT ROW) AS mn,
             MAX(x) OVER (ORDER BY x ROWS BETWEEN 500 PRECEDING AND CURRENT ROW) AS mx
           FROM UNNEST(GENERATE_ARRAY(1, 5000)) x
         )",
    )?;
    assert_eq!(
        r2.rows,
        vec![vec![
            BqValue::Int64(5_658_335_750),
            BqValue::Int64(10_127_750),
            BqValue::Int64(12_502_500),
        ]]
    );

    // 3. Prefix COUNTIF, LOGICAL_OR, LOGICAL_AND, ANY_VALUE (with leading NULLs) (N = 5,000)
    let r3 = engine.query(
        "SELECT SUM(c), COUNTIF(lor), COUNTIF(land), SUM(av) FROM (
           SELECT
             COUNTIF(MOD(x, 2) = 0) OVER (ORDER BY x) AS c,
             LOGICAL_OR(x = 2500) OVER (ORDER BY x) AS lor,
             LOGICAL_AND(x < 2500) OVER (ORDER BY x) AS land,
             ANY_VALUE(IF(x >= 4999, x, NULL)) OVER (ORDER BY x) AS av
           FROM UNNEST(GENERATE_ARRAY(1, 5000)) x
         )",
    )?;
    assert_eq!(
        r3.rows,
        vec![vec![
            BqValue::Int64(6_250_000),
            BqValue::Int64(2501),
            BqValue::Int64(2499),
            BqValue::Int64(9998),
        ]]
    );
    Ok(())
}
