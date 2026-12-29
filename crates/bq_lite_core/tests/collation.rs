//! `COLLATE` on stored columns; `bigquery_parity` covers the functions and operators.

use bq_lite_core::Engine;

const SETUP: &str = "CREATE SCHEMA d;
    CREATE TABLE d.t (k STRING COLLATE 'und:ci', plain STRING, tags ARRAY<STRING COLLATE 'und:ci'>);
    INSERT INTO d.t VALUES ('Ab', 'Ab', ['X']), ('AB', 'AB', ['y']), ('c', 'c', NULL), (NULL, NULL, []);";

fn count(engine: &Engine, filter: &str) -> String {
    engine
        .query(&format!("SELECT COUNT(*) FROM d.t WHERE {filter}"))
        .map_or_else(
            |error| error.message,
            |result| {
                let value = result.rows.first().and_then(|row| row.first());
                value.map_or_else(String::new, ToString::to_string)
            },
        )
}

fn check(engine: &Engine) {
    for (filter, expected) in [
        ("k = 'ab'", "2"),
        ("plain = 'ab'", "0"),
        ("k IN ('aB', 'C')", "3"),
        ("k LIKE 'a%'", "2"),
        ("k IS NULL", "1"),
        ("COLLATE(k, '') = 'ab'", "0"),
        (
            "EXISTS (SELECT 1 FROM UNNEST(tags) AS tag WHERE tag = 'x')",
            "1",
        ),
        ("k IN (SELECT LOWER(plain) FROM d.t)", "3"),
    ] {
        assert_eq!(count(engine, filter), expected, "{filter}");
    }
}

#[test]
fn stored_columns_ignore_case() {
    let mut engine = Engine::new();
    assert!(engine.exec_script(SETUP).is_ok());
    check(&engine);
}

#[cfg(feature = "persistence")]
#[test]
fn collation_is_kept_after_reopening() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("collation.redb");
    let mut engine = Engine::new();
    assert!(engine.exec_script(SETUP).is_ok());
    assert!(engine.save_persistent(&path).is_ok());
    drop(engine);
    let reopened = Engine::open_persistent(&path, "local").map_err(|error| error.message)?;
    check(&reopened);
    Ok(())
}
