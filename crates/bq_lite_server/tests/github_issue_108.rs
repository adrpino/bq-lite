//! Regression tests for GitHub issue #108:
//! `jobs.cancel` must stop running queries/DML cooperatively, record a terminal `stopped` error,
//! prevent `finish_job` from overwriting the cancelled job record, and never commit cancelled DML.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bq_lite_core::{BqErrorKind, Engine, QueryResult};
use bq_lite_server::state::{JobRecord, JobScriptMeta, JobStatus};
use bq_lite_server::{build_router, ServerState};
use chrono::Utc;
use serde_json::{json, Value};
use tokio::net::TcpListener;

const PROJECT_PREFIX: &str = "/bigquery/v2/projects/local";

async fn spawn_server(state: ServerState) -> Result<String, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        let _ = axum::serve(listener, build_router(state)).await;
    });
    Ok(base)
}

async fn run_query(
    client: &reqwest::Client,
    base: &str,
    sql: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let resp = client
        .post(format!("{base}{PROJECT_PREFIX}/queries"))
        .json(&json!({ "query": sql, "useLegacySql": false }))
        .send()
        .await?;
    Ok(resp.json().await?)
}

async fn insert_query_job(
    client: &reqwest::Client,
    base: &str,
    sql: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let resp = client
        .post(format!("{base}{PROJECT_PREFIX}/jobs"))
        .json(&json!({ "configuration": { "query": { "query": sql, "useLegacySql": false } } }))
        .send()
        .await?;
    Ok(resp.json().await?)
}

fn assert_stopped_job(
    job: &Value,
    expected_end: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    assert_eq!(
        job.pointer("/status/state").and_then(Value::as_str),
        Some("DONE")
    );
    assert_eq!(
        job.pointer("/status/errorResult/reason")
            .and_then(Value::as_str),
        Some("stopped")
    );
    let end_time = job
        .pointer("/statistics/endTime")
        .and_then(Value::as_str)
        .ok_or("missing endTime")?
        .to_owned();
    if let Some(exp) = expected_end {
        assert_eq!(
            end_time, exp,
            "finish_job must not overwrite endTime of a cancelled job"
        );
    }
    Ok(end_time)
}

#[tokio::test]
async fn cancel_running_dml_stops_execution_preserves_stopped_status_and_rolls_back(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server(ServerState::new("local")).await?;
    let client = reqwest::Client::new();

    run_query(&client, &base, "CREATE SCHEMA ds").await?;
    run_query(
        &client,
        &base,
        "CREATE TABLE ds.t AS SELECT id, 0 AS v FROM UNNEST(GENERATE_ARRAY(1, 2500)) AS id",
    )
    .await?;

    let inserted = insert_query_job(
        &client,
        &base,
        "UPDATE ds.t AS t SET v = (SELECT COUNT(*) FROM ds.t b WHERE b.id <= t.id) WHERE TRUE",
    )
    .await?;
    assert_eq!(
        inserted.pointer("/status/state").and_then(Value::as_str),
        Some("RUNNING"),
        "slow correlated UPDATE should still be RUNNING after insert grace wait"
    );
    let job_id = inserted
        .pointer("/jobReference/jobId")
        .and_then(Value::as_str)
        .ok_or("missing jobId")?
        .to_owned();

    let cancel_resp: Value = client
        .post(format!("{base}{PROJECT_PREFIX}/jobs/{job_id}/cancel"))
        .send()
        .await?
        .json()
        .await?;
    let cancel_end_time = assert_stopped_job(cancel_resp.get("job").ok_or("missing job")?, None)?;

    tokio::time::sleep(Duration::from_millis(300)).await;

    let polled: Value = client
        .get(format!("{base}{PROJECT_PREFIX}/jobs/{job_id}"))
        .send()
        .await?
        .json()
        .await?;
    assert_stopped_job(&polled, Some(&cancel_end_time))?;

    let check = run_query(
        &client,
        &base,
        "SELECT COUNTIF(v > 0) AS updated, COUNT(*) AS total FROM ds.t",
    )
    .await?;
    assert_eq!(
        check.pointer("/rows/0/f/0/v").and_then(Value::as_str),
        Some("0")
    );
    assert_eq!(
        check.pointer("/rows/0/f/1/v").and_then(Value::as_str),
        Some("2500")
    );
    Ok(())
}

