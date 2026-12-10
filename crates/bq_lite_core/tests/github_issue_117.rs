//! Regression tests for GitHub issue #117:
//! `can_implicitly_coerce` must reject `DATE -> FLOAT64` (including inside `ARRAY`/`STRUCT`
//! and TVF table-argument validation) and agree with `common_supertype` across the type lattice.

use bq_lite_core::coercion::{can_implicitly_coerce, coerce_value, common_supertype};
use bq_lite_core::{BqErrorKind, BqType, BqValue, Engine, StructField};
use chrono::NaiveDate;

#[test]
fn issue_117_date_does_not_implicitly_coerce_to_float64() {
    assert!(!can_implicitly_coerce(&BqType::Date, &BqType::Float64));
    assert!(!can_implicitly_coerce(&BqType::Date, &BqType::Int64));
    assert!(!can_implicitly_coerce(&BqType::Date, &BqType::Numeric));
    assert!(!can_implicitly_coerce(&BqType::Date, &BqType::BigNumeric));
    assert!(!can_implicitly_coerce(
        &BqType::BigNumeric,
        &BqType::Datetime
    ));

    // Valid coercions remain permitted.
    assert!(can_implicitly_coerce(&BqType::Date, &BqType::Datetime));
    assert!(can_implicitly_coerce(&BqType::BigNumeric, &BqType::Float64));

    // Composite types containing DATE must also reject FLOAT64.
    let arr_date = BqType::array(BqType::Date).unwrap();
    let arr_f64 = BqType::array(BqType::Float64).unwrap();
    assert!(!can_implicitly_coerce(&arr_date, &arr_f64));

    let struct_date = BqType::structure(vec![StructField::named("d", BqType::Date)]);
    let struct_f64 = BqType::structure(vec![StructField::named("d", BqType::Float64)]);
    assert!(!can_implicitly_coerce(&struct_date, &struct_f64));

    assert!(common_supertype(&[BqType::Date, BqType::Float64]).is_err());

    let date_val = BqValue::Date(NaiveDate::from_ymd_opt(2026, 1, 15).unwrap());
    let err = coerce_value(date_val, &BqType::Float64).unwrap_err();
    assert_eq!(err.kind, BqErrorKind::Query);
    assert!(
        err.message.contains("Cannot implicitly coerce"),
        "expected coercion error, got: {}",
        err.message
    );
}

#[test]
fn issue_117_tvf_rejects_date_column_for_float64_table_arg(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut engine = Engine::new();
    for stmt in [
        "CREATE SCHEMA ds",
        "CREATE TABLE ds.dates_non_empty (x DATE)",
        "INSERT INTO ds.dates_non_empty VALUES (DATE '2026-01-15')",
        "CREATE TABLE ds.dates_null_only (x DATE)",
        "INSERT INTO ds.dates_null_only VALUES (NULL)",
        "CREATE TABLE ds.dates_empty (x DATE)",
        "CREATE TABLE FUNCTION ds.expect_float(t TABLE<x FLOAT64>) AS (SELECT x FROM t)",
    ] {
        engine.exec(stmt)?;
    }

    for table in ["ds.dates_non_empty", "ds.dates_null_only", "ds.dates_empty"] {
        let sql = format!("SELECT * FROM ds.expect_float(TABLE {table})");
        let err = engine.query(&sql).unwrap_err();
        assert_eq!(
            err.kind,
            BqErrorKind::Query,
            "expected Query error for `{sql}`, got {err:?}"
        );
        assert!(
            err.message.contains("has type DATE, expected FLOAT64"),
            "unexpected error for `{sql}`: {}",
            err.message
        );
    }

    // Valid implicit coercion (INT64 -> FLOAT64, DATE -> DATETIME) still works in TVFs.
    for stmt in [
        "CREATE TABLE ds.ints (x INT64)",
        "INSERT INTO ds.ints VALUES (42)",
        "CREATE TABLE FUNCTION ds.expect_dt(t TABLE<x DATETIME>) AS (SELECT x FROM t)",
    ] {
        engine.exec(stmt)?;
    }
    let res_f = engine.query("SELECT * FROM ds.expect_float(TABLE ds.ints)")?;
    assert_eq!(res_f.columns[0].ty, BqType::Float64);
    assert_eq!(res_f.rows, vec![vec![BqValue::Float64(42.0)]]);

    let res_dt = engine.query("SELECT * FROM ds.expect_dt(TABLE ds.dates_non_empty)")?;
    assert_eq!(res_dt.columns[0].ty, BqType::Datetime);
    assert_eq!(res_dt.rows.len(), 1);

    Ok(())
}
