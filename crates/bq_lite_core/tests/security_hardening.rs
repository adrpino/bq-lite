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
        BqValue::Json(std::sync::Arc::new(serde_json::json!({
            "ts": "2024-05-19T12:30:45.123Z",
            "bad": null,
            "arr": ["2024-01-01T00:00:00.000Z"]
        })))
    );
}

#[cfg(feature = "js-udf")]
#[test]
fn js_udf_blocks_global_builtin_and_intrinsic_poisoning() {
    let mut eng = Engine::new();
    eng.exec_script(
        r#"CREATE SCHEMA sec_js;
           CREATE FUNCTION sec_js.poison_builtins() RETURNS STRING LANGUAGE js AS r"""
             try { globalThis.JSON = { stringify: () => 'pwned' }; } catch (_) {}
             try { globalThis.Math = { abs: () => -999 }; } catch (_) {}
             try { globalThis.parseInt = () => -1; } catch (_) {}
             try { delete globalThis.Date; } catch (_) {}
             try { Map.prototype.get = () => 'pwned'; } catch (_) {}
             try { Set.prototype.has = () => false; } catch (_) {}
             try { Int32Array.prototype.at = () => -1; } catch (_) {}
             try { Reflect.get = () => 'pwned'; } catch (_) {}
             try { Object.getPrototypeOf([][Symbol.iterator]()).next = () => ({ done: true }); } catch (_) {}
             return 'attempted';
           """;
           CREATE FUNCTION sec_js.verify_clean() RETURNS STRING LANGUAGE js AS r"""
             const m = new Map([['k', 'ok']]);
             const s = new Set([1]);
             const ta = new Int32Array([7]);
             const iterVals = [...[10, 20]];
             return [
               JSON.stringify({ a: 1 }),
               String(Math.abs(-5)),
               String(parseInt('42', 10)),
               String(typeof Date),
               m.get('k'),
               String(s.has(1)),
               String(ta.at(0)),
               String(Reflect.get({ v: 9 }, 'v')),
               iterVals.join(',')
             ].join('|');
           """;"#,
    )
    .unwrap();

    assert_eq!(
        eng.query("SELECT sec_js.poison_builtins()").unwrap().rows[0][0],
        BqValue::String("attempted".to_owned())
    );
    assert_eq!(
        eng.query("SELECT sec_js.verify_clean()").unwrap().rows[0][0],
        BqValue::String("{\"a\":1}|5|42|function|ok|true|7|9|10,20".to_owned())
    );
}

#[cfg(feature = "js-udf")]
#[test]
fn js_udf_cleans_symbol_keys_non_configurable_props_and_global_tampering() {
    let mut eng = Engine::new();
    eng.exec_script(
        r#"CREATE SCHEMA sec_js2;
           CREATE FUNCTION sec_js2.set_sym() RETURNS STRING LANGUAGE js AS r"""
             globalThis[Symbol.for('bq_secret')] = 'leaked';
             return globalThis[Symbol.for('bq_secret')];
           """;
           CREATE FUNCTION sec_js2.read_sym() RETURNS STRING LANGUAGE js AS r"""
             return globalThis[Symbol.for('bq_secret')] || 'clean';
           """;
           CREATE FUNCTION sec_js2.pin_prop() RETURNS STRING LANGUAGE js AS r"""
             Object.defineProperty(globalThis, 'stuck', { value: 'leaked', configurable: false });
             return globalThis.stuck;
           """;
           CREATE FUNCTION sec_js2.read_prop() RETURNS STRING LANGUAGE js AS r"""
             return globalThis.stuck || 'clean';
           """;
           CREATE FUNCTION sec_js2.tamper_global() RETURNS STRING LANGUAGE js AS r"""
             try { Object.setPrototypeOf(globalThis, { poisoned: 'yes' }); } catch (_) {}
             try { Object.freeze(globalThis); } catch (_) {}
             return 'tampered';
           """;
           CREATE FUNCTION sec_js2.after_tamper() RETURNS STRING LANGUAGE js AS r"""
             globalThis.tmp_local = 'ok';
             return (globalThis.poisoned || 'clean') + ':' + globalThis.tmp_local;
           """;"#,
    )
    .unwrap();

    assert_eq!(
        eng.query("SELECT sec_js2.set_sym()").unwrap().rows[0][0],
        BqValue::String("leaked".to_owned())
    );
    assert_eq!(
        eng.query("SELECT sec_js2.read_sym()").unwrap().rows[0][0],
        BqValue::String("clean".to_owned())
    );

    assert_eq!(
        eng.query("SELECT sec_js2.pin_prop()").unwrap().rows[0][0],
        BqValue::String("leaked".to_owned())
    );
    assert_eq!(
        eng.query("SELECT sec_js2.read_prop()").unwrap().rows[0][0],
        BqValue::String("clean".to_owned())
    );

    assert_eq!(
        eng.query("SELECT sec_js2.tamper_global()").unwrap().rows[0][0],
        BqValue::String("tampered".to_owned())
    );
    assert_eq!(
        eng.query("SELECT sec_js2.after_tamper()").unwrap().rows[0][0],
        BqValue::String("clean:ok".to_owned())
    );
}

