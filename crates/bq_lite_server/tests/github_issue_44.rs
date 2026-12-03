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

async fn post_query(client: &Client, u: &str, sql: &str) -> Result<JsonValue, TestErr> {
    let resp = client
        .post(format!("{u}/queries"))
        .json(&json!({ "useLegacySql": false, "query": sql, "timeoutMs": 30000 }))
        .send()
        .await?;
    let status = resp.status();
    let body: JsonValue = resp.json().await?;
    if !status.is_success() {
        return Err(format!("query failed ({status}): {body}").into());
    }
    Ok(body)
}

async fn create_dataset(client: &Client, u: &str, dataset_id: &str) -> Result<(), TestErr> {
    let resp = client
        .post(format!("{u}/datasets"))
        .json(&json!({ "datasetReference": { "projectId": "demo", "datasetId": dataset_id } }))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(format!("create dataset {dataset_id} failed: {}", resp.status()).into());
    }
    Ok(())
}

async fn verify_all_merged_objects(client: &Client, u: &str) -> Result<(), TestErr> {
    let slow_cnt = post_query(client, u, "SELECT n FROM ds.slow_script").await?;
    let n_val: i64 = slow_cnt
        .pointer("/rows/0/f/0/v")
        .and_then(JsonValue::as_str)
        .unwrap_or("0")
        .parse()?;
    assert!(n_val > 0, "expected positive count in ds.slow_script");

    let other_v = post_query(client, u, "SELECT x FROM other.v").await?;
    assert_eq!(
        other_v.pointer("/rows/0/f/0/v").and_then(JsonValue::as_str),
        Some("1")
    );
    let same_v = post_query(client, u, "SELECT y FROM ds.v_same").await?;
    assert_eq!(
        same_v.pointer("/rows/0/f/0/v").and_then(JsonValue::as_str),
        Some("2")
    );
    let fast_t = post_query(client, u, "SELECT k FROM other.t_fast").await?;
    assert_eq!(
        fast_t.pointer("/rows/0/f/0/v").and_then(JsonValue::as_str),
        Some("99")
    );
    let from_script = post_query(client, u, "SELECT z FROM other.from_script").await?;
    assert_eq!(
        from_script
            .pointer("/rows/0/f/0/v")
            .and_then(JsonValue::as_str),
        Some("7")
    );
    Ok(())
}

