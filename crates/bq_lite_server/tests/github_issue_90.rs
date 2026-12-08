use bq_lite_core::io::arrow_codec::query_result_to_arrow_storage_parts;
use bq_lite_core::{BqResult, BqType, BqValue, QueryColumn, QueryResult};
use bq_lite_server::grpc::proto::{
    storage_error_code, AppendRowsRequest, AppendRowsResponse, ArrowData, ArrowRecordBatch,
    ArrowSchema, BatchCommitWriteStreamsRequest, BatchCommitWriteStreamsResponse,
    CreateWriteStreamRequest, FinalizeWriteStreamRequest, FinalizeWriteStreamResponse,
    GetWriteStreamRequest, Int64Value, WriteStream,
};
use bq_lite_server::grpc::serve_grpc_with_listener;
use bq_lite_server::{build_router, ServerState};
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;
use tonic::client::Grpc;
use tonic::codec::ProstCodec;
use tonic::Request;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn spawn_http_and_grpc() -> TestResult<(String, String, ServerState)> {
    let state = ServerState::new("test-proj");
    let http_listener = TcpListener::bind("127.0.0.1:0").await?;
    let http_addr = http_listener.local_addr()?;
    let http_state = state.clone();
    tokio::spawn(async move {
        let _ = axum::serve(http_listener, build_router(http_state)).await;
    });

    let grpc_listener = TcpListener::bind("127.0.0.1:0").await?;
    let grpc_addr = grpc_listener.local_addr()?;
    let grpc_state = state.clone();
    tokio::spawn(async move {
        let _ = serve_grpc_with_listener(grpc_listener, grpc_state).await;
    });

    Ok((
        format!("http://{http_addr}"),
        format!("http://{grpc_addr}"),
        state,
    ))
}

async fn setup_table(http: &reqwest::Client, base: &str, ds: &str, tbl: &str) -> TestResult {
    let r1 = http
        .post(format!("{base}/bigquery/v2/projects/test-proj/datasets"))
        .json(&json!({ "datasetReference": { "datasetId": ds } }))
        .send()
        .await?;
    assert!(r1.status().is_success());
    let r2 = http
        .post(format!(
            "{base}/bigquery/v2/projects/test-proj/datasets/{ds}/tables"
        ))
        .json(&json!({
            "tableReference": { "projectId": "test-proj", "datasetId": ds, "tableId": tbl },
            "schema": { "fields": [{ "name": "id", "type": "INT64" }] }
        }))
        .send()
        .await?;
    assert!(r2.status().is_success());
    Ok(())
}

async fn row_count(http: &reqwest::Client, base: &str, table: &str) -> TestResult<String> {
    let v: JsonValue = http
        .post(format!("{base}/bigquery/v2/projects/test-proj/queries"))
        .json(&json!({
            "query": format!("SELECT COUNT(*) FROM {table}"),
            "useLegacySql": false
        }))
        .send()
        .await?
        .json()
        .await?;
    let val = v
        .get("rows")
        .and_then(|r| r.get(0))
        .and_then(|r| r.get("f"))
        .and_then(|f| f.get(0))
        .and_then(|c| c.get("v"))
        .and_then(JsonValue::as_str)
        .ok_or("missing COUNT(*) cell")?;
    Ok(val.to_owned())
}

fn make_id_batch(ids: &[i64]) -> BqResult<(Vec<u8>, Vec<u8>)> {
    let qr = QueryResult::new(
        vec![QueryColumn {
            name: "id".to_owned(),
            ty: BqType::Int64,
        }],
        ids.iter().map(|v| vec![BqValue::Int64(*v)]).collect(),
    );
    query_result_to_arrow_storage_parts(&qr)
}

