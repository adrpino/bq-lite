use bq_lite_core::types::StructField;
use bq_lite_core::{BqErrorKind, BqType, BqValue, Engine};

#[test]
fn group_by_ordinals_expand_select_star_and_qualified_star() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA s;
         CREATE TABLE s.kv (k INT64, v STRING);
         INSERT INTO s.kv VALUES (1, 'a'), (1, 'a'), (2, 'b');",
    )
    .unwrap();

    let star = eng
        .query("SELECT * FROM s.kv GROUP BY 1, 2 ORDER BY 1")
        .unwrap();
    assert_eq!(
        star.rows,
        vec![
            vec![BqValue::Int64(1), BqValue::String("a".to_owned())],
            vec![BqValue::Int64(2), BqValue::String("b".to_owned())],
        ]
    );

    let qual_star = eng
        .query("SELECT t.* FROM s.kv AS t GROUP BY 1, t.v ORDER BY 1")
        .unwrap();
    assert_eq!(qual_star.rows, star.rows);
}

#[test]
fn from_join_where_validation_and_using_dedup() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA s;
         CREATE TABLE s.kv (k INT64, v STRING);
         INSERT INTO s.kv VALUES (1, 'a'), (2, 'b');",
    )
    .unwrap();

    // Duplicate table aliases in the same FROM clause are rejected
    let dup = eng.query("SELECT 1 FROM s.kv, s.kv").unwrap_err();
    assert_eq!(dup.kind, BqErrorKind::Query);
    assert!(dup.message.contains("Duplicate table alias"));

    let dup_alias = eng
        .query("SELECT 1 FROM s.kv a JOIN s.kv a ON a.k = a.k")
        .unwrap_err();
    assert!(dup_alias.message.contains("Duplicate table alias"));

    // INNER/LEFT/RIGHT/FULL JOIN without ON or USING is rejected
    let bare_join = eng.query("SELECT 1 FROM s.kv a JOIN s.kv b").unwrap_err();
    assert_eq!(bare_join.kind, BqErrorKind::Query);

    let bare_right = eng
        .query("SELECT 1 FROM s.kv a RIGHT JOIN s.kv b")
        .unwrap_err();
    assert_eq!(bare_right.kind, BqErrorKind::Query);

    // Non-BOOL WHERE and JOIN ON predicates are rejected
    let bad_where = eng.query("SELECT k FROM s.kv WHERE 5").unwrap_err();
    assert!(bad_where.message.contains("BOOL"));

    let bad_on = eng
        .query("SELECT a.k FROM s.kv a JOIN s.kv b ON 5")
        .unwrap_err();
    assert!(bad_on.message.contains("BOOL"));

    // Repeated columns in JOIN ... USING (k, k, v, k) are deduplicated
    let dedup = eng
        .query("SELECT * FROM s.kv a JOIN s.kv b USING (k, k, v, k) ORDER BY k")
        .unwrap();
    assert_eq!(dedup.columns.len(), 2);
    assert_eq!(dedup.rows.len(), 2);
}

#[test]
fn grouping_having_and_qualify_validation() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA s;
         CREATE TABLE s.kv (k INT64, v STRING);
         INSERT INTO s.kv VALUES (1, 'a'), (2, 'a'), (3, 'b');",
    )
    .unwrap();

    // Ungrouped column reference in SELECT with aggregation is rejected
    let ungrouped = eng.query("SELECT k, COUNT(*) FROM s.kv").unwrap_err();
    assert_eq!(ungrouped.kind, BqErrorKind::Query);
    assert!(ungrouped.message.contains("neither grouped nor aggregated"));

    // Nested aggregate is rejected
    let nested = eng.query("SELECT SUM(SUM(k)) FROM s.kv").unwrap_err();
    assert!(nested.message.contains("Aggregations of aggregations"));

    // HAVING without GROUP BY or aggregation is rejected
    let bad_having = eng.query("SELECT k FROM s.kv HAVING TRUE").unwrap_err();
    assert!(bad_having.message.contains("HAVING"));

    // Aggregates inside QUALIFY and window-over-aggregate succeed
    let qual = eng
        .query(
            "SELECT v, SUM(k) AS total
             FROM s.kv
             GROUP BY v
             QUALIFY SUM(k) > 2 AND ROW_NUMBER() OVER (ORDER BY SUM(k) DESC) = 1",
        )
        .unwrap();
    assert_eq!(
        qual.rows,
        vec![vec![BqValue::String("a".to_owned()), BqValue::Int64(3)]]
    );

    let win_over_agg = eng
        .query("SELECT SUM(SUM(k)) OVER () AS grand FROM s.kv")
        .unwrap();
    assert_eq!(win_over_agg.rows, vec![vec![BqValue::Int64(6)]]);
}

