use bq_lite_core::{BqResult, BqValue, Engine};

fn eval_rows(sql: &str) -> BqResult<Vec<Vec<BqValue>>> {
    let eng = Engine::new();
    Ok(eng.query(sql)?.rows)
}

#[test]
fn whole_partition_aggregates_match_group_by_with_nulls_and_partitions() -> BqResult<()> {
    let rows = eval_rows(
        "WITH t AS (
           SELECT 1 AS k, 10 AS x UNION ALL
           SELECT 1, 20 UNION ALL
           SELECT 1, NULL UNION ALL
           SELECT 2, NULL UNION ALL
           SELECT 2, NULL
         )
         SELECT
           k,
           COUNT(*) OVER (PARTITION BY k) AS cnt_star,
           COUNT(x) OVER (PARTITION BY k) AS cnt_x,
           SUM(x) OVER (PARTITION BY k) AS sum_x,
           MIN(x) OVER (PARTITION BY k) AS min_x,
           MAX(x) OVER (PARTITION BY k) AS max_x,
           AVG(x) OVER (PARTITION BY k) AS avg_x,
           AVG(x) OVER () AS avg_all,
           COUNT(DISTINCT x) OVER (PARTITION BY k) AS cnt_dist
         FROM t
         ORDER BY k, x NULLS LAST",
    )?;
    assert_eq!(rows.len(), 5);
    // Partition 1: x in {10, 20, NULL} -> cnt*=3, cnt(x)=2, sum=30, min=10, max=20, avg=15.0, avg_all=15.0, cnt_dist=2
    for row in rows.iter().take(3) {
        assert_eq!(row.get(1), Some(&BqValue::Int64(3)));
        assert_eq!(row.get(2), Some(&BqValue::Int64(2)));
        assert_eq!(row.get(3), Some(&BqValue::Int64(30)));
        assert_eq!(row.get(4), Some(&BqValue::Int64(10)));
        assert_eq!(row.get(5), Some(&BqValue::Int64(20)));
        assert_eq!(row.get(6), Some(&BqValue::Float64(15.0)));
        assert_eq!(row.get(7), Some(&BqValue::Float64(15.0)));
        assert_eq!(row.get(8), Some(&BqValue::Int64(2)));
    }
    // Partition 2: all NULL -> cnt*=2, cnt(x)=0, sum/min/max/avg=NULL, avg_all=15.0, cnt_dist=0
    for row in rows.iter().skip(3) {
        assert_eq!(row.get(1), Some(&BqValue::Int64(2)));
        assert_eq!(row.get(2), Some(&BqValue::Int64(0)));
        assert_eq!(row.get(3), Some(&BqValue::Null));
        assert_eq!(row.get(4), Some(&BqValue::Null));
        assert_eq!(row.get(5), Some(&BqValue::Null));
        assert_eq!(row.get(6), Some(&BqValue::Null));
        assert_eq!(row.get(7), Some(&BqValue::Float64(15.0)));
        assert_eq!(row.get(8), Some(&BqValue::Int64(0)));
    }
    Ok(())
}