async fn unary_rpc<Req, Resp>(
    channel: &tonic::transport::Channel,
    path: &'static str,
    req: Req,
) -> Result<Resp, Box<tonic::Status>>
where
    Req: prost::Message + 'static,
    Resp: prost::Message + Default + 'static,
{
    let mut client = Grpc::new(channel.clone());
    client
        .ready()
        .await
        .map_err(|e| Box::new(tonic::Status::internal(e.to_string())))?;
    let codec: ProstCodec<Req, Resp> = ProstCodec::default();
    let resp = client
        .unary(
            Request::new(req),
            tonic::codegen::http::uri::PathAndQuery::from_static(path),
            codec,
        )
        .await
        .map_err(Box::new)?;
    Ok(resp.into_inner())
}

async fn create_ws(
    channel: &tonic::transport::Channel,
    parent: &str,
    stream_type: i32,
) -> Result<WriteStream, Box<tonic::Status>> {
    unary_rpc(
        channel,
        "/google.cloud.bigquery.storage.v1.BigQueryWrite/CreateWriteStream",
        CreateWriteStreamRequest {
            parent: parent.to_owned(),
            write_stream: Some(WriteStream {
                name: String::new(),
                r#type: stream_type,
                create_time: None,
                commit_time: None,
                table_schema: None,
                location: String::new(),
            }),
        },
    )
    .await
}

async fn finalize_ws(
    channel: &tonic::transport::Channel,
    name: &str,
) -> Result<FinalizeWriteStreamResponse, Box<tonic::Status>> {
    unary_rpc(
        channel,
        "/google.cloud.bigquery.storage.v1.BigQueryWrite/FinalizeWriteStream",
        FinalizeWriteStreamRequest {
            name: name.to_owned(),
        },
    )
    .await
}

async fn append_rows(
    channel: &tonic::transport::Channel,
    stream_name: &str,
    schema_bytes: &[u8],
    batch_bytes: &[u8],
    offset: Option<i64>,
) -> TestResult<AppendRowsResponse> {
    let mut client = Grpc::new(channel.clone());
    client.ready().await?;
    let codec: ProstCodec<AppendRowsRequest, AppendRowsResponse> = ProstCodec::default();
    let req = AppendRowsRequest {
        write_stream: stream_name.to_owned(),
        offset: offset.map(|v| Int64Value { value: v }),
        proto_rows: None,
        arrow_rows: Some(ArrowData {
            writer_schema: Some(ArrowSchema {
                serialized_schema: schema_bytes.to_vec(),
            }),
            rows: Some(ArrowRecordBatch {
                serialized_record_batch: batch_bytes.to_vec(),
                row_count: 1,
            }),
        }),
    };
    let mut resp_stream = client
        .streaming(
            Request::new(tokio_stream::iter(vec![req])),
            tonic::codegen::http::uri::PathAndQuery::from_static(
                "/google.cloud.bigquery.storage.v1.BigQueryWrite/AppendRows",
            ),
            codec,
        )
        .await?
        .into_inner();
    let first = resp_stream
        .message()
        .await?
        .ok_or("missing AppendRows response")?;
    Ok(first)
}

async fn batch_commit(
    channel: &tonic::transport::Channel,
    parent: &str,
    write_streams: Vec<String>,
) -> Result<BatchCommitWriteStreamsResponse, Box<tonic::Status>> {
    unary_rpc(
        channel,
        "/google.cloud.bigquery.storage.v1.BigQueryWrite/BatchCommitWriteStreams",
        BatchCommitWriteStreamsRequest {
            parent: parent.to_owned(),
            write_streams,
        },
    )
    .await
}

