//! Regression tests for GitHub issue #97:
//! Uncorrelated subqueries (and decorrelatable correlated `EXISTS`) inside nested-loop join
//! conditions (`RowRef::Joined`) and comma-join `WHERE` clauses must hit the subquery cache
//! instead of re-executing on every `(left, right)` row pair.

use std::sync::Arc;

use bq_lite_core::executor::QueryProgress;
use bq_lite_core::{BqValue, Engine};

fn setup_engine() -> Result<Engine, Box<dyn std::error::Error>> {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds")?;
    eng.exec("CREATE TABLE ds.s AS SELECT v FROM UNNEST(GENERATE_ARRAY(1, 500)) AS v")?;
    eng.exec("CREATE TABLE ds.a AS SELECT id, id AS x FROM UNNEST(GENERATE_ARRAY(1, 80)) AS id")?;
    eng.exec("CREATE TABLE ds.b AS SELECT id FROM UNNEST(GENERATE_ARRAY(1, 80)) AS id")?;
    Ok(eng)
}

fn run_with_rows_scanned(
    eng: &mut Engine,
    sql: &str,
) -> Result<(i64, u64), Box<dyn std::error::Error>> {
    let progress = Arc::new(QueryProgress::from_sql(sql, 0).ok_or("missing query progress")?);
    eng.set_query_progress(Some(Arc::clone(&progress)));
    let qr = eng.exec(sql)?;
    eng.set_query_progress(None);
    let (stages, _) = progress.snapshot(1);
    let records_read = stages.first().map_or(0, |s| s.records_read);
    let cell = qr
        .rows
        .first()
        .and_then(|r| r.first())
        .ok_or("missing result cell")?;
    let BqValue::Int64(count) = *cell else {
        return Err(format!("expected INT64 count, got {cell:?}").into());
    };
    Ok((count, records_read))
}

#[test]
fn uncorrelated_subqueries_in_join_on_and_comma_where_execute_once(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut eng = setup_engine()?;

    // 80 x 80 = 6,400 pairs, ds.s = 500 rows.
    // Without caching, each query scans ds.s 6,400 times (> 3,200,000 rows).
    // With caching, ds.s is scanned once, so total records_read stays well below 20,000.
    let cases = [
        (
            "IN subquery in JOIN ON",
            "SELECT COUNT(*) FROM ds.a JOIN ds.b ON a.id < b.id AND a.x IN (SELECT v FROM ds.s)",
            3160_i64,
        ),
        (
            "Scalar subquery in comma-join WHERE",
            "SELECT COUNT(*) FROM ds.a, ds.b WHERE a.id < b.id + (SELECT MIN(v) FROM ds.s)",
            3240_i64,
        ),
        (
            "EXISTS subquery in JOIN ON",
            "SELECT COUNT(*) FROM ds.a JOIN ds.b ON a.id < b.id AND EXISTS (SELECT 1 FROM ds.s WHERE v = 1)",
            3160_i64,
        ),
        (
            "ARRAY subquery in JOIN ON",
            "SELECT COUNT(*) FROM ds.a JOIN ds.b ON a.id < b.id AND a.x IN UNNEST(ARRAY(SELECT v FROM ds.s WHERE v <= 40))",
            2380_i64,
        ),
        (
            "Correlated EXISTS in JOIN ON",
            "SELECT COUNT(*) FROM ds.a JOIN ds.b ON a.id < b.id AND EXISTS (SELECT 1 FROM ds.s WHERE s.v = a.x AND s.v <= 40)",
            2380_i64,
        ),
    ];

    for (label, sql, expected_count) in cases {
        let (count, records_read) = run_with_rows_scanned(&mut eng, sql)?;
        assert_eq!(count, expected_count, "wrong result for {label}");
        assert!(
            records_read < 20_000,
            "{label}: subquery appears to have re-executed per join pair (records_read={records_read})"
        );
    }
    Ok(())
}

#[test]
fn join_subquery_cache_handles_empty_null_and_impure_edge_cases(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut eng = setup_engine()?;
    eng.exec("CREATE TABLE ds.empty_s (v INT64)")?;
    eng.exec("CREATE TABLE ds.null_s AS SELECT CAST(NULL AS INT64) AS v")?;

    let (c_empty, _) = run_with_rows_scanned(
        &mut eng,
        "SELECT COUNT(*) FROM ds.a JOIN ds.b ON a.id < b.id AND a.x IN (SELECT v FROM ds.empty_s)",
    )?;
    assert_eq!(c_empty, 0);

    let (c_not_in_null, _) = run_with_rows_scanned(
        &mut eng,
        "SELECT COUNT(*) FROM ds.a JOIN ds.b ON a.id < b.id AND a.x NOT IN (SELECT v FROM ds.null_s)",
    )?;
    assert_eq!(c_not_in_null, 0);

    let (c_exists_empty, _) = run_with_rows_scanned(
        &mut eng,
        "SELECT COUNT(*) FROM ds.a JOIN ds.b ON a.id < b.id AND EXISTS (SELECT 1 FROM ds.empty_s)",
    )?;
    assert_eq!(c_exists_empty, 0);

    // Impure subquery (RAND()) must NOT be falsely cached as a single constant across all pairs.
    let (distinct_r, _) = run_with_rows_scanned(
        &mut eng,
        "SELECT COUNT(DISTINCT r) FROM (
           SELECT (SELECT RAND()) AS r
           FROM UNNEST(GENERATE_ARRAY(1, 10)) AS a
           JOIN UNNEST(GENERATE_ARRAY(1, 10)) AS b ON a < b
         )",
    )?;
    assert!(
        distinct_r > 1,
        "impure RAND() scalar subquery must not be cached across rows (distinct={distinct_r})"
    );
    Ok(())
}
