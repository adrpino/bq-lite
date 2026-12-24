use bq_lite_core::{BqValue, Engine};

#[test]
fn issue_87_unknown_format_elements_are_copied_without_panicking() {
    let eng = Engine::new();
    for (sql, want) in [
        ("FORMAT_DATE('%Q', DATE '2024-01-01')", "1"),
        ("FORMAT_DATE('%', DATE '2024-01-01')", "%"),
        ("FORMAT_DATE('%@', DATE '2024-01-01')", "%@"),
        ("FORMAT_DATETIME('%Q', DATETIME '2024-01-01 12:30:00')", "1"),
        ("FORMAT_TIME('%Q', TIME '12:30:00')", "%Q"),
        (
            "FORMAT_TIMESTAMP('%Q', TIMESTAMP '2024-05-01 00:00:00+00')",
            "2",
        ),
    ] {
        let qr = eng.query(&format!("SELECT {sql}, SAFE.{sql}")).unwrap();
        let text = BqValue::String(want.to_owned());
        assert_eq!(qr.rows, vec![vec![text.clone(), text]], "failed SQL: {sql}");
    }
}

#[test]
fn issue_87_valid_and_null_formats() {
    let eng = Engine::new();

    for sql in [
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
