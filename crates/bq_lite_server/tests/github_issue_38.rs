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

#[tokio::test]
async fn issue_38_slow_ctas_does_not_block_reads_metadata_or_running_job_inspection(
) -> Result<(), TestErr> {
    let (base, client, _srv) = spawn_state(ServerState::new("demo")).await?;
    let u = format!("{base}/bigquery/v2/projects/demo");

    let ds_res = client
        .post(format!("{u}/datasets"))
        .json(&json!({ "datasetReference": { "projectId": "demo", "datasetId": "ds" } }))
        .send()
        .await?;
    assert!(ds_res.status().is_success());

    // 1,500 x 1,500 cross join takes ~0.5-2s in debug builds, comfortably exceeding the 50ms
    // jobs.insert grace window while keeping tests fast.
    let insert_start = Instant::now();
    let job_resp: JsonValue = client
        .post(format!("{u}/jobs"))
        .json(&json!({
            "jobReference": { "jobId": "slow-ctas" },
            "configuration": {
                "query": {
                    "useLegacySql": false,
                    "query": "CREATE OR REPLACE TABLE ds.t AS SELECT COUNT(*) AS n FROM UNNEST(GENERATE_ARRAY(1, 1500)) AS a CROSS JOIN UNNEST(GENERATE_ARRAY(1, 1500)) AS b WHERE MOD(a + b, 7) = 0"
                }
            }
        }))
        .send()
        .await?
        .json()
        .await?;
    assert!(
        insert_start.elapsed() < Duration::from_secs(2),
        "jobs.insert blocked synchronously on slow CTAS: {:?}",
        insert_start.elapsed()
    );
    assert_eq!(job_resp["status"]["state"], "RUNNING");
    assert!(job_resp["statistics"]["creationTime"].as_str().is_some());
    assert!(job_resp["statistics"]["startTime"].as_str().is_some());
    assert!(job_resp["statistics"]["endTime"].is_null());

    // Concurrent reads, metadata calls, and job inspection must answer immediately while CTAS runs.
    let probe_t0 = Instant::now();
    let (sel_res, ds_list, tbl_list, get_job, list_running, info_jobs, quick_poll) = tokio::join!(
        client
            .post(format!("{u}/queries"))
            .json(&json!({ "query": "SELECT 1 AS ok", "useLegacySql": false }))
            .send(),
        client.get(format!("{u}/datasets")).send(),
        client.get(format!("{u}/datasets/ds/tables")).send(),
        client.get(format!("{u}/jobs/slow-ctas")).send(),
        client.get(format!("{u}/jobs?stateFilter=RUNNING")).send(),
        client
            .post(format!("{u}/queries"))
            .json(&json!({
                "query": "SELECT job_id, creation_time, start_time, end_time, state FROM `region-us`.INFORMATION_SCHEMA.JOBS WHERE job_id = 'slow-ctas'",
                "useLegacySql": false
            }))
            .send(),
        client
            .get(format!("{u}/queries/slow-ctas?timeoutMs=1"))
            .send(),
    );
    assert!(
        probe_t0.elapsed() < Duration::from_secs(2),
        "concurrent probes blocked on slow CTAS: {:?}",
        probe_t0.elapsed()
    );
    assert!(sel_res?.status().is_success());
    assert!(ds_list?.status().is_success());
    assert!(tbl_list?.status().is_success());

    let polled_job: JsonValue = get_job?.json().await?;
    assert_eq!(polled_job["jobReference"]["jobId"], "slow-ctas");
    assert!(polled_job["statistics"]["startTime"].as_str().is_some());

    let running_list: JsonValue = list_running?.json().await?;
    assert!(running_list["jobs"].is_array());

    let info_json: JsonValue = info_jobs?.json().await?;
    assert_eq!(info_json["totalRows"], "1");
    assert_eq!(info_json["rows"][0]["f"][0]["v"], "slow-ctas");
    assert!(!info_json["rows"][0]["f"][1]["v"].is_null());
    assert!(!info_json["rows"][0]["f"][2]["v"].is_null());

    let quick_json: JsonValue = quick_poll?.json().await?;
    assert!(quick_json["jobComplete"].is_boolean());

    assert_slow_ctas_completed_and_timed(&client, &u, 1500).await
}