#[tokio::test]
async fn batch_commit_is_atomic_on_unfinalized_stream_and_rejects_double_commit() -> TestResult {
    let (http_base, grpc_base, _state) = spawn_http_and_grpc().await?;
    let http = reqwest::Client::new();
    setup_table(&http, &http_base, "wds", "logs").await?;
    let channel = tonic::transport::Endpoint::from_shared(grpc_base)?
        .connect()
        .await?;
    let parent = "projects/test-proj/datasets/wds/tables/logs";
    let (schema_bytes, b1) = make_id_batch(&[42])?;

    let good = create_ws(&channel, parent, 2).await?;
    append_rows(&channel, &good.name, &schema_bytes, &b1, Some(0)).await?;
    finalize_ws(&channel, &good.name).await?;

    let unfinalized = create_ws(&channel, parent, 2).await?;

    // Step 1: mixed batch [good, unfinalized] fails atomically with no commit_time and 0 rows.
    let r1 = batch_commit(
        &channel,
        parent,
        vec![good.name.clone(), unfinalized.name.clone()],
    )
    .await?;
    assert!(r1.commit_time.is_none());
    assert_eq!(r1.stream_errors.len(), 1);
    let err0 = r1.stream_errors.first().ok_or("missing stream error")?;
    assert_eq!(err0.code, storage_error_code::INVALID_STREAM_STATE);
    assert_eq!(err0.entity, unfinalized.name);
    assert_eq!(row_count(&http, &http_base, "wds.logs").await?, "0");

    // Step 2: retry with only [good] commits the preserved row and sets commit_time.
    let r2 = batch_commit(&channel, parent, vec![good.name.clone()]).await?;
    assert!(r2.commit_time.is_some());
    assert_eq!(r2.stream_errors.len(), 0);
    assert_eq!(row_count(&http, &http_base, "wds.logs").await?, "1");

    // GetWriteStream reflects commit_time after commit.
    let ws_after: WriteStream = unary_rpc(
        &channel,
        "/google.cloud.bigquery.storage.v1.BigQueryWrite/GetWriteStream",
        GetWriteStreamRequest {
            name: good.name.clone(),
        },
    )
    .await?;
    assert!(ws_after.commit_time.is_some());

    // Step 3: committing [good] again returns STREAM_ALREADY_COMMITTED and no commit_time.
    let r3 = batch_commit(&channel, parent, vec![good.name.clone()]).await?;
    assert!(r3.commit_time.is_none());
    assert_eq!(r3.stream_errors.len(), 1);
    let err3 = r3.stream_errors.first().ok_or("missing stream error")?;
    assert_eq!(err3.code, storage_error_code::STREAM_ALREADY_COMMITTED);
    assert_eq!(err3.entity, good.name);
    assert_eq!(row_count(&http, &http_base, "wds.logs").await?, "1");
    Ok(())
}

#[tokio::test]
async fn batch_commit_preserves_rows_on_missing_or_wrong_type_stream() -> TestResult {
    let (http_base, grpc_base, _state) = spawn_http_and_grpc().await?;
    let http = reqwest::Client::new();
    setup_table(&http, &http_base, "wds", "logs").await?;
    let channel = tonic::transport::Endpoint::from_shared(grpc_base)?
        .connect()
        .await?;
    let parent = "projects/test-proj/datasets/wds/tables/logs";
    let (schema_bytes, b1) = make_id_batch(&[7])?;

    let good = create_ws(&channel, parent, 2).await?;
    append_rows(&channel, &good.name, &schema_bytes, &b1, Some(0)).await?;
    finalize_ws(&channel, &good.name).await?;

    let committed_ws = create_ws(&channel, parent, 1).await?;
    let missing_name = format!("{parent}/streams/does-not-exist");

    let r1 = batch_commit(
        &channel,
        parent,
        vec![
            good.name.clone(),
            missing_name.clone(),
            committed_ws.name.clone(),
        ],
    )
    .await?;
    assert!(r1.commit_time.is_none());
    assert_eq!(r1.stream_errors.len(), 2);
    let err0 = r1.stream_errors.first().ok_or("missing error 0")?;
    let err1 = r1.stream_errors.get(1).ok_or("missing error 1")?;
    assert_eq!(err0.code, storage_error_code::STREAM_NOT_FOUND);
    assert_eq!(err0.entity, missing_name);
    assert_eq!(err1.code, storage_error_code::INVALID_STREAM_TYPE);
    assert_eq!(err1.entity, committed_ws.name);
    assert_eq!(row_count(&http, &http_base, "wds.logs").await?, "0");

    // Retry succeeds with the preserved row.
    let r2 = batch_commit(&channel, parent, vec![good.name.clone()]).await?;
    assert!(r2.commit_time.is_some());
    assert_eq!(r2.stream_errors.len(), 0);
    assert_eq!(row_count(&http, &http_base, "wds.logs").await?, "1");
    Ok(())
}