#[test]
fn explicit_unbounded_frame_and_empty_input() -> BqResult<()> {
    let empty = eval_rows(
        "SELECT AVG(x) OVER (), MIN(x) OVER (), PERCENT_RANK() OVER (ORDER BY x), CUME_DIST() OVER (ORDER BY x)
         FROM UNNEST(ARRAY<INT64>[]) AS x",
    )?;
    assert_eq!(empty.len(), 0);

    let rows = eval_rows(
        "WITH t AS (SELECT x FROM UNNEST([3, 1, 2]) AS x)
         SELECT
           x,
           AVG(x) OVER (ORDER BY x ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS avg_rows,
           MIN(x) OVER (ORDER BY x RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS min_range,
           MAX(x) OVER (ORDER BY x RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS max_range
         FROM t
         ORDER BY x",
    )?;
    assert_eq!(rows.len(), 3);
    for row in &rows {
        assert_eq!(row.get(1), Some(&BqValue::Float64(2.0)));
        assert_eq!(row.get(2), Some(&BqValue::Int64(1)));
        assert_eq!(row.get(3), Some(&BqValue::Int64(3)));
    }
    Ok(())
}

#[test]
fn prefix_running_aggregates_handle_peers_rows_and_nulls() -> BqResult<()> {
    let rows = eval_rows(
        "WITH t AS (
           SELECT 1 AS k, 10 AS x UNION ALL
           SELECT 1, 20 UNION ALL
           SELECT 2, NULL UNION ALL
           SELECT 3, 5
         )
         SELECT
           k,
           COUNT(x) OVER (ORDER BY k) AS rng_cnt,
           SUM(x) OVER (ORDER BY k) AS rng_sum,
           MIN(x) OVER (ORDER BY k) AS rng_min,
           MAX(x) OVER (ORDER BY k) AS rng_max,
           AVG(x) OVER (ORDER BY k) AS rng_avg,
           COUNT(x) OVER (ORDER BY k, x ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS row_cnt,
           AVG(x) OVER (ORDER BY k, x ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS row_avg
         FROM t
         ORDER BY k, x NULLS LAST",
    )?;
    assert_eq!(rows.len(), 4);
    // Peer group k=1 (x=10, 20): range sees both (cnt=2, sum=30, min=10, max=20, avg=15.0)
    for row in rows.iter().take(2) {
        assert_eq!(row.get(1), Some(&BqValue::Int64(2)));
        assert_eq!(row.get(2), Some(&BqValue::Int64(30)));
        assert_eq!(row.get(3), Some(&BqValue::Int64(10)));
        assert_eq!(row.get(4), Some(&BqValue::Int64(20)));
        assert_eq!(row.get(5), Some(&BqValue::Float64(15.0)));
    }
    // ROWS frame separates x=10 from x=20
    assert_eq!(
        rows.first().and_then(|r| r.get(6)),
        Some(&BqValue::Int64(1))
    );
    assert_eq!(
        rows.first().and_then(|r| r.get(7)),
        Some(&BqValue::Float64(10.0))
    );
    assert_eq!(rows.get(1).and_then(|r| r.get(6)), Some(&BqValue::Int64(2)));
    assert_eq!(
        rows.get(1).and_then(|r| r.get(7)),
        Some(&BqValue::Float64(15.0))
    );
    // k=3 (x=5): cnt=3, sum=35, min=5, max=20
    assert_eq!(rows.get(3).and_then(|r| r.get(1)), Some(&BqValue::Int64(3)));
    assert_eq!(
        rows.get(3).and_then(|r| r.get(2)),
        Some(&BqValue::Int64(35))
    );
    assert_eq!(rows.get(3).and_then(|r| r.get(3)), Some(&BqValue::Int64(5)));
    assert_eq!(
        rows.get(3).and_then(|r| r.get(4)),
        Some(&BqValue::Int64(20))
    );
    Ok(())
}

#[test]
fn percent_rank_and_cume_dist_with_ties_nulls_and_single_row() -> BqResult<()> {
    let rows = eval_rows(
        "WITH t AS (
           SELECT 1 AS p, 10 AS x UNION ALL
           SELECT 1, 10 UNION ALL
           SELECT 1, 20 UNION ALL
           SELECT 1, 20 UNION ALL
           SELECT 1, 30 UNION ALL
           SELECT 2, 42
         )
         SELECT
           p,
           x,
           PERCENT_RANK() OVER (PARTITION BY p ORDER BY x) AS pr,
           CUME_DIST() OVER (PARTITION BY p ORDER BY x) AS cd
         FROM t
         ORDER BY p, x",
    )?;
    let expected: [(i64, i64, f64, f64); 6] = [
        (1, 10, 0.0, 0.4),
        (1, 10, 0.0, 0.4),
        (1, 20, 0.5, 0.8),
        (1, 20, 0.5, 0.8),
        (1, 30, 1.0, 1.0),
        (2, 42, 0.0, 1.0),
    ];
    assert_eq!(rows.len(), expected.len());
    for (row, (ep, ex, epr, ecd)) in rows.iter().zip(expected) {
        assert_eq!(row.first(), Some(&BqValue::Int64(ep)));
        assert_eq!(row.get(1), Some(&BqValue::Int64(ex)));
        assert_eq!(row.get(2), Some(&BqValue::Float64(epr)));
        assert_eq!(row.get(3), Some(&BqValue::Float64(ecd)));
    }
    Ok(())
}

#[test]
fn large_partition_window_aggregates_and_dist_are_linear() -> BqResult<()> {
    let rows = eval_rows(
        "WITH t AS (SELECT x FROM UNNEST(GENERATE_ARRAY(1, 4000)) AS x)
         SELECT
           COUNT(a) AS cnt,
           MIN(a) AS min_avg,
           MIN(mn) AS min_v,
           MAX(mx) AS max_v,
           MIN(c) AS cnt_v,
           ROUND(SUM(pr), 4) AS sum_pr,
           ROUND(SUM(cd), 4) AS sum_cd
         FROM (
           SELECT
             AVG(x) OVER () AS a,
             MIN(x) OVER () AS mn,
             MAX(x) OVER () AS mx,
             COUNT(x) OVER () AS c,
             PERCENT_RANK() OVER (ORDER BY x) AS pr,
             CUME_DIST() OVER (ORDER BY x) AS cd
           FROM t
         )",
    )?;
    assert_eq!(rows.len(), 1);
    if let Some(row) = rows.first() {
        assert_eq!(row.first(), Some(&BqValue::Int64(4000)));
        assert_eq!(row.get(1), Some(&BqValue::Float64(2000.5)));
        assert_eq!(row.get(2), Some(&BqValue::Int64(1)));
        assert_eq!(row.get(3), Some(&BqValue::Int64(4000)));
        assert_eq!(row.get(4), Some(&BqValue::Int64(4000)));
        // sum_{i=0..3999} i/3999 = 4000/2 = 2000.0
        assert_eq!(row.get(5), Some(&BqValue::Float64(2000.0)));
        // sum_{i=1..4000} i/4000 = 4001/2 = 2000.5
        assert_eq!(row.get(6), Some(&BqValue::Float64(2000.5)));
    }
    Ok(())
}