#[test]
fn pipe_drop_aggregate_and_join_validation() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA s;
         CREATE TABLE s.kv (k INT64, v STRING);
         INSERT INTO s.kv VALUES (1, 'a'), (2, 'b');",
    )
    .unwrap();

    // |> DROP rejects duplicate, unknown, table alias, internal alias, and dropping all columns
    assert!(eng.query("FROM s.kv |> DROP k, k").is_err());
    assert!(eng.query("FROM s.kv |> DROP missing_col").is_err());
    assert!(eng.query("FROM s.kv AS t |> DROP t").is_err());
    assert!(eng.query("FROM s.kv |> DROP `$internal`").is_err());
    assert!(eng.query("FROM s.kv |> DROP k, v").is_err());

    // |> AGGREGATE rejects non-aggregate expressions
    let bad_agg = eng.query("FROM s.kv |> AGGREGATE k").unwrap_err();
    assert!(bad_agg.message.contains("non-aggregate"));

    // |> AGGREGATE supports ROLLUP in GROUP BY
    let rollup = eng
        .query("FROM s.kv |> AGGREGATE COUNT(*) AS c GROUP BY ROLLUP(v)")
        .unwrap();
    assert_eq!(rollup.rows.len(), 3);

    // |> JOIN rejects duplicate table alias
    assert!(eng.query("FROM s.kv |> JOIN s.kv USING (k)").is_err());
}

#[test]
fn table_range_variable_takes_precedence_over_other_or_ambiguous_columns() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA s;
         CREATE TABLE s.kv (k INT64, v STRING);
         INSERT INTO s.kv VALUES (1, 'a');",
    )
    .unwrap();

    // `v` is an explicit table range variable AND a column on both joined tables:
    // range variable `v` wins as STRUCT<k INT64, v STRING>, while `v.v` and `kv2.v` remain STRING.
    let qr = eng
        .query("SELECT v, v.v AS vv, kv2.v AS kv2v FROM s.kv v, s.kv kv2")
        .unwrap();
    assert_eq!(
        qr.columns[0].ty,
        BqType::Struct(vec![
            StructField::named("k", BqType::Int64),
            StructField::named("v", BqType::String),
        ])
    );
    assert_eq!(qr.columns[1].ty, BqType::String);
    assert_eq!(qr.columns[2].ty, BqType::String);

    // Explicit subquery range variable `value` wins over column `value` from an earlier scan.
    let sub = eng
        .query("SELECT value FROM (SELECT 1 value), (SELECT 2) value")
        .unwrap();
    assert!(matches!(sub.columns[0].ty, BqType::Struct(_)));
}

