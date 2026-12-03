use std::fmt::Write as _;
use std::time::Instant;

use bq_lite_core::{BqValue, Engine};

fn setup_issue_54_tables(eng: &mut Engine, n_wide: usize) -> Result<(), String> {
    eng.exec("CREATE SCHEMA ds")
        .map_err(|e| format!("create schema: {e}"))?;
    let mut cols = String::new();
    for i in 0..40 {
        let _ = write!(
            cols,
            ", CONCAT('value-{i}-', CAST(MOD(n, 997) AS STRING)) AS c{i}"
        );
    }
    let wide_sql = format!(
        "CREATE TABLE ds.wide AS \
         SELECT n AS id, MOD(n, 20) AS g1, CAST(MOD(n, 300) AS STRING) AS g2, DIV(n, 30) AS g3{cols} \
         FROM UNNEST(GENERATE_ARRAY(1, {n_wide})) AS n"
    );
    eng.exec(&wide_sql)
        .map_err(|e| format!("create wide: {e}"))?;
    eng.exec(
        "CREATE TABLE ds.dim1 AS \
         SELECT n AS g1, CONCAT('name-', CAST(n AS STRING)) AS name1 \
         FROM UNNEST(GENERATE_ARRAY(0, 19)) AS n",
    )
    .map_err(|e| format!("create dim1: {e}"))?;
    eng.exec(
        "CREATE TABLE ds.dim2 AS \
         SELECT CAST(n AS STRING) AS g2, CONCAT('name-', CAST(n AS STRING)) AS name2 \
         FROM UNNEST(GENERATE_ARRAY(0, 299)) AS n",
    )
    .map_err(|e| format!("create dim2: {e}"))?;
    eng.exec(
        "CREATE TABLE ds.dim3 AS \
         SELECT n AS g3, REPEAT('x', 300) AS doc \
         FROM UNNEST(GENERATE_ARRAY(0, 3333)) AS n",
    )
    .map_err(|e| format!("create dim3: {e}"))?;
    Ok(())
}

#[test]
fn issue_54_chained_left_joins_correctness() {
    let mut eng = Engine::new();
    setup_issue_54_tables(&mut eng, 500).expect("setup failed");

    // 1. Subquery COUNT(*) with 3 LEFT JOINs (exact #54 shape)
    let qr = eng
        .query(
            "SELECT COUNT(*) FROM ( \
               SELECT w.*, d1.name1, d2.name2, d3.doc \
               FROM ds.wide w \
               LEFT JOIN ds.dim1 d1 ON d1.g1 = w.g1 \
               LEFT JOIN ds.dim2 d2 ON d2.g2 = w.g2 \
               LEFT JOIN ds.dim3 d3 ON d3.g3 = w.g3 \
             )",
        )
        .expect("3-join count failed");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(500)]]);

    // 2. Direct COUNT(*) without subquery
    let qr = eng
        .query(
            "SELECT COUNT(*) \
             FROM ds.wide w \
             LEFT JOIN ds.dim1 d1 ON d1.g1 = w.g1 \
             LEFT JOIN ds.dim2 d2 ON d2.g2 = w.g2 \
             LEFT JOIN ds.dim3 d3 ON d3.g3 = w.g3",
        )
        .expect("direct 3-join count failed");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(500)]]);

    // 3. Direct SELECT with WHERE, LIMIT, and column verification
    let qr = eng
        .query(
            "SELECT w.id, d1.name1, d2.name2, LENGTH(d3.doc) AS doc_len \
             FROM ds.wide w \
             LEFT JOIN ds.dim1 d1 ON d1.g1 = w.g1 \
             LEFT JOIN ds.dim2 d2 ON d2.g2 = w.g2 \
             LEFT JOIN ds.dim3 d3 ON d3.g3 = w.g3 \
             WHERE w.id = 61",
        )
        .expect("direct 3-join select failed");
    assert_eq!(
        qr.rows,
        vec![vec![
            BqValue::Int64(61),
            BqValue::String("name-1".into()),
            BqValue::String("name-61".into()),
            BqValue::Int64(300),
        ]]
    );

    // 4. Streaming CTAS + LIMIT/OFFSET + GROUP BY + DISTINCT over join chain
    eng.exec(
        "CREATE TABLE ds.joined AS \
         SELECT w.* EXCEPT(c39), d1.name1, d2.name2 \
         FROM ds.wide w \
         LEFT JOIN ds.dim1 d1 ON d1.g1 = w.g1 \
         LEFT JOIN ds.dim2 d2 ON d2.g2 = w.g2 \
         LIMIT 25 OFFSET 10",
    )
    .expect("streaming ctas failed");
    let qr = eng
        .query("SELECT COUNT(*) FROM ds.joined")
        .expect("count ctas");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(25)]]);

    let qr = eng
        .query(
            "SELECT COUNT(DISTINCT d1.name1) \
             FROM ds.wide w \
             LEFT JOIN ds.dim1 d1 ON d1.g1 = w.g1",
        )
        .expect("distinct over join");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(20)]]);
}

