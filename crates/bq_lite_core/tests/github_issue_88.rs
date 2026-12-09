//! Regression tests for GitHub issue #88:
//! Storing `FLOAT64` `NaN`, `Infinity`, `-Infinity`, or `-0.0` must survive
//! compressed chunk eviction and persistence restarts without corrupting the table.

use bq_lite_core::{BqValue, Engine};

#[test]
fn nonfinite_float64_survives_compressed_chunk_eviction() -> Result<(), Box<dyn std::error::Error>>
{
    // 0-byte cache forces every chunk read to decompress and decode from the compressed store.
    let mut engine = Engine::with_compressed_memory("local", 0);
    engine.exec("CREATE SCHEMA s")?;
    engine.exec("CREATE TABLE s.t (id INT64, x FLOAT64)")?;
    engine.exec(
        "INSERT INTO s.t VALUES
            (1, CAST('NaN' AS FLOAT64)),
            (2, CAST('Infinity' AS FLOAT64)),
            (3, CAST('-Infinity' AS FLOAT64)),
            (4, -0.0)",
    )?;

    let res = engine.exec("SELECT id, x, IS_NAN(x), IS_INF(x) FROM s.t ORDER BY id")?;
    assert_eq!(res.rows.len(), 4);

    let r0 = res.rows.first().ok_or("missing row 0")?;
    assert!(matches!(r0.get(1), Some(BqValue::Float64(f)) if f.is_nan()));
    assert_eq!(r0.get(2), Some(&BqValue::Bool(true)));

    let r1 = res.rows.get(1).ok_or("missing row 1")?;
    assert!(
        matches!(r1.get(1), Some(BqValue::Float64(f)) if f.is_infinite() && f.is_sign_positive())
    );
    assert_eq!(r1.get(3), Some(&BqValue::Bool(true)));

    let r2 = res.rows.get(2).ok_or("missing row 2")?;
    assert!(
        matches!(r2.get(1), Some(BqValue::Float64(f)) if f.is_infinite() && f.is_sign_negative())
    );
    assert_eq!(r2.get(3), Some(&BqValue::Bool(true)));

    let r3 = res.rows.get(3).ok_or("missing row 3")?;
    assert!(matches!(r3.get(1), Some(&BqValue::Float64(f)) if f == 0.0 && f.is_sign_negative()));
    Ok(())
}

#[test]
fn nested_nonfinite_float64_survives_compressed_chunk_eviction(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut engine = Engine::with_compressed_memory("local", 0);
    engine.exec("CREATE SCHEMA s")?;
    engine.exec("CREATE TABLE s.t (arr ARRAY<FLOAT64>, st STRUCT<v FLOAT64>)")?;
    engine.exec(
        "INSERT INTO s.t VALUES
            ([CAST('NaN' AS FLOAT64), CAST('Infinity' AS FLOAT64)],
             STRUCT(CAST('-Infinity' AS FLOAT64) AS v))",
    )?;

    let nested = engine.exec("SELECT arr, st.v FROM s.t")?;
    let nr = nested.rows.first().ok_or("missing nested row")?;
    let Some(BqValue::Array(items)) = nr.first() else {
        return Err("expected ARRAY<FLOAT64>".into());
    };
    assert!(matches!(items.first(), Some(BqValue::Float64(f)) if f.is_nan()));
    assert!(
        matches!(items.get(1), Some(BqValue::Float64(f)) if f.is_infinite() && f.is_sign_positive())
    );
    assert!(
        matches!(nr.get(1), Some(BqValue::Float64(f)) if f.is_infinite() && f.is_sign_negative())
    );
    Ok(())
}

#[cfg(feature = "persistence")]
#[test]
fn nonfinite_float64_survives_persistence_restart() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!(
        "bq_lite_issue_88_{}_{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir)?;

    let db_path = dir.join("state.redb");

    {
        let mut engine = Engine::open_persistent(&db_path, "local")?;
        engine.exec("CREATE SCHEMA s")?;
        engine.exec(
            "CREATE TABLE s.t AS
             SELECT 1 AS id, CAST('NaN' AS FLOAT64) AS x
             UNION ALL SELECT 2, CAST('Infinity' AS FLOAT64)
             UNION ALL SELECT 3, CAST('-Infinity' AS FLOAT64)",
        )?;
        engine.save_persistent(&db_path)?;
    }

    {
        let mut engine = Engine::open_persistent(&db_path, "local")?;
        let res = engine.exec("SELECT id, x FROM s.t ORDER BY id")?;
        assert_eq!(res.rows.len(), 3);
        let r0 = res.rows.first().ok_or("missing row 0")?;
        let r1 = res.rows.get(1).ok_or("missing row 1")?;
        let r2 = res.rows.get(2).ok_or("missing row 2")?;
        assert!(matches!(r0.get(1), Some(BqValue::Float64(f)) if f.is_nan()));
        assert!(
            matches!(r1.get(1), Some(BqValue::Float64(f)) if f.is_infinite() && f.is_sign_positive())
        );
        assert!(
            matches!(r2.get(1), Some(BqValue::Float64(f)) if f.is_infinite() && f.is_sign_negative())
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
