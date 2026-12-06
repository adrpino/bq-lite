use std::time::Instant;

use bq_lite_core::catalog::{ColumnSchema, DatasetMeta, TableKind, TableMeta, TableRef};
use bq_lite_core::{BqType, BqValue, Engine};
use chrono::Utc;

fn seed_bench_table(eng: &mut Engine, name: &str, num_rows: i64, num_groups: i64) {
    let _ = eng
        .catalog_mut()
        .create_dataset("local", DatasetMeta::new("perf", "US"), true);
    let now = Utc::now();
    let meta = TableMeta {
        name: name.to_owned(),
        kind: TableKind::Table,
        columns: vec![
            ColumnSchema::new("id", BqType::Int64),
            ColumnSchema::new("grp", BqType::Int64),
            ColumnSchema::new("val", BqType::Int64),
        ],
        partition_by: None,
        cluster_by: Vec::new(),
        view_query: None,
        created_at: now,
        updated_at: now,
        options: std::collections::BTreeMap::new(),
        description: None,
        friendly_name: None,
        labels: std::collections::BTreeMap::new(),
        view_sql: None,
        expiration_ms: None,
        external_uris: Vec::new(),
        external_format: None,
        primary_key: Vec::new(),
    };
    let tref = TableRef::new("local", "perf", name);
    assert!(eng.create_table(&tref, meta).is_ok());
    let rows: Vec<Vec<BqValue>> = (0..num_rows)
        .map(|i| {
            vec![
                BqValue::Int64(i),
                BqValue::Int64(i % num_groups),
                BqValue::Int64((i * 13) % 100),
            ]
        })
        .collect();
    assert!(eng.insert_rows(&tref, rows).is_ok());
}

#[test]
fn non_quadratic_window_groupby_distinct_and_cte_correlated_guard() {
    let mut eng = Engine::new();
    seed_bench_table(&mut eng, "t_win", 2_000, 4);
    seed_bench_table(&mut eng, "t_gb", 4_000, 1_000);
    seed_bench_table(&mut eng, "t_cte", 2_000, 10);
    seed_bench_table(&mut eng, "t_outer", 150, 5);

    // Cumulative SUM + RANGE frame over 2,000 rows (would take seconds in debug if O(N^2))
    let t0 = Instant::now();
    let wqr = eng
        .query(
            "SELECT id,
                    SUM(val) OVER (PARTITION BY grp ORDER BY id) AS rsum,
                    COUNT(*) OVER (ORDER BY id RANGE BETWEEN 20 PRECEDING AND 20 FOLLOWING) AS rcnt
             FROM perf.t_win",
        )
        .unwrap();
    assert_eq!(wqr.rows.len(), 2_000);
    assert!(
        t0.elapsed().as_secs() < 5,
        "window regression: took {:?}",
        t0.elapsed()
    );

    // GROUP BY + DISTINCT over 4,000 rows / 1,000 groups (hashed O(N))
    let t1 = Instant::now();
    let gqr = eng
        .query("SELECT DISTINCT grp, SUM(val) AS s, COUNT(*) AS c FROM perf.t_gb GROUP BY grp")
        .unwrap();
    assert_eq!(gqr.rows.len(), 1_000);
    assert!(
        t1.elapsed().as_secs() < 5,
        "groupby/distinct regression: took {:?}",
        t1.elapsed()
    );

    // Correlated subquery inside query with large CTE (Arc<QueryResult> shared, no deep clone)
    let t2 = Instant::now();
    let cqr = eng
        .query(
            "WITH big AS (SELECT * FROM perf.t_cte)
             SELECT o.id, (SELECT COUNT(*) FROM UNNEST([o.id, o.val]) AS x WHERE x >= 0) AS n
             FROM perf.t_outer o
             WHERE EXISTS (SELECT 1 FROM (SELECT o.id AS k) WHERE k >= 0)",
        )
        .unwrap();
    assert_eq!(cqr.rows.len(), 150);
    assert!(
        t2.elapsed().as_secs() < 5,
        "correlated CTE regression: took {:?}",
        t2.elapsed()
    );

    // Repeated small appends must stay non-quadratic thanks to chunked TableStorage
    let t3 = Instant::now();
    eng.exec("CREATE TABLE perf.t_append (id INT64, label STRING)")
        .unwrap();
    let append_ref = TableRef::new("local", "perf", "t_append");
    for i in 0..250_i64 {
        eng.insert_rows(
            &append_ref,
            vec![vec![BqValue::Int64(i), BqValue::String(format!("row-{i}"))]],
        )
        .unwrap();
    }
    let aqr = eng
        .query("SELECT COUNT(*), SUM(id) FROM perf.t_append")
        .unwrap();
    assert_eq!(aqr.rows[0][0], BqValue::Int64(250));
    assert_eq!(aqr.rows[0][1], BqValue::Int64(249 * 250 / 2));
    assert!(
        t3.elapsed().as_secs() < 5,
        "repeated append regression: took {:?}",
        t3.elapsed()
    );

    // GROUP BY ROLLUP over indexed buckets (no per-grouping-set EvalRow cloning)
    let rqr = eng
        .query(
            "SELECT grp, MOD(val, 5) AS b, SUM(val) AS s
             FROM perf.t_gb
             GROUP BY ROLLUP(grp, MOD(val, 5))",
        )
        .unwrap();
    assert!(rqr.rows.len() > 1_000);
}

