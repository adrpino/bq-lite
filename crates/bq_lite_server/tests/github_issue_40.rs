use bq_lite_core::storage::persist::PersistHandle;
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

fn pseudo_random_ascii(seed: u64, len: usize) -> String {
    let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let b = b'a' + ((x >> 33) % 26) as u8;
        out.push(char::from(b));
    }
    out
}

async fn run_large_inserts(
    client: &Client,
    u: &str,
    state_ref: &ServerState,
) -> Result<(u64, u64, u64, String), TestErr> {
    let mut bytes_after_10 = 0_u64;
    let mut bytes_after_20 = 0_u64;
    let mut last_large_sql = String::new();
    for i in 1_u64..=30 {
        let mut values = Vec::with_capacity(100);
        for j in 0_u64..100 {
            let payload = pseudo_random_ascii(i * 1000 + j, 1000);
            values.push(format!("({}, '{payload}')", i * 1000 + j));
        }
        let sql = format!("INSERT INTO ds.t (id, payload) VALUES {}", values.join(","));
        assert!(sql.len() > 100_000);
        let job_id = format!("bulk-ins-{i:03}");
        let res: JsonValue = client
            .post(format!("{u}/jobs"))
            .json(&json!({
                "jobReference": { "jobId": job_id },
                "configuration": { "query": { "useLegacySql": false, "query": sql } }
            }))
            .send()
            .await?
            .json()
            .await?;
        let state_str = res
            .pointer("/status/state")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        if state_str == "RUNNING" {
            let poll: JsonValue = client
                .get(format!("{u}/queries/{job_id}?timeoutMs=30000"))
                .send()
                .await?
                .json()
                .await?;
            assert_eq!(poll.get("jobComplete"), Some(&json!(true)));
        } else {
            assert_eq!(state_str, "DONE");
        }
        if i == 10 {
            bytes_after_10 = state_ref.persisted_jobs_bytes();
        } else if i == 20 {
            bytes_after_20 = state_ref.persisted_jobs_bytes();
        } else if i == 30 {
            last_large_sql = sql;
        }
    }
    Ok((
        bytes_after_10,
        bytes_after_20,
        state_ref.persisted_jobs_bytes(),
        last_large_sql,
    ))
}

