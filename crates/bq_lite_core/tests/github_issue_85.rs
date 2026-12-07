use bq_lite_core::{BqErrorKind, BqValue, Engine};

/// Complete list of all 96 `GoogleSQL` reserved keywords (`BigQuery` Standard SQL).
const ALL_RESERVED_KEYWORDS: &[&str] = &[
    "ALL",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "ASC",
    "ASSERT_ROWS_MODIFIED",
    "AT",
    "BETWEEN",
    "BY",
    "CASE",
    "CAST",
    "COLLATE",
    "CONTAINS",
    "CREATE",
    "CROSS",
    "CUBE",
    "CURRENT",
    "DEFAULT",
    "DEFINE",
    "DESC",
    "DISTINCT",
    "ELSE",
    "END",
    "ENUM",
    "ESCAPE",
    "EXCEPT",
    "EXCLUDE",
    "EXISTS",
    "EXTRACT",
    "FALSE",
    "FETCH",
    "FOLLOWING",
    "FOR",
    "FROM",
    "FULL",
    "GROUP",
    "GROUPING",
    "GROUPS",
    "HASH",
    "HAVING",
    "IF",
    "IGNORE",
    "IN",
    "INNER",
    "INTERSECT",
    "INTERVAL",
    "INTO",
    "IS",
    "JOIN",
    "LATERAL",
    "LEFT",
    "LIKE",
    "LIMIT",
    "LOOKUP",
    "MERGE",
    "NATURAL",
    "NEW",
    "NO",
    "NOT",
    "NULL",
    "NULLS",
    "OF",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "PRECEDING",
    "PROTO",
    "QUALIFY",
    "RANGE",
    "RECURSIVE",
    "RESPECT",
    "RIGHT",
    "ROLLUP",
    "ROWS",
    "SELECT",
    "SET",
    "SOME",
    "STRUCT",
    "TABLESAMPLE",
    "THEN",
    "TO",
    "TREAT",
    "TRUE",
    "UNBOUNDED",
    "UNION",
    "UNNEST",
    "USING",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHIN",
];

fn assert_unexpected_keyword(eng: &Engine, sql: &str, kw: &str) {
    let res = eng.query(sql);
    assert!(res.is_err(), "expected syntax error for SQL: {sql}");
    if let Err(err) = res {
        assert_eq!(
            err.kind,
            BqErrorKind::Syntax,
            "expected Syntax error for SQL: {sql}, got: {err}"
        );
        let expected = format!("Syntax error: Unexpected keyword {kw}");
        assert!(
            err.message.contains(&expected),
            "expected '{expected}' in error for SQL: {sql}, got: {}",
            err.message
        );
    }
}

#[test]
fn issue_85_all_96_reserved_keywords_rejected_in_alias_positions() {
    assert_eq!(ALL_RESERVED_KEYWORDS.len(), 96);
    let eng = Engine::new();

    for &kw in ALL_RESERVED_KEYWORDS {
        let lower = kw.to_ascii_lowercase();
        assert_unexpected_keyword(&eng, &format!("SELECT 1 AS {lower}"), kw);
        assert_unexpected_keyword(&eng, &format!("SELECT STRUCT(1 AS {lower}) AS s"), kw);
        assert_unexpected_keyword(
            &eng,
            &format!("SELECT x FROM (SELECT 1 AS x) AS {lower}"),
            kw,
        );
        let expected_cte_kw = if kw == "RECURSIVE" { "AS" } else { kw };
        assert_unexpected_keyword(
            &eng,
            &format!("WITH {lower} AS (SELECT 1 AS x) SELECT x FROM {lower}"),
            expected_cte_kw,
        );
    }
}

#[test]
fn issue_85_backtick_quoted_and_unreserved_identifiers_still_work() {
    let eng = Engine::new();

    for kw in ["at", "from", "select", "end", "by", "with"] {
        let qr = eng.query(&format!("SELECT 1 AS `{kw}`")).unwrap();
        assert_eq!(qr.rows, vec![vec![BqValue::Int64(1)]]);

        let qr = eng
            .query(&format!("SELECT STRUCT(1 AS `{kw}`).`{kw}` AS v"))
            .unwrap();
        assert_eq!(qr.rows, vec![vec![BqValue::Int64(1)]]);

        let qr = eng
            .query(&format!("SELECT `{kw}`.x FROM (SELECT 1 AS x) AS `{kw}`"))
            .unwrap();
        assert_eq!(qr.rows, vec![vec![BqValue::Int64(1)]]);

        let qr = eng
            .query(&format!(
                "WITH `{kw}` AS (SELECT 1 AS x) SELECT x FROM `{kw}`"
            ))
            .unwrap();
        assert_eq!(qr.rows, vec![vec![BqValue::Int64(1)]]);
    }

    // Non-reserved identifiers remain valid unquoted.
    for ident in ["foo", "date", "time", "status", "value", "type", "offset"] {
        let qr = eng.query(&format!("SELECT 1 AS {ident}")).unwrap();
        assert_eq!(qr.rows, vec![vec![BqValue::Int64(1)]]);
    }

    // AT TIME ZONE contextual usage still works.
    let tz = eng
        .query("SELECT EXTRACT(HOUR FROM TIMESTAMP '2026-01-01 12:00:00 UTC' AT TIME ZONE 'UTC')")
        .unwrap();
    assert_eq!(tz.rows, vec![vec![BqValue::Int64(12)]]);
}

#[test]
fn issue_85_other_alias_and_identifier_positions_reject_reserved_keywords() {
    let eng = Engine::new();

    assert_unexpected_keyword(
        &eng,
        "SELECT * REPLACE (2 AS at) FROM (SELECT 1 AS x)",
        "AT",
    );
    assert_unexpected_keyword(
        &eng,
        "SELECT SUM(x) OVER at FROM (SELECT 1 AS x) WINDOW at AS (ORDER BY x)",
        "AT",
    );
    assert_unexpected_keyword(&eng, "SELECT WITH(at AS 1, 2)", "AT");
    assert_unexpected_keyword(&eng, "SELECT 1 AS x |> AS at", "AT");
    assert_unexpected_keyword(&eng, "SELECT CAST(STRUCT(1) AS STRUCT<from INT64>)", "FROM");

    // Quoted struct type field name still works.
    let qr = eng
        .query("SELECT CAST(STRUCT(1) AS STRUCT<`from` INT64>).`from`")
        .unwrap();
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(1)]]);
}
