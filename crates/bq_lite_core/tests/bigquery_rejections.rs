//! Statements that `BigQuery` rejects, where the error points to, and what script handlers catch.
//! The expected answers were recorded on `BigQuery`; all values are made up.

use bq_lite_core::{BqValue, Engine};

/// First line of the error and its position. An accepted query gives an empty message.
fn error_at(sql: &str) -> (String, Option<(usize, usize)>) {
    let Err(err) = Engine::new().query(sql) else {
        return (String::new(), None);
    };
    let line = err.message.lines().next().unwrap_or_default().to_owned();
    (line, err.span.map(|span| (span.line, span.column)))
}

#[test]
fn rejected_expressions_point_to_the_operand() {
    for (sql, message, position) in [
        (
            "SELECT INTERVAL 1 DAY * 1.5",
            "No matching signature for operator *",
            Some((1, 8)),
        ),
        (
            "SELECT INTERVAL 1 DAY * CAST(NULL AS FLOAT64)",
            "No matching signature for operator *",
            Some((1, 8)),
        ),
        (
            "SELECT DATE_ADD(DATE '2024-01-01', INTERVAL 1 DAY + INTERVAL 1 DAY)",
            "Expected INTERVAL expression",
            Some((1, 36)),
        ),
        (
            "SELECT CAST(1.0 AS JSON)",
            "Invalid cast from FLOAT64 to JSON",
            Some((1, 13)),
        ),
        (
            "SELECT\n  NULL + 1",
            "Operands of + cannot be literal NULL",
            Some((2, 3)),
        ),
    ] {
        assert_eq!(error_at(sql), (message.to_owned(), position), "{sql}");
    }
}

#[test]
fn errors_of_values_have_no_position() {
    assert_eq!(
        error_at("SELECT 1/0"),
        ("division by zero: 1 / 0".to_owned(), None)
    );
}

#[test]
fn a_clause_error_has_a_position_only_when_one_clause_can_be_meant() {
    let one = "SELECT COUNT(*) FROM UNNEST([1]) x WHERE 'a'";
    assert_eq!(error_at(one).1, Some((1, 42)));
    let two = "SELECT COUNT(*) FROM (SELECT x FROM UNNEST([1]) x WHERE TRUE) WHERE 'a'";
    let (message, position) = error_at(two);
    assert!(message.starts_with("WHERE clause should return type BOOL"));
    assert_eq!(position, None);
}

#[test]
fn handlers_catch_statements_that_are_not_valid() {
    for sql in [
        "BEGIN DELETE FROM d.t; EXCEPTION WHEN ERROR THEN SELECT 'caught'; END",
        "BEGIN SELECT NULL + 1; EXCEPTION WHEN ERROR THEN SELECT 'caught'; END",
    ] {
        let mut engine = Engine::new();
        engine.exec("CREATE SCHEMA d").unwrap();
        engine.exec("CREATE TABLE d.t (x INT64)").unwrap();
        let rows = engine.exec_script(sql).unwrap().rows;
        assert_eq!(
            rows,
            vec![vec![BqValue::String("caught".to_owned())]],
            "{sql}"
        );
    }
}

#[test]
fn domains_follow_the_public_suffix_list() {
    let rows = Engine::new()
        .query(
            "SELECT NET.PUBLIC_SUFFIX('www.example.co.uk'), NET.REG_DOMAIN('www.example.co.uk'),
                    NET.PUBLIC_SUFFIX('foo.github.io'), NET.REG_DOMAIN('localhost'),
                    EXTRACT(NANOSECOND FROM TIME '01:02:03.123456')",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        vec![vec![
            BqValue::String("co.uk".to_owned()),
            BqValue::String("example.co.uk".to_owned()),
            BqValue::String("io".to_owned()),
            BqValue::Null,
            BqValue::Int64(123_456_000),
        ]]
    );
}
