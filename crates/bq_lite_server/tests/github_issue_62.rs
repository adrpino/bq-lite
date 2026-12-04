//! Regression tests for GitHub issue #62:
//! "Running query jobs report no progress: statistics.query.timeline and queryPlan are never returned"

use std::time::{Duration, Instant};

use bq_lite_server::{build_router, ServerState};
use reqwest::Client;
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;

type TestErr = Box<dyn std::error::Error + Send + Sync>;

async fn spawn_server() -> Result<(String, Client, tokio::task::JoinHandle<()>), TestErr> {
    let state = ServerState::new("demo");
    let app = build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((format!("http://{addr}"), Client::new(), handle))
}

async fn submit_job(
    client: &Client,
    base: &str,
    job_id: &str,
    sql: &str,
    dry_run: bool,
) -> Result<JsonValue, TestErr> {
    let mut cfg = json!({ "query": { "query": sql, "useLegacySql": false } });
    if dry_run {
        if let Some(obj) = cfg.as_object_mut() {
            obj.insert("dryRun".to_owned(), json!(true));
        }
    }
    let resp = client
        .post(format!("{base}/bigquery/v2/projects/demo/jobs"))
        .json(&json!({
            "jobReference": { "projectId": "demo", "jobId": job_id, "location": "US" },
            "configuration": cfg,
        }))
        .send()
        .await?;
    assert!(
        resp.status().is_success(),
        "submit status={}",
        resp.status()
    );
    Ok(resp.json().await?)
}

