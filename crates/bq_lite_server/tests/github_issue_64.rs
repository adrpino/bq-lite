//! Integration tests for GitHub Issue #64 (and #60):
//! - Extract jobs & `EXPORT DATA` through `STORAGE_EMULATOR_HOST`
//! - `printHeader: false`, `fieldDelimiter`, `compression: GZIP`
//! - `statistics.extract` (`destinationUriFileCounts`, `inputBytes`) and
//!   `statistics.query.exportDataStatistics` (`fileCount`, `rowCount`)
//! - Upload error propagation (`404` -> `status.errorResult.reason == "notFound"`)
//! - `EXPORT DATA` wildcard (`*`) and `overwrite = false` validation
//! - Unconfigured `STORAGE_EMULATOR_HOST` error for `gs://` exports (#60)

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bq_lite_server::{build_router, ServerState};
use flate2::read::GzDecoder;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;

type ObjectStore = Arc<Mutex<BTreeMap<(String, String), Vec<u8>>>>;

#[derive(Clone, Default)]
struct MockGcsState {
    buckets: Arc<Mutex<BTreeSet<String>>>,
    objects: ObjectStore,
}

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
}

#[derive(Deserialize)]
struct ListQuery {
    prefix: Option<String>,
}

async fn mock_gcs_upload(
    State(gcs): State<MockGcsState>,
    Path(bucket): Path<String>,
    Query(q): Query<UploadQuery>,
    body: Bytes,
) -> Response {
    if !gcs.buckets.lock().contains(&bucket) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "code": 404, "message": format!("bucket {bucket} not found") } })),
        )
            .into_response();
    }
    gcs.objects.lock().insert((bucket, q.name), body.to_vec());
    (StatusCode::OK, Json(json!({ "kind": "storage#object" }))).into_response()
}

async fn mock_gcs_list(
    State(gcs): State<MockGcsState>,
    Path(bucket): Path<String>,
    Query(q): Query<ListQuery>,
) -> Response {
    if !gcs.buckets.lock().contains(&bucket) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "code": 404, "message": format!("bucket {bucket} not found") } })),
        )
            .into_response();
    }
    let prefix = q.prefix.unwrap_or_default();
    let items: Vec<JsonValue> = gcs
        .objects
        .lock()
        .keys()
        .filter(|(b, name)| b == &bucket && name.starts_with(&prefix))
        .map(|(_, name)| json!({ "name": name }))
        .collect();
    (StatusCode::OK, Json(json!({ "items": items }))).into_response()
}

