//! Regression tests for GitHub issue #156:
//! DML coerces AST string literals (incl. parenthesized, inside `STRUCT(...)`, and `STRING` query
//! parameters) into `DATE`, `DATETIME`, `TIMESTAMP`, and `TIME` columns, while rejecting bad
//! literals, non-literal `STRING` expressions, `INSERT ... SELECT`, and `ARRAY<STRING>`.

use std::collections::BTreeMap;

use bq_lite_core::types::{BqStructFieldValue, BqValue};
use bq_lite_core::{BqErrorKind, BqResult, Engine};
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};

fn make_engine(col_type: &str) -> BqResult<Engine> {
    let mut eng = Engine::new();
    let _ = eng.exec_script(&format!(
        "CREATE SCHEMA d; CREATE TABLE d.items (id INT64, c {col_type});"
    ))?;
    Ok(eng)
}

fn d(y: i32, m: u32, day: u32) -> BqValue {
    BqValue::Date(NaiveDate::from_ymd_opt(y, m, day).unwrap_or_default())
}

fn dt((y, m, day): (i32, u32, u32), (h, min, s, ms): (u32, u32, u32, u32)) -> BqValue {
    let nd = NaiveDate::from_ymd_opt(y, m, day).unwrap_or_default();
    let nt = NaiveTime::from_hms_milli_opt(h, min, s, ms).unwrap_or_default();
    BqValue::Datetime(nd.and_time(nt))
}

fn ts((y, m, day): (i32, u32, u32), (h, min, s, us): (u32, u32, u32, u32)) -> BqValue {
    let nd = NaiveDate::from_ymd_opt(y, m, day).unwrap_or_default();
    let nt = NaiveTime::from_hms_micro_opt(h, min, s, us).unwrap_or_default();
    BqValue::Timestamp(DateTime::<Utc>::from_naive_utc_and_offset(
        nd.and_time(nt),
        Utc,
    ))
}

fn tm(h: u32, min: u32, s: u32, ms: u32) -> BqValue {
    BqValue::Time(NaiveTime::from_hms_milli_opt(h, min, s, ms).unwrap_or_default())
}

fn assert_single_c(eng: &Engine, expected: &BqValue) -> BqResult<()> {
    let qr = eng.query("SELECT c FROM d.items")?;
    assert_eq!(qr.rows, vec![vec![expected.clone()]]);
    Ok(())
}

