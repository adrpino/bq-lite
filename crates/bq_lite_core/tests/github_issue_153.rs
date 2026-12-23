//! Regression tests for GitHub issue #153:
//! Non-transactional scripts keep earlier statements when a later statement fails,
//! while open `BEGIN TRANSACTION` blocks roll back on unhandled errors.

use bq_lite_core::types::BqValue;
use bq_lite_core::{BqError, BqErrorKind, BqResult, Engine};

fn seed_tables_and_view(eng: &mut Engine) -> BqResult<()> {
    let _ = eng.exec_script(
        "CREATE SCHEMA ds;
         CREATE TABLE ds.a (x INT64);
         CREATE TABLE ds.b (x INT64);
         CREATE TABLE ds.c_base (x INT64);
         CREATE VIEW ds.c AS SELECT x FROM ds.c_base;",
    )?;
    Ok(())
}

fn list_tables(eng: &Engine) -> BqResult<Vec<String>> {
    let qr =
        eng.query("SELECT table_name FROM ds.INFORMATION_SCHEMA.TABLES ORDER BY table_name")?;
    let mut names = Vec::with_capacity(qr.rows.len());
    for row in qr.rows {
        let Some(BqValue::String(s)) = row.into_iter().next() else {
            return Err(BqError::internal("expected STRING table_name"));
        };
        names.push(s);
    }
    Ok(names)
}

#[test]
fn issue_153_failed_script_keeps_earlier_statements() -> BqResult<()> {
    let mut eng = Engine::new();
    seed_tables_and_view(&mut eng)?;

    let err = eng
        .exec_script(
            "DROP TABLE IF EXISTS ds.a;
             DROP TABLE IF EXISTS ds.b;
             DROP TABLE IF EXISTS ds.c;",
        )
        .unwrap_err();
    assert_eq!(err.kind, BqErrorKind::Query);
    assert_eq!(list_tables(&eng)?, vec!["c", "c_base"]);
    Ok(())
}

#[test]
fn issue_153_open_transaction_rolls_back_on_unhandled_error() -> BqResult<()> {
    let mut eng = Engine::new();
    seed_tables_and_view(&mut eng)?;

    let err = eng
        .exec_script(
            "BEGIN TRANSACTION;
             DROP TABLE IF EXISTS ds.a;
             DROP TABLE IF EXISTS ds.b;
             DROP TABLE IF EXISTS ds.c;
             COMMIT TRANSACTION;",
        )
        .unwrap_err();
    assert_eq!(err.kind, BqErrorKind::Query);
    assert_eq!(list_tables(&eng)?, vec!["a", "b", "c", "c_base"]);
    Ok(())
}

#[test]
fn issue_153_statements_before_and_committed_transactions_survive_later_error() -> BqResult<()> {
    let mut eng = Engine::new();
    seed_tables_and_view(&mut eng)?;

    // `a` is dropped before BEGIN TRANSACTION, `b` is dropped inside the failing transaction.
    let err = eng
        .exec_script(
            "DROP TABLE IF EXISTS ds.a;
             BEGIN TRANSACTION;
             DROP TABLE IF EXISTS ds.b;
             DROP TABLE IF EXISTS ds.c;
             COMMIT TRANSACTION;",
        )
        .unwrap_err();
    assert_eq!(err.kind, BqErrorKind::Query);
    assert_eq!(list_tables(&eng)?, vec!["b", "c", "c_base"]);

    // Now commit dropping `b` and fail AFTER COMMIT; `b` must stay dropped.
    let err2 = eng
        .exec_script(
            "BEGIN TRANSACTION;
             DROP TABLE IF EXISTS ds.b;
             COMMIT TRANSACTION;
             DROP TABLE IF EXISTS ds.c;",
        )
        .unwrap_err();
    assert_eq!(err2.kind, BqErrorKind::Query);
    assert_eq!(list_tables(&eng)?, vec!["c", "c_base"]);
    Ok(())
}

#[test]
fn issue_153_caught_exception_inside_transaction_preserves_changes() -> BqResult<()> {
    let mut eng = Engine::new();
    seed_tables_and_view(&mut eng)?;

    let _ = eng.exec_script(
        "BEGIN TRANSACTION;
         DROP TABLE IF EXISTS ds.a;
         BEGIN
           DROP TABLE IF EXISTS ds.c;
         EXCEPTION WHEN ERROR THEN
           SELECT @@error.message;
         END;
         COMMIT TRANSACTION;",
    )?;
    assert_eq!(list_tables(&eng)?, vec!["b", "c", "c_base"]);
    Ok(())
}

#[test]
fn issue_153_procedure_with_open_transaction_rolls_back_on_error() -> BqResult<()> {
    let mut eng = Engine::new();
    seed_tables_and_view(&mut eng)?;

    let _ = eng.exec_script(
        "CREATE PROCEDURE ds.fail_in_tx()
         BEGIN
           BEGIN TRANSACTION;
           DROP TABLE IF EXISTS ds.a;
           DROP TABLE IF EXISTS ds.c;
           COMMIT TRANSACTION;
         END;
         CREATE PROCEDURE ds.fail_no_tx()
         BEGIN
           DROP TABLE IF EXISTS ds.a;
           DROP TABLE IF EXISTS ds.c;
         END;",
    )?;

    assert!(eng.exec_script("CALL ds.fail_in_tx();").is_err());
    assert_eq!(list_tables(&eng)?, vec!["a", "b", "c", "c_base"]);

    assert!(eng.exec_script("CALL ds.fail_no_tx();").is_err());
    assert_eq!(list_tables(&eng)?, vec!["b", "c", "c_base"]);
    Ok(())
}