#[tokio::test]
async fn issue_44_slow_script_does_not_block_concurrent_views_or_disjoint_ddl(
) -> Result<(), TestErr> {
    let (base, client, srv) = spawn_state(ServerState::new("demo")).await?;
    let u = format!("{base}/bigquery/v2/projects/demo");

    create_dataset(&client, &u, "ds").await?;
    create_dataset(&client, &u, "other").await?;

    let slow_script = concat!(
        "DECLARE sql_text STRING; ",
        "SET sql_text = \"CREATE OR REPLACE TABLE ds.slow_script AS ",
        "SELECT COUNT(*) AS n FROM UNNEST(GENERATE_ARRAY(1, 1500)) a ",
        "CROSS JOIN UNNEST(GENERATE_ARRAY(1, 1500)) b WHERE MOD(a * b, 7) = 3\"; ",
        "EXECUTE IMMEDIATE sql_text;"
    );

    let job_resp: JsonValue = client
        .post(format!("{u}/jobs"))
        .json(&json!({
            "jobReference": { "jobId": "slow-script-44" },
            "configuration": { "query": { "useLegacySql": false, "query": slow_script } }
        }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(job_resp["status"]["state"], "RUNNING");

    // While the slow script is still running, all of these must finish immediately without blocking:
    let t_fast = Instant::now();
    let sel = post_query(&client, &u, "SELECT 1").await?;
    assert_eq!(sel["rows"][0]["f"][0]["v"], "1");

    // 1. CREATE OR REPLACE VIEW in an unrelated dataset (exact #44 repro)
    post_query(
        &client,
        &u,
        "CREATE OR REPLACE VIEW other.v AS SELECT 1 AS x",
    )
    .await?;

    // 2. CREATE OR REPLACE VIEW in the SAME dataset as the running script
    post_query(
        &client,
        &u,
        "CREATE OR REPLACE VIEW ds.v_same AS SELECT 2 AS y",
    )
    .await?;

    // 3. Plain CTAS in another dataset
    post_query(&client, &u, "CREATE TABLE other.t_fast AS SELECT 99 AS k").await?;

    // 4. Another concurrent multi-statement script using a TEMP TABLE
    post_query(
        &client,
        &u,
        "CREATE TEMP TABLE tmp AS SELECT 7 AS z; CREATE OR REPLACE TABLE other.from_script AS SELECT z FROM tmp;",
    )
    .await?;

    let fast_elapsed = t_fast.elapsed();
    assert!(
        fast_elapsed < Duration::from_secs(1),
        "Concurrent SELECT/VIEW/script blocked on slow script: {fast_elapsed:?}"
    );

    // Wait for the slow script to finish and verify that its commit merges cleanly without
    // clobbering any of the concurrently created views or tables.
    let done: JsonValue = client
        .get(format!("{u}/queries/slow-script-44?timeoutMs=30000"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(done["jobComplete"], true);

    verify_all_merged_objects(&client, &u).await?;
    srv.abort();
    Ok(())
}

#[tokio::test]
async fn issue_44_conflicting_concurrent_writes_to_same_table_serialize_without_lost_updates(
) -> Result<(), TestErr> {
    let (base, client, srv) = spawn_state(ServerState::new("demo")).await?;
    let u = format!("{base}/bigquery/v2/projects/demo");

    create_dataset(&client, &u, "ds").await?;
    post_query(&client, &u, "CREATE TABLE ds.counter (id INT64)").await?;

    let mut handles = Vec::new();
    for i in 1_i64..=12 {
        let c = client.clone();
        let url = u.clone();
        handles.push(tokio::spawn(async move {
            post_query(&c, &url, &format!("INSERT INTO ds.counter VALUES ({i})")).await
        }));
    }
    for h in handles {
        h.await??;
    }

    let check = post_query(
        &client,
        &u,
        "SELECT COUNT(*) AS cnt, SUM(id) AS total FROM ds.counter",
    )
    .await?;
    assert_eq!(check["rows"][0]["f"][0]["v"], "12");
    assert_eq!(check["rows"][0]["f"][1]["v"], "78");

    srv.abort();
    Ok(())
}

#[tokio::test]
async fn issue_44_concurrent_dataset_drop_detects_conflict_and_does_not_resurrect_dataset(
) -> Result<(), TestErr> {
    let (base, client, srv) = spawn_state(ServerState::new("demo")).await?;
    let u = format!("{base}/bigquery/v2/projects/demo");

    create_dataset(&client, &u, "ds").await?;

    let slow_script = concat!(
        "DECLARE sql_text STRING; ",
        "SET sql_text = \"CREATE OR REPLACE TABLE ds.t_late AS ",
        "SELECT COUNT(*) AS n FROM UNNEST(GENERATE_ARRAY(1, 1500)) a ",
        "CROSS JOIN UNNEST(GENERATE_ARRAY(1, 1500)) b WHERE MOD(a * b, 7) = 3\"; ",
        "EXECUTE IMMEDIATE sql_text;"
    );

    let job_resp: JsonValue = client
        .post(format!("{u}/jobs"))
        .json(&json!({
            "jobReference": { "jobId": "slow-drop-conflict" },
            "configuration": { "query": { "useLegacySql": false, "query": slow_script } }
        }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(job_resp["status"]["state"], "RUNNING");

    // Drop the dataset while the script is mid-flight.
    let t_drop = Instant::now();
    post_query(&client, &u, "DROP SCHEMA ds CASCADE").await?;
    assert!(
        t_drop.elapsed() < Duration::from_secs(1),
        "DROP SCHEMA blocked on slow script: {:?}",
        t_drop.elapsed()
    );

    // Wait for the slow script job to reach DONE; it must fail on retry instead of resurrecting ds.
    let _ = client
        .get(format!("{u}/queries/slow-drop-conflict?timeoutMs=30000"))
        .send()
        .await?;
    let final_job: JsonValue = client
        .get(format!("{u}/jobs/slow-drop-conflict"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(final_job["status"]["state"], "DONE");
    assert!(
        final_job["status"]["errorResult"].is_object(),
        "Expected slow script to fail after concurrent DROP SCHEMA, got: {final_job}"
    );

    // Confirm dataset `ds` stayed dropped.
    let get_ds = client.get(format!("{u}/datasets/ds")).send().await?;
    assert_eq!(get_ds.status(), reqwest::StatusCode::NOT_FOUND);

    srv.abort();
    Ok(())
}
