//! Regression tests for Tier 1 core data-integrity and `BigQuery` parity fixes.

use bq_lite_core::catalog::{ColumnSchema, TableKind, TableMeta, TableRef};
use bq_lite_core::types::{BqType, BqValue};
use bq_lite_core::{BqErrorKind, BqResult, Engine};
use chrono::Utc;
use std::collections::BTreeMap;

fn seed_ds(eng: &mut Engine) -> BqResult<()> {
    let _ = eng.exec_script(
        "CREATE SCHEMA ds;
         CREATE TABLE ds.t1 (id INT64, name STRING);
         INSERT INTO ds.t1 VALUES (1, 'one'), (2, 'two');
         CREATE TABLE ds.t2 (v INT64);
         INSERT INTO ds.t2 VALUES (99);
         CREATE VIEW ds.v1 AS SELECT id FROM ds.t1;",
    )?;
    Ok(())
}

fn read_ids(eng: &Engine, table: &str) -> BqResult<Vec<i64>> {
    let qr = eng.query(&format!("SELECT id FROM {table} ORDER BY id"))?;
    let mut out = Vec::with_capacity(qr.rows.len());
    for row in qr.rows {
        if let Some(BqValue::Int64(n)) = row.into_iter().next() {
            out.push(n);
        }
    }
    Ok(out)
}

#[test]
fn alter_table_rename_to_is_atomic_standalone_unqualified_and_no_overwrite() -> BqResult<()> {
    let mut eng = Engine::new();
    seed_ds(&mut eng)?;

    // Combining RENAME TO with another action must fail without destroying ds.t1.
    let err = eng
        .exec("ALTER TABLE ds.t1 RENAME TO t_new, DROP COLUMN missing_col")
        .unwrap_err();
    assert_eq!(err.kind, BqErrorKind::Query);
    assert_eq!(read_ids(&eng, "ds.t1")?, vec![1, 2]);
    assert!(eng.query("SELECT * FROM ds.t_new").is_err());

    // Qualified target name must be rejected.
    let err_qual = eng
        .exec("ALTER TABLE ds.t1 RENAME TO ds.t_new")
        .unwrap_err();
    assert_eq!(err_qual.kind, BqErrorKind::InvalidArgument);
    assert_eq!(read_ids(&eng, "ds.t1")?, vec![1, 2]);

    // Renaming onto an existing table must fail with AlreadyExists and preserve both tables.
    let err_exists = eng.exec("ALTER TABLE ds.t1 RENAME TO t2").unwrap_err();
    assert_eq!(err_exists.kind, BqErrorKind::AlreadyExists);
    assert_eq!(read_ids(&eng, "ds.t1")?, vec![1, 2]);
    let t2_val = eng.query("SELECT v FROM ds.t2")?;
    assert_eq!(t2_val.rows, vec![vec![BqValue::Int64(99)]]);

    // Standalone valid rename moves schema and rows cleanly.
    let _ = eng.exec("ALTER TABLE ds.t1 RENAME TO t_moved")?;
    assert!(eng.query("SELECT * FROM ds.t1").is_err());
    assert_eq!(read_ids(&eng, "ds.t_moved")?, vec![1, 2]);
    Ok(())
}

#[test]
fn temp_table_precedence_in_dml_ddl_and_session_qualifier() -> BqResult<()> {
    let mut eng = Engine::new();
    let _ = eng.exec_script(
        "CREATE SCHEMA ds;
         CREATE TABLE ds.tmp (id INT64);
         INSERT INTO ds.tmp VALUES (100);",
    )?;
    eng.catalog_mut().set_default_dataset(Some("ds".to_owned()));

    // Inside a script with default_dataset = ds, unqualified DML/DDL must target temp table `tmp`.
    let qr = eng.exec_script(
        "CREATE TEMP TABLE tmp (id INT64);
         INSERT INTO tmp VALUES (1), (2);
         UPDATE tmp SET id = 10 WHERE id = 1;
         DELETE FROM tmp WHERE id = 2;
         MERGE tmp t USING (SELECT 20 AS id) s ON t.id = s.id
           WHEN NOT MATCHED THEN INSERT (id) VALUES (s.id);
         CREATE TABLE ds.copied LIKE tmp;
         ALTER TABLE tmp ADD COLUMN tag STRING;
         SELECT id FROM _SESSION.tmp ORDER BY id;",
    )?;
    assert_eq!(
        qr.rows,
        vec![vec![BqValue::Int64(10)], vec![BqValue::Int64(20)]]
    );
    // Permanent table ds.tmp must remain completely untouched.
    assert_eq!(read_ids(&eng, "ds.tmp")?, vec![100]);

    // DROP TABLE tmp drops temp table first; subsequent query falls back to ds.tmp.
    let qr2 = eng.exec_script(
        "CREATE TEMP TABLE tmp (id INT64);
         INSERT INTO tmp VALUES (7);
         DROP TABLE tmp;
         SELECT id FROM tmp;",
    )?;
    assert_eq!(qr2.rows, vec![vec![BqValue::Int64(100)]]);

    // Explicit _SESSION.missing must return NotFound referencing _SESSION (never __temp).
    let sess_err = eng
        .exec_script("SELECT * FROM _SESSION.missing")
        .unwrap_err();
    assert_eq!(sess_err.kind, BqErrorKind::NotFound);
    assert!(
        sess_err.message.contains("_SESSION") && !sess_err.message.contains("__temp"),
        "unexpected error message: {}",
        sess_err.message
    );
    Ok(())
}

