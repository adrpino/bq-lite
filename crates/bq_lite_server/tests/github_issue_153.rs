//! Regression tests for GitHub issue #153:
//! A script (without `BEGIN TRANSACTION`) that fails on a later statement keeps the statements
//! that already ran, matching `BigQuery`. Open `BEGIN TRANSACTION` blocks roll back on unhandled
//! errors, single statements stay atomic, and `dryRun` never mutates live state.

use bq_lite_server::{build_router, ServerState};
use reqwest::{Client, StatusCode};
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
    Ok((
        format!("http://{addr}/bigquery/v2/projects/demo"),
        Client::new(),
        handle,
    ))
}

async fn post_query_raw(
    client: &Client,
    u: &str,
    body: JsonValue,
) -> Result<(StatusCode, JsonValue), TestErr> {
    let resp = client
        .post(format!("{u}/queries"))
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    Ok((status, resp.json().await?))
}

async fn post_query_ok(client: &Client, u: &str, sql: &str) -> Result<JsonValue, TestErr> {
    let (status, body) = post_query_raw(
        client,
        u,
        json!({ "useLegacySql": false, "query": sql, "timeoutMs": 30000 }),
    )
    .await?;
    assert!(
        status.is_success(),
        "expected success, got {status}: {body}"
    );
    Ok(body)
}

async fn submit_and_wait_job(
    client: &Client,
    u: &str,
    job_id: &str,
    sql: &str,
) -> Result<JsonValue, TestErr> {
    let resp = client
        .post(format!("{u}/jobs"))
        .json(&json!({
            "jobReference": { "projectId": "demo", "jobId": job_id, "location": "US" },
            "configuration": { "query": { "useLegacySql": false, "query": sql } }
        }))
        .send()
        .await?;
    assert!(
        resp.status().is_success(),
        "submit failed: {}",
        resp.status()
    );
    let _ = client
        .get(format!("{u}/queries/{job_id}?timeoutMs=30000"))
        .send()
        .await?;
    let job: JsonValue = client
        .get(format!("{u}/jobs/{job_id}"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        job.pointer("/status/state").and_then(JsonValue::as_str),
        Some("DONE")
    );
    Ok(job)
}

async fn seed_ds(client: &Client, u: &str) -> Result<(), TestErr> {
    let resp = client
        .post(format!("{u}/datasets"))
        .json(&json!({ "datasetReference": { "datasetId": "ds" } }))
        .send()
        .await?;
    assert!(resp.status().is_success());
    post_query_ok(
        client,
        u,
        "CREATE TABLE ds.a (x INT64);
         CREATE TABLE ds.b (x INT64);
         CREATE TABLE ds.c_base (x INT64);
         CREATE VIEW ds.c AS SELECT x FROM ds.c_base;",
    )
    .await?;
    Ok(())
}

async fn list_table_names(client: &Client, u: &str) -> Result<Vec<String>, TestErr> {
    let qr = post_query_ok(
        client,
        u,
        "SELECT table_name FROM ds.INFORMATION_SCHEMA.TABLES ORDER BY table_name",
    )
    .await?;
    let rows = qr
        .get("rows")
        .and_then(JsonValue::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            r.pointer("/f/0/v")
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        })
        .collect())
}

const REPRO_SCRIPT: &str = "DROP TABLE IF EXISTS ds.a;
DROP TABLE IF EXISTS ds.b;
DROP TABLE IF EXISTS ds.c;";