async fn start_mock_gcs() -> Result<(String, MockGcsState), Box<dyn std::error::Error>> {
    let gcs = MockGcsState::default();
    gcs.buckets.lock().insert("demo-bucket".to_owned());
    let app = Router::new()
        .route("/upload/storage/v1/b/{bucket}/o", post(mock_gcs_upload))
        .route("/storage/v1/b/{bucket}/o", get(mock_gcs_list))
        .with_state(gcs.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((format!("http://{addr}"), gcs))
}

async fn start_bq_server(
    emu_host: Option<String>,
) -> Result<(String, reqwest::Client), Box<dyn std::error::Error>> {
    let mut state = ServerState::new("demo");
    state.storage_emulator_host = emu_host;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = build_router(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok((format!("http://{addr}"), reqwest::Client::new()))
}

async fn seed_demo_table(
    base: &str,
    http: &reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    let res = http
        .post(format!("{base}/bigquery/v2/projects/demo/queries"))
        .json(&json!({
            "query": "CREATE SCHEMA ds; \
                      CREATE TABLE ds.t AS \
                      SELECT n AS id, CONCAT('row-', CAST(n AS STRING)) AS label, n * 0.5 AS v \
                      FROM UNNEST(GENERATE_ARRAY(1, 20)) AS n;",
            "useLegacySql": false
        }))
        .send()
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    Ok(())
}

async fn submit_job(
    base: &str,
    http: &reqwest::Client,
    config: JsonValue,
) -> Result<(StatusCode, JsonValue), Box<dyn std::error::Error>> {
    let resp = http
        .post(format!("{base}/bigquery/v2/projects/demo/jobs"))
        .json(&json!({ "configuration": config }))
        .send()
        .await?;
    let status = resp.status();
    let body: JsonValue = resp.json().await?;
    Ok((status, body))
}

async fn wait_job_done(
    base: &str,
    http: &reqwest::Client,
    job_id: &str,
) -> Result<JsonValue, Box<dyn std::error::Error>> {
    for _ in 0..100 {
        let body: JsonValue = http
            .get(format!("{base}/bigquery/v2/projects/demo/jobs/{job_id}"))
            .send()
            .await?
            .json()
            .await?;
        if body.pointer("/status/state").and_then(JsonValue::as_str) == Some("DONE") {
            return Ok(body);
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    Err("job did not reach DONE in time".into())
}

#[tokio::test]
async fn extract_jobs_honor_csv_options_and_stats() -> Result<(), Box<dyn std::error::Error>> {
    let (gcs_url, gcs) = start_mock_gcs().await?;
    let (base, http) = start_bq_server(Some(gcs_url)).await?;
    seed_demo_table(&base, &http).await?;

    let (st, job) = submit_job(
        &base,
        &http,
        json!({ "extract": {
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "t" },
            "destinationUris": ["gs://demo-bucket/x_csv/t-*.csv"],
            "destinationFormat": "CSV"
        }}),
    )
    .await?;
    assert_eq!(st, StatusCode::OK);
    assert!(job.pointer("/status/errorResult").is_none());
    assert_eq!(
        job.pointer("/statistics/extract/destinationUriFileCounts"),
        Some(&json!(["1"]))
    );
    let csv_bytes = gcs
        .objects
        .lock()
        .get(&(
            "demo-bucket".to_owned(),
            "x_csv/t-000000000000.csv".to_owned(),
        ))
        .cloned()
        .ok_or("CSV object missing in mock GCS")?;
    let csv_text = String::from_utf8(csv_bytes.clone())?;
    assert!(csv_text.starts_with("id,label,v\n1,row-1,0.5\n"));
    assert_eq!(csv_text.lines().count(), 21);
    assert_eq!(
        job.pointer("/statistics/extract/inputBytes")
            .and_then(JsonValue::as_str),
        Some(csv_bytes.len().to_string().as_str())
    );

    // printHeader: false + custom fieldDelimiter
    let (_, job_no_hdr) = submit_job(
        &base,
        &http,
        json!({ "extract": {
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "t" },
            "destinationUris": ["gs://demo-bucket/x_single/t.csv"],
            "destinationFormat": "CSV",
            "printHeader": false,
            "fieldDelimiter": "|"
        }}),
    )
    .await?;
    assert!(job_no_hdr.pointer("/status/errorResult").is_none());
    let no_hdr_bytes = gcs
        .objects
        .lock()
        .get(&("demo-bucket".to_owned(), "x_single/t.csv".to_owned()))
        .cloned()
        .ok_or("no-header CSV missing")?;
    let no_hdr_text = String::from_utf8(no_hdr_bytes)?;
    assert!(no_hdr_text.starts_with("1|row-1|0.5\n"));
    assert_eq!(no_hdr_text.lines().count(), 20);
    Ok(())
}

#[tokio::test]
async fn extract_jobs_handle_gzip_avro_and_gcs_errors() -> Result<(), Box<dyn std::error::Error>> {
    let (gcs_url, gcs) = start_mock_gcs().await?;
    let (base, http) = start_bq_server(Some(gcs_url)).await?;
    seed_demo_table(&base, &http).await?;

    // compression: GZIP -> valid gzip stream with 1f 8b magic
    let (_, job_gz) = submit_job(
        &base,
        &http,
        json!({ "extract": {
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "t" },
            "destinationUris": ["gs://demo-bucket/x_gz/t-*.csv.gz"],
            "destinationFormat": "CSV",
            "compression": "GZIP"
        }}),
    )
    .await?;
    assert!(job_gz.pointer("/status/errorResult").is_none());
    let gz_bytes = gcs
        .objects
        .lock()
        .get(&(
            "demo-bucket".to_owned(),
            "x_gz/t-000000000000.csv.gz".to_owned(),
        ))
        .cloned()
        .ok_or("gzip CSV missing")?;
    assert!(gz_bytes.starts_with(&[0x1f, 0x8b]));
    let mut gunzipped = String::new();
    GzDecoder::new(gz_bytes.as_slice()).read_to_string(&mut gunzipped)?;
    assert!(gunzipped.starts_with("id,label,v\n1,row-1,0.5\n"));
    assert_eq!(gunzipped.lines().count(), 21);

    // AVRO -> HTTP 501
    let (avro_status, _) = submit_job(
        &base,
        &http,
        json!({ "extract": {
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "t" },
            "destinationUris": ["gs://demo-bucket/x_avro/t-*.avro"],
            "destinationFormat": "AVRO"
        }}),
    )
    .await?;
    assert_eq!(avro_status, StatusCode::NOT_IMPLEMENTED);

    // Missing bucket -> DONE with errorResult.reason == "notFound"
    let (nf_status, nf_job) = submit_job(
        &base,
        &http,
        json!({ "extract": {
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "t" },
            "destinationUris": ["gs://no-such-bucket/t-*.csv"],
            "destinationFormat": "CSV"
        }}),
    )
    .await?;
    assert_eq!(nf_status, StatusCode::OK);
    assert_eq!(
        nf_job
            .pointer("/status/errorResult/reason")
            .and_then(JsonValue::as_str),
        Some("notFound")
    );
    Ok(())
}

