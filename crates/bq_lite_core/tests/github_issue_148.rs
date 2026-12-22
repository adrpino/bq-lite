//! Regression tests for GitHub issue #148 (analyzer regressions):
//! - `JOIN ... USING (c)` with incomparable column types must fail before reading rows.
//! - `GROUP BY -1` is an out-of-range ordinal, not a constant grouping key.
//!
//! Both used to be accepted when a table side took the streaming or hash-join path.

use bq_lite_core::{BqErrorKind, BqValue, Engine};

fn engine_with_tables() -> Engine {
    let mut engine = Engine::new();
    for sql in [
        "CREATE SCHEMA d",
        "CREATE TABLE d.kv (key INT64, value STRING)",
        "CREATE TABLE d.empty (key INT64, value STRING)",
        "INSERT d.kv VALUES (1, 'a'), (2, 'b'), (3, NULL)",
    ] {
        let res = engine.exec(sql);
        assert!(res.is_ok(), "{sql}: {:?}", res.err());
    }
    engine
}

fn assert_query_error(engine: &Engine, sql: &str, expected: &str) {
    let res = engine.query(sql);
    assert!(res.is_err(), "{sql} must fail, got {res:?}");
    if let Err(err) = res {
        assert_eq!(err.kind, BqErrorKind::Query, "{sql}: {err}");
        assert_eq!(err.http_status(), 400, "{sql}");
        assert!(err.message.contains(expected), "{sql}: {err}");
    }
}

const USING_STRING_INT64: &str = "Column 'value' in USING has incompatible types that cannot be \
     directly compared using equality on either side of the join: STRING and INT64";

#[test]
fn issue_148_using_incompatible_types_rejected_for_every_join_shape() {
    let engine = engine_with_tables();
    for table in ["d.kv", "d.empty"] {
        for kind in ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"] {
            let sql = format!("SELECT 1 FROM {table} {kind} (SELECT 123 AS value) USING (value)");
            assert_query_error(&engine, &sql, USING_STRING_INT64);
        }
        // Table on the right, and a table-backed subquery on the right.
        assert_query_error(
            &engine,
            &format!("SELECT 1 FROM (SELECT 123 AS value) JOIN {table} USING (value)"),
            "STRING",
        );
        assert_query_error(
            &engine,
            &format!("SELECT 1 FROM {table} JOIN (SELECT key AS value FROM {table}) USING (value)"),
            USING_STRING_INT64,
        );
    }
}

#[test]
fn issue_148_using_second_column_and_chained_join_checked() {
    let engine = engine_with_tables();
    assert_query_error(
        &engine,
        "SELECT 1 FROM d.kv JOIN (SELECT 1 AS key, 2 AS value) USING (key, value)",
        USING_STRING_INT64,
    );
    assert_query_error(
        &engine,
        "SELECT 1 FROM d.kv JOIN d.kv AS k2 USING (key) JOIN (SELECT 'x' AS key) USING (key)",
        "INT64 and STRING",
    );
    assert_query_error(
        &engine,
        "SELECT 1 FROM (SELECT DATE '2020-01-01' AS v) JOIN (SELECT TIMESTAMP '2020-01-01' AS v) \
         USING (v)",
        "DATE and TIMESTAMP",
    );
}

#[test]
fn issue_148_using_comparable_types_still_join() {
    let engine = engine_with_tables();
    let qr = engine
        .query("SELECT key, value FROM d.kv JOIN (SELECT 2.0 AS key) USING (key)")
        .unwrap();
    // BigQuery keeps the left side's type for an inner-join USING column (INT64 here).
    assert_eq!(
        qr.rows,
        vec![vec![BqValue::Int64(2), BqValue::String("b".into())]]
    );
    let qr = engine
        .query("SELECT key FROM d.kv JOIN d.kv AS k2 USING (key, value) ORDER BY key")
        .unwrap();
    assert_eq!(
        qr.rows,
        vec![vec![BqValue::Int64(1)], vec![BqValue::Int64(2)]]
    );
    let qr = engine
        .query("SELECT COUNT(*) FROM d.empty LEFT JOIN (SELECT 'a' AS value) USING (value)")
        .unwrap();
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(0)]]);
    // An untyped NULL column carries no type to compare against.
    let qr = engine
        .query("SELECT COUNT(*) FROM d.kv JOIN (SELECT NULL AS value) USING (value)")
        .unwrap();
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(0)]]);
}

#[test]
fn issue_148_negative_group_by_ordinal_rejected() {
    let engine = engine_with_tables();
    for from in ["d.kv", "d.empty", "(SELECT 1 AS key)"] {
        for group_by in ["-1", "(-1)", "-2"] {
            let pos = group_by.trim_matches(|c| c == '(' || c == ')');
            assert_query_error(
                &engine,
                &format!("SELECT 'a' FROM {from} GROUP BY {group_by}"),
                &format!("GROUP BY is out of SELECT column number range: {pos}"),
            );
        }
        assert_query_error(
            &engine,
            &format!("SELECT key, COUNT(*) FROM {from} GROUP BY -1"),
            "GROUP BY is out of SELECT column number range: -1",
        );
    }
}

#[test]
fn issue_148_valid_group_by_ordinals_and_expressions_still_work() {
    let engine = engine_with_tables();
    let qr = engine
        .query("SELECT key, COUNT(*) FROM d.kv GROUP BY 1 ORDER BY 1")
        .unwrap();
    assert_eq!(qr.rows.len(), 3);
    assert_eq!(qr.rows[0], vec![BqValue::Int64(1), BqValue::Int64(1)]);
    let qr = engine
        .query("SELECT -key AS neg, COUNT(*) FROM d.kv GROUP BY -key ORDER BY neg")
        .unwrap();
    assert_eq!(qr.rows[0], vec![BqValue::Int64(-3), BqValue::Int64(1)]);
    let qr = engine.query("SELECT 'a' FROM d.empty GROUP BY 1").unwrap();
    assert_eq!(qr.rows, Vec::<Vec<BqValue>>::new());
}