#[tokio::test]
async fn issue_153_async_job_script_keeps_earlier_statements_and_reports_child_jobs(
) -> Result<(), TestErr> {
    let (u, client, srv) = spawn_state(ServerState::new("demo")).await?;
    seed_ds(&client, &u).await?;

    let job = submit_and_wait_job(&client, &u, "repro_153_async", REPRO_SCRIPT).await?;
    assert_eq!(
        job.pointer("/status/errorResult/reason")
            .and_then(JsonValue::as_str),
        Some("invalidQuery")
    );
    assert_eq!(list_table_names(&client, &u).await?, vec!["c", "c_base"]);

    let children: JsonValue = client
        .get(format!("{u}/jobs?parentJobId=repro_153_async"))
        .send()
        .await?
        .json()
        .await?;
    let arr = children["jobs"].as_array().ok_or("missing child jobs")?;
    assert_eq!(arr.len(), 3);
    assert_eq!(
        arr.iter()
            .filter(|j| j["status"]["errorResult"].is_null())
            .count(),
        2
    );
    assert_eq!(
        arr.iter()
            .filter(|j| j["status"]["errorResult"].is_object())
            .count(),
        1
    );

    srv.abort();
    Ok(())
}

#[tokio::test]
async fn issue_153_sync_query_script_keeps_earlier_statements() -> Result<(), TestErr> {
    let (u, client, srv) = spawn_state(ServerState::new("demo")).await?;
    seed_ds(&client, &u).await?;

    let (status, err_body) = post_query_raw(
        &client,
        &u,
        json!({ "useLegacySql": false, "query": REPRO_SCRIPT }),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        err_body.pointer("/error/code").and_then(JsonValue::as_u64),
        Some(400)
    );
    assert_eq!(
        err_body
            .pointer("/error/errors/0/reason")
            .and_then(JsonValue::as_str),
        Some("invalidQuery")
    );
    assert_eq!(list_table_names(&client, &u).await?, vec!["c", "c_base"]);

    srv.abort();
    Ok(())
}

