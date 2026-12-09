use bq_lite_core::{BqValue, Engine};

fn exec_rows(
    engine: &mut Engine,
    sql: &str,
) -> Result<Vec<Vec<BqValue>>, Box<dyn std::error::Error>> {
    let qr = engine.exec(sql)?;
    Ok(qr.rows)
}

#[test]
fn streaming_groupby_alias_ordinal_all_and_order_by() -> Result<(), Box<dyn std::error::Error>> {
    let mut engine = Engine::new();
    engine.exec("CREATE SCHEMA ds")?;
    engine.exec(
        "CREATE TABLE ds.a AS
         SELECT id, MOD(id, 4) AS k FROM UNNEST([1, 2, 3, 4, 5, 6, 7, 8]) AS id
         UNION ALL SELECT 9, NULL",
    )?;
    engine.exec(
        "CREATE TABLE ds.b AS
         SELECT 0 AS k, 10 AS v
         UNION ALL SELECT 1, 20
         UNION ALL SELECT 1, 30
         UNION ALL SELECT NULL, 99",
    )?;

    // Alias + ORDER BY DESC NULLS LAST
    let alias_rows = exec_rows(
        &mut engine,
        "SELECT MOD(a.k, 3) AS bucket, COUNT(*) AS cnt, COUNT(b.v) AS matched, SUM(COALESCE(b.v, 0)) AS total
         FROM ds.a LEFT JOIN ds.b ON a.k = b.k
         GROUP BY bucket
         ORDER BY bucket DESC NULLS LAST",
    )?;
    assert_eq!(
        alias_rows,
        vec![
            vec![
                BqValue::Int64(2),
                BqValue::Int64(2),
                BqValue::Int64(0),
                BqValue::Int64(0)
            ],
            vec![
                BqValue::Int64(1),
                BqValue::Int64(4),
                BqValue::Int64(4),
                BqValue::Int64(100)
            ],
            vec![
                BqValue::Int64(0),
                BqValue::Int64(4),
                BqValue::Int64(2),
                BqValue::Int64(20)
            ],
            vec![
                BqValue::Null,
                BqValue::Int64(1),
                BqValue::Int64(0),
                BqValue::Int64(0)
            ],
        ]
    );

    // Ordinal GROUP BY 1 ORDER BY 1 DESC NULLS LAST must produce identical rows
    let ordinal_rows = exec_rows(
        &mut engine,
        "SELECT MOD(a.k, 3) AS bucket, COUNT(*) AS cnt, COUNT(b.v) AS matched, SUM(COALESCE(b.v, 0)) AS total
         FROM ds.a LEFT JOIN ds.b ON a.k = b.k
         GROUP BY 1
         ORDER BY 1 DESC NULLS LAST",
    )?;
    assert_eq!(ordinal_rows, alias_rows);

    // GROUP BY ALL ORDER BY bucket DESC NULLS LAST must produce identical rows
    let all_rows = exec_rows(
        &mut engine,
        "SELECT MOD(a.k, 3) AS bucket, COUNT(*) AS cnt, COUNT(b.v) AS matched, SUM(COALESCE(b.v, 0)) AS total
         FROM ds.a LEFT JOIN ds.b ON a.k = b.k
         GROUP BY ALL
         ORDER BY bucket DESC NULLS LAST",
    )?;
    assert_eq!(all_rows, alias_rows);

    // Empty table produces 0 rows
    engine.exec("CREATE TABLE ds.empty_a (id INT64, k INT64)")?;
    let empty_rows = exec_rows(
        &mut engine,
        "SELECT MOD(a.k, 3) AS bucket, COUNT(*) AS cnt
         FROM ds.empty_a AS a LEFT JOIN ds.b ON a.k = b.k
         GROUP BY bucket
         ORDER BY bucket",
    )?;
    assert_eq!(empty_rows, Vec::<Vec<BqValue>>::new());

    Ok(())
}

#[test]
fn streaming_groupby_alias_shadowing_and_fallback_order_by(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut engine = Engine::new();
    engine.exec("CREATE SCHEMA ds")?;
    engine.exec(
        "CREATE TABLE ds.t AS
         SELECT 1 AS a, 10 AS b
         UNION ALL SELECT 1, 20
         UNION ALL SELECT 2, 10",
    )?;

    // Explicit SELECT alias `b` shadows FROM column `b` in GROUP BY
    let rows = exec_rows(
        &mut engine,
        "SELECT a + 100 AS b, COUNT(*) AS cnt FROM ds.t GROUP BY b ORDER BY b",
    )?;
    assert_eq!(
        rows,
        vec![
            vec![BqValue::Int64(101), BqValue::Int64(2)],
            vec![BqValue::Int64(102), BqValue::Int64(1)],
        ]
    );

    // ORDER BY an aggregate not directly in SELECT falls back cleanly
    let fb_rows = exec_rows(
        &mut engine,
        "SELECT a, COUNT(*) AS cnt FROM ds.t GROUP BY a ORDER BY SUM(b) DESC",
    )?;
    assert_eq!(
        fb_rows,
        vec![
            vec![BqValue::Int64(1), BqValue::Int64(2)],
            vec![BqValue::Int64(2), BqValue::Int64(1)],
        ]
    );

    Ok(())
}