#[test]
fn temp_table_dml_works_without_default_dataset_and_drop_temp_fn_errors() -> BqResult<()> {
    let mut eng = Engine::new();
    let qr = eng.exec_script(
        "CREATE TEMP TABLE scratch (id INT64);
         INSERT INTO scratch VALUES (5), (6);
         TRUNCATE TABLE scratch;
         INSERT INTO scratch VALUES (42);
         SELECT id FROM scratch;",
    )?;
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(42)]]);

    // In BigQuery, DROP FUNCTION does not resolve temp functions.
    let drop_err = eng
        .exec_script("CREATE TEMP FUNCTION f() AS (1); DROP FUNCTION f;")
        .unwrap_err();
    assert_eq!(drop_err.kind, BqErrorKind::InvalidArgument);
    assert!(
        drop_err
            .message
            .contains("must be qualified with a dataset"),
        "unexpected error message: {}",
        drop_err.message
    );

    // _SESSION.missing error when __temp exists must still reference _SESSION, never __temp.
    let sess_err = eng
        .exec_script(
            "CREATE TEMP TABLE scratch (id INT64);
             SELECT * FROM _SESSION.missing;",
        )
        .unwrap_err();
    assert_eq!(sess_err.kind, BqErrorKind::NotFound);
    assert!(
        sess_err.message.contains("_SESSION") && !sess_err.message.contains("__temp"),
        "unexpected error message: {}",
        sess_err.message
    );
    Ok(())
}

#[test]
fn open_transaction_rolls_back_at_script_eof_and_return() -> BqResult<()> {
    let mut eng = Engine::new();
    seed_ds(&mut eng)?;

    // No COMMIT at EOF -> automatically rolled back.
    let _ = eng.exec_script(
        "BEGIN TRANSACTION;
         INSERT INTO ds.t1 VALUES (999, 'uncommitted');",
    )?;
    assert_eq!(read_ids(&eng, "ds.t1")?, vec![1, 2]);

    // RETURN with open transaction -> automatically rolled back.
    let _ = eng.exec_script(
        "BEGIN TRANSACTION;
         INSERT INTO ds.t1 VALUES (888, 'returned');
         RETURN;",
    )?;
    assert_eq!(read_ids(&eng, "ds.t1")?, vec![1, 2]);

    // Inside a procedure with no COMMIT -> rolled back when procedure ends.
    let _ = eng.exec_script(
        "CREATE PROCEDURE ds.uncommitted_proc()
         BEGIN
           BEGIN TRANSACTION;
           INSERT INTO ds.t1 VALUES (777, 'proc');
         END;
         CALL ds.uncommitted_proc();",
    )?;
    assert_eq!(read_ids(&eng, "ds.t1")?, vec![1, 2]);
    Ok(())
}

#[test]
fn clone_with_invalid_snapshot_leaves_no_ghost_table() -> BqResult<()> {
    let mut eng = Engine::new();
    seed_ds(&mut eng)?;

    let err = eng
        .exec(
            "CREATE TABLE ds.ghost CLONE ds.t1
             FOR SYSTEM_TIME AS OF TIMESTAMP '1970-01-01 00:00:00 UTC'",
        )
        .unwrap_err();
    assert_eq!(err.kind, BqErrorKind::InvalidArgument);
    assert!(eng
        .catalog()
        .get_table(&TableRef::new("local", "ds", "ghost"))
        .is_err());
    Ok(())
}

#[test]
fn dml_insert_and_alter_reject_views() -> BqResult<()> {
    let mut eng = Engine::new();
    seed_ds(&mut eng)?;
    for sql in [
        "INSERT INTO ds.v1 VALUES (3)",
        "UPDATE ds.v1 SET id = 9 WHERE TRUE",
        "DELETE FROM ds.v1 WHERE TRUE",
        "TRUNCATE TABLE ds.v1",
        "MERGE ds.v1 t USING (SELECT 1 AS id) s ON t.id = s.id WHEN NOT MATCHED THEN INSERT (id) VALUES (s.id)",
        "ALTER TABLE ds.v1 ADD COLUMN extra INT64",
        "ALTER VIEW ds.t1 AS SELECT 1 AS x",
        "ALTER MATERIALIZED VIEW ds.v1 SET OPTIONS (description = 'bad')",
    ] {
        assert_eq!(eng.exec(sql).unwrap_err().kind, BqErrorKind::Query, "expected error for: {sql}");
    }
    assert_eq!(
        eng.insert_rows(
            &TableRef::new("local", "ds", "v1"),
            vec![vec![BqValue::Int64(5)]]
        )
        .unwrap_err()
        .kind,
        BqErrorKind::Query
    );
    Ok(())
}

#[test]
fn dml_rejects_external_tables() -> BqResult<()> {
    let mut eng = Engine::new();
    seed_ds(&mut eng)?;
    let now = Utc::now();
    eng.create_table(
        &TableRef::new("local", "ds", "ext_tbl"),
        TableMeta {
            name: "ext_tbl".to_owned(),
            kind: TableKind::External,
            columns: vec![ColumnSchema::new("id", BqType::Int64)],
            partition_by: None,
            cluster_by: Vec::new(),
            view_query: None,
            created_at: now,
            updated_at: now,
            options: BTreeMap::new(),
            description: None,
            friendly_name: None,
            labels: BTreeMap::new(),
            view_sql: None,
            expiration_ms: None,
            external_uris: Vec::new(),
            external_format: None,
            primary_key: Vec::new(),
        },
    )?;
    assert_eq!(
        eng.exec("INSERT INTO ds.ext_tbl VALUES (1)")
            .unwrap_err()
            .kind,
        BqErrorKind::Query
    );
    Ok(())
}
