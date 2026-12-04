//! Deterministic regression tests for GitHub Issue #68:
//! - `PreparedCtas` must pin GC until commit so intervening GC / commits cannot delete its chunks.
//! - Uncommitted / conflicting `PreparedCtas` must release its GC pin so orphaned chunks are freed.
//! - `TempChunkArena` created via `begin_temp_arena()` must pin GC even if its fork is dropped.

use std::collections::BTreeMap;
use std::sync::Arc;

use bq_lite_core::ast::{CreateTableStmt, Statement};
use bq_lite_core::parser::parse_script;
use bq_lite_core::storage::{ChunkStore as _, MemoryCompressedStore, StorageEngine};
use bq_lite_core::{BqValue, Engine};
use chrono::Utc;

fn parse_ctas(sql: &str) -> Result<CreateTableStmt, Box<dyn std::error::Error>> {
    let stmts = parse_script(sql)?;
    match stmts.into_iter().next() {
        Some(Statement::CreateTable(ct)) => Ok(*ct),
        other => Err(format!("expected CreateTable, got {other:?}").into()),
    }
}

#[test]
fn prepared_ctas_survives_intervening_gc_after_fork_dropped(
) -> Result<(), Box<dyn std::error::Error>> {
    let store = Arc::new(MemoryCompressedStore::new(64 * 1024));
    let mut eng = Engine::with_chunk_store("p", store);
    eng.exec_script("CREATE SCHEMA d")?;

    // 1. Prepare CTAS on a fork, then immediately drop the fork (exact #68 window).
    let snapshot = eng.fork_isolated();
    let ct1 = parse_ctas(
        "CREATE TABLE d.t1 AS SELECT x, CONCAT('v', CAST(x AS STRING)) AS v \
         FROM UNNEST(GENERATE_ARRAY(1, 5000)) AS x",
    )?;
    let prepared = snapshot.prepare_ctas_with_params(&ct1, &BTreeMap::new(), &[])?;
    drop(snapshot);

    // 2. Intervening GC and another CTAS commit while `prepared` is waiting for write_lock.
    eng.storage_mut().gc_orphaned_chunks();
    let ct2 =
        parse_ctas("CREATE TABLE d.t2 AS SELECT x FROM UNNEST(GENERATE_ARRAY(1, 1000)) AS x")?;
    let p2 = eng.prepare_ctas_with_params(&ct2, &BTreeMap::new(), &[])?;
    eng.commit_prepared_ctas(p2)?;
    eng.storage_mut().gc_orphaned_chunks();

    // 3. Commit `prepared` and verify all 5,000 rows are intact (no Missing compressed chunk).
    eng.commit_prepared_ctas(prepared)?;
    let qr = eng.query("SELECT COUNT(*) FROM d.t1")?;
    assert_eq!(
        qr.rows.first().and_then(|r| r.first()),
        Some(&BqValue::Int64(5000))
    );
    Ok(())
}

#[test]
fn uncommitted_or_conflicting_prepared_ctas_does_not_leak_chunks(
) -> Result<(), Box<dyn std::error::Error>> {
    let store = Arc::new(MemoryCompressedStore::new(64 * 1024));
    let mut eng = Engine::with_chunk_store("p", store);
    eng.exec_script("CREATE SCHEMA d")?;
    assert_eq!(eng.storage().chunk_store_stats().chunk_count, 0);

    // Case A: prepared CTAS dropped without committing -> GC reclaims all chunks.
    {
        let snapshot = eng.fork_isolated();
        let ct = parse_ctas(
            "CREATE TABLE d.aborted AS SELECT x FROM UNNEST(GENERATE_ARRAY(1, 3000)) AS x",
        )?;
        let prepared = snapshot.prepare_ctas_with_params(&ct, &BTreeMap::new(), &[])?;
        drop(snapshot);
        assert!(eng.storage().chunk_store_stats().chunk_count > 0);
        drop(prepared);
    }
    eng.storage_mut().gc_orphaned_chunks();
    assert_eq!(eng.storage().chunk_store_stats().chunk_count, 0);

    // Case B: two concurrent CTAS race on the same table name without OR REPLACE -> loser's
    // chunks are reclaimed when `commit_prepared_ctas` returns AlreadyExists.
    let ct_race =
        parse_ctas("CREATE TABLE d.raced AS SELECT x FROM UNNEST(GENERATE_ARRAY(1, 2000)) AS x")?;
    let snap_a = eng.fork_isolated();
    let snap_b = eng.fork_isolated();
    let prep_a = snap_a.prepare_ctas_with_params(&ct_race, &BTreeMap::new(), &[])?;
    let prep_b = snap_b.prepare_ctas_with_params(&ct_race, &BTreeMap::new(), &[])?;
    drop(snap_a);
    drop(snap_b);

    eng.commit_prepared_ctas(prep_a)?;
    let chunks_while_b_pending = eng.storage().chunk_store_stats().chunk_count;
    assert_eq!(chunks_while_b_pending, 2);

    let err = eng
        .commit_prepared_ctas(prep_b)
        .err()
        .ok_or("expected Already Exists error")?;
    assert!(
        err.message.contains("Already Exists"),
        "unexpected error: {err}"
    );
    assert_eq!(eng.storage().chunk_store_stats().chunk_count, 1);
    let qr = eng.query("SELECT COUNT(*) FROM d.raced")?;
    assert_eq!(
        qr.rows.first().and_then(|r| r.first()),
        Some(&BqValue::Int64(2000))
    );
    Ok(())
}

#[test]
fn temp_chunk_arena_pins_gc_even_after_fork_dropped() -> Result<(), Box<dyn std::error::Error>> {
    let mut storage = StorageEngine::with_compressed_memory(64 * 1024);
    let fork = storage.clone();
    let arena = fork.begin_temp_arena();
    drop(fork);

    let mut writer = arena.begin_writer(Utc::now());
    for i in 0..100_i64 {
        writer.push_row(vec![BqValue::Int64(i)])?;
    }
    let snap = writer.finish()?;
    assert!(storage.chunk_store_stats().chunk_count > 0);

    // GC must not evict live temp arena chunks while `arena` is still alive.
    storage.gc_orphaned_chunks();
    let chunk_id = snap.chunks.first().ok_or("missing temp chunk")?.id;
    let chunk = arena.get_chunk(chunk_id)?;
    assert_eq!(chunk.rows.len(), 100);

    // Dropping `arena` frees its chunks and releases its GC pin.
    drop(arena);
    storage.gc_orphaned_chunks();
    assert_eq!(storage.chunk_store_stats().chunk_count, 0);
    Ok(())
}
