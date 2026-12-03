use std::time::{Duration, Instant};

use bq_lite_core::{BqError, BqResult, BqValue, Engine};

fn scalar_i64(eng: &mut Engine, sql: &str) -> BqResult<i64> {
    let res = eng.exec(sql)?;
    match res.rows.first().and_then(|r| r.first()) {
        Some(BqValue::Int64(n)) => Ok(*n),
        other => Err(BqError::internal(format!(
            "expected Int64 for `{sql}`, got {other:?}"
        ))),
    }
}

#[test]
fn issue_42_exact_repro_table_and_view_perf_and_parity() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").unwrap();
    eng.exec(
        "CREATE TABLE ds.parents AS
         SELECT CAST(n AS STRING) AS id, MOD(n, 10) != 0 AS ok
         FROM UNNEST(GENERATE_ARRAY(1, 7000)) AS n",
    )
    .unwrap();
    eng.exec(
        "CREATE VIEW ds.parents_view AS
         SELECT id, ok FROM ds.parents WHERE id IS NOT NULL",
    )
    .unwrap();
    eng.exec(
        "CREATE TABLE ds.children AS
         SELECT n AS child_id, CAST(MOD(n, 7000) + 1 AS STRING) AS parent_id
         FROM UNNEST(GENERATE_ARRAY(1, 20000)) AS n",
    )
    .unwrap();

    let expected = scalar_i64(
        &mut eng,
        "SELECT COUNT(*) FROM ds.children c
         WHERE c.parent_id IN (SELECT p.id FROM ds.parents_view p WHERE p.ok IS TRUE)",
    )
    .unwrap();
    assert_eq!(expected, 18_000);

    let t_tbl = Instant::now();
    let exists_tbl = scalar_i64(
        &mut eng,
        "SELECT COUNT(*) FROM ds.children c
         WHERE EXISTS (SELECT 1 FROM ds.parents p WHERE p.id = c.parent_id AND p.ok IS TRUE)",
    )
    .unwrap();
    assert_eq!(exists_tbl, expected);
    assert!(
        t_tbl.elapsed() < Duration::from_secs(5),
        "correlated EXISTS on table took too long: {:?}",
        t_tbl.elapsed()
    );

    let t_view = Instant::now();
    let exists_view = scalar_i64(
        &mut eng,
        "SELECT COUNT(*) FROM ds.children c
         WHERE EXISTS (SELECT 1 FROM ds.parents_view p WHERE p.id = c.parent_id AND p.ok IS TRUE)",
    )
    .unwrap();
    assert_eq!(exists_view, expected);
    assert!(
        t_view.elapsed() < Duration::from_secs(5),
        "correlated EXISTS on view took too long: {:?}",
        t_view.elapsed()
    );

    let not_exists_view = scalar_i64(
        &mut eng,
        "SELECT COUNT(*) FROM ds.children c
         WHERE NOT EXISTS (SELECT 1 FROM ds.parents_view p WHERE p.id = c.parent_id AND p.ok IS TRUE)",
    )
    .unwrap();
    assert_eq!(not_exists_view, 2_000);

    let exists_limit_1 = scalar_i64(
        &mut eng,
        "SELECT COUNT(*) FROM ds.children c
         WHERE EXISTS (SELECT 1 FROM ds.parents_view p WHERE p.id = c.parent_id AND p.ok IS TRUE LIMIT 1)",
    )
    .unwrap();
    assert_eq!(exists_limit_1, expected);
}

#[test]
fn issue_42_multi_key_residual_outer_filter_and_expressions() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").unwrap();
    eng.exec(
        "CREATE TABLE ds.p AS
         SELECT a, b, a * 10 + b AS score
         FROM UNNEST(GENERATE_ARRAY(1, 50)) AS a
         CROSS JOIN UNNEST(GENERATE_ARRAY(1, 10)) AS b",
    )
    .unwrap();
    eng.exec(
        "CREATE TABLE ds.c AS
         SELECT n AS id, MOD(n, 60) AS a, MOD(n, 10) + 1 AS b,
                MOD(n, 2) = 0 AS active, MOD(n, 60) * 10 + 5 AS threshold
         FROM UNNEST(GENERATE_ARRAY(1, 300)) AS n",
    )
    .unwrap();

    let multi = scalar_i64(
        &mut eng,
        "SELECT COUNT(*) FROM ds.c c
         WHERE EXISTS (SELECT 1 FROM ds.p p WHERE p.a = c.a AND p.b = c.b)",
    )
    .unwrap();
    let multi_ref = scalar_i64(
        &mut eng,
        "SELECT COUNT(*) FROM ds.c c
         WHERE (c.a, c.b) IN (SELECT AS STRUCT p.a, p.b FROM ds.p p)",
    )
    .unwrap();
    assert_eq!(multi, multi_ref);

    let residual = scalar_i64(
        &mut eng,
        "SELECT COUNT(*) FROM ds.c c
         WHERE EXISTS (SELECT 1 FROM ds.p p WHERE p.a = c.a AND p.score > c.threshold)",
    )
    .unwrap();
    let residual_ref = scalar_i64(
        &mut eng,
        "SELECT COUNT(DISTINCT c.id) FROM ds.c c
         JOIN ds.p p ON p.a = c.a AND p.score > c.threshold",
    )
    .unwrap();
    assert_eq!(residual, residual_ref);

    let with_outer = scalar_i64(
        &mut eng,
        "SELECT COUNTIF(EXISTS (
             WITH p_hi AS (SELECT a, b FROM ds.p WHERE score >= 100)
             SELECT 1 FROM p_hi p WHERE p.a = c.a AND p.b = c.b AND c.active IS TRUE
         )) FROM ds.c c",
    )
    .unwrap();
    let with_outer_ref = scalar_i64(
        &mut eng,
        "SELECT COUNT(*) FROM ds.c c
         WHERE c.active IS TRUE
           AND (c.a, c.b) IN (SELECT AS STRUCT a, b FROM ds.p WHERE score >= 100)",
    )
    .unwrap();
    assert_eq!(with_outer, with_outer_ref);
}

