//! Regression tests for GitHub issue #61:
//! "A query's temporary result table cannot be read: tables.get / tabledata.list return 404"

use std::time::{Duration, Instant};

use bq_lite_server::grpc::proto::{CreateReadSessionRequest, ReadSession, TableReadOptions};
use bq_lite_server::grpc::serve_grpc_with_listener;
use bq_lite_server::{build_router, ServerState};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;
use tonic::codec::ProstCodec;
use tonic::Request;

type TestErr = Box<dyn std::error::Error + Send + Sync>;

async fn spawn_http_and_grpc() -> Result<(String, String, Client), TestErr> {
    let state = ServerState::new("demo");
    let http_listener = TcpListener::bind("127.0.0.1:0").await?;
    let http_addr = http_listener.local_addr()?;
    let grpc_listener = TcpListener::bind("127.0.0.1:0").await?;
    let grpc_addr = grpc_listener.local_addr()?;

    let s1 = state.clone();
    tokio::spawn(async move {
        let _ = axum::serve(http_listener, build_router(s1)).await;
    });
    tokio::spawn(async move {
        let _ = serve_grpc_with_listener(grpc_listener, state).await;
    });
    Ok((
        format!("http://{http_addr}"),
        format!("http://{grpc_addr}"),
        Client::new(),
    ))
}

async fn submit_and_wait(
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
        "submit status={}",
        resp.status()
    );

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
        assert!(Instant::now() < deadline, "timed out waiting for {job_id}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn issue_61_anon_result_table_meta_and_hidden_dataset() -> Result<(), TestErr> {
    let (http_base, _grpc_base, client) = spawn_http_and_grpc().await?;

    submit_and_wait(&client, &http_base, "setup_ds", "CREATE SCHEMA ds").await?;
    submit_and_wait(
        &client,
        &http_base,
        "setup_tbl",
        "CREATE TABLE ds.t AS \
         SELECT n AS id, CONCAT('row-', CAST(n AS STRING)) AS label \
         FROM UNNEST(GENERATE_ARRAY(1, 1000)) AS n",
    )
    .await?;

    let job = submit_and_wait(
        &client,
        &http_base,
        "q_1",
        "SELECT id, label FROM ds.t WHERE MOD(id, 10) = 0 ORDER BY id",
    )
    .await?;
    assert_eq!(
        job.pointer("/configuration/query/destinationTable"),
        Some(&json!({
            "projectId": "demo",
            "datasetId": "_bqlite_jobs",
            "tableId": "_anon_q_1"
        }))
    );

    let tbl_resp = client
        .get(format!(
            "{http_base}/bigquery/v2/projects/demo/datasets/_bqlite_jobs/tables/_anon_q_1"
        ))
        .send()
        .await?;
    assert_eq!(tbl_resp.status(), StatusCode::OK);
    let tbl: JsonValue = tbl_resp.json().await?;
    assert_eq!(tbl.get("type").and_then(JsonValue::as_str), Some("TABLE"));
    assert_eq!(tbl.get("numRows").and_then(JsonValue::as_str), Some("100"));
    assert!(tbl.get("expirationTime").is_some());
    assert_eq!(
        tbl.pointer("/schema/fields/0/name")
            .and_then(JsonValue::as_str),
        Some("id")
    );
    assert_eq!(
        tbl.pointer("/schema/fields/1/name")
            .and_then(JsonValue::as_str),
        Some("label")
    );

    let ds_list: JsonValue = client
        .get(format!("{http_base}/bigquery/v2/projects/demo/datasets"))
        .send()
        .await?
        .json()
        .await?;
    let has_virtual = ds_list
        .get("datasets")
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten()
        .filter_map(|d| {
            d.pointer("/datasetReference/datasetId")
                .and_then(JsonValue::as_str)
        })
        .any(|id| id == "_bqlite_jobs");
    assert!(!has_virtual);
    Ok(())
}