async fn assert_slow_ctas_completed_and_timed(
    client: &Client,
    u: &str,
    n: i64,
) -> Result<(), TestErr> {
    let final_poll: JsonValue = client
        .get(format!("{u}/queries/slow-ctas?timeoutMs=30000"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(final_poll.get("jobComplete"), Some(&json!(true)));

    let done_job: JsonValue = client
        .get(format!("{u}/jobs/slow-ctas"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(done_job.pointer("/status/state"), Some(&json!("DONE")));
    let c_ms: i64 = done_job
        .pointer("/statistics/creationTime")
        .and_then(JsonValue::as_str)
        .ok_or("missing creationTime")?
        .parse()?;
    let s_ms: i64 = done_job
        .pointer("/statistics/startTime")
        .and_then(JsonValue::as_str)
        .ok_or("missing startTime")?
        .parse()?;
    let e_ms: i64 = done_job
        .pointer("/statistics/endTime")
        .and_then(JsonValue::as_str)
        .ok_or("missing endTime")?
        .parse()?;
    assert!(c_ms <= s_ms && s_ms <= e_ms);

    let check_tbl: JsonValue = client
        .post(format!("{u}/queries"))
        .json(&json!({ "query": "SELECT n FROM ds.t", "useLegacySql": false }))
        .send()
        .await?
        .json()
        .await?;
    let expected_n = (1_i64..=n)
        .flat_map(|a| (1_i64..=n).map(move |b| a + b))
        .filter(|s| s % 7 == 0)
        .count();
    assert_eq!(
        check_tbl.pointer("/rows/0/f/0/v"),
        Some(&json!(expected_n.to_string()))
    );
    Ok(())
}

#[tokio::test]
async fn issue_38_finished_jobs_persist_across_restart_with_timings() -> Result<(), TestErr> {
    let dir = tempfile::tempdir()?;
    let data_path = dir.path().to_path_buf();

    {
        let state = ServerState::with_data_dir("demo", data_path.clone())?;
        let (base, client, srv) = spawn_state(state).await?;
        let u = format!("{base}/bigquery/v2/projects/demo");

        let resp: JsonValue = client
            .post(format!("{u}/jobs"))
            .json(&json!({
                "jobReference": { "jobId": "persisted-j1" },
                "configuration": {
                    "query": { "query": "SELECT 42 AS answer", "useLegacySql": false }
                }
            }))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(resp["jobReference"]["jobId"], "persisted-j1");
        let done: JsonValue = client
            .get(format!("{u}/queries/persisted-j1?timeoutMs=5000"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(done["jobComplete"], true);
        srv.abort();
        let _ = srv.await;
    }

    // Restart with a fresh ServerState pointing at the same redb data_dir.
    {
        let state = ServerState::with_data_dir("demo", data_path)?;
        let (base, client, _srv) = spawn_state(state).await?;
        let u = format!("{base}/bigquery/v2/projects/demo");

        let job: JsonValue = client
            .get(format!("{u}/jobs/persisted-j1"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(job["status"]["state"], "DONE");
        assert!(job["statistics"]["creationTime"].as_str().is_some());
        assert!(job["statistics"]["startTime"].as_str().is_some());
        assert!(job["statistics"]["endTime"].as_str().is_some());
        assert_eq!(
            job["configuration"]["query"]["query"],
            "SELECT 42 AS answer"
        );

        let info: JsonValue = client
            .post(format!("{u}/queries"))
            .json(&json!({
                "query": "SELECT job_id, creation_time, start_time, end_time, state FROM `region-us`.INFORMATION_SCHEMA.JOBS WHERE job_id = 'persisted-j1'",
                "useLegacySql": false
            }))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(info["totalRows"], "1");
        assert_eq!(info["rows"][0]["f"][0]["v"], "persisted-j1");
        assert!(!info["rows"][0]["f"][1]["v"].is_null());
        assert!(!info["rows"][0]["f"][2]["v"].is_null());
        assert!(!info["rows"][0]["f"][3]["v"].is_null());
        assert_eq!(info["rows"][0]["f"][4]["v"], "DONE");
    }
    Ok(())
}