async fn run_export_query(
    base: &str,
    http: &reqwest::Client,
    sql: &str,
) -> Result<JsonValue, Box<dyn std::error::Error>> {
    let (_, job) = submit_job(
        base,
        http,
        json!({ "query": { "query": sql, "useLegacySql": false } }),
    )
    .await?;
    let job_id = job
        .pointer("/jobReference/jobId")
        .and_then(JsonValue::as_str)
        .ok_or("missing jobId")?;
    wait_job_done(base, http, job_id).await
}

#[tokio::test]
async fn export_data_writes_to_gcs_and_populates_stats() -> Result<(), Box<dyn std::error::Error>> {
    let (gcs_url, gcs) = start_mock_gcs().await?;
    let (base, http) = start_bq_server(Some(gcs_url)).await?;
    seed_demo_table(&base, &http).await?;

    let done = run_export_query(
        &base,
        &http,
        "EXPORT DATA OPTIONS (uri='gs://demo-bucket/e_csv/*.csv', format='CSV', overwrite=true, header=true) AS \
         SELECT id, label, v FROM ds.t WHERE id <= 10",
    )
    .await?;
    assert!(done.pointer("/status/errorResult").is_none());
    assert_eq!(
        done.pointer("/statistics/query/exportDataStatistics/fileCount")
            .and_then(JsonValue::as_str),
        Some("1")
    );
    assert_eq!(
        done.pointer("/statistics/query/exportDataStatistics/rowCount")
            .and_then(JsonValue::as_str),
        Some("10")
    );
    let exported = gcs
        .objects
        .lock()
        .get(&(
            "demo-bucket".to_owned(),
            "e_csv/000000000000.csv".to_owned(),
        ))
        .cloned()
        .ok_or("EXPORT DATA CSV missing in GCS")?;
    let exported_text = String::from_utf8(exported)?;
    assert!(exported_text.starts_with("id,label,v\n1,row-1,0.5\n"));
    assert_eq!(exported_text.lines().count(), 11);

    // JSON + PARQUET
    for (sql, key, is_parquet) in [
        (
            "EXPORT DATA OPTIONS (uri='gs://demo-bucket/e_json/*.json', format='JSON', overwrite=true) AS SELECT id, label FROM ds.t WHERE id <= 3",
            "e_json/000000000000.json",
            false,
        ),
        (
            "EXPORT DATA OPTIONS (uri='gs://demo-bucket/e_pq/*.parquet', format='PARQUET', overwrite=true) AS SELECT id, label FROM ds.t WHERE id <= 3",
            "e_pq/000000000000.parquet",
            true,
        ),
    ] {
        let d = run_export_query(&base, &http, sql).await?;
        assert!(d.pointer("/status/errorResult").is_none());
        let obj = gcs
            .objects
            .lock()
            .get(&("demo-bucket".to_owned(), key.to_owned()))
            .cloned()
            .ok_or("missing exported object")?;
        if is_parquet {
            assert!(obj.starts_with(b"PAR1"));
        } else {
            assert_eq!(String::from_utf8(obj)?.lines().count(), 3);
        }
    }
    Ok(())
}

