use std::fmt::Write as _;
use std::time::Instant;

use bq_lite_core::{BqValue, Engine};

fn setup_issue_56_events(eng: &mut Engine, n_thousands: usize) -> Result<(), String> {
    eng.exec("CREATE SCHEMA ds")
        .map_err(|e| format!("create schema: {e}"))?;
    let mut cols = String::new();
    for i in 0..12 {
        let _ = write!(
            cols,
            ", CONCAT('v{i}-', CAST(MOD(n, 997) AS STRING)) AS c{i}"
        );
    }
    let a_max = n_thousands.saturating_sub(1);
    let sql = format!(
        "CREATE TABLE ds.events AS \
         SELECT n, \
                CONCAT('p', CAST(MOD(n, 10000) AS STRING)) AS person, \
                CAST(MOD(n, 300) AS STRING) AS item, \
                TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL n MINUTE) AS ts{cols} \
         FROM ( \
           SELECT a * 1000 + b AS n \
           FROM UNNEST(GENERATE_ARRAY(0, {a_max})) a \
           CROSS JOIN UNNEST(GENERATE_ARRAY(0, 999)) b \
         )"
    );
    eng.exec(&sql).map_err(|e| format!("create events: {e}"))?;
    Ok(())
}

fn rss_mib() -> f64 {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(0.0);
    out / 1024.0
}

#[test]
fn issue_56_window_over_cross_join_unnest_correctness() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").expect("create schema");
    eng.exec(
        "CREATE TABLE ds.events AS \
         SELECT 1 AS n, 'p1' AS person, 'i1' AS item, 10 AS ts, 'old' AS payload UNION ALL \
         SELECT 2 AS n, 'p1' AS person, 'i1' AS item, 30 AS ts, 'new' AS payload UNION ALL \
         SELECT 3 AS n, 'p1' AS person, 'i2' AS item, 20 AS ts, 'only' AS payload UNION ALL \
         SELECT 4 AS n, 'p2' AS person, 'i1' AS item, NULL AS ts, 'null_ts' AS payload UNION ALL \
         SELECT 5 AS n, 'p2' AS person, 'i1' AS item, 5 AS ts, 'has_ts' AS payload",
    )
    .expect("create events");

    // 1. Subquery wrapper with WHERE rn = 1 (exact #56 shape)
    let qr = eng
        .query(
            "SELECT person, item, x, n, payload, rn FROM ( \
               SELECT e.*, x, \
                      ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) AS rn \
               FROM ds.events e \
               CROSS JOIN UNNEST(['a', 'b']) AS x \
             ) WHERE rn = 1 \
             ORDER BY x, person, item",
        )
        .expect("subquery rn=1");
    let expected_row = |p: &str, i: &str, x: &str, n: i64, pay: &str| {
        vec![
            BqValue::String(p.into()),
            BqValue::String(i.into()),
            BqValue::String(x.into()),
            BqValue::Int64(n),
            BqValue::String(pay.into()),
            BqValue::Int64(1),
        ]
    };
    assert_eq!(
        qr.rows,
        vec![
            expected_row("p1", "i1", "a", 2, "new"),
            expected_row("p1", "i2", "a", 3, "only"),
            expected_row("p2", "i1", "a", 5, "has_ts"),
            expected_row("p1", "i1", "b", 2, "new"),
            expected_row("p1", "i2", "b", 3, "only"),
            expected_row("p2", "i1", "b", 5, "has_ts"),
        ]
    );

    // 2. Outer COUNT(*) with WHERE rn = 1 AND additional outer predicate
    let qr = eng
        .query(
            "SELECT COUNT(*) FROM ( \
               SELECT e.*, x, \
                      ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) AS rn \
               FROM ds.events e \
               CROSS JOIN UNNEST(['a', 'b', 'c']) AS x \
             ) WHERE rn = 1 AND x != 'c'",
        )
        .expect("subquery rn=1 with extra outer filter");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(6)]]);
}

#[test]
fn issue_56_qualify_variants() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").expect("create schema");
    eng.exec(
        "CREATE TABLE ds.events AS \
         SELECT 1 AS n, 'p1' AS person, 'i1' AS item, 10 AS ts UNION ALL \
         SELECT 2 AS n, 'p1' AS person, 'i1' AS item, 30 AS ts UNION ALL \
         SELECT 3 AS n, 'p1' AS person, 'i2' AS item, 20 AS ts UNION ALL \
         SELECT 4 AS n, 'p2' AS person, 'i1' AS item, NULL AS ts UNION ALL \
         SELECT 5 AS n, 'p2' AS person, 'i1' AS item, 5 AS ts",
    )
    .expect("create events");

    // 3. Direct QUALIFY ROW_NUMBER() = 1 over CROSS JOIN UNNEST
    let qr = eng
        .query(
            "SELECT COUNT(*) FROM ( \
               SELECT e.*, x \
               FROM ds.events e \
               CROSS JOIN UNNEST(['a', 'b', 'c']) AS x \
               QUALIFY ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) = 1 \
             )",
        )
        .expect("direct qualify over cross join unnest");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(9)]]);

    // 4. Direct QUALIFY rn = 1 referencing projected window alias
    let qr = eng
        .query(
            "SELECT person, item, x, n, \
                    ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) AS rn \
             FROM ds.events e \
             CROSS JOIN UNNEST(['a', 'b']) AS x \
             QUALIFY rn = 1 \
             ORDER BY x, person, item",
        )
        .expect("direct qualify rn = 1");
    assert_eq!(qr.rows.len(), 6);
}

