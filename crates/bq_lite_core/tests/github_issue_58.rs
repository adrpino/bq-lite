//! Regression & benchmark tests for GitHub issue #58:
//! "Window over a CROSS JOIN with a CTE + WHERE still ~2.8 KB per row (#56 covers only CROSS JOIN UNNEST)"

use std::time::Instant;

use bq_lite_core::{BqValue, Engine};

fn rss_mib() -> f64 {
    let pid = std::process::id().to_string();
    let Ok(out) = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
    else {
        return 0.0;
    };
    let kb: f64 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0.0);
    kb / 1024.0
}

fn setup_issue_58_events(eng: &mut Engine, n_thousands: usize) -> Result<(), String> {
    eng.exec("CREATE SCHEMA ds").map_err(|e| e.to_string())?;
    let last_a = n_thousands.saturating_sub(1);
    let sql = format!(
        "CREATE TABLE ds.events AS \
         SELECT \
           n, \
           CONCAT('p', CAST(MOD(n, 10000) AS STRING)) AS person, \
           CAST(MOD(n, 300) AS STRING) AS item, \
           MOD(n, 90) AS age, \
           IF(MOD(n, 2) = 0, 'female', 'male') AS sex, \
           TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL n MINUTE) AS ts, \
           CONCAT('v0-', CAST(MOD(n, 997) AS STRING)) AS c0, \
           CONCAT('v1-', CAST(MOD(n, 997) AS STRING)) AS c1, \
           CONCAT('v2-', CAST(MOD(n, 997) AS STRING)) AS c2, \
           CONCAT('v3-', CAST(MOD(n, 997) AS STRING)) AS c3, \
           CONCAT('v4-', CAST(MOD(n, 997) AS STRING)) AS c4, \
           CONCAT('v5-', CAST(MOD(n, 997) AS STRING)) AS c5, \
           CONCAT('v6-', CAST(MOD(n, 997) AS STRING)) AS c6, \
           CONCAT('v7-', CAST(MOD(n, 997) AS STRING)) AS c7, \
           CONCAT('v8-', CAST(MOD(n, 997) AS STRING)) AS c8, \
           CONCAT('v9-', CAST(MOD(n, 997) AS STRING)) AS c9, \
           CONCAT('v10-', CAST(MOD(n, 997) AS STRING)) AS c10, \
           CONCAT('v11-', CAST(MOD(n, 997) AS STRING)) AS c11 \
         FROM ( \
           SELECT a * 1000 + b AS n \
           FROM UNNEST(GENERATE_ARRAY(0, {last_a})) a \
           CROSS JOIN UNNEST(GENERATE_ARRAY(0, 999)) b \
         )"
    );
    eng.exec(&sql).map_err(|e| e.to_string())?;
    Ok(())
}

const DIMS_CTE: &str = "\
  dims AS ( \
    SELECT a, s \
    FROM UNNEST(['', '0-18', '18-30', '30-45', '45-60', '60+', '60-75', '75+']) AS a \
    CROSS JOIN UNNEST(['', 'female', 'male']) AS s \
  )";

const DIMS_FILTER: &str = "\
  (d.a = '' OR (d.a = '0-18' AND e.age <= 18) OR (d.a = '18-30' AND e.age > 18 AND e.age <= 30) \
   OR (d.a = '30-45' AND e.age > 30 AND e.age <= 45) OR (d.a = '45-60' AND e.age > 45 AND e.age <= 60) \
   OR (d.a = '60+' AND e.age > 60) OR (d.a = '60-75' AND e.age > 60 AND e.age <= 75) OR (d.a = '75+' AND e.age > 75)) \
  AND (d.s = '' OR e.sex = d.s)";