#[test]
fn issue_156_insert_values_temporal_literals_and_params() -> BqResult<()> {
    let cases: &[(&str, &str, BqValue)] = &[
        ("DATE", "'2025-06-01'", d(2025, 6, 1)),
        ("DATE", "\"2025-06-01\"", d(2025, 6, 1)),
        ("DATE", "('2025-06-01')", d(2025, 6, 1)),
        ("DATE", "'2025-6-1'", d(2025, 6, 1)),
        (
            "STRUCT<d DATE>",
            "STRUCT('2025-06-01')",
            BqValue::Struct(vec![BqStructFieldValue {
                name: Some("d".to_owned()),
                value: d(2025, 6, 1),
            }]),
        ),
        (
            "DATETIME",
            "'2025-06-01 10:00:00'",
            dt((2025, 6, 1), (10, 0, 0, 0)),
        ),
        (
            "DATETIME",
            "'2025-06-01T10:00:00.5'",
            dt((2025, 6, 1), (10, 0, 0, 500)),
        ),
        ("DATETIME", "'2025-06-01'", dt((2025, 6, 1), (0, 0, 0, 0))),
        (
            "TIMESTAMP",
            "'2025-06-01 10:00:00'",
            ts((2025, 6, 1), (10, 0, 0, 0)),
        ),
        (
            "TIMESTAMP",
            "'2025-06-01T10:00:00Z'",
            ts((2025, 6, 1), (10, 0, 0, 0)),
        ),
        (
            "TIMESTAMP",
            "'2025-06-01 10:00:00.123456'",
            ts((2025, 6, 1), (10, 0, 0, 123_456)),
        ),
        (
            "TIMESTAMP",
            "'2025-06-01 10:00:00+02'",
            ts((2025, 6, 1), (8, 0, 0, 0)),
        ),
        (
            "TIMESTAMP",
            "'2025-06-01 10:00:00 Europe/Madrid'",
            ts((2025, 6, 1), (8, 0, 0, 0)),
        ),
        ("TIMESTAMP", "'2025-06-01'", ts((2025, 6, 1), (0, 0, 0, 0))),
        ("TIME", "'10:00:00'", tm(10, 0, 0, 0)),
        ("TIME", "'10:00:00.5'", tm(10, 0, 0, 500)),
    ];
    for (col_ty, expr, expected) in cases {
        let mut eng = make_engine(col_ty)?;
        let _ = eng.exec(&format!("INSERT INTO d.items (id, c) VALUES (1, {expr})"))?;
        assert_single_c(&eng, expected)?;
    }

    // STRING query parameter @p and typed DATE query parameter @p both work.
    let mut eng_str = make_engine("DATE")?;
    let mut p_str = BTreeMap::new();
    p_str.insert("p".to_owned(), BqValue::String("2025-06-01".to_owned()));
    let _ = eng_str.exec_script_with_params(
        "INSERT INTO d.items (id, c) VALUES (1, @p);",
        &p_str,
        &[],
    )?;
    assert_single_c(&eng_str, &d(2025, 6, 1))?;

    let mut eng_date = make_engine("DATE")?;
    let mut p_date = BTreeMap::new();
    p_date.insert("p".to_owned(), d(2025, 6, 1));
    let _ = eng_date.exec_script_with_params(
        "INSERT INTO d.items (id, c) VALUES (1, @p);",
        &p_date,
        &[],
    )?;
    assert_single_c(&eng_date, &d(2025, 6, 1))?;

    // WHERE c = '2025-06-01' on DATE column continues to work.
    let filtered = eng_date.query("SELECT id FROM d.items WHERE c = '2025-06-01'")?;
    assert_eq!(filtered.rows, vec![vec![BqValue::Int64(1)]]);
    Ok(())
}

#[test]
fn issue_156_multirow_update_and_merge_across_all_temporal_types() -> BqResult<()> {
    let mut eng = make_engine("DATE")?;
    let _ = eng.exec("INSERT INTO d.items (id, c) VALUES (1, '2025-06-01'), (2, NULL)")?;
    assert_eq!(
        eng.query("SELECT id, c FROM d.items ORDER BY id")?.rows,
        vec![
            vec![BqValue::Int64(1), d(2025, 6, 1)],
            vec![BqValue::Int64(2), BqValue::Null],
        ]
    );

    let mut eng_mix = make_engine("DATE")?;
    let _ = eng_mix
        .exec("INSERT INTO d.items (id, c) VALUES (1, '2025-06-01'), (2, DATE '2025-06-02')")?;
    assert_eq!(
        eng_mix.query("SELECT id, c FROM d.items ORDER BY id")?.rows,
        vec![
            vec![BqValue::Int64(1), d(2025, 6, 1)],
            vec![BqValue::Int64(2), d(2025, 6, 2)],
        ]
    );

    let cases: &[(&str, &str, BqValue)] = &[
        ("DATE", "'2025-06-01'", d(2025, 6, 1)),
        (
            "DATETIME",
            "'2025-06-01 10:00:00'",
            dt((2025, 6, 1), (10, 0, 0, 0)),
        ),
        (
            "TIMESTAMP",
            "'2025-06-01 10:00:00'",
            ts((2025, 6, 1), (10, 0, 0, 0)),
        ),
        ("TIME", "'10:00:00'", tm(10, 0, 0, 0)),
    ];
    for (col_ty, lit, expected) in cases {
        let mut e1 = make_engine(col_ty)?;
        let _ = e1.exec("INSERT INTO d.items (id) VALUES (1)")?;
        let _ = e1.exec(&format!("UPDATE d.items SET c = {lit} WHERE id = 1"))?;
        assert_single_c(&e1, expected)?;

        let mut e2 = make_engine(col_ty)?;
        let _ = e2.exec("INSERT INTO d.items (id) VALUES (1)")?;
        let _ = e2.exec(&format!(
            "MERGE d.items USING (SELECT 1 AS k) s ON id = k WHEN MATCHED THEN UPDATE SET c = {lit}"
        ))?;
        assert_single_c(&e2, expected)?;

        let mut e3 = make_engine(col_ty)?;
        let _ = e3.exec(&format!(
            "MERGE d.items USING (SELECT 1 AS k) s ON id = k WHEN NOT MATCHED THEN INSERT (id, c) VALUES (k, {lit})"
        ))?;
        assert_single_c(&e3, expected)?;
    }
    Ok(())
}

