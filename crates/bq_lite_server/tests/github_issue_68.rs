//! Concurrent HTTP stress regression tests for GitHub Issue #68:
//! Concurrent `CREATE TABLE ... AS SELECT` jobs must never delete each other's chunks
//! (neither in `--memory` compressed store nor in persistent `RedbSpillStore` disk store).

use std::sync::Arc;

use axum::http::StatusCode;
use bq_lite_server::{build_router, ServerState};
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;

async fn start_server(
    state: ServerState,
) -> Result<(String, reqwest::Client), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = build_router(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok((format!("http://{addr}"), reqwest::Client::new()))
}

async fn run_sql(
    base: &str,
    http: &reqwest::Client,
    sql: &str,
) -> Result<(StatusCode, JsonValue), Box<dyn std::error::Error + Send + Sync>> {
    let resp = http
        .post(format!("{base}/bigquery/v2/projects/p/queries"))
        .json(&json!({
            "query": sql,
            "useLegacySql": false,
            "timeoutMs": 60_000
        }))
        .send()
        .await?;
    let status = resp.status();
    let body: JsonValue = resp.json().await?;
    Ok((status, body))
}

async fn run_concurrent_ctas_stress(
    state: ServerState,
    workers: usize,
    rounds: usize,
    rows_per_table: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let (base, http) = start_server(state).await?;
    let (st, _) = run_sql(&base, &http, "CREATE SCHEMA IF NOT EXISTS d")
        .await
        .map_err(|e| format!("create schema: {e}"))?;
    assert_eq!(st, StatusCode::OK);

    let base = Arc::new(base);
    let mut handles = Vec::with_capacity(workers);
    for worker_id in 0..workers {
        let base_c = Arc::clone(&base);
        let http_c = http.clone();
        handles.push(tokio::spawn(async move {
            for round in 0..rounds {
                let sql = format!(
                    "CREATE TABLE d.t{worker_id}_{round} AS \
                     SELECT x, CONCAT('v', CAST(x AS STRING)) AS v \
                     FROM UNNEST(GENERATE_ARRAY(1, {rows_per_table})) AS x"
                );
                let (status, body) = run_sql(&base_c, &http_c, &sql).await?;
                if status != StatusCode::OK {
                    return Err(
                        format!("CTAS t{worker_id}_{round} failed ({status}): {body}").into(),
                    );
                }
            }
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        }));
    }

    for h in handles {
        h.await?.map_err(|e| format!("worker failed: {e}"))?;
    }

    let expected = rows_per_table.to_string();
    for worker_id in 0..workers {
        for round in 0..rounds {
            let sql = format!("SELECT COUNT(*) FROM d.t{worker_id}_{round}");
            let (status, body) = run_sql(&base, &http, &sql)
                .await
                .map_err(|e| format!("read t{worker_id}_{round}: {e}"))?;
            assert_eq!(
                status,
                StatusCode::OK,
                "reading d.t{worker_id}_{round} failed: {body}"
            );
            let count = body
                .pointer("/rows/0/f/0/v")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            assert_eq!(
                count, expected,
                "row count mismatch on d.t{worker_id}_{round}: {body}"
            );
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_ctas_memory_compressed_never_loses_chunks(
) -> Result<(), Box<dyn std::error::Error>> {
    // 4 workers × 60 tables × 5,000 rows = 240 concurrent CTAS tables on MemoryCompressedStore.
    let state = ServerState::with_memory_cache("p", 8 * 1024 * 1024);
    run_concurrent_ctas_stress(state, 4, 60, 5_000).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_ctas_disk_redb_never_loses_chunks() -> Result<(), Box<dyn std::error::Error>> {
    // 4 workers × 25 tables × 2,000 rows = 100 concurrent CTAS tables on RedbSpillStore.
    let tmp = tempfile::tempdir()?;
    let state = ServerState::with_data_dir("p", tmp.path().to_path_buf())?;
    run_concurrent_ctas_stress(state, 4, 25, 2_000).await
}