#[test]
fn issue_58_cte_cross_join_window_correctness() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").expect("create schema");
    eng.exec(
        "CREATE TABLE ds.events AS \
         SELECT 1 AS n, 'p1' AS person, 'i1' AS item, 25 AS age, 'female' AS sex, 100 AS ts UNION ALL \
         SELECT 2 AS n, 'p1' AS person, 'i1' AS item, 25 AS age, 'female' AS sex, 200 AS ts UNION ALL \
         SELECT 3 AS n, 'p2' AS person, 'i1' AS item, 65 AS age, 'male' AS sex, 150 AS ts UNION ALL \
         SELECT 4 AS n, 'p2' AS person, 'i1' AS item, 65 AS age, 'male' AS sex, 120 AS ts",
    )
    .expect("create events");

    // Shape 1: CTE dims + CROSS JOIN + WHERE + ROW_NUMBER in CTE, WHERE rn = 1 in outer query.
    let q1 = format!(
        "WITH {DIMS_CTE}, \
         expanded AS ( \
           SELECT e.*, d.a, d.s, \
                  ROW_NUMBER() OVER (PARTITION BY d.a, d.s, e.person, e.item ORDER BY e.ts DESC) AS rn \
           FROM ds.events e \
           CROSS JOIN dims d \
           WHERE {DIMS_FILTER} \
         ) \
         SELECT COUNT(*), SUM(n) FROM expanded WHERE rn = 1"
    );
    let r1 = eng.query(&q1).expect("shape 1");
    // p1 (age=25, female) matches a in {'', '18-30'} x s in {'', 'female'} = 4 slices (winner n=2).
    // p2 (age=65, male)   matches a in {'', '60+', '60-75'} x s in {'', 'male'} = 6 slices (winner n=3).
    // Total 10 winning rows, SUM(n) = 4*2 + 6*3 = 26.
    assert_eq!(r1.rows, vec![vec![BqValue::Int64(10), BqValue::Int64(26)]]);

    // Shape 2: expansion in its own CTE, window in the next CTE, WHERE rn = 1 in outer query.
    let q2 = format!(
        "WITH {DIMS_CTE}, \
         exp AS ( \
           SELECT e.*, d.a, d.s \
           FROM ds.events e \
           CROSS JOIN dims d \
           WHERE {DIMS_FILTER} \
         ), \
         win AS ( \
           SELECT *, ROW_NUMBER() OVER (PARTITION BY a, s, person, item ORDER BY ts DESC) AS rn \
           FROM exp \
         ) \
         SELECT COUNT(*), SUM(n) FROM win WHERE rn = 1"
    );
    let r2 = eng.query(&q2).expect("shape 2");
    assert_eq!(r2.rows, r1.rows);

    // Shape 3: intermediate CTE filters WHERE rn = 1, outer query aggregates it.
    let q3 = format!(
        "WITH {DIMS_CTE}, \
         expanded AS ( \
           SELECT e.*, d.a, d.s, \
                  ROW_NUMBER() OVER (PARTITION BY d.a, d.s, e.person, e.item ORDER BY e.ts DESC) AS rn \
           FROM ds.events e \
           CROSS JOIN dims d \
           WHERE {DIMS_FILTER} \
         ), \
         latest AS ( \
           SELECT * FROM expanded WHERE rn = 1 \
         ) \
         SELECT COUNT(*), SUM(n) FROM latest"
    );
    let r3 = eng.query(&q3).expect("shape 3");
    assert_eq!(r3.rows, r1.rows);
}

#[test]
fn issue_58_edge_cases() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").expect("create schema");
    eng.exec(
        "CREATE TABLE ds.events AS \
         SELECT 1 AS n, CAST(NULL AS STRING) AS person, 'i1' AS item, 25 AS age, 'female' AS sex, 100 AS ts UNION ALL \
         SELECT 2 AS n, CAST(NULL AS STRING) AS person, 'i1' AS item, 25 AS age, 'female' AS sex, 200 AS ts UNION ALL \
         SELECT 3 AS n, 'p1' AS person, 'i1' AS item, 25 AS age, 'female' AS sex, 150 AS ts",
    )
    .expect("create events");

    // CTE referenced twice: one with rn = 1 and one with rn = 2 (must preserve full CTE).
    let q_multi = format!(
        "WITH {DIMS_CTE}, \
         expanded AS ( \
           SELECT e.*, d.a, d.s, \
                  ROW_NUMBER() OVER (PARTITION BY d.a, d.s, e.person, e.item ORDER BY e.ts DESC) AS rn \
           FROM ds.events e \
           CROSS JOIN dims d \
           WHERE d.a = '' AND d.s = '' \
         ) \
         SELECT \
           (SELECT COUNT(*) FROM expanded WHERE rn = 1) AS c1, \
           (SELECT COUNT(*) FROM expanded WHERE rn = 2) AS c2"
    );
    let r_multi = eng.query(&q_multi).expect("multi-ref cte");
    assert_eq!(
        r_multi.rows,
        vec![vec![BqValue::Int64(2), BqValue::Int64(1)]]
    );

    // Additional outer predicate alongside rn = 1.
    let q_extra_pred = format!(
        "WITH {DIMS_CTE}, \
         expanded AS ( \
           SELECT e.*, d.a, d.s, \
                  ROW_NUMBER() OVER (PARTITION BY d.a, d.s, e.person, e.item ORDER BY e.ts DESC) AS rn \
           FROM ds.events e \
           CROSS JOIN dims d \
           WHERE {DIMS_FILTER} \
         ) \
         SELECT COUNT(*) FROM expanded WHERE rn = 1 AND s = 'female'"
    );
    let r_extra = eng.query(&q_extra_pred).expect("extra pred");
    assert_eq!(r_extra.rows, vec![vec![BqValue::Int64(4)]]);

    // GROUP BY over deduped CTE.
    let q_group = format!(
        "WITH {DIMS_CTE}, \
         expanded AS ( \
           SELECT e.*, d.a, d.s, \
                  ROW_NUMBER() OVER (PARTITION BY d.a, d.s, e.person, e.item ORDER BY e.ts DESC) AS rn \
           FROM ds.events e \
           CROSS JOIN dims d \
           WHERE d.a = '' \
         ) \
         SELECT s, COUNT(*) AS cnt FROM expanded WHERE rn = 1 GROUP BY s ORDER BY s"
    );
    let r_group = eng.query(&q_group).expect("group by");
    assert_eq!(
        r_group.rows,
        vec![
            vec![BqValue::String(String::new()), BqValue::Int64(2)],
            vec![BqValue::String("female".into()), BqValue::Int64(2)],
            vec![BqValue::String("male".into()), BqValue::Int64(2)],
        ]
    );
}

