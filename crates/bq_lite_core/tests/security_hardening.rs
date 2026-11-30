use bq_lite_core::catalog::TableRef;
use bq_lite_core::{BqValue, Engine};

#[test]
fn local_file_uris_are_blocked_when_disabled() {
    let mut eng = Engine::new();
    eng.set_allow_local_file_uris(false);
    eng.exec("CREATE SCHEMA sec").unwrap();
    eng.exec("CREATE TABLE sec.t (x INT64)").unwrap();

    let dir = tempfile::tempdir().unwrap();
    let csv_path = dir.path().join("data.csv");
    std::fs::write(&csv_path, "x\n1\n").unwrap();
    let path_str = csv_path.to_string_lossy().replace('\\', "/");

    let err = eng
        .exec(&format!(
            "LOAD DATA INTO sec.t FROM FILES (format = 'CSV', uris = ['{path_str}'])"
        ))
        .unwrap_err();
    assert!(
        err.message.contains("is disabled"),
        "unexpected error: {}",
        err.message
    );

    let err = eng
        .exec(&format!(
            "LOAD DATA INTO sec.t FROM FILES (format = 'CSV', uris = ['file://{path_str}'])"
        ))
        .unwrap_err();
    assert!(err.message.contains("is disabled"));

    let err = eng
        .exec(&format!(
            "CREATE EXTERNAL TABLE sec.ext OPTIONS (format = 'CSV', uris = ['{path_str}'])"
        ))
        .unwrap_err();
    assert!(err.message.contains("is disabled"));

    let out_path = dir.path().join("out.csv");
    let out_str = out_path.to_string_lossy().replace('\\', "/");
    let err = eng
        .exec(&format!(
            "EXPORT DATA OPTIONS (uri = '{out_str}', format = 'CSV') AS SELECT 1 AS x"
        ))
        .unwrap_err();
    assert!(err.message.contains("is disabled"));
}

#[test]
fn gs_uri_traversal_and_absolute_paths_are_rejected() {
    let mut eng = Engine::new();
    eng.set_allow_local_file_uris(false);
    eng.exec("CREATE SCHEMA sec").unwrap();
    eng.exec("CREATE TABLE sec.t (x INT64)").unwrap();

    for bad_uri in [
        "gs:///etc/passwd",
        "gs://bucket/../secret.csv",
        "gs://bucket/a\\..\\b.csv",
        "gs://C:/Windows/win.ini",
        "gs://",
    ] {
        let sql = format!(
            "LOAD DATA INTO sec.t FROM FILES (format = 'CSV', uris = ['{}'])",
            bad_uri.replace('\\', "\\\\")
        );
        assert!(
            eng.exec(&sql).is_err(),
            "expected gs URI to be rejected: {bad_uri}"
        );
    }
}

#[test]
fn project_and_filter_table_blocks_sql_injection_and_subqueries() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA sec").unwrap();
    eng.exec("CREATE TABLE sec.public_t (id INT64, name STRING)")
        .unwrap();
    eng.exec("CREATE TABLE sec.secret_t (secret STRING)")
        .unwrap();
    eng.exec("INSERT INTO sec.public_t VALUES (1, 'a'), (2, 'b')")
        .unwrap();
    eng.exec("INSERT INTO sec.secret_t VALUES ('top-secret')")
        .unwrap();

    let tref = TableRef::new("local", "sec", "public_t");

    // Valid projection & predicate works
    let ok = eng
        .project_and_filter_table(&tref, &["name".to_owned()], "id = 2")
        .unwrap();
    assert_eq!(ok.columns.len(), 1);
    assert_eq!(ok.rows.len(), 1);
    assert_eq!(ok.rows[0][0], BqValue::String("b".to_owned()));

    // SQL injection in selected_fields fails as unknown column
    assert!(eng
        .project_and_filter_table(&tref, &["id` FROM sec.secret_t --".to_owned()], "")
        .is_err());

    // Stacked statement / UNION in row_restriction are rejected as Syntax errors
    for bad_syntax in [
        "1 = 1 UNION ALL SELECT 99, secret FROM sec.secret_t",
        "1 = 1; DROP TABLE sec.public_t",
    ] {
        let err = eng
            .project_and_filter_table(&tref, &[], bad_syntax)
            .unwrap_err();
        assert_eq!(
            err.kind,
            bq_lite_core::BqErrorKind::Syntax,
            "expected Syntax error for row_restriction: {bad_syntax} (got {err:?})"
        );
    }

    // Subqueries (including inside FunctionCall clauses) and window functions are rejected with InvalidArgument
    for bad_filter in [
        "id IN (SELECT 1 FROM sec.secret_t)",
        "EXISTS (SELECT 1 FROM sec.secret_t)",
        "name = (SELECT secret FROM sec.secret_t)",
        "ARRAY_AGG(id ORDER BY (SELECT 1 FROM sec.secret_t)) IS NOT NULL",
        "ANY_VALUE(id HAVING MAX (SELECT 1 FROM sec.secret_t)) IS NOT NULL",
        "ARRAY_AGG(id LIMIT (SELECT 1 FROM sec.secret_t)) IS NOT NULL",
        "SUM(id) OVER (PARTITION BY (SELECT 1 FROM sec.secret_t)) > 0",
        "ROW_NUMBER() OVER (ORDER BY id) = 1",
    ] {
        let err = eng
            .project_and_filter_table(&tref, &[], bad_filter)
            .unwrap_err();
        assert_eq!(
            err.kind,
            bq_lite_core::BqErrorKind::InvalidArgument,
            "expected InvalidArgument for row_restriction: {bad_filter} (got {err:?})"
        );
    }
}

