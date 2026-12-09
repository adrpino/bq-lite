//! Regression tests for GitHub issue #95:
//! Streaming single-row `insertAll` appends must coalesce tail chunks so chunk counts,
//! per-insert latency, and persisted database size stay bounded rather than growing O(N²).

use bq_lite_core::catalog::TableRef;
use bq_lite_core::storage::StorageEngine;
use bq_lite_core::{BqValue, Engine};
use chrono::{SecondsFormat, TimeZone, Utc};

#[test]
fn streaming_single_row_inserts_coalesce_tail_chunks() -> Result<(), Box<dyn std::error::Error>> {
    let mut storage = StorageEngine::new();
    let tref = TableRef::new("local", "ds", "t");
    let ts = Utc
        .with_ymd_and_hms(2026, 4, 15, 12, 0, 0)
        .single()
        .ok_or("invalid timestamp")?;

    let total: i64 = 4_000;
    for i in 1..=total {
        storage.insert_rows_at(
            &tref,
            vec![vec![BqValue::Int64(i), BqValue::String(format!("row-{i}"))]],
            ts,
        )?;
    }

    let (row_count, chunk_iter) = storage.scan_chunks(&tref);
    let chunk_count = chunk_iter.count();
    assert_eq!(row_count, 4_000);
    // 4,000 rows coalesced into <= 512-row tail chunks should produce 8 chunks, never 4,000.
    assert!(
        chunk_count <= 16,
        "expected coalesced chunk count <= 16, got {chunk_count}"
    );

    let rows = storage.read_rows(&tref);
    assert_eq!(rows.len(), 4_000);
    assert_eq!(
        rows.first().and_then(|r| r.first()),
        Some(&BqValue::Int64(1))
    );
    assert_eq!(
        rows.last().and_then(|r| r.first()),
        Some(&BqValue::Int64(total))
    );

    storage.gc_orphaned_chunks();
    let stats = storage.chunk_store_stats();
    assert!(
        stats.chunk_count <= 64,
        "expected bounded live+history chunks after GC, got {}",
        stats.chunk_count
    );
    Ok(())
}

#[test]
fn tail_coalescing_preserves_time_travel_and_clones() -> Result<(), Box<dyn std::error::Error>> {
    let mut engine = Engine::with_project("local");
    engine.exec("CREATE SCHEMA ds")?;
    engine.exec("CREATE TABLE ds.t (id INT64)")?;
    let tref = TableRef::new("local", "ds", "t");

    engine.insert_rows(&tref, vec![vec![BqValue::Int64(1)]])?;
    std::thread::sleep(std::time::Duration::from_millis(5));
    let t1 = Utc::now();
    std::thread::sleep(std::time::Duration::from_millis(5));

    engine.insert_rows(&tref, vec![vec![BqValue::Int64(2)]])?;
    std::thread::sleep(std::time::Duration::from_millis(5));
    let t2 = Utc::now();
    engine.exec("CREATE TABLE ds.cloned CLONE ds.t")?;
    std::thread::sleep(std::time::Duration::from_millis(5));

    engine.insert_rows(&tref, vec![vec![BqValue::Int64(3)]])?;

    let q1 = format!(
        "SELECT COUNT(*) FROM ds.t FOR SYSTEM_TIME AS OF TIMESTAMP '{}'",
        t1.to_rfc3339_opts(SecondsFormat::Micros, true)
    );
    assert_eq!(engine.exec(&q1)?.rows, vec![vec![BqValue::Int64(1)]]);

    let q2 = format!(
        "SELECT COUNT(*) FROM ds.t FOR SYSTEM_TIME AS OF TIMESTAMP '{}'",
        t2.to_rfc3339_opts(SecondsFormat::Micros, true)
    );
    assert_eq!(engine.exec(&q2)?.rows, vec![vec![BqValue::Int64(2)]]);

    let r3 = engine.exec("SELECT COUNT(*) FROM ds.t")?;
    assert_eq!(r3.rows, vec![vec![BqValue::Int64(3)]]);

    let cloned = engine.exec("SELECT id FROM ds.cloned ORDER BY id")?;
    assert_eq!(
        cloned.rows,
        vec![vec![BqValue::Int64(1)], vec![BqValue::Int64(2)]]
    );
    Ok(())
}

