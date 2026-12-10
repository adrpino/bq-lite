//! Regression tests for GitHub issue #98:
//! Table copy jobs must not hold the engine write lock while reading source tables or decode/re-encode
//! all rows; they should reuse immutable `TableSnapshot` chunk handles via a `fork_isolated()`
//! snapshot inside `spawn_blocking`.

use std::time::{Duration, Instant};

use bq_lite_server::{build_router, ServerState};
use reqwest::Client;
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;

type TestErr = Box<dyn std::error::Error + Send + Sync>;

async fn spawn_state(
    state: ServerState,
) -> Result<(String, Client, tokio::task::JoinHandle<()>), TestErr> {
    let app = build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((format!("http://{addr}"), Client::new(), handle))
}

async fn run_query(client: &Client, u: &str, sql: &str) -> Result<JsonValue, TestErr> {
    let resp = client
        .post(format!("{u}/queries"))
        .json(&json!({ "query": sql, "useLegacySql": false, "timeoutMs": 60_000 }))
        .send()
        .await?;
    let status = resp.status();
    let body: JsonValue = resp.json().await?;
    assert!(
        status.is_success(),
        "query `{sql}` failed ({status}): {body}"
    );
    Ok(body)
}

async fn run_copy(
    client: &Client,
    u: &str,
    copy_cfg: JsonValue,
) -> Result<(reqwest::StatusCode, JsonValue), TestErr> {
    let resp = client
        .post(format!("{u}/jobs"))
        .json(&json!({ "configuration": { "copy": copy_cfg } }))
        .send()
        .await?;
    let status = resp.status();
    let body: JsonValue = resp.json().await?;
    Ok((status, body))
}

#[tokio::test]
async fn issue_98_copy_reuses_chunks_and_does_not_block_concurrent_queries() -> Result<(), TestErr>
{
    let state = ServerState::new("demo");
    let (base, client, _srv) = spawn_state(state.clone()).await?;
    let u = format!("{base}/bigquery/v2/projects/demo");

    run_query(&client, &u, "CREATE SCHEMA ds").await?;
    run_query(
        &client,
        &u,
        "CREATE TABLE ds.big AS SELECT id, CONCAT('row-', CAST(id AS STRING)) AS s FROM UNNEST(GENERATE_ARRAY(1, 50000)) AS id",
    )
    .await?;
    run_query(&client, &u, "CREATE TABLE ds.small AS SELECT 42 AS x").await?;

    let chunks_before = state
        .engine
        .read()
        .storage()
        .chunk_store_stats()
        .chunk_count;

    // Launch multiple copies concurrently alongside unrelated queries on ds.small.
    let copy_client = client.clone();
    let copy_u = u.clone();
    let copy_task = tokio::spawn(async move {
        let t0 = Instant::now();
        for i in 0..5 {
            let (st, body) = run_copy(
                &copy_client,
                &copy_u,
                json!({
                    "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "big" },
                    "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": format!("big_copy_{i}") }
                }),
            )
            .await?;
            assert!(st.is_success(), "copy {i} failed ({st}): {body}");
        }
        Ok::<Duration, TestErr>(t0.elapsed())
    });

    let query_client = client.clone();
    let query_u = u.clone();
    let query_task = tokio::spawn(async move {
        let mut max_ms = 0_u128;
        for _ in 0..20 {
            let t0 = Instant::now();
            let body = run_query(&query_client, &query_u, "SELECT x FROM ds.small").await?;
            assert_eq!(body["rows"][0]["f"][0]["v"], "42");
            max_ms = max_ms.max(t0.elapsed().as_millis());
        }
        Ok::<u128, TestErr>(max_ms)
    });

    let copy_elapsed = copy_task.await??;
    let max_query_ms = query_task.await??;

    // Chunk handles are reused directly: copying 50k rows 5 times must not allocate new chunks.
    let chunks_after = state
        .engine
        .read()
        .storage()
        .chunk_store_stats()
        .chunk_count;
    assert_eq!(
        chunks_before, chunks_after,
        "expected O(1) chunk-handle reuse on copy (before={chunks_before}, after={chunks_after})"
    );
    assert!(
        copy_elapsed < Duration::from_secs(5),
        "5 chunk-handle copies took unexpectedly long: {copy_elapsed:?}"
    );
    assert!(
        max_query_ms < 2_000,
        "unrelated query on ds.small blocked during copy: max={max_query_ms}ms"
    );

    let cnt = run_query(&client, &u, "SELECT COUNT(*), SUM(id) FROM ds.big_copy_0").await?;
    assert_eq!(cnt["rows"][0]["f"][0]["v"], "50000");
    assert_eq!(cnt["rows"][0]["f"][1]["v"], "1250025000");

    Ok(())
}

