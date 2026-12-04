use bq_lite_core::{BqValue, Engine};

#[test]
fn issue_72_generate_array_does_not_truncate_above_100k() {
    let mut engine = Engine::new();
    let res = engine
        .exec(
            "SELECT \
               ARRAY_LENGTH(GENERATE_ARRAY(1, 600000)), \
               (SELECT COUNT(*) FROM UNNEST(GENERATE_ARRAY(1, 600000))), \
               ARRAY_LENGTH(GENERATE_ARRAY(1, 100001)), \
               ARRAY_LENGTH(GENERATE_ARRAY(100001, 1, -1))",
        )
        .unwrap();
    assert_eq!(
        res.rows,
        vec![vec![
            BqValue::Int64(600_000),
            BqValue::Int64(600_000),
            BqValue::Int64(100_001),
            BqValue::Int64(100_001),
        ]]
    );
}

#[test]
fn issue_72_generate_array_exceeding_max_limit_errors_instead_of_truncating() {
    let mut engine = Engine::new();
    let err = engine
        .exec("SELECT GENERATE_ARRAY(1, 10000001)")
        .unwrap_err();
    assert!(
        err.to_string().contains("exceeds maximum length"),
        "unexpected error: {err}"
    );

    // SAFE.GENERATE_ARRAY returns NULL when limit is exceeded.
    let safe = engine
        .exec("SELECT SAFE.GENERATE_ARRAY(1, 10000001)")
        .unwrap();
    assert_eq!(safe.rows, vec![vec![BqValue::Null]]);
}

#[test]
fn issue_72_generate_date_and_timestamp_array_above_100k_and_limit_error() {
    let mut engine = Engine::new();
    // 300 years of days > 100,000 elements (~109,573 days).
    let date_res = engine
        .exec("SELECT ARRAY_LENGTH(GENERATE_DATE_ARRAY('2000-01-01', '2299-12-31'))")
        .unwrap();
    assert_eq!(date_res.rows, vec![vec![BqValue::Int64(109_573)]]);

    // 100,001 seconds in GENERATE_TIMESTAMP_ARRAY.
    let ts_res = engine
        .exec(
            "SELECT ARRAY_LENGTH(GENERATE_TIMESTAMP_ARRAY(\
               TIMESTAMP '2025-01-01 00:00:00 UTC', \
               TIMESTAMP '2025-01-02 03:46:40 UTC', \
               INTERVAL 1 SECOND))",
        )
        .unwrap();
    assert_eq!(ts_res.rows, vec![vec![BqValue::Int64(100_001)]]);

    // Exceeding max length on GENERATE_TIMESTAMP_ARRAY fails fast without allocating.
    let ts_err = engine
        .exec(
            "SELECT GENERATE_TIMESTAMP_ARRAY(\
               TIMESTAMP '2020-01-01 00:00:00 UTC', \
               TIMESTAMP '2025-01-01 00:00:00 UTC', \
               INTERVAL 1 SECOND)",
        )
        .unwrap_err();
    assert!(
        ts_err.to_string().contains("exceeds maximum length"),
        "unexpected error: {ts_err}"
    );
}