#[test]
fn issue_54_join_stream_edge_cases() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA e").expect("schema");
    eng.exec(
        "CREATE TABLE e.lhs AS \
         SELECT 1 AS id, 10 AS k1, 'a' AS k2 \
         UNION ALL SELECT 2, 20, 'b' \
         UNION ALL SELECT 3, CAST(NULL AS INT64), 'c' \
         UNION ALL SELECT 4, 99, 'z'",
    )
    .expect("lhs");
    eng.exec(
        "CREATE TABLE e.rhs AS \
         SELECT 10 AS k1, 'a' AS k2, 'm1' AS tag \
         UNION ALL SELECT 10, 'a', 'm2' \
         UNION ALL SELECT 20, 'x', 'wrong_k2' \
         UNION ALL SELECT CAST(NULL AS INT64), 'c', 'null_key'",
    )
    .expect("rhs");
    eng.exec("CREATE TABLE e.empty (k1 INT64, v STRING)")
        .expect("empty");

    // Multi-key LEFT JOIN: fan-out on k1=10/k2='a' (2 rows), unmatched for id=2,3,4 (NULL tag)
    let qr = eng
        .query(
            "SELECT l.id, r.tag \
             FROM e.lhs l \
             LEFT JOIN e.rhs r ON l.k1 = r.k1 AND l.k2 = r.k2 \
             ORDER BY l.id, r.tag",
        )
        .expect("multi-key left join");
    assert_eq!(
        qr.rows,
        vec![
            vec![BqValue::Int64(1), BqValue::String("m1".into())],
            vec![BqValue::Int64(1), BqValue::String("m2".into())],
            vec![BqValue::Int64(2), BqValue::Null],
            vec![BqValue::Int64(3), BqValue::Null],
            vec![BqValue::Int64(4), BqValue::Null],
        ]
    );

    // INNER JOIN with residual non-equi predicate
    let qr = eng
        .query(
            "SELECT l.id, r.tag \
             FROM e.lhs l \
             INNER JOIN e.rhs r ON l.k1 = r.k1 AND r.tag = 'm2'",
        )
        .expect("inner join with residual");
    assert_eq!(
        qr.rows,
        vec![vec![BqValue::Int64(1), BqValue::String("m2".into())]]
    );

    // USING clause
    let qr = eng
        .query(
            "SELECT k1, l.id, r.tag \
             FROM e.lhs l \
             LEFT JOIN e.rhs r USING (k1) \
             WHERE l.id = 2",
        )
        .expect("using left join");
    assert_eq!(
        qr.rows,
        vec![vec![
            BqValue::Int64(20),
            BqValue::Int64(2),
            BqValue::String("wrong_k2".into()),
        ]]
    );

    // Empty right table: LEFT JOIN keeps all 4 rows with NULL; INNER JOIN returns 0
    let qr = eng
        .query("SELECT COUNT(*), COUNT(r.v) FROM e.lhs l LEFT JOIN e.empty r ON l.k1 = r.k1")
        .expect("left join empty");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(4), BqValue::Int64(0)]]);

    let qr = eng
        .query("SELECT COUNT(*) FROM e.lhs l INNER JOIN e.empty r ON l.k1 = r.k1")
        .expect("inner join empty");
    assert_eq!(qr.rows, vec![vec![BqValue::Int64(0)]]);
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
fn issue_54_bench_3_joins_100k() {
    let mut eng = Engine::new();
    let n_wide: usize = if cfg!(debug_assertions) {
        10_000
    } else {
        100_000
    };
    let expected = i64::try_from(n_wide).expect("fits i64");
    let t_setup = Instant::now();
    setup_issue_54_tables(&mut eng, n_wide).expect("setup failed");
    let setup_ms = t_setup.elapsed();
    let base_rss = rss_mib();
    eprintln!("n_wide={n_wide}, setup={setup_ms:?}, post_setup_rss={base_rss:.1} MiB");

    let cases = [
        ("count_wide", "SELECT COUNT(*) FROM ds.wide"),
        (
            "subq_no_join",
            "SELECT COUNT(*) FROM (SELECT w.* FROM ds.wide w)",
        ),
        (
            "subq_1_left_join",
            "SELECT COUNT(*) FROM ( \
               SELECT w.*, d1.name1 \
               FROM ds.wide w \
               LEFT JOIN ds.dim1 d1 ON d1.g1 = w.g1 \
             )",
        ),
        (
            "subq_2_left_joins",
            "SELECT COUNT(*) FROM ( \
               SELECT w.*, d1.name1, d2.name2 \
               FROM ds.wide w \
               LEFT JOIN ds.dim1 d1 ON d1.g1 = w.g1 \
               LEFT JOIN ds.dim2 d2 ON d2.g2 = w.g2 \
             )",
        ),
        (
            "subq_3_left_joins",
            "SELECT COUNT(*) FROM ( \
               SELECT w.*, d1.name1, d2.name2, d3.doc \
               FROM ds.wide w \
               LEFT JOIN ds.dim1 d1 ON d1.g1 = w.g1 \
               LEFT JOIN ds.dim2 d2 ON d2.g2 = w.g2 \
               LEFT JOIN ds.dim3 d3 ON d3.g3 = w.g3 \
             )",
        ),
    ];

    for (label, sql) in cases {
        let t0 = Instant::now();
        let qr = eng.query(sql).expect(label);
        let elapsed = t0.elapsed();
        let rss = rss_mib();
        assert_eq!(qr.rows, vec![vec![BqValue::Int64(expected)]]);
        eprintln!("{label:20}: time={elapsed:?}, rss={rss:.1} MiB");
    }
}