#[tokio::test]
async fn issue_98_copy_isolation_after_source_mutation_and_drop() -> Result<(), TestErr> {
    let (base, client, _srv) = spawn_state(ServerState::new("demo")).await?;
    let u = format!("{base}/bigquery/v2/projects/demo");

    run_query(&client, &u, "CREATE SCHEMA ds").await?;
    run_query(
        &client,
        &u,
        "CREATE TABLE ds.src AS SELECT id, id * 10 AS v FROM UNNEST(GENERATE_ARRAY(1, 500)) AS id",
    )
    .await?;

    let (st, body) = run_copy(
        &client,
        &u,
        json!({
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "src" },
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "dst" }
        }),
    )
    .await?;
    assert!(st.is_success(), "copy failed ({st}): {body}");

    // Mutate and drop the source table (triggering chunk GC); destination must remain intact.
    run_query(&client, &u, "INSERT INTO ds.src VALUES (999, 9990)").await?;
    run_query(&client, &u, "DELETE FROM ds.src WHERE id <= 250").await?;
    run_query(&client, &u, "DROP TABLE ds.src").await?;

    let dst = run_query(
        &client,
        &u,
        "SELECT COUNT(*), MIN(id), MAX(id), SUM(v) FROM ds.dst",
    )
    .await?;
    assert_eq!(dst["rows"][0]["f"][0]["v"], "500");
    assert_eq!(dst["rows"][0]["f"][1]["v"], "1");
    assert_eq!(dst["rows"][0]["f"][2]["v"], "500");
    assert_eq!(dst["rows"][0]["f"][3]["v"], "1252500");

    // Mutating a copy must not affect another copy sharing the same chunks.
    let (st, body) = run_copy(
        &client,
        &u,
        json!({
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "dst" },
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "dst2" }
        }),
    )
    .await?;
    assert!(st.is_success(), "second copy failed ({st}): {body}");
    run_query(&client, &u, "DELETE FROM ds.dst2 WHERE id > 10").await?;

    let first_copy = run_query(&client, &u, "SELECT COUNT(*) FROM ds.dst").await?;
    let second_copy = run_query(&client, &u, "SELECT COUNT(*) FROM ds.dst2").await?;
    assert_eq!(first_copy["rows"][0]["f"][0]["v"], "500");
    assert_eq!(second_copy["rows"][0]["f"][0]["v"], "10");

    Ok(())
}