#[test]
fn like_any_all_some_and_parser_grammar_tightening() {
    let eng = Engine::new();

    // LIKE ANY / SOME / ALL with list, UNNEST, subquery, NOT LIKE, empty, and NULLs
    let qr = eng
        .query(
            "SELECT
               'hello' LIKE ANY ('h%', 'x%') AS any_t,
               'hello' LIKE SOME ('z%', '%lo') AS some_t,
               'hello' LIKE ALL ('h%', '%o') AS all_t,
               'hello' LIKE ALL ('h%', 'x%') AS all_f,
               'hello' NOT LIKE ANY ('h%', 'x%') AS not_any_t,
               'hello' NOT LIKE ALL ('x%', 'y%') AS not_all_t,
               'hello' LIKE ANY UNNEST(['a%', 'he%']) AS unnest_t,
               'hello' LIKE ANY UNNEST(CAST([] AS ARRAY<STRING>)) AS empty_any,
               'hello' LIKE ALL UNNEST(CAST([] AS ARRAY<STRING>)) AS empty_all,
               'hello' LIKE ANY ('x%', NULL) AS any_null,
               'hello' LIKE ALL ('h%', NULL) AS all_null,
               'hello' LIKE ANY (SELECT p FROM UNNEST(['x%', 'h%']) AS p) AS sub_t",
        )
        .unwrap();
    assert_eq!(
        qr.rows,
        vec![vec![
            BqValue::Bool(true),
            BqValue::Bool(true),
            BqValue::Bool(true),
            BqValue::Bool(false),
            BqValue::Bool(true),
            BqValue::Bool(true),
            BqValue::Bool(true),
            BqValue::Bool(false),
            BqValue::Bool(true),
            BqValue::Null,
            BqValue::Null,
            BqValue::Bool(true),
        ]]
    );

    // Grouped HAVING with LIKE ANY
    let grp = eng
        .query(
            "WITH t AS (SELECT 'apple' AS w UNION ALL SELECT 'pear')
             SELECT w FROM t GROUP BY w HAVING w LIKE ANY ('ap%', 'z%')",
        )
        .unwrap();
    assert_eq!(grp.rows, vec![vec![BqValue::String("apple".to_owned())]]);

    // Lexer rejects missing whitespace between numeric literal and identifier / invalid exponents
    for bad in [
        "SELECT 2.2m",
        "SELECT 1BEGIN",
        "SELECT .1dayago",
        "SELECT 1.0x1",
        "SELECT 1e+",
        "SELECT 0x",
    ] {
        assert!(
            bq_lite_core::parser::parse_statement(bad).is_err(),
            "expected syntax error for: {bad}"
        );
    }

    // Non-associative comparisons, reserved keywords, FROM parenthesization, call modifier order, DECLARE
    for bad in [
        "SELECT 1 > 3 > 5",
        "SELECT 1 BETWEEN 0 AND 2 BETWEEN 0 AND 3",
        "SELECT 1 BETWEEN 0 AND 2 IS NULL",
        "SELECT * FROM select",
        "ALTER TABLE t ADD COLUMN union STRING",
        "SELECT * FROM (t1)",
        "SELECT * FROM a, b RIGHT JOIN c ON b.id = c.id",
        "SELECT * FROM a, b FULL JOIN c ON b.id = c.id",
        "SELECT LEAD(a) IGNORE NULLS OVER () FROM t",
        "SELECT ARRAY_AGG(x ORDER BY z HAVING MIN y) FROM t",
        "DECLARE x;",
        "DECLARE STRUCT INT64;",
    ] {
        assert!(
            bq_lite_core::parser::parse_script(bad).is_err(),
            "expected syntax error for: {bad}"
        );
    }
}

#[test]
fn analyzer_burndown_dotstar_windows_pivot_unpivot_and_pipe_scoping() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA ds;
         CREATE TABLE ds.kv (key INT64, value STRING);
         INSERT INTO ds.kv VALUES (1, 'a'), (2, 'b');",
    )
    .unwrap();

    // Window inside expr.* and implicit field names in grouped STRUCT(...).*
    let win_star = eng
        .query(
            "WITH t AS (SELECT 1 AS k, 'a' AS v)
             SELECT ANY_VALUE([t]) OVER ()[OFFSET(0)].* FROM t",
        )
        .unwrap();
    assert_eq!(win_star.columns.len(), 2);
    assert_eq!(win_star.columns[0].name, "k");
    assert_eq!(win_star.columns[1].name, "v");

    let grp_struct_star = eng
        .query("SELECT STRUCT(x).* FROM UNNEST([1, 2, 3]) AS x GROUP BY x ORDER BY x")
        .unwrap();
    assert_eq!(grp_struct_star.columns[0].name, "x");

    // Correlated array-path UNNEST shadows outer array column
    let corr = eng
        .query("SELECT (SELECT SUM(y) FROM t.y GROUP BY t.x) FROM (SELECT 1 AS x, [2, 3] AS y) t")
        .unwrap();
    assert_eq!(corr.rows, vec![vec![BqValue::Int64(5)]]);

    // PIVOT with qualified FOR column + UNPIVOT with integer labels
    let piv = eng
        .query("SELECT * FROM ds.kv k PIVOT(SUM(k.key) FOR k.key IN (1 AS one, 2 AS two))")
        .unwrap();
    assert_eq!(piv.columns.len(), 3);

    let unpiv = eng
        .query("SELECT * FROM (SELECT 10 AS a, 20 AS b) UNPIVOT(v FOR lbl IN (a AS 1, b AS 2)) ORDER BY lbl")
        .unwrap();
    assert_eq!(
        unpiv.rows,
        vec![
            vec![BqValue::Int64(10), BqValue::Int64(1)],
            vec![BqValue::Int64(20), BqValue::Int64(2)],
        ]
    );

    // Pipe SELECT DISTINCT / AS STRUCT and pre-SET/pre-RENAME table alias range-variable preservation
    let pset = eng
        .query(
            "FROM ds.kv AS k |> SET key = 1.5 |> SELECT key, k.key AS orig_key |> ORDER BY orig_key |> LIMIT 1",
        )
        .unwrap();
    assert_eq!(pset.columns[0].ty, BqType::Float64);
    assert_eq!(pset.columns[1].ty, BqType::Int64);

    let pdist = eng
        .query("SELECT 1 AS x UNION ALL SELECT 1 |> SELECT DISTINCT x")
        .unwrap();
    assert_eq!(pdist.rows.len(), 1);

    // Temporal subtraction -> INTERVAL and DATE + INTERVAL -> DATETIME
    let iv = eng
        .query("SELECT DATE '2024-05-19' - DATE '2024-05-10', DATE '2024-05-10' + INTERVAL 1 DAY")
        .unwrap();
    assert_eq!(iv.columns[0].ty, BqType::Interval);
    assert_eq!(iv.columns[1].ty, BqType::Datetime);
}