#[tokio::test]
async fn export_data_validates_overwrite_wildcard_and_gcs_errors(
) -> Result<(), Box<dyn std::error::Error>> {
    let (gcs_url, _gcs) = start_mock_gcs().await?;
    let (base, http) = start_bq_server(Some(gcs_url)).await?;
    seed_demo_table(&base, &http).await?;

    let first = run_export_query(
        &base,
        &http,
        "EXPORT DATA OPTIONS (uri='gs://demo-bucket/e_ow/*.csv', format='CSV', overwrite=true) AS SELECT id FROM ds.t WHERE id <= 5",
    )
    .await?;
    assert!(first.pointer("/status/errorResult").is_none());

    // overwrite=false while files already exist -> errorResult
    let ow_done = run_export_query(
        &base,
        &http,
        "EXPORT DATA OPTIONS (uri='gs://demo-bucket/e_ow/*.csv', format='CSV', overwrite=false) AS SELECT id FROM ds.t WHERE id <= 5",
    )
    .await?;
    assert!(ow_done.pointer("/status/errorResult").is_some());

    // missing bucket -> errorResult.reason == "notFound"
    let nf_done = run_export_query(
        &base,
        &http,
        "EXPORT DATA OPTIONS (uri='gs://no-such-bucket/e/*.csv', format='CSV', overwrite=true) AS SELECT id FROM ds.t",
    )
    .await?;
    assert_eq!(
        nf_done
            .pointer("/status/errorResult/reason")
            .and_then(JsonValue::as_str),
        Some("notFound")
    );

    // missing '*' wildcard -> errorResult.reason == "invalid"
    let bad_done = run_export_query(
        &base,
        &http,
        "EXPORT DATA OPTIONS (uri='gs://demo-bucket/e_bad/out.csv', format='CSV', overwrite=true) AS SELECT id FROM ds.t",
    )
    .await?;
    assert_eq!(
        bad_done
            .pointer("/status/errorResult/reason")
            .and_then(JsonValue::as_str),
        Some("invalid")
    );
    Ok(())
}

#[tokio::test]
async fn gs_exports_fail_clearly_when_storage_emulator_not_configured(
) -> Result<(), Box<dyn std::error::Error>> {
    let (base, http) = start_bq_server(None).await?;
    seed_demo_table(&base, &http).await?;

    // Extract job without STORAGE_EMULATOR_HOST or data_dir -> DONE with errorResult
    let (st, ext_job) = submit_job(
        &base,
        &http,
        json!({ "extract": {
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "t" },
            "destinationUris": ["gs://no-such-bucket/t-*.csv"],
            "destinationFormat": "CSV"
        }}),
    )
    .await?;
    assert_eq!(st, StatusCode::OK);
    let ext_msg = ext_job
        .pointer("/status/errorResult/message")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    assert!(ext_msg.contains("STORAGE_EMULATOR_HOST"), "got: {ext_msg}");

    // EXPORT DATA without STORAGE_EMULATOR_HOST or data_dir -> DONE with errorResult
    let (_, ed_job) = submit_job(
        &base,
        &http,
        json!({ "query": {
            "query": "EXPORT DATA OPTIONS (uri='gs://no-such-bucket/e/*.csv', format='CSV', overwrite=true) AS SELECT id FROM ds.t",
            "useLegacySql": false
        }}),
    )
    .await?;
    let ed_id = ed_job
        .pointer("/jobReference/jobId")
        .and_then(JsonValue::as_str)
        .ok_or("missing jobId")?;
    let ed_done = wait_job_done(&base, &http, ed_id).await?;
    let ed_msg = ed_done
        .pointer("/status/errorResult/message")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    assert!(ed_msg.contains("STORAGE_EMULATOR_HOST"), "got: {ed_msg}");
    Ok(())
}