async fn wait_job_done(client: &Client, base: &str, job_id: &str) -> Result<JsonValue, TestErr> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let body: JsonValue = client
            .get(format!("{base}/bigquery/v2/projects/demo/jobs/{job_id}"))
            .send()
            .await?
            .json()
            .await?;
        if body.pointer("/status/state").and_then(JsonValue::as_str) == Some("DONE") {
            return Ok(body);
        }
        assert!(Instant::now() < deadline, "timed out waiting for {job_id}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn issue_62_running_and_done_query_reports_timeline_and_query_plan() -> Result<(), TestErr> {
    let (base, client, _handle) = spawn_server().await?;
    let sql = "SELECT COUNT(*) AS n \
               FROM UNNEST(GENERATE_ARRAY(1, 1500)) a \
               CROSS JOIN UNNEST(GENERATE_ARRAY(1, 1000)) b \
               WHERE MOD(a * b, 7) = 3";
    let initial = submit_job(&client, &base, "slow_62", sql, false).await?;

    let mut saw_running_progress = false;
    let mut max_running_samples = 0usize;
    let mut final_body = initial;
    let deadline = Instant::now() + Duration::from_secs(30);

    loop {
        let state = final_body
            .pointer("/status/state")
            .and_then(JsonValue::as_str);
        if state == Some("RUNNING") {
            let tl = final_body
                .pointer("/statistics/query/timeline")
                .and_then(JsonValue::as_array)
                .ok_or("RUNNING job missing statistics.query.timeline")?;
            let plan = final_body
                .pointer("/statistics/query/queryPlan")
                .and_then(JsonValue::as_array)
                .ok_or("RUNNING job missing statistics.query.queryPlan")?;
            assert_ne!(tl.len(), 0);
            assert_ne!(plan.len(), 0);
            saw_running_progress = true;
            max_running_samples = max_running_samples.max(tl.len());
        } else if state == Some("DONE") {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for slow_62");
        tokio::time::sleep(Duration::from_millis(250)).await;
        final_body = client
            .get(format!("{base}/bigquery/v2/projects/demo/jobs/slow_62"))
            .send()
            .await?
            .json()
            .await?;
    }

    assert!(saw_running_progress, "expected at least one RUNNING poll");
    assert_done_plan_and_timeline(&final_body, max_running_samples)
}

fn assert_done_plan_and_timeline(
    final_body: &JsonValue,
    max_running_samples: usize,
) -> Result<(), TestErr> {
    let done_tl = final_body
        .pointer("/statistics/query/timeline")
        .and_then(JsonValue::as_array)
        .ok_or("DONE job missing timeline")?;
    let done_plan = final_body
        .pointer("/statistics/query/queryPlan")
        .and_then(JsonValue::as_array)
        .ok_or("DONE job missing queryPlan")?;
    assert!(done_tl.len() >= max_running_samples);
    assert_eq!(done_plan.len(), 4);
    let stage_names: Vec<Option<&str>> = done_plan
        .iter()
        .map(|s| s.get("name").and_then(JsonValue::as_str))
        .collect();
    assert_eq!(
        stage_names,
        vec![
            Some("S00: Input"),
            Some("S01: Join+"),
            Some("S02: Aggregate"),
            Some("S03: Output"),
        ]
    );
    for stage in done_plan {
        assert_eq!(
            stage.get("status").and_then(JsonValue::as_str),
            Some("COMPLETE")
        );
        assert!(stage.get("startMs").is_some());
        assert!(stage.get("endMs").is_some());
        assert_eq!(
            stage.get("completedParallelInputs"),
            stage.get("parallelInputs")
        );
    }
    assert_eq!(
        done_plan
            .get(3)
            .and_then(|s| s.get("recordsWritten"))
            .and_then(JsonValue::as_str),
        Some("1")
    );
    let last_sample = done_tl.last().ok_or("empty timeline")?;
    assert_eq!(
        last_sample.get("pendingUnits").and_then(JsonValue::as_str),
        Some("0")
    );
    assert_eq!(
        last_sample.get("activeUnits").and_then(JsonValue::as_str),
        Some("0")
    );
    Ok(())
}

#[tokio::test]
async fn issue_62_script_child_jobs_dry_run_and_failed_query() -> Result<(), TestErr> {
    let (base, client, _handle) = spawn_server().await?;

    // 1. Dry run carries neither timeline nor queryPlan
    let dry = submit_job(&client, &base, "dry_62", "SELECT 1 AS a", true).await?;
    assert!(dry.pointer("/statistics/query/timeline").is_none());
    assert!(dry.pointer("/statistics/query/queryPlan").is_none());

    // 2. Non-query DDL carries neither timeline nor queryPlan
    submit_job(&client, &base, "ddl_62", "CREATE SCHEMA ds62", false).await?;
    let ddl_done = wait_job_done(&client, &base, "ddl_62").await?;
    assert!(ddl_done.pointer("/statistics/query/timeline").is_none());
    assert!(ddl_done.pointer("/statistics/query/queryPlan").is_none());

    // 3. Script child query jobs carry timeline and queryPlan
    submit_job(
        &client,
        &base,
        "script_62",
        "CREATE TABLE ds62.t AS SELECT 1 AS id; SELECT COUNT(*) FROM ds62.t;",
        false,
    )
    .await?;
    let _ = wait_job_done(&client, &base, "script_62").await?;
    let children: JsonValue = client
        .get(format!(
            "{base}/bigquery/v2/projects/demo/jobs?parentJobId=script_62"
        ))
        .send()
        .await?
        .json()
        .await?;
    let child_arr = children
        .get("jobs")
        .and_then(JsonValue::as_array)
        .ok_or("missing child jobs")?;
    assert_eq!(child_arr.len(), 2);
    for child in child_arr {
        assert!(child.pointer("/statistics/query/timeline").is_some());
        assert!(child.pointer("/statistics/query/queryPlan").is_some());
    }

    // 4. Failed query records FAILED stage
    submit_job(
        &client,
        &base,
        "fail_62",
        "SELECT * FROM ds62.does_not_exist",
        false,
    )
    .await?;
    let fail_done = wait_job_done(&client, &base, "fail_62").await?;
    let fail_stages = fail_done
        .pointer("/statistics/query/queryPlan")
        .and_then(JsonValue::as_array)
        .ok_or("failed query missing queryPlan")?;
    assert!(fail_stages
        .iter()
        .any(|s| s.get("status").and_then(JsonValue::as_str) == Some("FAILED")));
    Ok(())
}
