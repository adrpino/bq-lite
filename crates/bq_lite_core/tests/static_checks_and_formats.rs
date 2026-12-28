//! Checks on table columns; `bigquery_parity` covers the same rules on literals.

use bq_lite_core::Engine;

fn engine() -> Engine {
    let mut engine = Engine::new();
    let setup = "CREATE SCHEMA d;
        CREATE TABLE d.empty (n INT64, items ARRAY<INT64>, doc JSON);
        CREATE TABLE d.nulls (n INT64, items ARRAY<INT64>, doc JSON);
        INSERT INTO d.nulls VALUES (NULL, NULL, NULL), (1, [1], JSON '1');";
    assert!(engine.exec_script(setup).is_ok());
    engine
}

fn error(sql: &str) -> String {
    engine()
        .query(sql)
        .map_or_else(|error| error.message, |_| "no error".to_owned())
}

#[test]
fn rejects_invalid_types_without_rows() {
    for table in ["empty", "nulls"] {
        for (expr, message) in [
            ("items = items", "Equality is not defined for arguments of type ARRAY<INT64>"),
            ("doc < doc", "Less than is not defined for arguments of type JSON"),
            ("CAST(doc AS STRING)", "Invalid cast from JSON to STRING"),
            ("SAFE_CAST(doc AS INT64)", "Invalid cast from JSON to INT64"),
            (
                "[items]",
                "Cannot construct array with element type ARRAY<INT64> because nested arrays are not supported",
            ),
        ] {
            let found = error(&format!("SELECT {expr} FROM d.{table}"));
            assert!(found.starts_with(message), "{expr} on {table}: {found}");
        }
    }
}

#[test]
fn rejects_invalid_types_in_every_clause() {
    for sql in [
        "SELECT n FROM d.empty WHERE items = items",
        "SELECT n FROM d.empty WHERE FALSE AND items = items",
        "SELECT n FROM d.empty ORDER BY items = items",
        "SELECT COUNT(*) FROM d.empty GROUP BY n HAVING FALSE AND [1] = [1]",
        "SELECT IF(FALSE, items = items, TRUE) FROM d.nulls",
    ] {
        let found = error(sql);
        assert!(
            found.starts_with("Equality is not defined"),
            "{sql}: {found}"
        );
    }
}

#[test]
fn accepts_valid_uses_of_the_same_columns() {
    for sql in [
        "SELECT items IS NULL, doc IS NULL, ARRAY_LENGTH([n, NULL]) FROM d.nulls",
        "SELECT CAST(doc AS JSON), INT64(doc), CAST(n AS STRING) FROM d.nulls",
        "SELECT ARRAY_LENGTH(items) = 1, [STRUCT(items)] FROM d.nulls",
    ] {
        assert_eq!(error(sql), "no error", "{sql}");
    }
}

#[test]
fn casts_text_columns_with_a_format() {
    let sql = "SELECT CAST(t AS TIME FORMAT f) FROM UNNEST([
            STRUCT('86399' AS t, 'SSSSS' AS f), ('3:07 p.m.', 'HH12:MI A.M.'), (NULL, 'HH24')
        ]) WHERE f = 'SSSSS' OR t IS NULL";
    let found = error(sql);
    assert!(found == "no error", "{found}");
}
