//! Regression tests for GitHub issue #109:
//! - BYTES `LPAD`/`RPAD` must enforce the same 1 MiB output cap as STRING with `BigQuery`'s message.
//! - `REPLACE` and `REGEXP_REPLACE` (STRING and BYTES) must allow multi-MB outputs (no 1 MiB cap)
//!   while bounding output size before allocating so huge expansions return an error instead of running out of memory.

use bq_lite_core::{BqValue, Engine};

fn assert_err_contains(engine: &Engine, sql: &str, expected_substr: &str) {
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
fn issue_109_lpad_rpad_bytes_and_string_1mib_cap() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new();
    let expected = "Output of LPAD/RPAD exceeds max allowed output size of 1MB";

    assert_err_contains(&engine, "SELECT LENGTH(LPAD('x', 2000000))", expected);
    assert_err_contains(&engine, "SELECT LENGTH(RPAD('x', 2000000))", expected);
    assert_err_contains(&engine, "SELECT LENGTH(LPAD(b'x', 2000000))", expected);
    assert_err_contains(&engine, "SELECT LENGTH(RPAD(b'x', 2000000))", expected);
    assert_err_contains(&engine, "SELECT LPAD(b'x', 9223372036854775807)", expected);
    assert_err_contains(&engine, "SELECT RPAD(b'x', 9223372036854775807)", expected);
    assert_err_contains(&engine, "SELECT LENGTH(LPAD(b'x', 1048577))", expected);
    assert_err_contains(&engine, "SELECT LENGTH(LPAD('x', 1048577))", expected);
    // Multi-byte UTF-8 padding exceeding 1 MiB in bytes even when char count < 1 MiB.
    assert_err_contains(&engine, "SELECT LENGTH(LPAD('x', 500000, '😀'))", expected);

    // Exact 1 MiB boundary succeeds for both STRING and BYTES.
    let res = engine.query(
        "SELECT LENGTH(LPAD('x', 1048576)), LENGTH(RPAD('x', 1048576)), \
                LENGTH(LPAD(b'x', 1048576)), LENGTH(RPAD(b'x', 1048576))",
    )?;
    assert_eq!(
        res.rows,
        vec![vec![
            BqValue::Int64(1_048_576),
            BqValue::Int64(1_048_576),
            BqValue::Int64(1_048_576),
            BqValue::Int64(1_048_576),
        ]]
    );

    // Basic correctness for BYTES LPAD/RPAD with multi-byte pattern and truncation.
    let res = engine
        .query("SELECT LPAD(b'x', 5, b'ab'), RPAD(b'x', 5, b'ab'), LPAD(b'abcdef', 3, b'z')")?;
    assert_eq!(
        res.rows,
        vec![vec![
            BqValue::Bytes(b"ababx".to_vec()),
            BqValue::Bytes(b"xabab".to_vec()),
            BqValue::Bytes(b"abc".to_vec()),
        ]]
    );

    Ok(())
}

#[test]
fn issue_109_replace_bounds_and_multi_mb_outputs() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new();

    // Multi-MB outputs (> 1 MiB) succeed for both STRING and BYTES.
    let res = engine.query(
        "SELECT LENGTH(REPLACE(REPEAT('a', 100), 'a', REPEAT('b', 20000))), \
                LENGTH(REPLACE(REPEAT(b'a', 100), b'a', REPEAT(b'b', 20000)))",
    )?;
    assert_eq!(
        res.rows,
        vec![vec![BqValue::Int64(2_000_000), BqValue::Int64(2_000_000)]]
    );

    // 1 GB and 1 TB expansions fail immediately without allocating.
    assert_err_contains(
        &engine,
        "SELECT LENGTH(REPLACE(REPEAT('a', 1000), 'a', REPEAT('b', 1000000)))",
        "REPLACE output size exceeds maximum allowed length",
    );
    assert_err_contains(
        &engine,
        "SELECT LENGTH(REPLACE(REPEAT('a', 1000000), 'a', REPEAT('b', 1000000)))",
        "REPLACE output size exceeds maximum allowed length",
    );
    assert_err_contains(
        &engine,
        "SELECT LENGTH(REPLACE(REPEAT(b'a', 1000), b'a', REPEAT(b'b', 1000000)))",
        "REPLACE output size exceeds maximum allowed length",
    );
    assert_err_contains(
        &engine,
        "SELECT LENGTH(REPLACE(REPEAT(b'a', 1000000), b'a', REPEAT(b'b', 1000000)))",
        "REPLACE output size exceeds maximum allowed length",
    );

    // Empty pattern returns original unchanged (GoogleSQL semantics).
    let res = engine.query("SELECT REPLACE('abc', '', 'xyz'), REPLACE(b'abc', b'', b'xyz')")?;
    assert_eq!(
        res.rows,
        vec![vec![
            BqValue::String("abc".to_owned()),
            BqValue::Bytes(b"abc".to_vec()),
        ]]
    );

    Ok(())
}

