use bq_lite_core::{BqErrorKind, BqType, BqValue, Engine};

#[test]
fn issue_26_exact_repro_unnest_alias_precedence_over_joined_column() {
    let eng = Engine::new();
    let qr = eng
        .query(
            "WITH bd AS (SELECT 1 AS bucket, 10 AS total)
             SELECT bucket, COALESCE(bd.total, 0) AS total, bd.bucket AS bd_bucket
             FROM UNNEST(GENERATE_ARRAY(0, 2)) AS bucket
             LEFT JOIN bd ON bd.bucket = bucket
             ORDER BY bucket",
        )
        .unwrap();
    assert_eq!(
        qr.rows,
        vec![
            vec![BqValue::Int64(0), BqValue::Int64(0), BqValue::Null],
            vec![BqValue::Int64(1), BqValue::Int64(10), BqValue::Int64(1)],
            vec![BqValue::Int64(2), BqValue::Int64(0), BqValue::Null],
        ]
    );
}

#[test]
fn issue_26_wide_schema_hash_join_reversed_order_and_zero_row_schema() {
    let eng = Engine::new();

    // Wide schema (>6 columns -> RowSchema ident_index) + >64 pairs -> hash join path
    let wide = eng
        .query(
            "WITH bd AS (
               SELECT n AS bucket, n * 10 AS total,
                      1 AS c1, 2 AS c2, 3 AS c3, 4 AS c4, 5 AS c5, 6 AS c6
               FROM UNNEST(GENERATE_ARRAY(0, 9)) AS n
             )
             SELECT bucket, COALESCE(bd.total, 0) AS total
             FROM UNNEST(GENERATE_ARRAY(0, 19)) AS bucket
             LEFT JOIN bd ON bd.bucket = bucket
             WHERE bucket IN (0, 5, 15)
             ORDER BY bucket",
        )
        .unwrap();
    assert_eq!(
        wide.rows,
        vec![
            vec![BqValue::Int64(0), BqValue::Int64(0)],
            vec![BqValue::Int64(5), BqValue::Int64(50)],
            vec![BqValue::Int64(15), BqValue::Int64(0)],
        ]
    );

    // UNNEST subquery on the right side of a join + ORDER BY bucket when bucket is not projected
    let right_side = eng
        .query(
            "WITH bd AS (SELECT 1 AS bucket, 10 AS total)
             SELECT COALESCE(bd.total, 0) AS total
             FROM bd
             RIGHT JOIN (SELECT bucket FROM UNNEST(GENERATE_ARRAY(0, 2)) AS bucket) b ON bd.bucket = b.bucket
             ORDER BY b.bucket",
        )
        .unwrap();
    assert_eq!(
        right_side.rows,
        vec![
            vec![BqValue::Int64(0)],
            vec![BqValue::Int64(10)],
            vec![BqValue::Int64(0)],
        ]
    );

    // 0-row static schema inference (WHERE FALSE) must also resolve without ambiguity
    let zero = eng
        .query(
            "WITH bd AS (SELECT 1 AS bucket, 10 AS total)
             SELECT bucket, bd.total
             FROM UNNEST(GENERATE_ARRAY(0, 2)) AS bucket
             LEFT JOIN bd ON bd.bucket = bucket
             WHERE FALSE",
        )
        .unwrap();
    assert_eq!(zero.rows.len(), 0);
    assert_eq!(zero.columns[0].name, "bucket");
    assert_eq!(zero.columns[0].ty, BqType::Int64);
    assert_eq!(zero.columns[1].name, "total");
    assert_eq!(zero.columns[1].ty, BqType::Int64);
}

#[test]
fn issue_26_struct_unnest_alias_and_genuine_ambiguity_still_errors() {
    let eng = Engine::new();

    // STRUCT UNNEST range variable s wins over joined table column t.s; qualified t.s stays intact
    let struct_qr = eng
        .query(
            "WITH t AS (SELECT 1 AS id, 'table_s' AS s)
             SELECT s.id AS sid, t.s AS ts
             FROM UNNEST([STRUCT(1 AS id, 'u' AS label)]) AS s
             JOIN t ON t.id = s.id",
        )
        .unwrap();
    assert_eq!(
        struct_qr.rows,
        vec![vec![
            BqValue::Int64(1),
            BqValue::String("table_s".to_owned())
        ]]
    );

    // Two UNNEST aliases with the same name must still be reported as ambiguous
    let err_two_unnests = eng
        .query(
            "SELECT x
             FROM UNNEST([1]) AS x
             CROSS JOIN UNNEST([2]) AS x",
        )
        .unwrap_err();
    assert_eq!(err_two_unnests.kind, BqErrorKind::Query);
    assert!(err_two_unnests.message.contains("ambiguous"));

    // Two regular tables with the same column name must still be reported as ambiguous
    let err_two_tables = eng
        .query(
            "WITH a AS (SELECT 1 AS x), b AS (SELECT 1 AS x)
             SELECT x FROM a JOIN b ON a.x = b.x",
        )
        .unwrap_err();
    assert_eq!(err_two_tables.kind, BqErrorKind::Query);
    assert!(err_two_tables.message.contains("ambiguous"));
}

#[test]
fn issue_26_where_pushdown_does_not_shadow_unnest_alias() {
    let eng = Engine::new();
    // Table `kv` has STRING column `value`, while CROSS JOIN UNNEST([10, 20]) AS value
    // introduces an INT64 range variable `value`. WHERE `value > 10` must resolve to the
    // UNNEST alias (INT64), NOT be pushed down onto `kv` (STRING).
    let qr = eng
        .query(
            "WITH kv AS (SELECT 1 AS k, 'a' AS value)
             SELECT value, kv.k
             FROM kv
             CROSS JOIN UNNEST([10, 20]) AS value
             WHERE value > 10",
        )
        .unwrap();
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(20), BqValue::Int64(1)]]);
}
