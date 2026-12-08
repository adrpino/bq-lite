use bq_lite_core::{BqErrorKind, BqValue, Engine};

fn assert_invalid_format_error(eng: &Engine, sql: &str) {
    let res = eng.query(sql);
    assert!(res.is_err(), "expected error for SQL: {sql}");
    if let Err(err) = res {
        assert_eq!(
            err.kind,
            BqErrorKind::Semantic,
            "expected Semantic error for SQL: {sql}, got: {err}"
        );
    }
}

#[test]
fn issue_87_invalid_format_specifier_returns_error_without_panicking() {
    let eng = Engine::new();

    for fmt in ["%Q", "%", "%@"] {
        assert_invalid_format_error(
            &eng,
            &format!("SELECT FORMAT_DATE('{fmt}', DATE '2024-01-01')"),
        );
        assert_invalid_format_error(
            &eng,
            &format!("SELECT FORMAT_DATE('{fmt}', DATETIME '2024-01-01 12:30:00')"),
        );
        assert_invalid_format_error(
            &eng,
            &format!("SELECT FORMAT_DATETIME('{fmt}', DATETIME '2024-01-01 12:30:00')"),
        );
        assert_invalid_format_error(
            &eng,
            &format!("SELECT FORMAT_DATETIME('{fmt}', TIMESTAMP '2024-01-01 12:30:00+00')"),
        );
        assert_invalid_format_error(
            &eng,
            &format!("SELECT FORMAT_TIME('{fmt}', TIME '12:30:00')"),
        );
        assert_invalid_format_error(
            &eng,
            &format!("SELECT FORMAT_TIMESTAMP('{fmt}', TIMESTAMP '2024-01-01 00:00:00+00')"),
        );
        assert_invalid_format_error(
            &eng,
            &format!(
                "SELECT FORMAT_TIMESTAMP('{fmt}', TIMESTAMP '2024-01-01 00:00:00+00', 'America/New_York')"
            ),
        );
        assert_invalid_format_error(
            &eng,
            &format!(
                "SELECT FORMAT_TIMESTAMP('{fmt}', TIMESTAMP '2024-01-01 00:00:00+00', '+02:00')"
            ),
        );
    }
}

#[test]
fn issue_87_safe_prefix_and_valid_or_null_formats() {
    let eng = Engine::new();

    for sql in [
        "SELECT SAFE.FORMAT_DATE('%Q', DATE '2024-01-01')",
        "SELECT SAFE.FORMAT_DATETIME('%Q', DATETIME '2024-01-01 12:30:00')",
        "SELECT SAFE.FORMAT_TIME('%Q', TIME '12:30:00')",
        "SELECT SAFE.FORMAT_TIMESTAMP('%Q', TIMESTAMP '2024-01-01 00:00:00+00')",
        "SELECT FORMAT_DATE(NULL, DATE '2024-01-01')",
        "SELECT FORMAT_DATE('%Q', CAST(NULL AS DATE))",
    ] {
        let qr = eng.query(sql).unwrap();
        assert_eq!(qr.rows, vec![vec![BqValue::Null]], "failed SQL: {sql}");
    }

    let valid = eng
        .query(
            "SELECT
                FORMAT_DATE('%Y-%m-%d', DATE '2024-01-01'),
                FORMAT_DATETIME('%Y-%m-%d %H:%M', DATETIME '2024-01-01 12:30:00'),
                FORMAT_TIME('%H:%M:%S', TIME '12:30:45'),
                FORMAT_TIMESTAMP('%Y-%m-%d %H:%M', TIMESTAMP '2024-01-01 12:30:00+00')",
        )
        .unwrap();
    assert_eq!(
        valid.rows,
        vec![vec![
            BqValue::String("2024-01-01".to_owned()),
            BqValue::String("2024-01-01 12:30".to_owned()),
            BqValue::String("12:30:45".to_owned()),
            BqValue::String("2024-01-01 12:30".to_owned()),
        ]]
    );
}