#[test]
fn issue_56_edge_cases() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").expect("create schema");
    eng.exec("CREATE TABLE ds.empty_events (n INT64, person STRING, item STRING, ts INT64)")
        .expect("create empty");
    eng.exec(
        "CREATE TABLE ds.e2 AS \
         SELECT 1 AS n, CAST(NULL AS STRING) AS person, 'i1' AS item, 10 AS ts UNION ALL \
         SELECT 2 AS n, CAST(NULL AS STRING) AS person, 'i1' AS item, 20 AS ts UNION ALL \
         SELECT 3 AS n, 'p1' AS person, 'i1' AS item, 15 AS ts",
    )
    .expect("create e2");

    // Empty table
    let qr = eng
        .query(
            "SELECT COUNT(*) FROM ( \
               SELECT e.*, x, \
                      ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) AS rn \
               FROM ds.empty_events e \
               CROSS JOIN UNNEST(['a', 'b']) AS x \
             ) WHERE rn = 1",
        )
        .expect("empty table");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(0)]]);

    // Empty UNNEST array
    let qr = eng
        .query(
            "SELECT COUNT(*) FROM ( \
               SELECT e.*, x, \
                      ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) AS rn \
               FROM ds.e2 e \
               CROSS JOIN UNNEST(CAST([] AS ARRAY<STRING>)) AS x \
             ) WHERE rn = 1",
        )
        .expect("empty unnest");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(0)]]);

    // NULL partition key: BigQuery groups NULLs together in PARTITION BY
    let qr = eng
        .query(
            "SELECT person, x, n FROM ( \
               SELECT e.*, x, \
                      ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) AS rn \
               FROM ds.e2 e \
               CROSS JOIN UNNEST(['a']) AS x \
             ) WHERE rn = 1 \
             ORDER BY n",
        )
        .expect("null partition key");
    assert_eq!(
        qr.rows,
        vec![
            vec![
                BqValue::Null,
                BqValue::String("a".into()),
                BqValue::Int64(2),
            ],
            vec![
                BqValue::String("p1".into()),
                BqValue::String("a".into()),
                BqValue::Int64(3),
            ],
        ]
    );

    // rn = 2 must NOT be misrouted to rn = 1 fast path
    let qr = eng
        .query(
            "SELECT person, n, rn FROM ( \
               SELECT e.*, x, \
                      ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) AS rn \
               FROM ds.e2 e \
               CROSS JOIN UNNEST(['a']) AS x \
             ) WHERE rn = 2",
        )
        .expect("rn = 2");
    assert_eq!(
        qr.rows,
        vec![vec![BqValue::Null, BqValue::Int64(1), BqValue::Int64(2),]]
    );
}

#[test]
fn issue_56_cte_where_and_correlated_unnest() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").expect("create schema");
    eng.exec(
        "CREATE TABLE ds.e2 AS \
         SELECT 1 AS n, CAST(NULL AS STRING) AS person, 'i1' AS item, 10 AS ts UNION ALL \
         SELECT 2 AS n, CAST(NULL AS STRING) AS person, 'i1' AS item, 20 AS ts UNION ALL \
         SELECT 3 AS n, 'p1' AS person, 'i1' AS item, 15 AS ts",
    )
    .expect("create e2");

    // CTE with QUALIFY ROW_NUMBER() = 1 over CROSS JOIN UNNEST
    let qr = eng
        .query(
            "WITH deduped AS ( \
               SELECT e.*, x \
               FROM ds.e2 e \
               CROSS JOIN UNNEST(['a', 'b']) AS x \
               QUALIFY ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) = 1 \
             ) \
             SELECT COUNT(*) FROM deduped",
        )
        .expect("cte qualify");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(4)]]);

    // Inner WHERE clause combined with CROSS JOIN UNNEST and rn = 1
    let qr = eng
        .query(
            "SELECT COUNT(*) FROM ( \
               SELECT e.*, x, \
                      ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) AS rn \
               FROM ds.e2 e \
               CROSS JOIN UNNEST(['a', 'b']) AS x \
               WHERE e.person IS NOT NULL \
             ) WHERE rn = 1",
        )
        .expect("inner where + rn = 1");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(2)]]);

    // Correlated CROSS JOIN UNNEST(e.tags) with ROW_NUMBER() = 1
    eng.exec(
        "CREATE TABLE ds.tagged AS \
         SELECT 1 AS id, ['x', 'y'] AS tags, 10 AS ts UNION ALL \
         SELECT 2 AS id, ['x', 'z'] AS tags, 30 AS ts UNION ALL \
         SELECT 3 AS id, ['y'] AS tags, 20 AS ts",
    )
    .expect("create tagged");
    let qr = eng
        .query(
            "SELECT tag, id FROM ( \
               SELECT t.*, tag, \
                      ROW_NUMBER() OVER (PARTITION BY tag ORDER BY ts DESC) AS rn \
               FROM ds.tagged t \
               CROSS JOIN UNNEST(t.tags) AS tag \
             ) WHERE rn = 1 \
             ORDER BY tag",
        )
        .expect("correlated unnest rn=1");
    assert_eq!(
        qr.rows,
        vec![
            vec![BqValue::String("x".into()), BqValue::Int64(2)],
            vec![BqValue::String("y".into()), BqValue::Int64(3)],
            vec![BqValue::String("z".into()), BqValue::Int64(2)],
        ]
    );
}