#[test]
fn uncorrelated_in_subquery_and_using_hash_join_guard() {
    let mut eng = Engine::new();
    seed_bench_table(&mut eng, "t_gb", 4_000, 1_000);
    seed_bench_table(&mut eng, "t_cte", 2_000, 10);

    // Uncorrelated IN (SELECT ...) must hoist & hash-index once (O(N + M), not O(N * M))
    let t0 = Instant::now();
    let in_qr = eng
        .query(
            "SELECT COUNT(*) FROM perf.t_gb
             WHERE grp IN (SELECT grp FROM perf.t_cte WHERE grp < 5)",
        )
        .unwrap();
    assert_eq!(in_qr.rows[0][0], BqValue::Int64(20));
    assert!(
        t0.elapsed().as_secs() < 5,
        "uncorrelated IN subquery regression: took {:?}",
        t0.elapsed()
    );

    // JOIN ... USING must share RowSchema across matched rows
    let t1 = Instant::now();
    let jqr = eng
        .query(
            "SELECT COUNT(*), SUM(b.val)
             FROM perf.t_gb a
             JOIN (SELECT DISTINCT grp, grp * 2 AS val FROM perf.t_gb) b USING (grp)",
        )
        .unwrap();
    assert_eq!(jqr.rows[0][0], BqValue::Int64(4_000));
    assert!(
        t1.elapsed().as_secs() < 5,
        "USING hash join regression: took {:?}",
        t1.elapsed()
    );
}

#[test]
fn non_quadratic_like_matcher_guard() {
    let mut eng = Engine::new();
    let _ = eng
        .catalog_mut()
        .create_dataset("local", DatasetMeta::new("perf", "US"), true);
    eng.exec("CREATE TABLE perf.t_like (id INT64, s STRING)")
        .unwrap();

    let tref = TableRef::new("local", "perf", "t_like");
    let needle = "z".repeat(512);
    let prefix = "a".repeat(256);
    let suffix = "b".repeat(256);
    let matching_val = format!("{prefix}{needle}{suffix}");
    let non_matching_val = "a".repeat(1024);

    let rows: Vec<Vec<BqValue>> = (0..2_000_i64)
        .map(|i| {
            let s = if i % 20 == 0 {
                matching_val.clone()
            } else {
                non_matching_val.clone()
            };
            vec![BqValue::Int64(i), BqValue::String(s)]
        })
        .collect();
    eng.insert_rows(&tref, rows).unwrap();

    // Fast path: %<512-char needle>% over 2,000 x 1,024-char strings (old O(L*P) DP allocated >1 GB and took >15s in debug)
    let fast_sql = format!("SELECT COUNT(*) FROM perf.t_like WHERE s LIKE '%{needle}%'");
    let t0 = Instant::now();
    let fast_qr = eng.query(&fast_sql).unwrap();
    assert_eq!(fast_qr.rows[0][0], BqValue::Int64(100));
    assert!(
        t0.elapsed().as_secs() < 5,
        "LIKE fast-path regression: took {:?}",
        t0.elapsed()
    );

    // General path: %_<512-char needle>% forces wildcard+single-char engine
    let gen_sql = format!("SELECT COUNT(*) FROM perf.t_like WHERE s LIKE '%_{needle}%'");
    let t1 = Instant::now();
    let gen_qr = eng.query(&gen_sql).unwrap();
    assert_eq!(gen_qr.rows[0][0], BqValue::Int64(100));
    assert!(
        t1.elapsed().as_secs() < 5,
        "LIKE general-path regression: took {:?}",
        t1.elapsed()
    );
}