#[tokio::test]
async fn issue_61_anon_result_tabledata_list_pagination() -> Result<(), TestErr> {
    let (http_base, _grpc_base, client) = spawn_http_and_grpc().await?;
    submit_and_wait(
        &client,
        &http_base,
        "q_page",
        "SELECT n * 10 AS id, CONCAT('row-', CAST(n * 10 AS STRING)) AS label \
         FROM UNNEST(GENERATE_ARRAY(1, 100)) AS n ORDER BY id",
    )
    .await?;

    let p1_resp = client
        .get(format!(
            "{http_base}/bigquery/v2/projects/demo/datasets/_bqlite_jobs/tables/_anon_q_page/data?maxResults=3"
        ))
        .send()
        .await?;
    assert_eq!(p1_resp.status(), StatusCode::OK);
    let p1: JsonValue = p1_resp.json().await?;
    assert_eq!(p1.get("totalRows").and_then(JsonValue::as_str), Some("100"));
    assert_eq!(
        p1.get("rows").and_then(JsonValue::as_array).map(Vec::len),
        Some(3)
    );
    assert_eq!(
        p1.pointer("/rows/0/f/0/v").and_then(JsonValue::as_str),
        Some("10")
    );
    assert_eq!(
        p1.pointer("/rows/0/f/1/v").and_then(JsonValue::as_str),
        Some("row-10")
    );
    let tok = p1
        .get("pageToken")
        .and_then(JsonValue::as_str)
        .ok_or("missing pageToken")?;
    assert_eq!(tok, "3");

    let p2: JsonValue = client
        .get(format!(
            "{http_base}/bigquery/v2/projects/demo/datasets/_bqlite_jobs/tables/_anon_q_page/data?maxResults=2&pageToken={tok}"
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        p2.get("rows").and_then(JsonValue::as_array).map(Vec::len),
        Some(2)
    );
    assert_eq!(
        p2.pointer("/rows/0/f/0/v").and_then(JsonValue::as_str),
        Some("40")
    );
    Ok(())
}

#[tokio::test]
async fn issue_61_anon_result_table_readable_via_storage_api() -> Result<(), TestErr> {
    let (http_base, grpc_base, client) = spawn_http_and_grpc().await?;
    submit_and_wait(
        &client,
        &http_base,
        "q_storage",
        "SELECT n AS id FROM UNNEST(GENERATE_ARRAY(1, 50)) AS n",
    )
    .await?;

    let channel = tonic::transport::Endpoint::from_shared(grpc_base)?
        .connect()
        .await?;
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready().await?;
    let path = "/google.cloud.bigquery.storage.v1.BigQueryRead/CreateReadSession"
        .parse::<tonic::codegen::http::uri::PathAndQuery>()?;
    let session: ReadSession = grpc
        .unary(
            Request::new(CreateReadSessionRequest {
                parent: "projects/demo".to_owned(),
                read_session: Some(ReadSession {
                    table: "projects/demo/datasets/_bqlite_jobs/tables/_anon_q_storage".to_owned(),
                    data_format: 2,
                    read_options: Some(TableReadOptions {
                        selected_fields: vec!["id".to_owned()],
                        row_restriction: String::new(),
                        sample_percentage: None,
                    }),
                    ..Default::default()
                }),
                max_stream_count: 2,
            }),
            path,
            ProstCodec::<CreateReadSessionRequest, ReadSession>::default(),
        )
        .await?
        .into_inner();
    assert_eq!(session.estimated_row_count, 50);
    assert_ne!(session.streams.len(), 0);
    Ok(())
}

#[tokio::test]
async fn issue_61_anon_result_table_error_cases() -> Result<(), TestErr> {
    let (http_base, _grpc_base, client) = spawn_http_and_grpc().await?;

    submit_and_wait(&client, &http_base, "q_ok", "SELECT 1 AS x").await?;
    let failed =
        submit_and_wait(&client, &http_base, "q_fail", "SELECT * FROM no_such_ds.t").await?;
    assert!(failed.pointer("/status/errorResult").is_some());

    // Missing job -> 404
    let r = client
        .get(format!(
            "{http_base}/bigquery/v2/projects/demo/datasets/_bqlite_jobs/tables/_anon_missing"
        ))
        .send()
        .await?;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    // Wrong project -> 404
    let r = client
        .get(format!(
            "{http_base}/bigquery/v2/projects/other/datasets/_bqlite_jobs/tables/_anon_q_ok"
        ))
        .send()
        .await?;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    // Failed job -> 404 on both tables.get and tabledata.list
    let r = client
        .get(format!(
            "{http_base}/bigquery/v2/projects/demo/datasets/_bqlite_jobs/tables/_anon_q_fail"
        ))
        .send()
        .await?;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = client
        .get(format!(
            "{http_base}/bigquery/v2/projects/demo/datasets/_bqlite_jobs/tables/_anon_q_fail/data"
        ))
        .send()
        .await?;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    // Non-_anon_ table name in _bqlite_jobs -> 404
    let r = client
        .get(format!(
            "{http_base}/bigquery/v2/projects/demo/datasets/_bqlite_jobs/tables/q_ok"
        ))
        .send()
        .await?;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    Ok(())
}