#[tokio::test]
async fn issue_153_dml_ddl_temp_and_begin_end_block_semantics() -> Result<(), TestErr> {
    let (u, client, srv) = spawn_state(ServerState::new("demo")).await?;
    seed_ds(&client, &u).await?;

    // Mixed DDL + DML + TEMP TABLE: permanent table and rows stay, temp table is cleaned up.
    let (status, _) = post_query_raw(
        &client,
        &u,
        json!({
            "useLegacySql": false,
            "query": "CREATE TABLE ds.keep_me (v INT64);
                      INSERT INTO ds.keep_me VALUES (1), (2);
                      CREATE TEMP TABLE tmp_only AS SELECT 99 AS k;
                      SELECT * FROM ds.does_not_exist;"
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let cnt = post_query_ok(&client, &u, "SELECT SUM(v) FROM ds.keep_me").await?;
    assert_eq!(cnt["rows"][0]["f"][0]["v"], "3");
    let (tmp_status, _) = post_query_raw(
        &client,
        &u,
        json!({ "useLegacySql": false, "query": "SELECT * FROM tmp_only" }),
    )
    .await?;
    assert!(!tmp_status.is_success());

    // Single procedural BEGIN ... END block (no BEGIN TRANSACTION) also keeps earlier statements.
    let (blk_status, _) = post_query_raw(
        &client,
        &u,
        json!({
            "useLegacySql": false,
            "query": "BEGIN DROP TABLE IF EXISTS ds.a; DROP TABLE IF EXISTS ds.c; END;"
        }),
    )
    .await?;
    assert_eq!(blk_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        list_table_names(&client, &u).await?,
        vec!["b", "c", "c_base", "keep_me"]
    );

    srv.abort();
    Ok(())
}

#[tokio::test]
async fn issue_153_transaction_rolls_back_while_pre_tx_and_committed_survive() -> Result<(), TestErr>
{
    let (u, client, srv) = spawn_state(ServerState::new("demo")).await?;
    seed_ds(&client, &u).await?;

    // Unhandled error inside BEGIN TRANSACTION rolls back everything inside the transaction.
    let job1 = submit_and_wait_job(
        &client,
        &u,
        "tx_rollback_153",
        "BEGIN TRANSACTION;
         DROP TABLE IF EXISTS ds.a;
         DROP TABLE IF EXISTS ds.b;
         DROP TABLE IF EXISTS ds.c;
         COMMIT TRANSACTION;",
    )
    .await?;
    assert!(job1.pointer("/status/errorResult").is_some());
    assert_eq!(
        list_table_names(&client, &u).await?,
        vec!["a", "b", "c", "c_base"]
    );

    // Statement before BEGIN TRANSACTION stays applied; statement inside failing tx rolls back.
    let (status, _) = post_query_raw(
        &client,
        &u,
        json!({
            "useLegacySql": false,
            "query": "DROP TABLE IF EXISTS ds.a;
                      BEGIN TRANSACTION;
                      DROP TABLE IF EXISTS ds.b;
                      DROP TABLE IF EXISTS ds.c;
                      COMMIT TRANSACTION;"
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        list_table_names(&client, &u).await?,
        vec!["b", "c", "c_base"]
    );

    // Caught exception inside BEGIN TRANSACTION lets COMMIT persist.
    post_query_ok(
        &client,
        &u,
        "BEGIN TRANSACTION;
         DROP TABLE IF EXISTS ds.b;
         BEGIN
           DROP TABLE IF EXISTS ds.c;
         EXCEPTION WHEN ERROR THEN
           SELECT @@error.message;
         END;
         COMMIT TRANSACTION;",
    )
    .await?;
    assert_eq!(list_table_names(&client, &u).await?, vec!["c", "c_base"]);

    srv.abort();
    Ok(())
}

#[tokio::test]
async fn issue_153_single_statement_and_dry_run_remain_atomic() -> Result<(), TestErr> {
    let (u, client, srv) = spawn_state(ServerState::new("demo")).await?;
    seed_ds(&client, &u).await?;

    // Single ALTER TABLE with a failing second action must not leave the table renamed.
    let (alter_status, _) = post_query_raw(
        &client,
        &u,
        json!({
            "useLegacySql": false,
            "query": "ALTER TABLE ds.a RENAME TO a_renamed, DROP COLUMN missing_col;"
        }),
    )
    .await?;
    assert!(!alter_status.is_success());
    assert_eq!(
        list_table_names(&client, &u).await?,
        vec!["a", "b", "c", "c_base"]
    );

    // dryRun on a script that drops tables and then fails must not mutate live state.
    let (dry_status, _) = post_query_raw(
        &client,
        &u,
        json!({
            "useLegacySql": false,
            "dryRun": true,
            "query": REPRO_SCRIPT
        }),
    )
    .await?;
    assert_eq!(dry_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        list_table_names(&client, &u).await?,
        vec!["a", "b", "c", "c_base"]
    );

    srv.abort();
    Ok(())
}

#[tokio::test]
async fn issue_153_failed_script_mutations_persist_across_restart() -> Result<(), TestErr> {
    let tmp = tempfile::tempdir()?;
    let data_dir = tmp.path().to_path_buf();

    {
        let state = ServerState::with_data_dir("demo", data_dir.clone())?;
        let (u, client, srv) = spawn_state(state).await?;
        seed_ds(&client, &u).await?;

        // Sync query failing script persists dropped `a` and `b`.
        let (status, _) = post_query_raw(
            &client,
            &u,
            json!({ "useLegacySql": false, "query": REPRO_SCRIPT }),
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(list_table_names(&client, &u).await?, vec!["c", "c_base"]);

        // Async job failing script persists created table `async_kept`.
        let job = submit_and_wait_job(
            &client,
            &u,
            "async_persist_153",
            "CREATE TABLE ds.async_kept (x INT64); DROP TABLE IF EXISTS ds.c;",
        )
        .await?;
        assert!(job.pointer("/status/errorResult").is_some());
        assert_eq!(
            list_table_names(&client, &u).await?,
            vec!["async_kept", "c", "c_base"]
        );

        drop(client);
        srv.abort();
        let _ = srv.await;
    }

    {
        let reopened = ServerState::with_data_dir("demo", data_dir)?;
        let (u, client, srv) = spawn_state(reopened).await?;
        assert_eq!(
            list_table_names(&client, &u).await?,
            vec!["async_kept", "c", "c_base"]
        );
        drop(client);
        srv.abort();
        let _ = srv.await;
    }

    Ok(())
}