#[test]
fn streaming_single_step_join_using_nan_null_and_limit() -> Result<(), Box<dyn std::error::Error>> {
    let mut engine = Engine::new();
    engine.exec("CREATE SCHEMA ds")?;
    engine.exec(
        "CREATE TABLE ds.l AS
         SELECT 1 AS k, 'a' AS lv
         UNION ALL SELECT 2, 'b'
         UNION ALL SELECT NULL, 'n'",
    )?;
    engine.exec(
        "CREATE TABLE ds.r AS
         SELECT 1 AS k, 100 AS rv
         UNION ALL SELECT 1, 200
         UNION ALL SELECT NULL, 999",
    )?;

    // LEFT JOIN USING with duplicate matches, unmatched left, and NULL key
    let using_rows = exec_rows(
        &mut engine,
        "SELECT k, COUNT(*) AS cnt, SUM(COALESCE(rv, 0)) AS total
         FROM ds.l LEFT JOIN ds.r USING (k)
         GROUP BY k
         ORDER BY k NULLS LAST",
    )?;
    assert_eq!(
        using_rows,
        vec![
            vec![BqValue::Int64(1), BqValue::Int64(2), BqValue::Int64(300)],
            vec![BqValue::Int64(2), BqValue::Int64(1), BqValue::Int64(0)],
            vec![BqValue::Null, BqValue::Int64(1), BqValue::Int64(0)],
        ]
    );

    // NaN keys must never match in FLOAT64 joins
    engine.exec(
        "CREATE TABLE ds.fl AS
         SELECT CAST('NaN' AS FLOAT64) AS k, 1 AS x
         UNION ALL SELECT 1.5, 2",
    )?;
    engine.exec(
        "CREATE TABLE ds.fr AS
         SELECT CAST('NaN' AS FLOAT64) AS k, 10 AS y
         UNION ALL SELECT 1.5, 20",
    )?;
    let nan_rows = exec_rows(
        &mut engine,
        "SELECT COUNT(*) AS cnt, COUNT(fr.y) AS matched, SUM(COALESCE(fr.y, 0)) AS total
         FROM ds.fl LEFT JOIN ds.fr ON fl.k = fr.k",
    )?;
    assert_eq!(
        nan_rows,
        vec![vec![
            BqValue::Int64(2),
            BqValue::Int64(1),
            BqValue::Int64(20),
        ]]
    );

    // Cross-type INT64 = FLOAT64 equality + LIMIT early stop
    engine.exec("CREATE TABLE ds.fi AS SELECT 1 AS k UNION ALL SELECT 2 UNION ALL SELECT 3")?;
    engine.exec("CREATE TABLE ds.ff AS SELECT 1.0 AS k, 10 AS v UNION ALL SELECT 2.0, 20")?;
    let cross_rows = exec_rows(
        &mut engine,
        "SELECT fi.k, ff.v FROM ds.fi INNER JOIN ds.ff ON fi.k = ff.k ORDER BY fi.k LIMIT 1",
    )?;
    assert_eq!(
        cross_rows,
        vec![vec![BqValue::Int64(1), BqValue::Int64(10)]]
    );

    Ok(())
}

#[test]
fn coalesce_if_case_supertype_coercion_preserved() -> Result<(), Box<dyn std::error::Error>> {
    let mut engine = Engine::new();
    engine.exec("CREATE SCHEMA ds")?;
    engine.exec(
        "CREATE TABLE ds.t AS
         SELECT 1 AS id, 10 AS i, CAST(NULL AS INT64) AS ni
         UNION ALL SELECT 2, NULL, 20",
    )?;

    // Mixed INT64 column + FLOAT64 literal MUST coerce INT64 -> FLOAT64
    let mixed = exec_rows(
        &mut engine,
        "SELECT
           id,
           COALESCE(i, 1.5) AS c_mixed,
           IF(i IS NOT NULL, i, 2.5) AS if_mixed,
           CASE WHEN i IS NOT NULL THEN i ELSE 3.5 END AS case_mixed,
           COALESCE(i, 0) AS c_same,
           COALESCE(1, SAFE_DIVIDE(1, 0)) AS c_safe
         FROM ds.t
         ORDER BY id",
    )?;
    assert_eq!(
        mixed,
        vec![
            vec![
                BqValue::Int64(1),
                BqValue::Float64(10.0),
                BqValue::Float64(10.0),
                BqValue::Float64(10.0),
                BqValue::Int64(10),
                BqValue::Float64(1.0),
            ],
            vec![
                BqValue::Int64(2),
                BqValue::Float64(1.5),
                BqValue::Float64(2.5),
                BqValue::Float64(3.5),
                BqValue::Int64(0),
                BqValue::Float64(1.0),
            ],
        ]
    );

    // Short-circuit: division by zero is not evaluated when earlier arg is non-NULL
    // (`/` has FLOAT64 result type so INT64 coerces to FLOAT64; `DIV` stays INT64).
    let sc = exec_rows(
        &mut engine,
        "SELECT COALESCE(i, 1 / 0), COALESCE(i, DIV(1, 0)) FROM ds.t WHERE id = 1",
    )?;
    assert_eq!(sc, vec![vec![BqValue::Float64(10.0), BqValue::Int64(10)]]);

    Ok(())
}