#[test]
#[ignore = "benchmark: run manually with --release -- --ignored --nocapture"]
fn issue_58_benchmark() {
    let mut eng = Engine::new();
    let n_thousands = 200; // 200k rows -> ~930k expanded rows
    let t_setup = Instant::now();
    setup_issue_58_events(&mut eng, n_thousands).expect("setup failed");
    let setup_ms = t_setup.elapsed();
    let base_rss = rss_mib();
    eprintln!(
        "n_rows={}, setup={setup_ms:?}, post_setup_rss={base_rss:.1} MiB",
        n_thousands * 1000
    );

    let q_no_win = format!(
        "WITH {DIMS_CTE} \
         SELECT COUNT(*) \
         FROM ds.events e \
         CROSS JOIN dims d \
         WHERE {DIMS_FILTER}"
    );
    let q_cte_win = format!(
        "WITH {DIMS_CTE}, \
         expanded AS ( \
           SELECT e.*, d.a, d.s, \
                  ROW_NUMBER() OVER (PARTITION BY d.a, d.s, e.person, e.item ORDER BY e.ts DESC) AS rn \
           FROM ds.events e \
           CROSS JOIN dims d \
           WHERE {DIMS_FILTER} \
         ) \
         SELECT COUNT(*) FROM expanded WHERE rn = 1"
    );
    let q_two_ctes = format!(
        "WITH {DIMS_CTE}, \
         exp AS ( \
           SELECT e.*, d.a, d.s \
           FROM ds.events e \
           CROSS JOIN dims d \
           WHERE {DIMS_FILTER} \
         ), \
         win AS ( \
           SELECT *, ROW_NUMBER() OVER (PARTITION BY a, s, person, item ORDER BY ts DESC) AS rn \
           FROM exp \
         ) \
         SELECT COUNT(*) FROM win WHERE rn = 1"
    );
    let q_cte_sum = format!(
        "WITH {DIMS_CTE}, \
         expanded AS ( \
           SELECT e.*, d.a, d.s, \
                  ROW_NUMBER() OVER (PARTITION BY d.a, d.s, e.person, e.item ORDER BY e.ts DESC) AS rn \
           FROM ds.events e \
           CROSS JOIN dims d \
           WHERE {DIMS_FILTER} \
         ) \
         SELECT COUNT(*), SUM(n) FROM expanded WHERE rn = 1"
    );

    for (label, sql) in [
        ("expand_no_win", &q_no_win),
        ("cte_cross_win", &q_cte_win),
        ("two_ctes_win", &q_two_ctes),
        ("cte_cross_sum", &q_cte_sum),
    ] {
        let t0 = Instant::now();
        let qr = eng.query(sql).expect(label);
        let elapsed = t0.elapsed();
        let rss = rss_mib();
        eprintln!(
            "{label:16}: time={elapsed:?}, rss={rss:.1} MiB, result={:?}",
            qr.rows
        );
    }
}
