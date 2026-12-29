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

fn rows(engine: &Engine, sql: &str) -> String {
    engine.query(sql).map_or_else(
        |error| error.message,
        |result| {
            let rows = result.rows.iter().map(|row| {
                let values: Vec<String> = row.iter().map(ToString::to_string).collect();
                values.join(" ")
            });
            rows.collect::<Vec<_>>().join("; ")
        },
    )
}

#[test]
fn information_schema_has_the_collation() {
    let mut engine = Engine::new();
    let setup = "CREATE SCHEMA d;
        CREATE TABLE d.t (k STRING COLLATE 'und:ci', plain STRING, n INT64,
            tags ARRAY<STRING COLLATE 'und:ci'>, s STRUCT<x STRING COLLATE 'und:ci', y STRING>);";
    assert!(engine.exec_script(setup).is_ok());
    assert_eq!(
        rows(&engine, "SELECT column_name, collation_name FROM d.INFORMATION_SCHEMA.COLUMNS ORDER BY ordinal_position"),
        "k und:ci; plain NULL; n NULL; tags und:ci; s NULL"
    );
    assert_eq!(
        rows(&engine, "SELECT field_path, collation_name FROM d.INFORMATION_SCHEMA.COLUMN_FIELD_PATHS WHERE column_name = 's' ORDER BY 1"),
        "s NULL; s.x und:ci; s.y NULL"
    );
    let ddl = rows(&engine, "SELECT ddl FROM d.INFORMATION_SCHEMA.TABLES");
    assert!(
        engine
            .exec_script(&format!("DROP TABLE d.t; {ddl}"))
            .is_ok(),
        "{ddl}"
    );
    assert_eq!(
        rows(&engine, "SELECT ddl FROM d.INFORMATION_SCHEMA.TABLES"),
        ddl
    );
    assert!(
        ddl.contains("s STRUCT<x STRING COLLATE 'und:ci', y STRING>"),
        "{ddl}"
    );
}

#[test]
fn views_of_a_dataset_need_one() {
    let mut engine = Engine::new();
    let setup = "CREATE SCHEMA d; CREATE SCHEMA other; CREATE TABLE d.t (x INT64); CREATE TABLE other.u (x INT64);";
    assert!(engine.exec_script(setup).is_ok());
    for view in [
        "TABLES",
        "TABLE_OPTIONS",
        "COLUMNS",
        "COLUMN_FIELD_PATHS",
        "VIEWS",
        "ROUTINES",
        "ROUTINE_OPTIONS",
        "PARAMETERS",
        "PARTITIONS",
        "ROW_ACCESS_POLICIES",
    ] {
        assert_eq!(
            rows(&engine, &format!("SELECT 1 FROM INFORMATION_SCHEMA.{view}")),
            format!("Table \"INFORMATION_SCHEMA.{view}\" must be qualified with a dataset (e.g. dataset.table).")
        );
    }
    let tables = "SELECT table_name FROM INFORMATION_SCHEMA.TABLES";
    let in_region = tables.replace("FROM ", "FROM `region-us`.");
    assert_eq!(rows(&engine, &format!("{in_region} ORDER BY 1")), "t; u");
    assert_eq!(
        rows(&engine, "SELECT COUNT(*) FROM INFORMATION_SCHEMA.SCHEMATA"),
        "2"
    );
    engine
        .catalog_mut()
        .set_default_dataset(Some("d".to_owned()));
    assert_eq!(rows(&engine, tables), "t");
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