#[test]
fn issue_56_bench_window_over_cross_join() {
    let mut eng = Engine::new();
    let n_thousands: usize = if cfg!(debug_assertions) { 10 } else { 200 };
    let expected_total = i64::try_from(n_thousands * 1000).expect("fits i64");
    // lcm(10000, 300) = 30000; for 10k rows, all 10k pairs are unique.
    let expected_dedup_1x = expected_total.min(30_000);
    let expected_5x = expected_total * 5;
    let expected_dedup_5x = expected_dedup_1x * 5;

    let t_setup = Instant::now();
    setup_issue_56_events(&mut eng, n_thousands).expect("setup failed");
    let setup_ms = t_setup.elapsed();
    let base_rss = rss_mib();
    eprintln!("n_rows={expected_total}, setup={setup_ms:?}, post_setup_rss={base_rss:.1} MiB");

    let cases: [(&str, &str, i64); 5] = [
        (
            "count_table",
            "SELECT COUNT(*) FROM ds.events",
            expected_total,
        ),
        (
            "table_rn_eq_1",
            "SELECT COUNT(*) FROM ( \
               SELECT e.*, \
                      ROW_NUMBER() OVER (PARTITION BY person, item ORDER BY ts DESC) AS rn \
               FROM ds.events e \
             ) WHERE rn = 1",
            expected_dedup_1x,
        ),
        (
            "expand_5x_no_win",
            "SELECT COUNT(*) FROM ( \
               SELECT e.*, x \
               FROM ds.events e \
               CROSS JOIN UNNEST(['a', 'b', 'c', 'd', 'e']) AS x \
             )",
            expected_5x,
        ),
        (
            "expand_5x_rn_eq_1",
            "SELECT COUNT(*) FROM ( \
               SELECT e.*, x, \
                      ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) AS rn \
               FROM ds.events e \
               CROSS JOIN UNNEST(['a', 'b', 'c', 'd', 'e']) AS x \
             ) WHERE rn = 1",
            expected_dedup_5x,
        ),
        (
            "expand_5x_qualify",
            "SELECT COUNT(*) FROM ( \
               SELECT e.*, x \
               FROM ds.events e \
               CROSS JOIN UNNEST(['a', 'b', 'c', 'd', 'e']) AS x \
               QUALIFY ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) = 1 \
             )",
            expected_dedup_5x,
        ),
    ];

    for (label, sql, expected) in cases {
        let t0 = Instant::now();
        let qr = eng.query(sql).expect(label);
        let elapsed = t0.elapsed();
        let rss = rss_mib();
        assert_eq!(qr.rows, vec![vec![BqValue::Int64(expected)]], "{label}");
        eprintln!("{label:20}: time={elapsed:?}, rss={rss:.1} MiB");
    }

    // Non-count-only case: materializes winning rows (1 per partition) to compute SUM(n).
    let t0 = Instant::now();
    let qr = eng
        .query(
            "SELECT COUNT(*), SUM(n) FROM ( \
               SELECT e.*, x, \
                      ROW_NUMBER() OVER (PARTITION BY x, person, item ORDER BY ts DESC) AS rn \
               FROM ds.events e \
               CROSS JOIN UNNEST(['a', 'b', 'c', 'd', 'e']) AS x \
             ) WHERE rn = 1",
        )
        .expect("expand_5x_sum_rn_1");
    let elapsed = t0.elapsed();
    let rss = rss_mib();
    assert_eq!(qr.rows[0][0], BqValue::Int64(expected_dedup_5x));
    eprintln!("expand_5x_sum_rn_1  : time={elapsed:?}, rss={rss:.1} MiB");
}