fn seed_edge_case_tables() -> BqResult<Engine> {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds")?;
    eng.exec("CREATE TABLE ds.p (id INT64, f FLOAT64, s STRING)")?;
    eng.exec(
        "INSERT INTO ds.p VALUES
         (1, 1.0, 'a'),
         (2, CAST('NaN' AS FLOAT64), 'b'),
         (NULL, NULL, NULL)",
    )?;
    eng.exec("CREATE TABLE ds.c (id INT64, f FLOAT64, s STRING)")?;
    eng.exec(
        "INSERT INTO ds.c VALUES
         (1, 1.0, 'a'),
         (2, CAST('NaN' AS FLOAT64), 'z'),
         (99, 2.0, 'a'),
         (NULL, NULL, NULL)",
    )?;
    Ok(eng)
}

#[test]
fn issue_42_shadowing_nulls_nan_and_cross_type_parity() {
    let mut eng = seed_edge_case_tables().unwrap();

    // Inner-shadows-outer: unqualified `id = id` binds to inner `p.id = p.id` (true for all rows).
    assert_eq!(
        scalar_i64(
            &mut eng,
            "SELECT COUNT(*) FROM ds.c WHERE EXISTS (SELECT 1 FROM ds.p WHERE id = id)",
        )
        .unwrap(),
        4
    );
    // NULLs never match equality; only id=1 and id=2 match in ds.p.
    assert_eq!(
        scalar_i64(
            &mut eng,
            "SELECT COUNT(*) FROM ds.c c WHERE EXISTS (SELECT 1 FROM ds.p p WHERE p.id = c.id)",
        )
        .unwrap(),
        2
    );
    assert_eq!(
        scalar_i64(
            &mut eng,
            "SELECT COUNT(*) FROM ds.c c WHERE NOT EXISTS (SELECT 1 FROM ds.p p WHERE p.id = c.id)",
        )
        .unwrap(),
        2
    );
    // NaN != NaN: only f = 1.0 matches.
    assert_eq!(
        scalar_i64(
            &mut eng,
            "SELECT COUNT(*) FROM ds.c c WHERE EXISTS (SELECT 1 FROM ds.p p WHERE p.f = c.f)",
        )
        .unwrap(),
        1
    );
    // Cross-type numeric equality (INT64 = FLOAT64): c.f=1.0 and c.f=2.0 match p.id=1,2.
    assert_eq!(
        scalar_i64(
            &mut eng,
            "SELECT COUNT(*) FROM ds.c c WHERE EXISTS (SELECT 1 FROM ds.p p WHERE p.id = c.f)",
        )
        .unwrap(),
        2
    );
}

#[test]
fn issue_42_aggregates_limit_zero_struct_and_type_errors() {
    let mut eng = seed_edge_case_tables().unwrap();

    // Incompatible type equality (STRING = INT64) must still return a type error.
    assert!(eng
        .exec("SELECT COUNT(*) FROM ds.c c WHERE EXISTS (SELECT 1 FROM ds.p p WHERE p.s = c.id)")
        .is_err());

    // Aggregate inside EXISTS always produces 1 row -> TRUE even for non-matching outer rows.
    assert_eq!(
        scalar_i64(
            &mut eng,
            "SELECT COUNT(*) FROM ds.c c
             WHERE EXISTS (SELECT COUNT(*) FROM ds.p p WHERE p.id = c.id)",
        )
        .unwrap(),
        4
    );

    // LIMIT 0 inside EXISTS must return FALSE for every row.
    assert_eq!(
        scalar_i64(
            &mut eng,
            "SELECT COUNT(*) FROM ds.c c
             WHERE EXISTS (SELECT 1 FROM ds.p p WHERE p.id = c.id LIMIT 0)",
        )
        .unwrap(),
        0
    );

    // Struct equality falls back safely and still returns exact matches.
    assert_eq!(
        scalar_i64(
            &mut eng,
            "SELECT COUNT(*) FROM ds.c c
             WHERE EXISTS (
                 SELECT 1 FROM ds.p p
                 WHERE STRUCT(p.id, p.s) = STRUCT(c.id, c.s)
             )",
        )
        .unwrap(),
        1
    );
}
