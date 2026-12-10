//! Regression tests for GitHub issue #125:
//! QUALIFY: a select alias named like a table alias should shadow it
//! (`BigQuery`: `Cannot access field … on a value with type …`).

use bq_lite_core::{BqValue, Engine};

#[test]
fn issue_125_qualify_select_alias_shadows_table_alias_in_over() {
    let engine = Engine::new();
    let sql = "
        WITH a AS (SELECT 1 AS id, TIMESTAMP '2026-01-01' AS t, 2.0 AS v),
             b AS (SELECT 1 AS id, TIMESTAMP '2026-01-02' AS t, 3.0 AS v)
        SELECT a.id, b.v AS b
        FROM a JOIN b ON b.id = a.id
        QUALIFY ROW_NUMBER() OVER (PARTITION BY a.id ORDER BY b.t DESC) = 1
    ";
    let err = engine
        .query(sql)
        .expect_err("SELECT alias `b` (FLOAT64) must shadow table alias `b` in QUALIFY");
    let msg = err.to_string();
    assert!(
        msg.contains("Cannot access field t on a value with type FLOAT64"),
        "unexpected error: {msg}"
    );
}

#[test]
fn issue_125_qualify_select_alias_shadowing_on_empty_and_null_inputs() {
    let engine = Engine::new();
    let empty_sql = "
        WITH a AS (SELECT 1 AS id, TIMESTAMP '2026-01-01' AS t, 2.0 AS v LIMIT 0),
             b AS (SELECT 1 AS id, TIMESTAMP '2026-01-02' AS t, 3.0 AS v LIMIT 0)
        SELECT a.id, b.v AS b
        FROM a JOIN b ON b.id = a.id
        QUALIFY ROW_NUMBER() OVER (PARTITION BY a.id ORDER BY b.t DESC) = 1
    ";
    let err = engine
        .query(empty_sql)
        .expect_err("empty tables must still reject invalid field access on shadowed SELECT alias");
    assert!(
        err.to_string()
            .contains("Cannot access field t on a value with type FLOAT64"),
        "unexpected error: {err}"
    );

    let null_sql = "
        WITH a AS (SELECT 1 AS id, TIMESTAMP '2026-01-01' AS t, 2.0 AS v),
             b AS (SELECT 1 AS id, TIMESTAMP '2026-01-02' AS t, CAST(NULL AS FLOAT64) AS v)
        SELECT a.id, b.v AS b
        FROM a JOIN b ON b.id = a.id
        QUALIFY ROW_NUMBER() OVER (PARTITION BY a.id ORDER BY b.t DESC) = 1
    ";
    let err = engine
        .query(null_sql)
        .expect_err("NULL FLOAT64 value must still reject invalid field access on shadowed alias");
    assert!(
        err.to_string()
            .contains("Cannot access field t on a value with type FLOAT64"),
        "unexpected error: {err}"
    );
}

#[test]
fn issue_125_qualify_struct_select_alias_shadows_table_alias() {
    let engine = Engine::new();
    // Table `b` orders (k='first' has b.t=100, k='second' has b.t=1), while the
    // SELECT alias `b` (a STRUCT) has b.t=1 for 'first' and b.t=100 for 'second'.
    // Because SELECT alias `b` shadows table `b`, ORDER BY b.t DESC must pick 'second'.
    let sql = "
        WITH a AS (
          SELECT 1 AS id, 'first' AS k, 1 AS s_t
          UNION ALL
          SELECT 1 AS id, 'second' AS k, 100 AS s_t
        ),
        b AS (
          SELECT 'first' AS k, 100 AS t
          UNION ALL
          SELECT 'second' AS k, 1 AS t
        )
        SELECT a.k, STRUCT(a.s_t AS t) AS b
        FROM a JOIN b ON b.k = a.k
        QUALIFY ROW_NUMBER() OVER (PARTITION BY a.id ORDER BY b.t DESC) = 1
    ";
    let res = engine
        .query(sql)
        .expect("STRUCT SELECT alias with field `t` should shadow table `b`");
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], BqValue::String("second".to_owned()));

    let missing_field_sql = "
        WITH a AS (SELECT 1 AS id, 10 AS x),
             b AS (SELECT 1 AS id, 20 AS t)
        SELECT a.id, STRUCT(a.x AS x) AS b
        FROM a JOIN b ON b.id = a.id
        QUALIFY ROW_NUMBER() OVER (PARTITION BY a.id ORDER BY b.t DESC) = 1
    ";
    let err = engine
        .query(missing_field_sql)
        .expect_err("STRUCT SELECT alias missing field `t` must error");
    assert!(
        err.to_string().contains("Field name t does not exist"),
        "unexpected error: {err}"
    );
}