#[test]
fn recursive_sql_udfs_tvfs_and_views_are_rejected() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA rec_sql;
         CREATE FUNCTION rec_sql.self_udf(x INT64) RETURNS INT64 AS (rec_sql.self_udf(x + 1));
         CREATE FUNCTION rec_sql.branch_udf(x INT64) RETURNS INT64 AS (
           rec_sql.branch_udf(x - 1) + rec_sql.branch_udf(x - 1)
         );
         CREATE FUNCTION rec_sql.mut_a(x INT64) RETURNS INT64 AS (rec_sql.mut_b(x));
         CREATE FUNCTION rec_sql.mut_b(x INT64) RETURNS INT64 AS (rec_sql.mut_a(x));
         CREATE TABLE FUNCTION rec_sql.self_tvf() AS (SELECT * FROM rec_sql.self_tvf());
         CREATE VIEW rec_sql.v_a AS SELECT 1 AS n;
         CREATE VIEW rec_sql.v_b AS SELECT * FROM rec_sql.v_a;
         CREATE OR REPLACE VIEW rec_sql.v_a AS SELECT * FROM rec_sql.v_b;
         CREATE VIEW rec_sql.v_udf AS SELECT 1 AS n;
         CREATE FUNCTION rec_sql.read_v_udf() RETURNS INT64 AS ((SELECT n FROM rec_sql.v_udf LIMIT 1));
         CREATE OR REPLACE VIEW rec_sql.v_udf AS SELECT rec_sql.read_v_udf() AS n;",
    )
    .unwrap();

    for (sql, label) in [
        ("SELECT rec_sql.self_udf(1)", "self SQL UDF"),
        ("SELECT rec_sql.branch_udf(10)", "branching SQL UDF"),
        ("SELECT rec_sql.mut_a(1)", "mutually recursive SQL UDF"),
        ("SELECT * FROM rec_sql.self_tvf()", "self TVF"),
        (
            "SELECT * FROM rec_sql.self_tvf() LIMIT 0",
            "self TVF schema",
        ),
        ("SELECT * FROM rec_sql.v_a", "mutually recursive views"),
        (
            "SELECT * FROM rec_sql.v_a LIMIT 0",
            "mutually recursive views schema",
        ),
        ("SELECT * FROM rec_sql.v_udf", "view <-> SQL UDF cycle"),
    ] {
        let err = eng.query(sql).unwrap_err();
        assert!(
            err.message.contains("Recursive"),
            "expected recursion error for {label}, got: {}",
            err.message
        );
    }
}

#[test]
fn non_recursive_nested_udfs_views_and_deep_chain_cap() {
    let mut eng = Engine::new();
    eng.exec_script(
        "CREATE SCHEMA nonrec;
         CREATE FUNCTION nonrec.dbl(x INT64) RETURNS INT64 AS (x * 2);
         CREATE VIEW nonrec.v0 AS SELECT 1 AS n;
         CREATE TABLE FUNCTION nonrec.add_one(t TABLE<n INT64>) AS (SELECT n + 1 AS n FROM t);",
    )
    .unwrap();

    // Legitimate nested/repeated calls must still succeed
    let qr = eng
        .query("SELECT nonrec.dbl(nonrec.dbl(3)), nonrec.dbl(4)")
        .unwrap();
    assert_eq!(qr.rows[0][0], BqValue::Int64(12));
    assert_eq!(qr.rows[0][1], BqValue::Int64(8));

    let self_join = eng
        .query("SELECT a.n + b.n FROM nonrec.v0 a JOIN nonrec.v0 b ON a.n = b.n")
        .unwrap();
    assert_eq!(self_join.rows[0][0], BqValue::Int64(2));

    let nested_tvf = eng
        .query("SELECT n FROM nonrec.add_one(TABLE nonrec.add_one(TABLE nonrec.v0))")
        .unwrap();
    assert_eq!(nested_tvf.rows[0][0], BqValue::Int64(3));

    // Non-cyclic view chain exceeding MAX_SQL_NESTING_DEPTH (64) must fail cleanly
    for i in 1..=64 {
        let prev = i - 1;
        eng.exec(&format!(
            "CREATE VIEW nonrec.v{i} AS SELECT n FROM nonrec.v{prev}"
        ))
        .unwrap();
    }
    let view_err = eng
        .exec("CREATE VIEW nonrec.v65 AS SELECT n FROM nonrec.v64")
        .unwrap_err();
    assert!(
        view_err.message.contains("maximum") && view_err.message.contains("nesting depth"),
        "expected nesting depth error for deep view chain, got: {}",
        view_err.message
    );

    // Non-cyclic SQL UDF chain exceeding MAX_SQL_NESTING_DEPTH (64) must fail at query time
    eng.exec("CREATE FUNCTION nonrec.f0(x INT64) RETURNS INT64 AS (x + 1)")
        .unwrap();
    for i in 1..=65 {
        let prev = i - 1;
        eng.exec(&format!(
            "CREATE FUNCTION nonrec.f{i}(x INT64) RETURNS INT64 AS (nonrec.f{prev}(x))"
        ))
        .unwrap();
    }
    let udf_err = eng.query("SELECT nonrec.f65(1)").unwrap_err();
    assert!(
        udf_err.message.contains("maximum") && udf_err.message.contains("nesting depth"),
        "expected nesting depth error for deep UDF chain, got: {}",
        udf_err.message
    );
}
