//! Regression tests for Tier 1 REST, wire JSON, and gRPC Storage API integrity fixes.

use bq_lite_core::catalog::TableRef;
use bq_lite_core::io::arrow_codec::query_result_to_arrow_storage_parts;
use bq_lite_core::io::parquet_codec::export_parquet;
use bq_lite_core::types::{BqType, BqValue};
use bq_lite_core::{QueryColumn, QueryResult};
use bq_lite_server::grpc::proto::{
    AppendRowsRequest, AppendRowsResponse, ArrowData, ArrowRecordBatch, ArrowSchema,
    CreateWriteStreamRequest, FlushRowsRequest, FlushRowsResponse, Int64Value, WriteStream,
};
use bq_lite_server::grpc::serve_grpc_with_listener;
use bq_lite_server::{build_router, ServerState};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;
use tokio_stream::StreamExt;
use tonic::codec::ProstCodec;
use tonic::Request;

type TestErr = Box<dyn std::error::Error + Send + Sync>;

async fn spawn_http(
    state: ServerState,
) -> Result<(String, Client, tokio::task::JoinHandle<()>), TestErr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, build_router(state)).await;
    });
    Ok((
        format!("http://{addr}/bigquery/v2/projects/demo"),
        Client::new(),
        handle,
    ))
}