#[test]
fn non_quadratic_in_list_and_unnest_guard() {
    let mut eng = Engine::new();
    let _ = eng
        .catalog_mut()
        .create_dataset("local", DatasetMeta::new("perf", "US"), true);
    eng.exec("CREATE TABLE perf.t_in (id INT64, s STRING)")
        .unwrap();

    let tref = TableRef::new("local", "perf", "t_in");
    let rows: Vec<Vec<BqValue>> = (0..5_000_i64)
        .map(|i| {
            vec![
                BqValue::Int64(i),
                BqValue::String(format!("user-key-{i:06}")),
            ]
        })
        .collect();
    eng.insert_rows(&tref, rows).unwrap();

    let k = 2_000_i64;
    let int_list: String = (0..k)
        .map(|i| (100_000 + i).to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let str_list: String = (0..k)
        .map(|i| format!("'user-key-{:06}'", 100_000 + i))
        .collect::<Vec<_>>()
        .join(", ");

    // INT64 IN (2000 literals) over 5,000 rows
    let int_sql = format!("SELECT COUNT(*) FROM perf.t_in WHERE id IN ({int_list})");
    let t0 = Instant::now();
    let qr0 = eng.query(&int_sql).unwrap();
    assert_eq!(qr0.rows[0][0], BqValue::Int64(0));
    assert!(
        t0.elapsed().as_secs() < 5,
        "INT64 IN list regression: took {:?}",
        t0.elapsed()
    );

    // STRING IN (2000 literals) over 5,000 rows
    let str_sql = format!("SELECT COUNT(*) FROM perf.t_in WHERE s IN ({str_list})");
    let t1 = Instant::now();
    let qr1 = eng.query(&str_sql).unwrap();
    assert_eq!(qr1.rows[0][0], BqValue::Int64(0));
    assert!(
        t1.elapsed().as_secs() < 5,
        "STRING IN list regression: took {:?}",
        t1.elapsed()
    );

    // STRING IN UNNEST([2000 literals]) over 5,000 rows
    let unnest_sql = format!("SELECT COUNT(*) FROM perf.t_in WHERE s IN UNNEST([{str_list}])");
    let t2 = Instant::now();
    let qr2 = eng.query(&unnest_sql).unwrap();
    assert_eq!(qr2.rows[0][0], BqValue::Int64(0));
    assert!(
        t2.elapsed().as_secs() < 5,
        "STRING IN UNNEST regression: took {:?}",
        t2.elapsed()
    );
}

#[test]
fn non_quadratic_pk_dml_guard() {
    let mut eng = Engine::new();
    let _ = eng
        .catalog_mut()
        .create_dataset("local", DatasetMeta::new("perf", "US"), true);
    eng.exec("CREATE TABLE perf.t_pk (id INT64, v STRING, PRIMARY KEY (id))")
        .unwrap();

    let tref = TableRef::new("local", "perf", "t_pk");
    let seed: Vec<Vec<BqValue>> = (0..4_000_i64)
        .map(|i| vec![BqValue::Int64(i), BqValue::String(format!("row-{i}"))])
        .collect();
    eng.insert_rows(&tref, seed).unwrap();

    // 2,000-row INSERT into 4,000-row enforced PK table (old O(N*M) took >10s in debug)
    let t0 = Instant::now();
    eng.exec(
        "INSERT INTO perf.t_pk (id, v) \
         SELECT x, CONCAT('new-', CAST(x AS STRING)) FROM UNNEST(GENERATE_ARRAY(4000, 5999)) AS x",
    )
    .unwrap();
    assert!(
        t0.elapsed().as_secs() < 5,
        "PK INSERT regression: took {:?}",
        t0.elapsed()
    );

    // Single-row UPDATE on 6,000-row enforced PK table (old O(N^2) verify_pk_uniqueness took >15s in debug)
    let t1 = Instant::now();
    eng.exec("UPDATE perf.t_pk SET v = 'updated' WHERE id = 1")
        .unwrap();
    assert!(
        t1.elapsed().as_secs() < 5,
        "PK UPDATE verify_pk_uniqueness regression: took {:?}",
        t1.elapsed()
    );

    let cnt = eng.query("SELECT COUNT(*) FROM perf.t_pk").unwrap();
    assert_eq!(cnt.rows[0][0], BqValue::Int64(6_000));
    let upd = eng.query("SELECT v FROM perf.t_pk WHERE id = 1").unwrap();
    assert_eq!(upd.rows[0][0], BqValue::String("updated".to_owned()));
}

#[test]
fn pk_dml_modes_and_returning_correctness() {
    let mut eng = Engine::new();
    let _ = eng
        .catalog_mut()
        .create_dataset("local", DatasetMeta::new("perf", "US"), true);
    eng.exec("CREATE TABLE perf.t_pk_modes (k1 INT64, k2 STRING, v INT64, PRIMARY KEY (k1, k2))")
        .unwrap();

    // INSERT + THEN RETURN WITH ACTION on PK table
    let r1 = eng
        .exec(
            "INSERT INTO perf.t_pk_modes VALUES (1, 'a', 10), (2, 'b', 20) \
             THEN RETURN WITH ACTION AS act k1, v",
        )
        .unwrap();
    assert_eq!(r1.rows.len(), 2);

    // Duplicate PK rejected on default INSERT (both against existing and within same batch)
    assert!(eng
        .exec("INSERT INTO perf.t_pk_modes VALUES (1, 'a', 99)")
        .is_err());
    assert!(eng
        .exec("INSERT INTO perf.t_pk_modes VALUES (9, 'z', 1), (9, 'z', 2)")
        .is_err());

    // INSERT IGNORE skips existing, inserts new
    eng.exec("INSERT IGNORE INTO perf.t_pk_modes VALUES (1, 'a', 99), (3, 'c', 30)")
        .unwrap();
    let q_ign = eng
        .query("SELECT v FROM perf.t_pk_modes WHERE k1 = 1 AND k2 = 'a'")
        .unwrap();
    assert_eq!(q_ign.rows[0][0], BqValue::Int64(10));

    // INSERT REPLACE overwrites existing and returns action
    let r_rep = eng
        .exec(
            "INSERT REPLACE INTO perf.t_pk_modes VALUES (2, 'b', 200) \
             THEN RETURN WITH ACTION AS act k1, v",
        )
        .unwrap();
    assert_eq!(r_rep.rows.len(), 1);
    assert_eq!(r_rep.rows[0][1], BqValue::Int64(200));

    // INSERT UPDATE updates only targeted columns
    eng.exec("INSERT UPDATE INTO perf.t_pk_modes (k1, k2, v) VALUES (3, 'c', 300)")
        .unwrap();
    let q_upd = eng
        .query("SELECT v FROM perf.t_pk_modes WHERE k1 = 3 AND k2 = 'c'")
        .unwrap();
    assert_eq!(q_upd.rows[0][0], BqValue::Int64(300));

    // UPDATE creating duplicate PK is rejected
    assert!(eng
        .exec("UPDATE perf.t_pk_modes SET k1 = 1, k2 = 'a' WHERE k1 = 2")
        .is_err());

    // Non-PK table INSERT with and without THEN RETURN
    eng.exec("CREATE TABLE perf.t_nopk (id INT64, s STRING)")
        .unwrap();
    eng.exec("INSERT INTO perf.t_nopk VALUES (1, 'x'), (2, 'y')")
        .unwrap();
    let r_nopk = eng
        .exec("INSERT INTO perf.t_nopk VALUES (3, 'z') THEN RETURN id, s")
        .unwrap();
    assert_eq!(r_nopk.rows.len(), 1);
    assert_eq!(r_nopk.rows[0][0], BqValue::Int64(3));
}

#[test]
fn non_quadratic_pivot_guard() {
    let mut eng = Engine::new();
    let _ = eng
        .catalog_mut()
        .create_dataset("local", DatasetMeta::new("perf", "US"), true);
    eng.exec("CREATE TABLE perf.t_piv (grp INT64, q STRING, v INT64)")
        .unwrap();

    let tref = TableRef::new("local", "perf", "t_piv");
    let groups = 3_000_i64;
    let quarters = ["Q1", "Q2", "Q3", "Q4"];
    let mut rows = Vec::with_capacity(usize::try_from(groups).unwrap() * 4);
    for g in 0..groups {
        for (qi, q) in quarters.iter().enumerate() {
            rows.push(vec![
                BqValue::Int64(g),
                BqValue::String((*q).to_owned()),
                BqValue::Int64(g + i64::try_from(qi).unwrap() + 1),
            ]);
        }
    }
    eng.insert_rows(&tref, rows).unwrap();

    // 12,000 rows into 3,000 pivot groups (old O(N*G) + per-row schema allocs took >10s in debug)
    let t0 = Instant::now();
    let qr = eng
        .query("SELECT * FROM perf.t_piv PIVOT(SUM(v) FOR q IN ('Q1', 'Q2', 'Q3', 'Q4'))")
        .unwrap();
    assert!(
        t0.elapsed().as_secs() < 5,
        "PIVOT bucketing/schema regression: took {:?}",
        t0.elapsed()
    );
    assert_eq!(qr.rows.len(), 3_000);
    assert_eq!(qr.rows[0][0], BqValue::Int64(0));
    assert_eq!(qr.rows[0][1], BqValue::Int64(1));
    assert_eq!(qr.rows[0][4], BqValue::Int64(4));
}

#[test]
fn pivot_edge_cases_and_shared_schema_correctness() {
    let eng = Engine::new();
    // NULL group keys, missing pivot buckets (COUNT=0, SUM=NULL), multiple aggregates,
    // and non-trivial expression args (exercises pre_eval_pivot_agg_args shared schema).
    let qr = eng
        .query(
            "WITH data AS ( \
               SELECT CAST(NULL AS STRING) AS grp, 'Q1' AS q, 10 AS v \
               UNION ALL SELECT NULL, 'Q1', 5 \
               UNION ALL SELECT 'a', 'Q2', 7 \
             ) \
             SELECT * FROM data \
             PIVOT(SUM(v * 2) AS dbl, COUNT(v) AS cnt FOR q IN ('Q1', 'Q2')) \
             ORDER BY grp NULLS FIRST",
        )
        .unwrap();
    assert_eq!(qr.rows.len(), 2);
    // NULL group: Q1 has 10+5 -> dbl=30, cnt=2; Q2 is empty -> dbl=NULL, cnt=0
    assert_eq!(qr.rows[0][0], BqValue::Null);
    assert_eq!(qr.rows[0][1], BqValue::Int64(30));
    assert_eq!(qr.rows[0][2], BqValue::Int64(2));
    assert_eq!(qr.rows[0][3], BqValue::Null);
    assert_eq!(qr.rows[0][4], BqValue::Int64(0));
    // 'a' group: Q1 empty -> dbl=NULL, cnt=0; Q2 has 7 -> dbl=14, cnt=1
    assert_eq!(qr.rows[1][0], BqValue::String("a".to_owned()));
    assert_eq!(qr.rows[1][1], BqValue::Null);
    assert_eq!(qr.rows[1][2], BqValue::Int64(0));
    assert_eq!(qr.rows[1][3], BqValue::Int64(14));
    assert_eq!(qr.rows[1][4], BqValue::Int64(1));
}
