//! Regression tests for GitHub issue #89:
//! Concurrent `insertAll` rows must not be lost when a DML statement retries after a merge conflict.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bq_lite_server::{build_router, ServerState};
use serde_json::{json, Value};
use tokio::net::TcpListener;

const PROJECT_PREFIX: &str = "/bigquery/v2/projects/test-proj";

async fn run_query(
    client: &reqwest::Client,
    base: &str,
    sql: &str,
) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    let resp = client
        .post(format!("{base}{PROJECT_PREFIX}/queries"))
        .json(&json!({ "query": sql, "useLegacySql": false, "timeoutMs": 600_000 }))
        .send()
        .await?;
    Ok(resp.json().await?)
}

async fn insert_all_row(
    client: &reqwest::Client,
    base: &str,
    table: &str,
    val: usize,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let resp = client
        .post(format!(
            "{base}{PROJECT_PREFIX}/datasets/ds/tables/{table}/insertAll"
        ))
        .json(&json!({ "rows": [{ "json": { "v": val } }] }))
        .send()
        .await?;
    let ok = resp.status().is_success();
    let body: Value = resp.json().await?;
    Ok(ok && body.get("insertErrors").is_none())
}

async fn count_table(
    client: &reqwest::Client,
    base: &str,
    table: &str,
) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    let body = run_query(client, base, &format!("SELECT COUNT(*) FROM ds.{table}")).await?;
    let raw = body
        .get("rows")
        .and_then(|r| r.get(0))
        .and_then(|r| r.get("f"))
        .and_then(|f| f.get(0))
        .and_then(|c| c.get("v"))
        .and_then(Value::as_str)
        .ok_or("missing count cell")?;
    Ok(raw.parse()?)
}

async fn spawn_server() -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let state = ServerState::new("test-proj");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        let _ = axum::serve(listener, build_router(state)).await;
    });
    Ok(base)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn insert_all_not_lost_during_dml_conflict_retry(
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let base = spawn_server().await?;
    let client = reqwest::Client::new();
    run_query(&client, &base, "CREATE SCHEMA ds").await?;
    run_query(&client, &base, "CREATE TABLE ds.a (v INT64)").await?;
    run_query(&client, &base, "CREATE TABLE ds.b (v INT64)").await?;
    run_query(&client, &base, "INSERT INTO ds.a VALUES (1)").await?;

    let slow =
        "(SELECT COUNT(*) FROM UNNEST(GENERATE_ARRAY(1, 800)) x, UNNEST(GENERATE_ARRAY(1, 800)) y)";
    let t = Instant::now();
    run_query(&client, &base, &format!("SELECT {slow}")).await?;
    let slow_ms = u64::try_from(t.elapsed().as_millis()).unwrap_or(100);

    let done = Arc::new(AtomicBool::new(false));
    let acked = Arc::new(AtomicUsize::new(0));

    let (c2, b2, d2, a2) = (client.clone(), base.clone(), done.clone(), acked.clone());
    let writer = tokio::spawn(async move {
        let mut id = 0_usize;
        while !d2.load(Ordering::SeqCst) {
            id += 1;
            if insert_all_row(&c2, &b2, "b", id).await.unwrap_or(false) {
                a2.fetch_add(1, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });

    let (c3, b3) = (client.clone(), base.clone());
    let upd = tokio::spawn(async move {
        run_query(
            &c3,
            &b3,
            &format!("UPDATE ds.a SET v = v + 1 WHERE v < {slow}"),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis((slow_ms / 3).max(5))).await;
    assert!(insert_all_row(&client, &base, "a", 100).await?);

    let upd_res = upd.await??;
    assert!(upd_res.get("errors").is_none());
    done.store(true, Ordering::SeqCst);
    writer.await?;

    let in_b = count_table(&client, &base, "b").await?;
    assert_eq!(in_b, acked.load(Ordering::SeqCst));
    assert_eq!(count_table(&client, &base, "a").await?, 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn continuous_same_table_conflict_preserves_all_rows_via_serial_fallback(
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let base = spawn_server().await?;
    let client = reqwest::Client::new();
    run_query(&client, &base, "CREATE SCHEMA ds").await?;
    run_query(&client, &base, "CREATE TABLE ds.a (v INT64)").await?;
    run_query(&client, &base, "CREATE TABLE ds.b (v INT64)").await?;
    run_query(&client, &base, "INSERT INTO ds.a VALUES (1)").await?;

    let slow =
        "(SELECT COUNT(*) FROM UNNEST(GENERATE_ARRAY(1, 500)) x, UNNEST(GENERATE_ARRAY(1, 500)) y)";
    let done = Arc::new(AtomicBool::new(false));
    let acked_a = Arc::new(AtomicUsize::new(0));
    let acked_b = Arc::new(AtomicUsize::new(0));

    let (ca, ba, da, aa) = (client.clone(), base.clone(), done.clone(), acked_a.clone());
    let writer_a = tokio::spawn(async move {
        let mut id = 10_usize;
        while !da.load(Ordering::SeqCst) {
            id += 1;
            if insert_all_row(&ca, &ba, "a", id).await.unwrap_or(false) {
                aa.fetch_add(1, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });

    let (cb, bb, db, ab) = (client.clone(), base.clone(), done.clone(), acked_b.clone());
    let writer_b = tokio::spawn(async move {
        let mut id = 0_usize;
        while !db.load(Ordering::SeqCst) {
            id += 1;
            if insert_all_row(&cb, &bb, "b", id).await.unwrap_or(false) {
                ab.fetch_add(1, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });

    let upd_res = run_query(
        &client,
        &base,
        &format!("UPDATE ds.a SET v = v + 1 WHERE v < {slow}"),
    )
    .await?;
    assert!(upd_res.get("errors").is_none());

    done.store(true, Ordering::SeqCst);
    writer_a.await?;
    writer_b.await?;

    assert_eq!(
        count_table(&client, &base, "a").await?,
        1 + acked_a.load(Ordering::SeqCst)
    );
    assert_eq!(
        count_table(&client, &base, "b").await?,
        acked_b.load(Ordering::SeqCst)
    );
    Ok(())
}