#[test]
fn recursive_call_execute_immediate_and_with_depth_are_bounded() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA sec").unwrap();
    eng.exec("CREATE PROCEDURE sec.inf_rec() BEGIN CALL sec.inf_rec(); END")
        .unwrap();

    let err = eng.exec_script("CALL sec.inf_rec();").unwrap_err();
    assert!(
        err.message.contains("depth"),
        "expected recursion depth error, got: {}",
        err.message
    );

    let err = eng
        .exec_script(
            "CREATE PROCEDURE sec.inf_dyn() BEGIN EXECUTE IMMEDIATE 'CALL sec.inf_dyn()'; END;
             CALL sec.inf_dyn();",
        )
        .unwrap_err();
    assert!(
        err.message.contains("depth"),
        "expected recursion depth error, got: {}",
        err.message
    );

    let err = eng
        .query(
            "WITH RECURSIVE r AS (
               SELECT 1 AS n
               UNION ALL
               SELECT n + 1 FROM r WHERE n < 1000000
             ) WITH DEPTH BETWEEN 0 AND 1000000
             SELECT COUNT(*) FROM r",
        )
        .unwrap_err();
    assert!(
        err.message.contains("maximum"),
        "expected WITH DEPTH cap error, got: {}",
        err.message
    );
}

#[cfg(feature = "js-udf")]
#[test]
fn js_udf_handles_cyclic_objects_and_freezes_prototypes() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA sec").unwrap();
    eng.exec(
        r#"CREATE FUNCTION sec.cyclic()
           RETURNS JSON
           LANGUAGE js AS r"""
             const a = {};
             a.self = a;
             return a;
           """;"#,
    )
    .unwrap();

    let err = eng.query("SELECT sec.cyclic()").unwrap_err();
    assert!(
        err.message.contains("nesting depth"),
        "expected nesting depth error for cyclic JS value, got: {}",
        err.message
    );

    // Prototype pollution attempt should not leak to subsequent JS UDFs
    eng.exec(
        r#"CREATE FUNCTION sec.pollute()
           RETURNS STRING
           LANGUAGE js AS r"""
             try { Object.prototype.polluted = 'yes'; } catch (e) {}
             return ({}).polluted || 'clean';
           """;"#,
    )
    .unwrap();
    let qr = eng.query("SELECT sec.pollute()").unwrap();
    assert_eq!(qr.rows[0][0], BqValue::String("clean".to_owned()));
}

#[cfg(feature = "js-udf")]
#[test]
fn js_udf_rejects_sparse_huge_arrays_and_serializes_dates_in_json() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA sec").unwrap();

    // Sparse huge array returning ARRAY<INT64> must be rejected cleanly without OOM/hang
    eng.exec(
        r#"CREATE FUNCTION sec.sparse_arr()
           RETURNS ARRAY<INT64>
           LANGUAGE js AS r"""
             const a = [];
             a[100000000] = 1;
             return a;
           """;"#,
    )
    .unwrap();
    let err = eng.query("SELECT sec.sparse_arr()").unwrap_err();
    assert!(
        err.message.contains("exceeds maximum allowed"),
        "expected array length cap error, got: {}",
        err.message
    );

    // Sparse huge array returning JSON must also be rejected cleanly without OOM/hang
    eng.exec(
        r#"CREATE FUNCTION sec.sparse_json()
           RETURNS JSON
           LANGUAGE js AS r"""
             const a = [];
             a[100000000] = 1;
             return { items: a };
           """;"#,
    )
    .unwrap();
    let err = eng.query("SELECT sec.sparse_json()").unwrap_err();
    assert!(
        err.message.contains("exceeds maximum allowed"),
        "expected JSON array length cap error, got: {}",
        err.message
    );

    // Date inside RETURNS JSON preserves ISO-8601 Date.prototype.toJSON semantics (and invalid Date -> null)
    eng.exec(
        r#"CREATE FUNCTION sec.json_dates()
           RETURNS JSON
           LANGUAGE js AS r"""
             return {
               ts: new Date('2024-05-19T12:30:45.123Z'),
               bad: new Date(NaN),
               arr: [new Date('2024-01-01T00:00:00.000Z')]
             };
           """;"#,
    )
    .unwrap();
    let qr = eng.query("SELECT sec.json_dates()").unwrap();
    assert_eq!(
        qr.rows[0][0],
        BqValue::Json(Box::new(serde_json::json!({
            "ts": "2024-05-19T12:30:45.123Z",
            "bad": null,
            "arr": ["2024-01-01T00:00:00.000Z"]
        })))
    );
}