async fn post_query(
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

async fn setup_ds(client: &Client, u: &str, ds: &str) -> Result<(), TestErr> {
    let r = client
        .post(format!("{u}/datasets"))
        .json(&json!({ "datasetReference": { "datasetId": ds } }))
        .send()
        .await?;
    assert!(r.status().is_success());
    Ok(())
}

async fn unary_rpc<Req, Resp>(
    channel: &tonic::transport::Channel,
    path: &'static str,
    req: Req,
) -> Result<Resp, Box<tonic::Status>>
where
    Req: prost::Message + Default + 'static,
    Resp: prost::Message + Default + 'static,
{
    let mut client = tonic::client::Grpc::new(channel.clone());
    client
        .ready()
        .await
        .map_err(|e| Box::new(tonic::Status::unavailable(e.to_string())))?;
    let codec: ProstCodec<Req, Resp> = ProstCodec::default();
    let p = tonic::codegen::http::uri::PathAndQuery::from_static(path);
    client
        .unary(Request::new(req), p, codec)
        .await
        .map(tonic::Response::into_inner)
        .map_err(Box::new)
}

async fn append_rows_rpc(
    channel: &tonic::transport::Channel,
    reqs: Vec<AppendRowsRequest>,
) -> Result<Vec<AppendRowsResponse>, Box<tonic::Status>> {
    let mut client = tonic::client::Grpc::new(channel.clone());
    client
        .ready()
        .await
        .map_err(|e| Box::new(tonic::Status::unavailable(e.to_string())))?;
    let codec: ProstCodec<AppendRowsRequest, AppendRowsResponse> = ProstCodec::default();
    let p = tonic::codegen::http::uri::PathAndQuery::from_static(
        "/google.cloud.bigquery.storage.v1.BigQueryWrite/AppendRows",
    );
    let mut stream = client
        .streaming(Request::new(tokio_stream::iter(reqs)), p, codec)
        .await
        .map_err(Box::new)?
        .into_inner();
    let mut out = Vec::new();
    while let Some(item) = stream.next().await {
        out.push(item.map_err(Box::new)?);
    }
    Ok(out)
}

#[tokio::test]
async fn pre_1970_fractional_timestamps_encode_accurately() -> Result<(), TestErr> {
    let (u, client, srv) = spawn_http(ServerState::new("demo")).await?;
    let (status, body) = post_query(
        &client,
        &u,
        json!({
            "useLegacySql": false,
            "query": "SELECT \
                TIMESTAMP '1969-12-31 23:59:59.900000 UTC' AS t1, \
                TIMESTAMP '1969-12-31 23:59:59.000000 UTC' AS t2, \
                TIMESTAMP '1969-12-31 23:59:58.500000 UTC' AS t3, \
                TIMESTAMP '1970-01-01 00:00:00.100000 UTC' AS t4"
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body.pointer("/rows/0/f/0/v").and_then(JsonValue::as_str),
        Some("-0.1")
    );
    assert_eq!(
        body.pointer("/rows/0/f/1/v").and_then(JsonValue::as_str),
        Some("-1")
    );
    assert_eq!(
        body.pointer("/rows/0/f/2/v").and_then(JsonValue::as_str),
        Some("-1.5")
    );
    assert_eq!(
        body.pointer("/rows/0/f/3/v").and_then(JsonValue::as_str),
        Some("0.1")
    );
    srv.abort();
    Ok(())
}

async fn post_job(client: &Client, u: &str, body: JsonValue) -> Result<StatusCode, TestErr> {
    Ok(client
        .post(format!("{u}/jobs"))
        .json(&body)
        .send()
        .await?
        .status())
}

#[tokio::test]
async fn jobs_dry_run_honored_for_copy_load_extract() -> Result<(), TestErr> {
    let tmp = tempfile::tempdir()?;
    let state = ServerState::with_data_dir("demo", tmp.path().to_path_buf())?;
    let gcs_dir = tmp.path().join("gcs").join("bkt");
    std::fs::create_dir_all(&gcs_dir)?;
    std::fs::write(gcs_dir.join("in.csv"), "id\n1\n2\n")?;

    let (u, client, srv) = spawn_http(state).await?;
    setup_ds(&client, &u, "ds").await?;
    let _ = post_query(
        &client,
        &u,
        json!({ "useLegacySql": false, "query": "CREATE TABLE ds.src (id INT64); INSERT INTO ds.src VALUES (10);" }),
    )
    .await?;

    let copy_st = post_job(&client, &u, json!({
        "jobReference": { "jobId": "copy_dry_1" },
        "configuration": { "dryRun": true, "copy": {
            "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "src" },
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "dst_copy" },
            "writeDisposition": "WRITE_TRUNCATE"
        }}
    })).await?;
    assert_eq!(copy_st, StatusCode::OK);
    assert_eq!(
        client
            .get(format!("{u}/datasets/ds/tables/dst_copy"))
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .get(format!("{u}/jobs/copy_dry_1"))
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    let load_st = post_job(&client, &u, json!({
        "jobReference": { "jobId": "load_dry_1" },
        "configuration": { "dryRun": true, "load": {
            "sourceUris": ["gs://bkt/in.csv"], "sourceFormat": "CSV", "skipLeadingRows": 1,
            "schema": { "fields": [{ "name": "id", "type": "INT64" }] },
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "dst_load" }
        }}
    })).await?;
    assert_eq!(load_st, StatusCode::OK);
    assert_eq!(
        client
            .get(format!("{u}/datasets/ds/tables/dst_load"))
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    let ext_st = post_job(
        &client,
        &u,
        json!({
            "jobReference": { "jobId": "ext_dry_1" },
            "configuration": { "dryRun": true, "extract": {
                "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "src" },
                "destinationUris": ["gs://bkt/out.csv"], "destinationFormat": "CSV"
            }}
        }),
    )
    .await?;
    assert_eq!(ext_st, StatusCode::OK);
    assert!(!gcs_dir.join("out.csv").exists());

    drop(client);
    srv.abort();
    let _ = srv.await;
    Ok(())
}

#[tokio::test]
async fn duplicate_explicit_job_id_returns_409_conflict() -> Result<(), TestErr> {
    let (u, client, srv) = spawn_http(ServerState::new("demo")).await?;
    setup_ds(&client, &u, "ds").await?;
    let _ = post_query(
        &client,
        &u,
        json!({ "useLegacySql": false, "query": "CREATE TABLE ds.src (id INT64);" }),
    )
    .await?;

    let j1 = client
        .post(format!("{u}/jobs"))
        .json(&json!({
            "jobReference": { "jobId": "dup_job_1" },
            "configuration": { "copy": {
                "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "src" },
                "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "dst_real" }
            }}
        }))
        .send()
        .await?;
    assert_eq!(j1.status(), StatusCode::OK);

    let j2 = client
        .post(format!("{u}/jobs"))
        .json(&json!({
            "jobReference": { "jobId": "dup_job_1" },
            "configuration": { "query": { "query": "SELECT 2", "useLegacySql": false } }
        }))
        .send()
        .await?;
    assert_eq!(j2.status(), StatusCode::CONFLICT);
    let j2_body: JsonValue = j2.json().await?;
    assert_eq!(
        j2_body
            .pointer("/error/errors/0/reason")
            .and_then(JsonValue::as_str),
        Some("duplicate")
    );
    srv.abort();
    Ok(())
}

async fn create_partitioned_events(client: &Client, u: &str) -> Result<(), TestErr> {
    let r = client
        .post(format!("{u}/datasets/ds/tables"))
        .json(&json!({
            "tableReference": { "tableId": "events" },
            "timePartitioning": { "type": "DAY" },
            "schema": { "fields": [{ "name": "id", "type": "INT64" }] }
        }))
        .send()
        .await?;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = post_query(
        client,
        u,
        json!({ "useLegacySql": false, "query": "INSERT INTO ds.events VALUES (1);" }),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn partition_decorators_reject_invalid_and_job_destinations() -> Result<(), TestErr> {
    let (u, client, srv) = spawn_http(ServerState::new("demo")).await?;
    setup_ds(&client, &u, "ds").await?;
    create_partitioned_events(&client, &u).await?;

    // Special BigQuery partition decorators $__NULL__ and $__UNPARTITIONED__ return 200.
    for ok_dec in ["events$__NULL__", "events$__UNPARTITIONED__"] {
        assert_eq!(
            client
                .get(format!("{u}/datasets/ds/tables/{ok_dec}/data"))
                .send()
                .await?
                .status(),
            StatusCode::OK,
            "expected 200 for {ok_dec}"
        );
    }

    // Invalid decorator must fail with 400 on tabledata.list and insertAll.
    for bad in ["events$20259999", "events$202501", "events$bogus"] {
        assert_eq!(
            client
                .get(format!("{u}/datasets/ds/tables/{bad}/data"))
                .send()
                .await?
                .status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for {bad}"
        );
        assert_eq!(
            client
                .post(format!("{u}/datasets/ds/tables/{bad}/insertAll"))
                .json(&json!({ "rows": [{ "json": { "id": 2 } }] }))
                .send()
                .await?
                .status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for {bad} insertAll"
        );
    }

    // Valid decorator on job destinationTable must NOT silently wipe the entire table.
    let _ = client.post(format!("{u}/jobs")).json(&json!({
        "configuration": { "query": {
            "query": "SELECT 9 AS id", "useLegacySql": false,
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "events$20250101" },
            "writeDisposition": "WRITE_TRUNCATE"
        }}
    })).send().await?.json::<JsonValue>().await?;
    let check = post_query(
        &client,
        &u,
        json!({ "useLegacySql": false, "query": "SELECT id FROM ds.events" }),
    )
    .await?;
    assert_eq!(
        check.1.pointer("/rows/0/f/0/v").and_then(JsonValue::as_str),
        Some("1")
    );

    // Copy job with decorator (date or special) returns 501 directly.
    for dst in ["events$20250101", "events$__NULL__"] {
        let st = post_job(
            &client,
            &u,
            json!({
                "configuration": { "copy": {
                    "sourceTable": { "projectId": "demo", "datasetId": "ds", "tableId": "events" },
                    "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": dst },
                    "writeDisposition": "WRITE_TRUNCATE"
                }}
            }),
        )
        .await?;
        assert_eq!(st, StatusCode::NOT_IMPLEMENTED, "expected 501 for {dst}");
    }
    srv.abort();
    Ok(())
}

#[tokio::test]
async fn schema_safety_copy_truncate_patch_and_insert_all_view() -> Result<(), TestErr> {
    let (u, client, srv) = spawn_http(ServerState::new("demo")).await?;
    setup_ds(&client, &u, "ds").await?;
    let _ = post_query(
        &client,
        &u,
        json!({
            "useLegacySql": false,
            "query": "CREATE TABLE ds.s1 (a INT64, b STRING); INSERT INTO ds.s1 VALUES (1, 'x');
                      CREATE TABLE ds.s2 (b STRING, a INT64); INSERT INTO ds.s2 VALUES ('y', 2);
                      CREATE VIEW ds.v AS SELECT a FROM ds.s1;"
        }),
    )
    .await?;

    let bad_copy = client
        .post(format!("{u}/jobs"))
        .json(&json!({ "configuration": { "copy": {
            "sourceTables": [
                { "projectId": "demo", "datasetId": "ds", "tableId": "s1" },
                { "projectId": "demo", "datasetId": "ds", "tableId": "s2" }
            ],
            "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "dst_bad" }
        }}}))
        .send()
        .await?;
    assert_eq!(bad_copy.status(), StatusCode::BAD_REQUEST);

    let trunc_job = client
        .post(format!("{u}/jobs"))
        .json(&json!({
            "jobReference": { "jobId": "trunc_schema_1" },
            "configuration": { "query": {
                "query": "SELECT 42 AS new_col", "useLegacySql": false,
                "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "s1" },
                "writeDisposition": "WRITE_TRUNCATE"
            }}
        }))
        .send()
        .await?;
    assert_eq!(trunc_job.status(), StatusCode::OK);
    let _ = client
        .get(format!("{u}/queries/trunc_schema_1?timeoutMs=10000"))
        .send()
        .await?;
    let meta: JsonValue = client
        .get(format!("{u}/datasets/ds/tables/s1"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        meta.pointer("/schema/fields/0/name")
            .and_then(JsonValue::as_str),
        Some("new_col")
    );
    assert_eq!(
        meta.pointer("/schema/fields/0/type")
            .and_then(JsonValue::as_str),
        Some("INTEGER")
    );

    let bad_patch = client
        .patch(format!("{u}/datasets/ds/tables/s2"))
        .json(&json!({ "schema": { "fields": [
            { "name": "b", "type": "INTEGER" }, { "name": "a", "type": "INTEGER" }
        ]}}))
        .send()
        .await?;
    assert_eq!(bad_patch.status(), StatusCode::BAD_REQUEST);

    let view_ins = client
        .post(format!("{u}/datasets/ds/tables/v/insertAll"))
        .json(&json!({ "rows": [{ "json": { "a": 1 } }] }))
        .send()
        .await?;
    assert_eq!(view_ins.status(), StatusCode::BAD_REQUEST);
    srv.abort();
    Ok(())
}

fn reordered_ba_result(label: &str, num: i64) -> QueryResult {
    QueryResult {
        columns: vec![
            QueryColumn {
                name: "b".to_owned(),
                ty: BqType::String,
            },
            QueryColumn {
                name: "a".to_owned(),
                ty: BqType::Int64,
            },
        ],
        rows: vec![vec![BqValue::String(label.to_owned()), BqValue::Int64(num)]],
        rows_affected: 0,
        export_data_stats: None,
    }
}

#[tokio::test]
async fn parquet_load_aligns_reordered_columns() -> Result<(), TestErr> {
    let (u, client, srv) = spawn_http(ServerState::new("demo")).await?;
    setup_ds(&client, &u, "ds").await?;
    let _ = post_query(
        &client,
        &u,
        json!({ "useLegacySql": false, "query": "CREATE TABLE ds.t (a INT64, b STRING);" }),
    )
    .await?;
    let pq_bytes = export_parquet(&reordered_ba_result("hi", 7))?;
    let boundary = "bqlite_pq_bound";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Type: application/json\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(
        serde_json::to_vec(&json!({
            "configuration": { "load": {
                "destinationTable": { "projectId": "demo", "datasetId": "ds", "tableId": "t" },
                "sourceFormat": "PARQUET", "writeDisposition": "WRITE_APPEND"
            }}
        }))?
        .as_slice(),
    );
    body.extend_from_slice(
        format!("\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(&pq_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let http_root = u.trim_end_matches("/bigquery/v2/projects/demo");
    let up = client
        .post(format!(
            "{http_root}/upload/bigquery/v2/projects/demo/jobs?uploadType=multipart"
        ))
        .header(
            "Content-Type",
            format!("multipart/related; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await?;
    assert_eq!(up.status(), StatusCode::OK);
    let q = post_query(
        &client,
        &u,
        json!({ "useLegacySql": false, "query": "SELECT a, b FROM ds.t" }),
    )
    .await?;
    assert_eq!(
        q.1.pointer("/rows/0/f/0/v").and_then(JsonValue::as_str),
        Some("7")
    );
    assert_eq!(
        q.1.pointer("/rows/0/f/1/v").and_then(JsonValue::as_str),
        Some("hi")
    );
    srv.abort();
    Ok(())
}

async fn create_and_append_buffered(
    channel: &tonic::transport::Channel,
    parent: &str,
    qr: &QueryResult,
) -> Result<String, TestErr> {
    let stream: WriteStream = unary_rpc(
        channel,
        "/google.cloud.bigquery.storage.v1.BigQueryWrite/CreateWriteStream",
        CreateWriteStreamRequest {
            parent: parent.to_owned(),
            write_stream: Some(WriteStream {
                name: String::new(),
                r#type: 3,
                create_time: None,
                commit_time: None,
                table_schema: None,
                location: String::new(),
            }),
        },
    )
    .await?;
    let (schema_bytes, batch_bytes) = query_result_to_arrow_storage_parts(qr)?;
    let _ = append_rows_rpc(
        channel,
        vec![AppendRowsRequest {
            write_stream: stream.name.clone(),
            offset: Some(Int64Value { value: 0 }),
            arrow_rows: Some(ArrowData {
                writer_schema: Some(ArrowSchema {
                    serialized_schema: schema_bytes,
                }),
                rows: Some(ArrowRecordBatch {
                    serialized_record_batch: batch_bytes,
                    row_count: 1,
                }),
            }),
            proto_rows: None,
        }],
    )
    .await?;
    Ok(stream.name)
}

async fn flush_rows_rpc(
    channel: &tonic::transport::Channel,
    stream_name: &str,
) -> Result<FlushRowsResponse, Box<tonic::Status>> {
    unary_rpc(
        channel,
        "/google.cloud.bigquery.storage.v1.BigQueryWrite/FlushRows",
        FlushRowsRequest {
            write_stream: stream_name.to_owned(),
            offset: Some(Int64Value { value: 0 }),
        },
    )
    .await
}

#[tokio::test]
async fn grpc_arrow_aligns_columns_and_flush_preserves_rows_on_error() -> Result<(), TestErr> {
    let state = ServerState::new("demo");
    let grpc_listener = TcpListener::bind("127.0.0.1:0").await?;
    let grpc_addr = grpc_listener.local_addr()?;
    let state_grpc = state.clone();
    let grpc_srv = tokio::spawn(async move {
        let _ = serve_grpc_with_listener(grpc_listener, state_grpc).await;
    });
    let (u, client, http_srv) = spawn_http(state.clone()).await?;
    setup_ds(&client, &u, "ds").await?;
    let _ = post_query(
        &client,
        &u,
        json!({ "useLegacySql": false, "query": "CREATE TABLE ds.t (a INT64, b STRING);" }),
    )
    .await?;

    let channel = tonic::transport::Endpoint::from_shared(format!("http://{grpc_addr}"))?
        .connect()
        .await?;
    let stream_name = create_and_append_buffered(
        &channel,
        "projects/demo/datasets/ds/tables/t",
        &reordered_ba_result("grpc", 9),
    )
    .await?;

    let _ = post_query(
        &client,
        &u,
        json!({ "useLegacySql": false, "query": "DROP TABLE ds.t;" }),
    )
    .await?;
    assert_eq!(
        flush_rows_rpc(&channel, &stream_name)
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );
    let rec = state
        .write_streams
        .read()
        .get(&stream_name)
        .cloned()
        .ok_or("stream missing")?;
    assert_eq!((rec.staged_rows.len(), rec.flushed_count), (1, 0));

    let _ = post_query(
        &client,
        &u,
        json!({ "useLegacySql": false, "query": "CREATE TABLE ds.t (a INT64, b STRING);" }),
    )
    .await?;
    let _ = flush_rows_rpc(&channel, &stream_name).await?;
    let after = post_query(
        &client,
        &u,
        json!({ "useLegacySql": false, "query": "SELECT a, b FROM ds.t" }),
    )
    .await?;
    assert_eq!(
        after.1.pointer("/rows/0/f/0/v").and_then(JsonValue::as_str),
        Some("9")
    );
    assert_eq!(
        after.1.pointer("/rows/0/f/1/v").and_then(JsonValue::as_str),
        Some("grpc")
    );
    assert!(state
        .engine
        .read()
        .catalog()
        .get_table(&TableRef::new("demo", "ds", "t"))
        .is_ok());

    http_srv.abort();
    grpc_srv.abort();
    Ok(())
}
