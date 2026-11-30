use bq_lite_server::grpc::proto::{CreateReadSessionRequest, ReadSession, TableReadOptions};
use bq_lite_server::grpc::serve_grpc_with_listener;
use bq_lite_server::{build_router, ServerState};
use reqwest::StatusCode;
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;
use tonic::codec::ProstCodec;
use tonic::Request;

async fn spawn_server(state: ServerState) -> std::io::Result<String> {
    let app = build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(format!("http://{addr}"))
}

#[tokio::test]
async fn cors_is_disabled_by_default_and_opt_in_when_configured() {
    let base_default = spawn_server(ServerState::new("p")).await.unwrap();
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base_default}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get("access-control-allow-origin").is_none());

    let base_cors = spawn_server(
        ServerState::new("p").with_cors_origin(Some("https://app.example".to_owned())),
    )
    .await
    .unwrap();
    let resp = client
        .get(format!("{base_cors}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://app.example")
    );
}

#[tokio::test]
async fn server_blocks_local_file_uris_by_default() {
    let base = spawn_server(ServerState::new("p")).await.unwrap();
    let client = reqwest::Client::new();

    let dir = tempfile::tempdir().unwrap();
    let csv_path = dir.path().join("secret.csv");
    std::fs::write(&csv_path, "id\n42\n").unwrap();
    let path_str = csv_path.to_string_lossy().replace('\\', "/");

    // REST load job with local file URI should record a job error
    let resp = client
        .post(format!("{base}/bigquery/v2/projects/p/jobs"))
        .json(&json!({
            "configuration": {
                "load": {
                    "sourceUris": [format!("file://{path_str}")],
                    "destinationTable": {
                        "projectId": "p",
                        "datasetId": "d",
                        "tableId": "t"
                    },
                    "sourceFormat": "CSV",
                    "autodetect": true
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body: JsonValue = resp.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("is disabled"),
        "expected local file URI rejection, got: {body}"
    );
}

#[tokio::test]
async fn resumable_upload_sanitizes_forwarded_proto_and_host() {
    let base = spawn_server(ServerState::new("p")).await.unwrap();
    let client = reqwest::Client::new();

    let resp = client
        .post(format!(
            "{base}/upload/bigquery/v2/projects/p/jobs?uploadType=resumable"
        ))
        .header("x-forwarded-proto", "javascript")
        .json(&json!({
            "configuration": {
                "load": {
                    "destinationTable": { "projectId": "p", "datasetId": "d", "tableId": "t" }
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let loc = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap();
    assert!(
        loc.starts_with("http://"),
        "expected invalid x-forwarded-proto to fall back to http://, got: {loc}"
    );
}

#[tokio::test]
async fn grpc_read_session_rejects_sql_injection_in_row_restriction() {
    let state = ServerState::new("p");
    {
        let mut eng = state.engine.write();
        eng.exec("CREATE SCHEMA ds").unwrap();
        eng.exec("CREATE TABLE ds.t (id INT64)").unwrap();
        eng.exec("INSERT INTO ds.t VALUES (1), (2)").unwrap();
    }
    let grpc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc_addr = grpc_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = serve_grpc_with_listener(grpc_listener, state).await;
    });

    let channel = tonic::transport::Endpoint::from_shared(format!("http://{grpc_addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut client = tonic::client::Grpc::new(channel);
    client.ready().await.unwrap();

    let req = CreateReadSessionRequest {
        parent: "projects/p".to_owned(),
        read_session: Some(ReadSession {
            table: "projects/p/datasets/ds/tables/t".to_owned(),
            data_format: 2, // ARROW
            read_options: Some(TableReadOptions {
                selected_fields: vec![],
                row_restriction: "1 = 1 UNION ALL SELECT 999".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        max_stream_count: 1,
    };

    let codec: ProstCodec<CreateReadSessionRequest, ReadSession> = ProstCodec::default();
    let path = tonic::codegen::http::uri::PathAndQuery::from_static(
        "/google.cloud.bigquery.storage.v1.BigQueryRead/CreateReadSession",
    );
    let err = client
        .unary(Request::new(req), path, codec)
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
}