#[test]
fn issue_156_bad_literals_fail_with_bigquery_message() -> BqResult<()> {
    let cases: &[(&str, &str)] = &[
        ("DATE", "nope"),
        ("DATE", ""),
        ("DATE", "20250601"),
        ("DATE", "2025-02-30"),
        ("DATE", "2025-06-01 10:00:00"),
        ("DATETIME", "nope"),
        ("DATETIME", "2025-06-01 10:00:00+02"),
        ("TIMESTAMP", "nope"),
        ("TIME", "nope"),
        ("TIME", "10:00"),
    ];
    for (col_ty, bad) in cases {
        let mut eng = make_engine(col_ty)?;
        let err = eng
            .exec(&format!("INSERT INTO d.items (id, c) VALUES (1, '{bad}')"))
            .unwrap_err();
        assert_eq!(err.kind, BqErrorKind::Query);
        assert_eq!(
            err.message,
            format!("Could not cast literal \"{bad}\" to type {col_ty}")
        );
    }

    let mut eng = make_engine("DATE")?;
    let _ = eng.exec("INSERT INTO d.items (id) VALUES (1)")?;
    let upd_err = eng
        .exec("UPDATE d.items SET c = 'nope' WHERE id = 1")
        .unwrap_err();
    assert_eq!(
        upd_err.message,
        "Could not cast literal \"nope\" to type DATE"
    );
    Ok(())
}

#[test]
fn issue_156_non_literals_select_merge_ident_and_array_fail() -> BqResult<()> {
    let mut eng = make_engine("DATE")?;
    for expr in [
        "CONCAT('2025-06', '-01')",
        "CAST('2025-06-01' AS STRING)",
        "IF(TRUE, '2025-06-01', NULL)",
        "COALESCE('2025-06-01', NULL)",
        "(SELECT '2025-06-01')",
    ] {
        let err = eng
            .exec(&format!("INSERT INTO d.items (id, c) VALUES (1, {expr})"))
            .unwrap_err();
        assert_eq!(err.kind, BqErrorKind::Query);
        assert_eq!(
            err.message,
            "Value has type STRING which cannot be inserted into column c, which has type DATE",
            "expr={expr}"
        );
    }

    let sel_err = eng
        .exec("INSERT INTO d.items (id, c) SELECT 1, '2025-06-01'")
        .unwrap_err();
    assert_eq!(
        sel_err.message,
        "Query column 2 has type STRING which cannot be inserted into column c, which has type DATE"
    );

    let _ = eng.exec("INSERT INTO d.items (id) VALUES (1)")?;
    let upd_err = eng
        .exec("UPDATE d.items SET c = CONCAT('2025-06', '-01') WHERE id = 1")
        .unwrap_err();
    assert_eq!(
        upd_err.message,
        "Value of type STRING cannot be assigned to c, which has type DATE"
    );

    let mut merge_eng = make_engine("DATE")?;
    let merge_err = merge_eng
        .exec(
            "MERGE d.items USING (SELECT 1 AS k, '2025-06-01' AS v) s ON id = k
             WHEN NOT MATCHED THEN INSERT (id, c) VALUES (k, v)",
        )
        .unwrap_err();
    assert_eq!(
        merge_err.message,
        "Value has type STRING which cannot be inserted into column c, which has type DATE"
    );

    let mut arr_eng = make_engine("ARRAY<DATE>")?;
    let arr_err = arr_eng
        .exec("INSERT INTO d.items (id, c) VALUES (1, ['2025-06-01'])")
        .unwrap_err();
    assert_eq!(
        arr_err.message,
        "Value has type ARRAY<STRING> which cannot be inserted into column c, which has type ARRAY<DATE>"
    );
    Ok(())
}