#[tokio::test]
async fn cancel_already_done_job_preserves_completed_status(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server(ServerState::new("local")).await?;
    let client = reqwest::Client::new();

    let inserted: Value = client
        .post(format!("{base}{PROJECT_PREFIX}/jobs"))
        .json(&json!({
            "configuration": {
                "query": {
                    "query": "SELECT 42 AS answer",
                    "useLegacySql": false
                }
            }
        }))
        .send()
        .await?
        .json()
        .await?;

    let job_id = inserted
        .pointer("/jobReference/jobId")
        .and_then(Value::as_str)
        .ok_or("missing jobId")?
        .to_owned();
    // A slow machine can answer `RUNNING` to the request that starts the job.
    client
        .get(format!(
            "{base}{PROJECT_PREFIX}/queries/{job_id}?timeoutMs=30000"
        ))
        .send()
        .await?;
    let inserted: Value = client
        .get(format!("{base}{PROJECT_PREFIX}/jobs/{job_id}"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        inserted.pointer("/status/state").and_then(Value::as_str),
        Some("DONE")
    );
    let orig_end = inserted
        .pointer("/statistics/endTime")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let cancel_resp: Value = client
        .post(format!("{base}{PROJECT_PREFIX}/jobs/{job_id}/cancel"))
        .send()
        .await?
        .json()
        .await?;

    assert_eq!(
        cancel_resp
            .pointer("/job/status/state")
            .and_then(Value::as_str),
        Some("DONE")
    );
    assert!(
        cancel_resp.pointer("/job/status/errorResult").is_none(),
        "cancelling an already-DONE job must not attach an errorResult"
    );
    assert_eq!(
        cancel_resp
            .pointer("/job/statistics/endTime")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        orig_end
    );
    Ok(())
}

#[test]
fn finish_job_does_not_overwrite_cancelled_job_record() {
    let state = ServerState::new("local");
    let now = Utc::now();
    let cancel_flag = state.start_running_job(JobRecord {
        job_id: "job_cancel_race".to_owned(),
        project_id: "local".to_owned(),
        location: "US".to_owned(),
        state: JobStatus::Running,
        created_at: now,
        started_at: Some(now),
        ended_at: None,
        result: None,
        error: None,
        total_bytes_processed: 0,
        query: Some("SELECT 1".to_owned()),
        configuration: None,
        load_output_rows: None,
        script_meta: JobScriptMeta::default(),
        query_progress: None,
        extract_stats: None,
    });
    assert!(!cancel_flag.load(Ordering::Acquire));

    let cancelled = state
        .cancel_running_job("job_cancel_race")
        .expect("job should exist");
    assert!(cancel_flag.load(Ordering::Acquire));
    assert_eq!(cancelled.state, JobStatus::Done);
    assert_eq!(
        cancelled.error.as_ref().map(|e| e.kind),
        Some(BqErrorKind::Stopped)
    );
    let cancel_ended_at = cancelled.ended_at;

    // A late finish_job call from the unwinding worker must be a no-op.
    state.finish_job(
        "job_cancel_race",
        Some(Arc::new(QueryResult::empty())),
        None,
        1234,
    );

    let rec = state
        .jobs
        .read()
        .get("job_cancel_race")
        .cloned()
        .expect("job should still exist");
    assert_eq!(rec.state, JobStatus::Done);
    assert_eq!(rec.ended_at, cancel_ended_at);
    assert!(rec.result.is_none());
    assert_eq!(
        rec.error.as_ref().map(|e| e.kind),
        Some(BqErrorKind::Stopped)
    );
    assert_eq!(rec.total_bytes_processed, 0);
}

#[test]
fn core_engine_cooperative_cancellation_stops_query_dml_and_script() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").expect("schema");
    eng.exec("CREATE TABLE ds.t AS SELECT id, 0 AS v FROM UNNEST(GENERATE_ARRAY(1, 50)) AS id")
        .expect("table");

    let flag = Arc::new(AtomicBool::new(true));
    eng.set_cancel_flag(Some(Arc::clone(&flag)));

    for sql in [
        "SELECT id FROM ds.t WHERE id > 0",
        "UPDATE ds.t SET v = 1 WHERE TRUE",
        "DELETE FROM ds.t WHERE id <= 10",
        "MERGE ds.t AS tgt USING (SELECT 1 AS id) AS src ON tgt.id = src.id WHEN MATCHED THEN UPDATE SET v = 9",
    ] {
        let err = eng.exec(sql).expect_err("should stop when cancel flag is set");
        assert_eq!(err.kind, BqErrorKind::Stopped, "sql={sql}");
    }

    let script_err = eng
        .exec_script("DECLARE x INT64 DEFAULT 1; UPDATE ds.t SET v = x WHERE TRUE;")
        .expect_err("script should stop when cancel flag is set");
    assert_eq!(script_err.kind, BqErrorKind::Stopped);

    // Clear flag and verify table was untouched.
    eng.set_cancel_flag(None);
    let qr = eng
        .exec("SELECT COUNTIF(v > 0), COUNT(*) FROM ds.t")
        .expect("verify");
    assert_eq!(qr.rows.len(), 1);
    assert_eq!(qr.rows[0][0].to_string(), "0");
    assert_eq!(qr.rows[0][1].to_string(), "50");
}