#[tokio::test]
async fn batch_commit_rejects_malformed_stream_name_with_invalid_argument() -> TestResult {
    let (http_base, grpc_base, _state) = spawn_http_and_grpc().await?;
    let http = reqwest::Client::new();
    setup_table(&http, &http_base, "wds", "logs").await?;
    let channel = tonic::transport::Endpoint::from_shared(grpc_base)?
        .connect()
        .await?;
    let parent = "projects/test-proj/datasets/wds/tables/logs";
    let (schema_bytes, b1) = make_id_batch(&[99])?;

    let good = create_ws(&channel, parent, 2).await?;
    append_rows(&channel, &good.name, &schema_bytes, &b1, Some(0)).await?;
    finalize_ws(&channel, &good.name).await?;

    let err = batch_commit(
        &channel,
        parent,
        vec![good.name.clone(), "not-a-valid-stream-name".to_owned()],
    )
    .await
    .err()
    .ok_or("expected InvalidArgument error")?;
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert_eq!(row_count(&http, &http_base, "wds.logs").await?, "0");

    // Good stream's rows are still intact and committable.
    let r2 = batch_commit(&channel, parent, vec![good.name.clone()]).await?;
    assert!(r2.commit_time.is_some());
    assert_eq!(r2.stream_errors.len(), 0);
    assert_eq!(row_count(&http, &http_base, "wds.logs").await?, "1");
    Ok(())
}

#[tokio::test]
async fn batch_commit_preserves_rows_when_insert_fails() -> TestResult {
    let (http_base, grpc_base, _state) = spawn_http_and_grpc().await?;
    let http = reqwest::Client::new();
    setup_table(&http, &http_base, "wds", "logs").await?;
    let channel = tonic::transport::Endpoint::from_shared(grpc_base)?
        .connect()
        .await?;
    let parent = "projects/test-proj/datasets/wds/tables/logs";
    let (schema_bytes, b1) = make_id_batch(&[123])?;

    let good = create_ws(&channel, parent, 2).await?;
    append_rows(&channel, &good.name, &schema_bytes, &b1, Some(0)).await?;
    finalize_ws(&channel, &good.name).await?;

    // Drop the table so insert_rows fails with NOT_FOUND.
    let del = http
        .delete(format!(
            "{http_base}/bigquery/v2/projects/test-proj/datasets/wds/tables/logs"
        ))
        .send()
        .await?;
    assert!(del.status().is_success());

    let err = batch_commit(&channel, parent, vec![good.name.clone()])
        .await
        .err()
        .ok_or("expected NotFound error")?;
    assert_eq!(err.code(), tonic::Code::NotFound);

    // Recreate the table and retry commit: rows must still be present and committable.
    let recreate = http
        .post(format!(
            "{http_base}/bigquery/v2/projects/test-proj/datasets/wds/tables"
        ))
        .json(&json!({
            "tableReference": { "projectId": "test-proj", "datasetId": "wds", "tableId": "logs" },
            "schema": { "fields": [{ "name": "id", "type": "INT64" }] }
        }))
        .send()
        .await?;
    assert!(recreate.status().is_success());

    let r2 = batch_commit(&channel, parent, vec![good.name.clone()]).await?;
    assert!(r2.commit_time.is_some());
    assert_eq!(r2.stream_errors.len(), 0);
    assert_eq!(row_count(&http, &http_base, "wds.logs").await?, "1");
    Ok(())
}