#[test]
fn issue_125_qualify_direct_predicate_and_window_alias_shadowing() {
    let engine = Engine::new();
    let direct_pred_sql = "
        WITH a AS (SELECT 1 AS id, TIMESTAMP '2026-01-01' AS t, 2.0 AS v),
             b AS (SELECT 1 AS id, TIMESTAMP '2026-01-02' AS t, 3.0 AS v)
        SELECT a.id, b.v AS b, ROW_NUMBER() OVER (PARTITION BY a.id ORDER BY a.t DESC) AS rn
        FROM a JOIN b ON b.id = a.id
        QUALIFY rn = 1 AND b.t IS NOT NULL
    ";
    let err = engine
        .query(direct_pred_sql)
        .expect_err("direct QUALIFY predicate must see SELECT alias `b`");
    assert!(
        err.to_string()
            .contains("Cannot access field t on a value with type FLOAT64"),
        "unexpected error: {err}"
    );

    let win_alias_sql = "
        WITH a AS (SELECT 1 AS id, TIMESTAMP '2026-01-01' AS t, 2.0 AS v),
             b AS (SELECT 1 AS id, TIMESTAMP '2026-01-02' AS t, 3.0 AS v)
        SELECT a.id, ROW_NUMBER() OVER (PARTITION BY a.id ORDER BY a.t DESC) AS b
        FROM a JOIN b ON b.id = a.id
        QUALIFY b.t IS NOT NULL
    ";
    let err = engine
        .query(win_alias_sql)
        .expect_err("window SELECT alias `b` (INT64) must shadow table `b` in QUALIFY");
    assert!(
        err.to_string()
            .contains("Cannot access field t on a value with type INT64"),
        "unexpected error: {err}"
    );
}

#[test]
fn issue_125_qualify_grouped_and_non_shadowed_and_bare_alias() {
    let engine = Engine::new();
    let grouped_sql = "
        WITH a AS (SELECT 1 AS id, TIMESTAMP '2026-01-01' AS t, 2.0 AS v),
             b AS (SELECT 1 AS id, TIMESTAMP '2026-01-02' AS t, 3.0 AS v)
        SELECT a.id, MAX(b.v) AS b
        FROM a JOIN b ON b.id = a.id
        GROUP BY a.id
        QUALIFY ROW_NUMBER() OVER (PARTITION BY a.id ORDER BY b.t DESC) = 1
    ";
    let err = engine
        .query(grouped_sql)
        .expect_err("GROUP BY + QUALIFY must shadow table alias `b` with SELECT alias `b`");
    assert!(
        err.to_string()
            .contains("Cannot access field t on a value with type FLOAT64"),
        "unexpected error: {err}"
    );

    let non_shadowed_sql = "
        WITH a AS (SELECT 1 AS id, TIMESTAMP '2026-01-01' AS t, 2.0 AS v),
             b AS (SELECT 1 AS id, TIMESTAMP '2026-01-02' AS t, 3.0 AS v)
        SELECT a.id, b.v AS val
        FROM a JOIN b ON b.id = a.id
        QUALIFY ROW_NUMBER() OVER (PARTITION BY a.id ORDER BY b.t DESC) = 1
    ";
    let res = engine
        .query(non_shadowed_sql)
        .expect("non-shadowed table alias `b.t` must keep working");
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0], vec![BqValue::Int64(1), BqValue::Float64(3.0)]);

    let bare_alias_sql = "
        WITH a AS (SELECT 1 AS id, 10 AS k UNION ALL SELECT 1, 20),
             b AS (SELECT 10 AS k, 1.0 AS v UNION ALL SELECT 20, 5.0)
        SELECT a.k, b.v AS b
        FROM a JOIN b ON b.k = a.k
        QUALIFY ROW_NUMBER() OVER (PARTITION BY a.id ORDER BY b DESC) = 1
    ";
    let res = engine
        .query(bare_alias_sql)
        .expect("bare SELECT alias `b` in QUALIFY ORDER BY should resolve to b.v");
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0], vec![BqValue::Int64(20), BqValue::Float64(5.0)]);
}