#[test]
fn tail_coalescing_preserves_ingestion_time_partition_boundaries(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut storage = StorageEngine::new();
    let tref = TableRef::new("local", "ds", "by_hour");

    let h1 = Utc
        .with_ymd_and_hms(2026, 4, 15, 22, 10, 0)
        .single()
        .ok_or("invalid h1")?;
    let h2 = Utc
        .with_ymd_and_hms(2026, 4, 15, 23, 20, 0)
        .single()
        .ok_or("invalid h2")?;
    let h3 = Utc
        .with_ymd_and_hms(2026, 4, 16, 0, 5, 0)
        .single()
        .ok_or("invalid h3")?;

    for (i, ts) in [(1, h1), (2, h1), (3, h2), (4, h3), (5, h3), (6, h3)] {
        storage.insert_rows_at(&tref, vec![vec![BqValue::Int64(i)]], ts)?;
    }

    // Same-hour rows coalesce, different-hour/day rows stay in separate chunks.
    let (row_count, chunks) = storage.scan_chunks(&tref);
    assert_eq!(row_count, 6);
    assert_eq!(chunks.count(), 3);

    let timed = storage.read_rows_with_times(&tref, Utc::now());
    let hours: Vec<_> = timed
        .iter()
        .map(|(_, ts)| ts.format("%Y-%m-%d %H").to_string())
        .collect();
    assert_eq!(
        hours,
        vec![
            "2026-04-15 22",
            "2026-04-15 22",
            "2026-04-15 23",
            "2026-04-16 00",
            "2026-04-16 00",
            "2026-04-16 00",
        ]
    );

    // Also verify SQL `_PARTITIONDATE` day boundaries via Engine.
    let mut engine = Engine::with_project("local");
    engine.exec("CREATE SCHEMA ds")?;
    engine.exec("CREATE TABLE ds.by_day (id INT64) PARTITION BY DATE(_PARTITIONTIME)")?;
    let day_ref = TableRef::new("local", "ds", "by_day");
    for (i, ts) in [(1, h1), (2, h1), (3, h2), (4, h3), (5, h3), (6, h3)] {
        engine.insert_rows_at(&day_ref, vec![vec![BqValue::Int64(i)]], ts)?;
    }
    let by_day = engine.exec(
        "SELECT CAST(_PARTITIONDATE AS STRING), COUNT(*) \
         FROM ds.by_day GROUP BY 1 ORDER BY 1",
    )?;
    assert_eq!(
        by_day.rows,
        vec![
            vec![BqValue::String("2026-04-15".to_owned()), BqValue::Int64(3)],
            vec![BqValue::String("2026-04-16".to_owned()), BqValue::Int64(3)],
        ]
    );
    Ok(())
}

#[cfg(feature = "persistence")]
#[test]
fn streaming_single_row_inserts_keep_persisted_db_bounded() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = std::env::temp_dir().join(format!(
        "bq_lite_issue_95_{}_{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir)?;

    let db_path = dir.join("state.redb");
    let total: i64 = 1_500;
    {
        let mut engine = Engine::open_persistent(&db_path, "local")?;
        engine.exec("CREATE SCHEMA ds")?;
        engine.exec("CREATE TABLE ds.t (id INT64, s STRING)")?;
        let tref = TableRef::new("local", "ds", "t");
        for i in 1..=total {
            engine.insert_rows(
                &tref,
                vec![vec![BqValue::Int64(i), BqValue::String(format!("row-{i}"))]],
            )?;
        }
        engine.save_persistent(&db_path)?;
    }

    let total_bytes = std::fs::metadata(&db_path)?.len();
    assert!(
        total_bytes < 4 * 1024 * 1024,
        "expected persisted DB < 4 MiB for {total} single-row inserts, got {total_bytes} bytes"
    );

    {
        let mut reopened = Engine::open_persistent(&db_path, "local")?;
        let res = reopened.exec("SELECT COUNT(*), SUM(id) FROM ds.t")?;
        assert_eq!(
            res.rows,
            vec![vec![
                BqValue::Int64(total),
                BqValue::Int64(total * (total + 1) / 2)
            ]]
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
