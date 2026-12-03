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
) -> Result<JsonValue, TestErr> {
    let resp = client
        .post(format!("{base}/bigquery/v2/projects/demo/jobs"))
        .json(&json!({
            "jobReference": { "projectId": "demo", "jobId": job_id, "location": "US" },
            "configuration": { "query": { "query": sql, "useLegacySql": false } }
        }))
        .send()
        .await?;
    assert!(
        resp.status().is_success(),
        "submit_job status={}",
        resp.status()
    );
    Ok(resp.json().await?)
}

async fn wait_job_done(client: &Client, base: &str, job_id: &str) -> Result<JsonValue, TestErr> {
    let deadline = Instant::now() + Duration::from_secs(15);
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
        assert!(
            Instant::now() < deadline,
            "timed out waiting for job {job_id}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn list_child_jobs(
    client: &Client,
    base: &str,
    parent_job_id: &str,
) -> Result<Vec<JsonValue>, TestErr> {
    let body: JsonValue = client
        .get(format!(
            "{base}/bigquery/v2/projects/demo/jobs?parentJobId={parent_job_id}"
        ))
        .send()
        .await?
        .json()
        .await?;
    Ok(body
        .get("jobs")
        .and_then(JsonValue::as_array)
        .cloned()
        .unwrap_or_default())
}

fn assert_child_job(child: &JsonValue, parent_id: &str, expected_type: &str, expected_line: u64) {
    assert_ne!(
        child
            .pointer("/jobReference/jobId")
            .and_then(JsonValue::as_str),
        Some(parent_id),
        "parentJobId filter must not return the parent itself"
    );
    assert_eq!(
        child.pointer("/status/state").and_then(JsonValue::as_str),
        Some("DONE")
    );
    assert_eq!(
        child
            .pointer("/statistics/parentJobId")
            .and_then(JsonValue::as_str),
        Some(parent_id)
    );
    assert_eq!(
        child
            .pointer("/statistics/query/statementType")
            .and_then(JsonValue::as_str),
        Some(expected_type)
    );
    assert!(child.pointer("/statistics/startTime").is_some());
    assert!(child.pointer("/statistics/endTime").is_some());
    assert!(child.pointer("/statistics/totalSlotMs").is_some());
    assert_eq!(
        child
            .pointer("/statistics/scriptStatistics/stackFrames/0/startLine")
            .and_then(JsonValue::as_u64),
        Some(expected_line)
    );
}

#[tokio::test]
async fn script_creates_child_jobs_with_statement_types_timings_and_parent_filter(
) -> Result<(), TestErr> {
    let (base, client, handle) = spawn_server().await?;
    let sql = concat!(
        "CREATE TEMP TABLE t1 AS SELECT n FROM UNNEST(GENERATE_ARRAY(1, 500)) AS n;\n",
        "CREATE TEMP TABLE t2 AS\n",
        "  SELECT COUNT(*) AS c\n",
        "  FROM UNNEST(GENERATE_ARRAY(1, 50)) a CROSS JOIN UNNEST(GENERATE_ARRAY(1, 50)) b\n",
        "  WHERE MOD(a * b, 7) = 3;\n",
        "SELECT (SELECT COUNT(*) FROM t1) AS rows_t1, (SELECT c FROM t2) AS c;"
    );

    let _ = submit_job(&client, &base, "script_parent", sql).await?;
    let parent = wait_job_done(&client, &base, "script_parent").await?;

    assert_eq!(
        parent
            .pointer("/statistics/query/statementType")
            .and_then(JsonValue::as_str),
        Some("SCRIPT")
    );
    assert_eq!(
        parent
            .pointer("/statistics/numChildJobs")
            .and_then(JsonValue::as_str),
        Some("3")
    );
    assert!(parent.pointer("/statistics/startTime").is_some());
    assert!(parent.pointer("/statistics/endTime").is_some());
    assert!(parent.pointer("/statistics/totalSlotMs").is_some());

    let children = list_child_jobs(&client, &base, "script_parent").await?;
    assert_eq!(children.len(), 3);
    let expected = [
        ("CREATE_TABLE_AS_SELECT", 1_u64),
        ("CREATE_TABLE_AS_SELECT", 2_u64),
        ("SELECT", 6_u64),
    ];
    for (child, (ty, line)) in children.iter().zip(expected) {
        assert_child_job(child, "script_parent", ty, line);
    }

    // Listing without parentJobId returns only top-level jobs (parent, not children).
    let top_level: JsonValue = client
        .get(format!("{base}/bigquery/v2/projects/demo/jobs"))
        .send()
        .await?
        .json()
        .await?;
    let top_jobs = top_level
        .get("jobs")
        .and_then(JsonValue::as_array)
        .cloned()
        .unwrap_or_default();
    assert_eq!(top_jobs.len(), 1);
    assert_eq!(
        top_jobs[0]
            .pointer("/jobReference/jobId")
            .and_then(JsonValue::as_str),
        Some("script_parent")
    );

    assert_eq!(
        list_child_jobs(&client, &base, "does_not_exist").await?,
        Vec::<JsonValue>::new()
    );

    handle.abort();
    Ok(())
}

#[tokio::test]
async fn script_child_jobs_are_visible_while_running() -> Result<(), TestErr> {
    let (base, client, handle) = spawn_server().await?;
    let sql = concat!(
        "CREATE TEMP TABLE t1 AS SELECT n FROM UNNEST(GENERATE_ARRAY(1, 100)) AS n;\n",
        "CREATE TEMP TABLE t2 AS\n",
        "  SELECT COUNT(*) AS c\n",
        "  FROM UNNEST(GENERATE_ARRAY(1, 1200)) a CROSS JOIN UNNEST(GENERATE_ARRAY(1, 1200)) b\n",
        "  WHERE MOD(a * b, 7) = 3;\n",
        "SELECT COUNT(*) FROM t1;"
    );

    let initial = submit_job(&client, &base, "slow_script", sql).await?;
    let mut saw_running_child = false;
    if initial.pointer("/status/state").and_then(JsonValue::as_str) == Some("RUNNING") {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let children = list_child_jobs(&client, &base, "slow_script").await?;
            if children
                .iter()
                .any(|c| c.pointer("/status/state").and_then(JsonValue::as_str) == Some("RUNNING"))
            {
                saw_running_child = true;
                break;
            }
            let parent: JsonValue = client
                .get(format!("{base}/bigquery/v2/projects/demo/jobs/slow_script"))
                .send()
                .await?
                .json()
                .await?;
            if parent.pointer("/status/state").and_then(JsonValue::as_str) == Some("DONE") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    let parent = wait_job_done(&client, &base, "slow_script").await?;
    assert_eq!(
        parent
            .pointer("/statistics/numChildJobs")
            .and_then(JsonValue::as_str),
        Some("3")
    );
    let children = list_child_jobs(&client, &base, "slow_script").await?;
    assert_eq!(children.len(), 3);
    assert!(children
        .iter()
        .all(|c| c.pointer("/status/state").and_then(JsonValue::as_str) == Some("DONE")));
    if initial.pointer("/status/state").and_then(JsonValue::as_str) == Some("RUNNING") {
        assert!(
            saw_running_child,
            "expected to observe a RUNNING child job while parent script was still RUNNING"
        );
    }

    handle.abort();
    Ok(())
}

#[tokio::test]
async fn execute_immediate_emits_child_jobs_with_nested_stack_frames() -> Result<(), TestErr> {
    let (base, client, handle) = spawn_server().await?;
    let sql = concat!(
        "DECLARE x INT64 DEFAULT 42;\n",
        "EXECUTE IMMEDIATE 'CREATE TEMP TABLE dyn AS SELECT 42 AS v';\n",
        "EXECUTE IMMEDIATE 'SELECT v FROM dyn';"
    );

    let _ = submit_job(&client, &base, "exec_imm_parent", sql).await?;
    let parent = wait_job_done(&client, &base, "exec_imm_parent").await?;

    assert_eq!(
        parent
            .pointer("/statistics/query/statementType")
            .and_then(JsonValue::as_str),
        Some("SCRIPT")
    );
    assert_eq!(
        parent
            .pointer("/statistics/numChildJobs")
            .and_then(JsonValue::as_str),
        Some("2")
    );

    let children = list_child_jobs(&client, &base, "exec_imm_parent").await?;
    assert_eq!(children.len(), 2);
    assert_eq!(
        children[0]
            .pointer("/statistics/query/statementType")
            .and_then(JsonValue::as_str),
        Some("CREATE_TABLE_AS_SELECT")
    );
    assert_eq!(
        children[1]
            .pointer("/statistics/query/statementType")
            .and_then(JsonValue::as_str),
        Some("SELECT")
    );
    // Inner frame is dynamic SQL (line 1); outer frame is EXECUTE IMMEDIATE line (line 2 / 3).
    assert_eq!(
        children[0]
            .pointer("/statistics/scriptStatistics/stackFrames/1/startLine")
            .and_then(JsonValue::as_u64),
        Some(2)
    );
    assert_eq!(
        children[1]
            .pointer("/statistics/scriptStatistics/stackFrames/1/startLine")
            .and_then(JsonValue::as_u64),
        Some(3)
    );

    handle.abort();
    Ok(())
}

#[tokio::test]
async fn failing_statement_records_error_on_child_and_parent() -> Result<(), TestErr> {
    let (base, client, handle) = spawn_server().await?;
    let sql = concat!(
        "SELECT 1 AS ok;\n",
        "SELECT 1 / 0 AS boom;\n",
        "SELECT 2 AS never_runs;"
    );

    let _ = submit_job(&client, &base, "failing_script", sql).await?;
    let parent = wait_job_done(&client, &base, "failing_script").await?;

    assert!(parent.pointer("/status/errorResult").is_some());
    assert_eq!(
        parent
            .pointer("/statistics/numChildJobs")
            .and_then(JsonValue::as_str),
        Some("2")
    );

    let children = list_child_jobs(&client, &base, "failing_script").await?;
    assert_eq!(children.len(), 2);
    assert!(children[0].pointer("/status/errorResult").is_none());
    assert!(children[1].pointer("/status/errorResult").is_some());
    assert_eq!(
        children[1]
            .pointer("/statistics/scriptStatistics/stackFrames/0/startLine")
            .and_then(JsonValue::as_u64),
        Some(2)
    );

    handle.abort();
    Ok(())
}

#[tokio::test]
async fn single_statement_job_sets_statement_type_without_child_jobs() -> Result<(), TestErr> {
    let (base, client, handle) = spawn_server().await?;

    let _ = submit_job(&client, &base, "single_select", "SELECT 1 AS a").await?;
    let job = wait_job_done(&client, &base, "single_select").await?;

    assert_eq!(
        job.pointer("/statistics/query/statementType")
            .and_then(JsonValue::as_str),
        Some("SELECT")
    );
    assert!(job.pointer("/statistics/numChildJobs").is_none());
    assert_eq!(
        list_child_jobs(&client, &base, "single_select").await?,
        Vec::<JsonValue>::new()
    );

    handle.abort();
    Ok(())
}