#[tokio::test]
async fn issue_98_copy_dispositions_and_multi_source() -> Result<(), TestErr> {
    let (base, client, _srv) = spawn_state(ServerState::new("demo")).await?;
    let u = format!("{base}/bigquery/v2/projects/demo");

    run_query(&client, &u, "CREATE SCHEMA ds").await?;
    run_query(
        &client,
        &u,
        "CREATE TABLE ds.a AS SELECT 1 AS id UNION ALL SELECT 2",
    )
    .await?;
    run_query(
        &client,
        &u,
        "CREATE TABLE ds.b AS SELECT 3 AS id UNION ALL SELECT 4",
    )
    .await?;

    // Multi-source copy
    let (st, _) = run_copy(
        &client,
        &u,
        json!({
            "sourceTables": [
                { "projectId": "demo", "datasetId": "ds", "tableId": "a" },
                { "projectId": "demo", "datasetId": "ds", "tableId": "b" }
            ],
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "ab" }
        }),
    )
    .await?;
    assert!(st.is_success());
    let ab = run_query(&client, &u, "SELECT COUNT(*), SUM(id) FROM ds.ab").await?;
    assert_eq!(ab["rows"][0]["f"][0]["v"], "4");
    assert_eq!(ab["rows"][0]["f"][1]["v"], "10");

    // WRITE_EMPTY on non-empty destination fails with 409.
    let (st, _) = run_copy(
        &client,
        &u,
        json!({
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "a" },
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "ab" },
            "writeDisposition": "WRITE_EMPTY"
        }),
    )
    .await?;
    assert_eq!(st.as_u16(), 409);

    // WRITE_APPEND appends rows.
    let (st, _) = run_copy(
        &client,
        &u,
        json!({
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "a" },
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "ab" },
            "writeDisposition": "WRITE_APPEND"
        }),
    )
    .await?;
    assert!(st.is_success());
    let ab_app = run_query(&client, &u, "SELECT COUNT(*), SUM(id) FROM ds.ab").await?;
    assert_eq!(ab_app["rows"][0]["f"][0]["v"], "6");
    assert_eq!(ab_app["rows"][0]["f"][1]["v"], "13");

    // WRITE_TRUNCATE replaces rows.
    let (st, _) = run_copy(
        &client,
        &u,
        json!({
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "b" },
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "ab" },
            "writeDisposition": "WRITE_TRUNCATE"
        }),
    )
    .await?;
    assert!(st.is_success());
    let ab_trunc = run_query(&client, &u, "SELECT COUNT(*), SUM(id) FROM ds.ab").await?;
    assert_eq!(ab_trunc["rows"][0]["f"][0]["v"], "2");
    assert_eq!(ab_trunc["rows"][0]["f"][1]["v"], "7");

    Ok(())
}

#[tokio::test]
async fn issue_98_copy_self_empty_and_error_cases() -> Result<(), TestErr> {
    let (base, client, _srv) = spawn_state(ServerState::new("demo")).await?;
    let u = format!("{base}/bigquery/v2/projects/demo");

    run_query(&client, &u, "CREATE SCHEMA ds").await?;
    run_query(
        &client,
        &u,
        "CREATE TABLE ds.t AS SELECT 3 AS id UNION ALL SELECT 4",
    )
    .await?;
    run_query(&client, &u, "CREATE TABLE ds.empty_tbl (id INT64)").await?;

    // Self-copy with WRITE_APPEND doubles rows.
    let (st, _) = run_copy(
        &client,
        &u,
        json!({
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "t" },
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "t" },
            "writeDisposition": "WRITE_APPEND"
        }),
    )
    .await?;
    assert!(st.is_success());
    let doubled = run_query(&client, &u, "SELECT COUNT(*), SUM(id) FROM ds.t").await?;
    assert_eq!(doubled["rows"][0]["f"][0]["v"], "4");
    assert_eq!(doubled["rows"][0]["f"][1]["v"], "14");

    // CREATE_NEVER on missing destination fails with 404.
    let (st, _) = run_copy(
        &client,
        &u,
        json!({
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "t" },
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "no_such_dest" },
            "createDisposition": "CREATE_NEVER"
        }),
    )
    .await?;
    assert_eq!(st.as_u16(), 404);

    // Missing source fails with 404.
    let (st, _) = run_copy(
        &client,
        &u,
        json!({
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "no_such_src" },
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "should_not_exist" }
        }),
    )
    .await?;
    assert_eq!(st.as_u16(), 404);

    // Empty source copies schema with 0 rows.
    let (st, _) = run_copy(
        &client,
        &u,
        json!({
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "empty_tbl" },
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "empty_copy" }
        }),
    )
    .await?;
    assert!(st.is_success());
    let empty_cnt = run_query(&client, &u, "SELECT COUNT(*) FROM ds.empty_copy").await?;
    assert_eq!(empty_cnt["rows"][0]["f"][0]["v"], "0");

    Ok(())
}
