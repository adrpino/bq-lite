use bq_lite_core::types::BqValue;
use bq_lite_core::Engine;

fn assert_single_i64(engine: &Engine, sql: &str, expected: i64) {
    let res = match engine.query(sql) {
        Ok(r) => r,
        Err(e) => {
            assert_eq!("ok", e.to_string(), "query failed: {sql}");
            return;
        }
    };
    assert_eq!(res.rows.len(), 1, "expected 1 row for: {sql}");
    assert_eq!(
        res.rows.first().and_then(|r| r.first()),
        Some(&BqValue::Int64(expected)),
        "unexpected result for: {sql}"
    );
}

#[test]
fn issue_130_unnest_cross_join_streams_without_materializing() {
    let mut engine = Engine::new();
    // 16 KiB materialization cap guarantees that any accidental materialization of the
    // 2000 x 2000 = 4,000,000-row product would fail immediately with Resources exceeded.
    engine.set_max_materialized_bytes(16 * 1024);

    // For 1..=N, SUM_{a,b}(a + b) = N * N * (N + 1)
    assert_single_i64(
        &engine,
        "SELECT SUM(a + b) \
         FROM UNNEST(GENERATE_ARRAY(1, 2000)) a \
         CROSS JOIN UNNEST(GENERATE_ARRAY(1, 2000)) b",
        2000_i64 * 2000 * 2001,
    );

    assert_single_i64(
        &engine,
        "SELECT COUNT(*) \
         FROM UNNEST(GENERATE_ARRAY(1, 2000)) a \
         CROSS JOIN UNNEST(GENERATE_ARRAY(1, 2000)) b",
        4_000_000,
    );
}

#[test]
fn issue_130_unnest_comma_join_and_join_on_true_stream() {
    let mut engine = Engine::new();
    engine.set_max_materialized_bytes(16 * 1024);

    assert_single_i64(
        &engine,
        "SELECT SUM(a + b) \
         FROM UNNEST(GENERATE_ARRAY(1, 1000)) a, UNNEST(GENERATE_ARRAY(1, 1000)) b",
        1000_i64 * 1000 * 1001,
    );

    assert_single_i64(
        &engine,
        "SELECT COUNT(*) \
         FROM UNNEST(GENERATE_ARRAY(1, 1000)) a \
         JOIN UNNEST(GENERATE_ARRAY(1, 1000)) b ON TRUE",
        1_000_000,
    );

    let res = engine.query(
        "SELECT SUM(a + b), COUNT(*) \
         FROM UNNEST(GENERATE_ARRAY(1, 500)) a \
         JOIN UNNEST(GENERATE_ARRAY(1, 500)) b ON a < b",
    );
    assert!(res.is_ok());
    if let Ok(r) = res {
        assert_eq!(r.rows.len(), 1);
        assert_eq!(
            r.rows.first().and_then(|row| row.get(1)),
            Some(&BqValue::Int64(500 * 499 / 2))
        );
    }
}

#[test]
fn issue_130_unnest_group_by_with_offset_and_edge_cases() {
    let mut engine = Engine::new();
    engine.set_max_materialized_bytes(16 * 1024);

    let grouped = engine.query(
        "SELECT MOD(a + b, 5) AS k, COUNT(*) AS c \
         FROM UNNEST(GENERATE_ARRAY(1, 500)) a WITH OFFSET oa \
         CROSS JOIN UNNEST(GENERATE_ARRAY(1, 500)) b WITH OFFSET ob \
         WHERE oa >= 0 AND ob >= 0 \
         GROUP BY k \
         ORDER BY k",
    );
    assert!(grouped.is_ok());
    if let Ok(g) = grouped {
        assert_eq!(g.rows.len(), 5);
        let total: i64 = g
            .rows
            .iter()
            .filter_map(|r| match r.get(1) {
                Some(BqValue::Int64(v)) => Some(*v),
                _ => None,
            })
            .sum();
        assert_eq!(total, 250_000);
    }

    // Empty & NULL arrays
    let empty = engine.query(
        "SELECT SUM(a + b), COUNT(*) \
         FROM UNNEST(ARRAY<INT64>[]) a \
         CROSS JOIN UNNEST(GENERATE_ARRAY(1, 10)) b",
    );
    assert!(empty.is_ok());
    if let Ok(e) = empty {
        assert_eq!(e.rows.first().and_then(|r| r.first()), Some(&BqValue::Null));
        assert_eq!(
            e.rows.first().and_then(|r| r.get(1)),
            Some(&BqValue::Int64(0))
        );
    }

    let null_arr = engine.query(
        "SELECT SUM(a + b), COUNT(*) \
         FROM UNNEST(CAST(NULL AS ARRAY<INT64>)) a \
         CROSS JOIN UNNEST(GENERATE_ARRAY(1, 10)) b",
    );
    assert!(null_arr.is_ok());
    if let Ok(n) = null_arr {
        assert_eq!(n.rows.first().and_then(|r| r.first()), Some(&BqValue::Null));
        assert_eq!(
            n.rows.first().and_then(|r| r.get(1)),
            Some(&BqValue::Int64(0))
        );
    }

    // Struct element pseudo-column alias preserved
    assert_single_i64(
        &engine,
        "SELECT COUNT(s) \
         FROM UNNEST([STRUCT(1 AS x), STRUCT(2 AS x)]) AS s \
         CROSS JOIN UNNEST([10, 20]) AS b",
        4,
    );
}

#[test]
fn issue_130_materialized_product_hits_memory_cap_instead_of_oom() {
    let mut engine = Engine::new();
    engine.set_max_materialized_bytes(256 * 1024);

    // Unbounded materialization of 1,000,000 rows fails cleanly with Resources exceeded.
    let err = engine.query(
        "SELECT a + b \
         FROM UNNEST(GENERATE_ARRAY(1, 1000)) a \
         CROSS JOIN UNNEST(GENERATE_ARRAY(1, 1000)) b",
    );
    assert!(err.is_err());
    if let Err(e) = err {
        assert!(
            e.to_string().contains("Resources exceeded"),
            "expected Resources exceeded error, got: {e}"
        );
    }

    // ORDER BY without LIMIT forces materialization and also fails cleanly.
    let err_order = engine.query(
        "SELECT a, b \
         FROM UNNEST(GENERATE_ARRAY(1, 1000)) a \
         CROSS JOIN UNNEST(GENERATE_ARRAY(1, 1000)) b \
         ORDER BY a + b",
    );
    assert!(err_order.is_err());
    if let Err(e) = err_order {
        assert!(
            e.to_string().contains("Resources exceeded"),
            "expected Resources exceeded error, got: {e}"
        );
    }

    // With LIMIT 10, streaming projection stays well under the 256 KiB cap.
    let limited = engine.query(
        "SELECT a + b \
         FROM UNNEST(GENERATE_ARRAY(1, 1000)) a \
         CROSS JOIN UNNEST(GENERATE_ARRAY(1, 1000)) b \
         LIMIT 10",
    );
    assert!(limited.is_ok());
    if let Ok(r) = limited {
        assert_eq!(r.rows.len(), 10);
    }
}