#[test]
fn analyzer_burndown_semantic_error_validation() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA ds;
         CREATE TABLE ds.kv (key INT64, value STRING);
         INSERT INTO ds.kv VALUES (1, 'a'), (2, 'b');",
    )
    .unwrap();

    // Semantic error checks across SELECT, GROUP BY, HAVING, ORDER BY, QUALIFY, WITH, PIVOT, UNPIVOT, JSON, INTERVAL, PIPE
    for bad in [
        "SELECT a.*",
        "SELECT 1 WHERE TRUE",
        "SELECT SUM(1)",
        "SELECT 1 ORDER BY 1",
        "SELECT * FROM ds.kv ORDER BY -1",
        "SELECT * FROM ds.kv ORDER BY 'foo'",
        "SELECT key, key FROM ds.kv ORDER BY key",
        "SELECT key, key FROM ds.kv GROUP BY key",
        "SELECT SUM(key) AS key FROM ds.kv HAVING SUM(key) > 5",
        "SELECT DISTINCT key FROM ds.kv ORDER BY value",
        "SELECT DISTINCT key FROM ds.kv GROUP BY key ORDER BY MAX(key)",
        "SELECT key FROM ds.kv QUALIFY key > 0",
        "SELECT ROW_NUMBER() OVER () AS rn FROM ds.kv QUALIFY rn",
        "SELECT ds.kv FROM ds.kv GROUP BY key",
        "SELECT COUNT(*, 1) FROM ds.kv",
        "SELECT COUNT(* IGNORE NULLS) FROM ds.kv",
        "SELECT ARRAY_AGG(CAST(NULL AS ARRAY<INT64>)) FROM ds.kv",
        "SELECT value, GROUPING(1) FROM ds.kv GROUP BY ROLLUP(value)",
        "WITH a AS (SELECT 1), A AS (SELECT 2) SELECT * FROM a",
        "WITH t AS (SELECT 1 FROM no_such_table) SELECT * FROM ds.kv",
        "WITH r1 AS (SELECT * FROM r2), r2 AS (SELECT 1) SELECT 2",
        "WITH r1 AS (SELECT * FROM r1) SELECT 2",
        "WITH `` AS (SELECT 1) SELECT 2",
        "SELECT * FROM ds.kv PIVOT(3 FOR key IN (1))",
        "SELECT * FROM ds.kv PIVOT(SUM(key) FOR key IN (1, 'bad'))",
        "SELECT * FROM (SELECT 1 AS a, 'x' AS b) UNPIVOT(v FOR k IN (a, b))",
        "SELECT * FROM (SELECT 1 AS a, 2 AS b) UNPIVOT(v FOR k IN (a, a))",
        "SELECT JSON '1' = JSON '1'",
        "SELECT JSON_EXTRACT('{\"a\":1}', p) FROM (SELECT '$.a' AS p)",
        "SELECT INTERVAL CONCAT('1', '2') MONTH",
        "SELECT INTERVAL 2-1 YEAR TO MONTH",
        "SELECT 1 AS x |> AGGREGATE GROUP BY ()",
        "SELECT 1 AS x |> AGGREGATE GROUP BY 1",
        "FROM ds.kv |> SET key = 1, KEY = 2",
        "FROM ds.kv |> RENAME key AS a, KEY AS b",
    ] {
        assert!(
            eng.query(bad).is_err(),
            "expected semantic/syntax error for: {bad}"
        );
    }
}