async fn verify_reloaded_after_restart(
    data_dir: std::path::PathBuf,
    small_sql: &str,
) -> Result<(), TestErr> {
    let state2 = ServerState::with_data_dir("demo", data_dir)?;
    let (base2, client2, srv2) = spawn_state(state2).await?;
    let u2 = format!("{base2}/bigquery/v2/projects/demo");

    let reloaded_small: JsonValue = client2
        .get(format!("{u2}/jobs/small-verbatim-job"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        reloaded_small
            .pointer("/status/state")
            .and_then(JsonValue::as_str),
        Some("DONE")
    );
    assert_eq!(
        reloaded_small
            .pointer("/configuration/query/query")
            .and_then(JsonValue::as_str),
        Some(small_sql)
    );
    assert!(reloaded_small
        .pointer("/statistics/startTime")
        .and_then(JsonValue::as_str)
        .is_some());
    assert!(reloaded_small
        .pointer("/statistics/endTime")
        .and_then(JsonValue::as_str)
        .is_some());

    let reloaded_large: JsonValue = client2
        .get(format!("{u2}/jobs/bulk-ins-030"))
        .send()
        .await?
        .json()
        .await?;
    let persisted_sql = reloaded_large
        .pointer("/configuration/query/query")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    assert!(persisted_sql.starts_with("INSERT INTO ds.t (id, payload) VALUES "));
    assert!(persisted_sql.ends_with("-- [truncated by bq-lite]"));
    assert!(persisted_sql.len() <= 64 * 1024);

    let count_resp: JsonValue = client2
        .post(format!("{u2}/queries"))
        .json(&json!({
            "useLegacySql": false,
            "query": "SELECT COUNT(*) AS n FROM ds.t"
        }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        count_resp
            .pointer("/rows/0/f/0/v")
            .and_then(JsonValue::as_str),
        Some("3000")
    );

    srv2.abort();
    Ok(())
}

/// The job once it is done: a slow machine can answer `RUNNING` to the request that starts it.
async fn finished(client: &Client, u: &str, started: &JsonValue) -> Result<JsonValue, TestErr> {
    let job_id = started
        .pointer("/jobReference/jobId")
        .and_then(JsonValue::as_str)
        .ok_or("missing jobId")?;
    client
        .get(format!("{u}/queries/{job_id}?timeoutMs=30000"))
        .send()
        .await?;
    let job = client.get(format!("{u}/jobs/{job_id}")).send().await?;
    Ok(job.json().await?)
}

#[tokio::test]
async fn issue_40_many_large_inserts_persist_jobs_in_o1_without_write_amplification(
) -> Result<(), TestErr> {
    let dir = tempfile::tempdir()?;
    let data_dir = dir.path().to_path_buf();
    let state = ServerState::with_data_dir("demo", data_dir.clone())?;
    let state_ref = state.clone();
    let (base, client, srv) = spawn_state(state).await?;
    let u = format!("{base}/bigquery/v2/projects/demo");

    let ds_res = client
        .post(format!("{u}/datasets"))
        .json(&json!({ "datasetReference": { "projectId": "demo", "datasetId": "ds" } }))
        .send()
        .await?;
    assert!(ds_res.status().is_success());

    let create_res = client
        .post(format!("{u}/queries"))
        .json(&json!({
            "useLegacySql": false,
            "query": "CREATE TABLE ds.t (id INT64, payload STRING)"
        }))
        .send()
        .await?;
    assert!(create_res.status().is_success());

    let small_sql = "SELECT 42 AS answer";
    let small_job: JsonValue = client
        .post(format!("{u}/jobs"))
        .json(&json!({
            "jobReference": { "jobId": "small-verbatim-job" },
            "configuration": { "query": { "useLegacySql": false, "query": small_sql } }
        }))
        .send()
        .await?
        .json()
        .await?;
    let small_job = finished(&client, &u, &small_job).await?;
    assert_eq!(small_job["status"]["state"], "DONE");

    let (bytes_after_10, bytes_after_20, bytes_after_30, last_large_sql) =
        run_large_inserts(&client, &u, &state_ref).await?;

    let delta_mid = bytes_after_20.saturating_sub(bytes_after_10);
    let delta_late = bytes_after_30.saturating_sub(bytes_after_20);
    assert!(delta_mid > 0 && delta_late > 0);
    assert!(
        delta_late <= delta_mid * 2,
        "Persisted jobs grew super-linearly: delta_mid={delta_mid}, delta_late={delta_late}"
    );
    assert!(
        bytes_after_30 < 3 * 1024 * 1024,
        "30 persisted jobs unexpectedly large: {bytes_after_30} bytes"
    );

    let live_last: JsonValue = client
        .get(format!("{u}/jobs/bulk-ins-030"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        live_last["configuration"]["query"]["query"].as_str(),
        Some(last_large_sql.as_str())
    );

    let redb_size = std::fs::metadata(data_dir.join("bq_lite.redb"))?.len();
    assert!(
        redb_size < 32 * 1024 * 1024,
        "redb file grew unexpectedly large: {redb_size} bytes"
    );

    srv.abort();
    drop(state_ref);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    verify_reloaded_after_restart(data_dir, small_sql).await
}

#[tokio::test]
async fn issue_40_evicted_jobs_deleted_from_redb_and_v1_migrates_to_v2() -> Result<(), TestErr> {
    let dir = tempfile::tempdir()?;
    let data_dir = dir.path().to_path_buf();
    let db_path = data_dir.join("bq_lite.redb");

    // Seed a legacy v0.2.46 V1 single-blob job record directly into redb.
    {
        let handle = PersistHandle::open(&db_path)?;
        let legacy_json = json!([{
            "job_id": "legacy-v1-job",
            "project_id": "demo",
            "location": "US",
            "created_at": "2026-01-01T00:00:00Z",
            "started_at": "2026-01-01T00:00:00Z",
            "ended_at": "2026-01-01T00:00:01Z",
            "error_reason": null,
            "error_message": null,
            "total_bytes_processed": 123,
            "query": "SELECT 'from-v1'",
            "configuration": { "query": { "query": "SELECT 'from-v1'", "useLegacySql": false } },
            "load_output_rows": null
        }]);
        handle.save_legacy_jobs_v1_blob(&serde_json::to_vec(&legacy_json)?)?;
    }

    // Open with max_retained_jobs = 3; V1 should migrate cleanly to V2.
    let state = ServerState::with_data_dir("demo", data_dir.clone())?.with_max_retained_jobs(3);
    let (base, client, srv) = spawn_state(state).await?;
    let u = format!("{base}/bigquery/v2/projects/demo");

    let legacy_res: JsonValue = client
        .get(format!("{u}/jobs/legacy-v1-job"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(legacy_res["status"]["state"], "DONE");
    assert_eq!(
        legacy_res["configuration"]["query"]["query"],
        "SELECT 'from-v1'"
    );

    // Run 3 more jobs so legacy-v1-job is evicted (cap = 3).
    for i in 1..=3 {
        let res: JsonValue = client
            .post(format!("{u}/jobs"))
            .json(&json!({
                "jobReference": { "jobId": format!("new-job-{i}") },
                "configuration": { "query": { "useLegacySql": false, "query": format!("SELECT {i}") } }
            }))
            .send()
            .await?
            .json()
            .await?;
        let res = finished(&client, &u, &res).await?;
        assert_eq!(res["status"]["state"], "DONE");
    }

    srv.abort();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Verify V1 table was removed and only the 3 non-evicted jobs remain in V2.
    {
        let handle = PersistHandle::open(&db_path)?;
        assert!(handle.load_jobs_blob()?.is_none());
        let v2 = handle.load_jobs_v2()?;
        assert_eq!(v2.len(), 3);
    }

    // Restart and confirm evicted job does not reappear.
    let state2 = ServerState::with_data_dir("demo", data_dir)?;
    let (base2, client2, srv2) = spawn_state(state2).await?;
    let u2 = format!("{base2}/bigquery/v2/projects/demo");

    let gone = client2
        .get(format!("{u2}/jobs/legacy-v1-job"))
        .send()
        .await?;
    assert_eq!(gone.status(), reqwest::StatusCode::NOT_FOUND);
    let kept = client2.get(format!("{u2}/jobs/new-job-3")).send().await?;
    assert!(kept.status().is_success());

    srv2.abort();
    Ok(())
}
