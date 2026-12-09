//! Regression tests for GitHub issue #107:
//! `FORMAT` must bound dynamic/literal width, dynamic/literal precision, and total output length
//! before allocating, returning BigQuery-compatible errors instead of panicking or running out of memory.

use bq_lite_core::{BqValue, Engine};

fn assert_format_err(engine: &Engine, sql: &str, expected_substr: &str) {
    let res = engine.query(sql);
    assert!(res.is_err(), "expected error for SQL `{sql}`, got {res:?}");
    if let Err(err) = res {
        let msg = err.to_string();
        assert!(
            msg.contains(expected_substr),
            "SQL `{sql}` returned `{msg}`, expected substring `{expected_substr}`"
        );
    }
}

#[test]
fn issue_107_repro_queries_return_bigquery_errors() {
    let engine = Engine::new();

    // 1. Dynamic width out of INT32 range (-2147483648, 2147483647]
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%*d', 9223372036854775807, 1))",
        "Width in the format string should be within the range (-2147483648, 2147483647] while evaluating FORMAT",
    );
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%*d', -2147483648, 1))",
        "Width in the format string should be within the range (-2147483648, 2147483647] while evaluating FORMAT",
    );
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%*d', 2147483648, 1))",
        "Width in the format string should be within the range (-2147483648, 2147483647] while evaluating FORMAT",
    );

    // 2. Dynamic precision > INT32_MAX
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%.*f', 9223372036854775807, 1.0))",
        "Precision in the format string is too large while evaluating FORMAT; limit: 2147483647",
    );
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%.*s', 9223372036854775807, 'abc'))",
        "Precision in the format string is too large while evaluating FORMAT; limit: 2147483647",
    );

    // 3. Literal width > 1048576
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%1000000000d', 1))",
        "Width 1000000000 exceeds the maximum supported output width of FORMAT. Limit: 1048576",
    );
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%99999999999999999999999d', 1))",
        "Width 99999999999999999999999 exceeds the maximum supported output width of FORMAT. Limit: 1048576",
    );

    // 4. Literal precision causing output > 1048576
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%.1000000000f', 1.0))",
        "Output string too long while evaluating FORMAT; limit 1048576",
    );
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%.1000000000d', 1))",
        "Output string too long while evaluating FORMAT; limit 1048576",
    );

    // 5. Dynamic width / negative dynamic width just over 1048576
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%*d', 1048577, 1))",
        "Output string too long while evaluating FORMAT; limit 1048576",
    );
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%*d', -1048577, 1))",
        "Output string too long while evaluating FORMAT; limit 1048576",
    );

    // 6. Combined multi-specifier output exceeding 1048576
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%600000s%600000s', 'a', 'b'))",
        "Output string too long while evaluating FORMAT; limit 1048576",
    );
    assert_format_err(
        &engine,
        "SELECT LENGTH(FORMAT('%1048576d%s', 1, 'x'))",
        "Output string too long while evaluating FORMAT; limit 1048576",
    );
}

#[test]
fn issue_107_boundaries_nulls_and_safe_prefix() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new();

    // Exact 1048576 boundary succeeds for dynamic and literal width.
    let res = engine.query("SELECT LENGTH(FORMAT('%*d', 1048576, 1))")?;
    assert_eq!(res.rows, vec![vec![BqValue::Int64(1_048_576)]]);

    let res = engine.query("SELECT LENGTH(FORMAT('%1048576d', 1))")?;
    assert_eq!(res.rows, vec![vec![BqValue::Int64(1_048_576)]]);

    // Large string precision within INT32_MAX does not allocate beyond string length.
    let res = engine.query("SELECT FORMAT('%.*s', 2147483647, 'abc')")?;
    assert_eq!(res.rows, vec![vec![BqValue::String("abc".to_owned())]]);

    // Negative dynamic precision is treated as omitted.
    let res = engine.query("SELECT FORMAT('%.*f', -5, 1.5)")?;
    assert_eq!(res.rows, vec![vec![BqValue::String("1.500000".to_owned())]]);

    // Non-finite floats with huge valid precision do not panic.
    let res = engine.query("SELECT FORMAT('%.1000000000f', CAST('NaN' AS FLOAT64))")?;
    assert_eq!(res.rows, vec![vec![BqValue::String("NaN".to_owned())]]);

    // NULL inputs propagate NULL cleanly.
    let res = engine.query("SELECT FORMAT('%*d', NULL, 1), FORMAT('%*d', 1048577, NULL)")?;
    assert_eq!(res.rows, vec![vec![BqValue::Null, BqValue::Null]]);

    // SAFE.FORMAT suppresses all of these semantic errors to NULL.
    let res = engine.query(
        "SELECT \
           SAFE.FORMAT('%*d', 9223372036854775807, 1), \
           SAFE.FORMAT('%.*f', 9223372036854775807, 1.0), \
           SAFE.FORMAT('%1000000000d', 1), \
           SAFE.FORMAT('%.1000000000f', 1.0), \
           SAFE.FORMAT('%*d', 1048577, 1)",
    )?;
    assert_eq!(
        res.rows,
        vec![vec![
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
        ]]
    );

    Ok(())
}