#[test]
fn issue_109_regexp_replace_bounds_and_captures() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new();
    let expected = "REGEXP_REPLACE: exceeded maximum output length";

    // Multi-MB outputs (> 1 MiB) succeed for both STRING and BYTES.
    let res = engine.query(
        "SELECT LENGTH(REGEXP_REPLACE(REPEAT('a', 100), 'a', REPEAT('b', 20000))), \
                LENGTH(REGEXP_REPLACE(REPEAT(b'a', 100), b'a', REPEAT(b'b', 20000)))",
    )?;
    assert_eq!(
        res.rows,
        vec![vec![BqValue::Int64(2_000_000), BqValue::Int64(2_000_000)]]
    );

    // 200 MB expansion fails with BigQuery's message without allocating 200 MB.
    assert_err_contains(
        &engine,
        "SELECT LENGTH(REGEXP_REPLACE(REPEAT('a', 1000), 'a', REPEAT('b', 200000)))",
        expected,
    );
    assert_err_contains(
        &engine,
        "SELECT LENGTH(REGEXP_REPLACE(REPEAT(b'a', 1000), b'a', REPEAT(b'b', 200000)))",
        expected,
    );

    // Capture-group amplification bomb is caught before allocation.
    assert_err_contains(
        &engine,
        "SELECT LENGTH(REGEXP_REPLACE(REPEAT('a', 100000), r'(.+)', REPEAT(r'\\0', 5000)))",
        expected,
    );
    assert_err_contains(
        &engine,
        "SELECT LENGTH(REGEXP_REPLACE(REPEAT(b'a', 100000), b'(.+)', REPEAT(br'\\0', 5000)))",
        expected,
    );

    // Normal capture-group replacement still works for STRING and BYTES.
    let res = engine.query(
        "SELECT REGEXP_REPLACE('foo 123', r'([a-z]+) (\\d+)', r'\\2-\\1'), \
                REGEXP_REPLACE(b'foo 123', b'([a-z]+) ([0-9]+)', br'\\2-\\1')",
    )?;
    assert_eq!(
        res.rows,
        vec![vec![
            BqValue::String("123-foo".to_owned()),
            BqValue::Bytes(b"123-foo".to_vec()),
        ]]
    );

    Ok(())
}

#[test]
fn issue_109_nulls_and_safe_prefix() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new();

    // NULL propagation
    let res = engine.query(
        "SELECT LPAD(CAST(NULL AS BYTES), 2000000), \
                REPLACE(CAST(NULL AS STRING), 'a', 'b'), \
                REGEXP_REPLACE(CAST(NULL AS BYTES), b'a', b'b')",
    )?;
    assert_eq!(
        res.rows,
        vec![vec![BqValue::Null, BqValue::Null, BqValue::Null]]
    );

    // SAFE. suppresses semantic output-cap errors to NULL.
    let res = engine.query(
        "SELECT \
           SAFE.LPAD(b'x', 2000000), \
           SAFE.RPAD(b'x', 9223372036854775807), \
           SAFE.LPAD('x', 2000000), \
           SAFE.REPLACE(REPEAT('a', 1000), 'a', REPEAT('b', 1000000)), \
           SAFE.REPLACE(REPEAT(b'a', 1000), b'a', REPEAT(b'b', 1000000)), \
           SAFE.REGEXP_REPLACE(REPEAT('a', 1000), 'a', REPEAT('b', 200000)), \
           SAFE.REGEXP_REPLACE(REPEAT(b'a', 1000), b'a', REPEAT(b'b', 200000))",
    )?;
    assert_eq!(
        res.rows,
        vec![vec![
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
        ]]
    );

    Ok(())
}
