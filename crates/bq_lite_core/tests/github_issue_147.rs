//! Regression tests for GitHub issue #147:
//! `SUM(FLOAT64)` that overflows must fail like `BigQuery`
//! (`Error in SUM aggregation: floating point overflow`), on every aggregation path.

use bq_lite_core::{BqErrorKind, BqValue, Engine};

fn engine_with_tables() -> Engine {
    let mut engine = Engine::new();
    for sql in [
        "CREATE SCHEMA d",
        "CREATE TABLE d.big AS \
         SELECT 1 AS g, 1.1e308 AS f UNION ALL SELECT 1, 1.2e308 UNION ALL SELECT 2, 1.0",
        "CREATE TABLE d.empty (g INT64, f FLOAT64)",
        "CREATE TABLE d.inf AS \
         SELECT CAST('inf' AS FLOAT64) AS f UNION ALL SELECT 1.0e308 UNION ALL SELECT NULL",
    ] {
        let res = engine.exec(sql);
        assert!(res.is_ok(), "{sql}: {:?}", res.err());
    }
    engine
}

fn assert_overflow(engine: &Engine, sql: &str) {
    let res = engine.query(sql);
    assert!(res.is_err(), "{sql} must fail, got {res:?}");
    if let Err(err) = res {
        assert_eq!(err.kind, BqErrorKind::Semantic, "{sql}: {err}");
        assert!(err.message.contains("overflow"), "{sql}: {err}");
    }
}

fn single_value(engine: &Engine, sql: &str) -> BqValue {
    let res = engine.query(sql);
    assert!(res.is_ok(), "{sql}: {:?}", res.as_ref().err());
    let rows = res.map(|qr| qr.rows).unwrap_or_default();
    assert_eq!(rows.len(), 1, "{sql}");
    let row = rows.into_iter().next().unwrap_or_default();
    assert_eq!(row.len(), 1, "{sql}");
    row.into_iter().next().unwrap_or(BqValue::Null)
}

#[test]
fn issue_147_sum_float_overflow_errors_on_every_path() {
    let engine = engine_with_tables();
    // Streaming table scan, streaming GROUP BY, materialized UNNEST, analytic SUM.
    assert_overflow(&engine, "SELECT SUM(f) FROM d.big");
    assert_overflow(&engine, "SELECT g, SUM(f) FROM d.big GROUP BY g");
    assert_overflow(
        &engine,
        "SELECT SUM(x) FROM UNNEST([1.1e308, 1.2e308]) AS x",
    );
    assert_overflow(&engine, "SELECT SUM(f) OVER () FROM d.big");
    assert_overflow(
        &engine,
        "SELECT SUM(x) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) \
         FROM UNNEST([1.0, 1.1e308, 1.2e308]) AS x",
    );
    // The running sum overflows before the negative value is added (BigQuery errors too).
    assert_overflow(
        &engine,
        "SELECT SUM(x) FROM UNNEST([1.7e308, 1.7e308, -1.7e308]) AS x",
    );
}

#[test]
fn issue_147_sum_float_happy_path_and_groups_below_overflow() {
    let engine = engine_with_tables();
    let qr = engine
        .query("SELECT g, SUM(f) FROM d.big WHERE g = 2 GROUP BY g")
        .unwrap();
    assert_eq!(
        qr.rows,
        vec![vec![BqValue::Int64(2), BqValue::Float64(1.0)]]
    );
    assert_eq!(
        single_value(&engine, "SELECT SUM(f) FROM d.big WHERE f < 1.15e308"),
        BqValue::Float64(1.1e308 + 1.0)
    );
}

#[test]
fn issue_147_sum_float_null_and_empty_inputs() {
    let engine = engine_with_tables();
    assert_eq!(
        single_value(&engine, "SELECT SUM(f) FROM d.empty"),
        BqValue::Null
    );
    assert_eq!(
        single_value(&engine, "SELECT SUM(f) FROM d.inf WHERE f IS NULL"),
        BqValue::Null
    );
    let qr = engine
        .query("SELECT g, SUM(f) FROM d.empty GROUP BY g")
        .unwrap();
    assert_eq!(qr.rows, Vec::<Vec<BqValue>>::new());
}

#[test]
fn issue_147_infinite_inputs_propagate_without_error() {
    let engine = engine_with_tables();
    // BigQuery: SUM over an infinite input returns Infinity, not an overflow error.
    assert_eq!(
        single_value(&engine, "SELECT SUM(f) FROM d.inf"),
        BqValue::Float64(f64::INFINITY)
    );
    let BqValue::Float64(nan) = single_value(
        &engine,
        "SELECT SUM(x) FROM UNNEST([CAST('inf' AS FLOAT64), CAST('-inf' AS FLOAT64)]) AS x",
    ) else {
        panic!("expected FLOAT64");
    };
    assert!(nan.is_nan());
}
