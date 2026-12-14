//! Mock GCE Metadata Server endpoints for zero-credential local authentication.
//!
//! When clients set `GCE_METADATA_HOST=127.0.0.1:9050`, Google auth libraries
//! (`google-auth`, `dbt-bigquery`, `bq` CLI, Go/Java/Node SDKs) probe these routes
//! and obtain a local bearer token without requiring GCP credentials or network access.

use axum::extract::{Path, Query, State};
use axum::http::header::HeaderName;
use axum::http::HeaderValue;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::state::ServerState;

const METADATA_FLAVOR: HeaderName = HeaderName::from_static("metadata-flavor");
const GOOGLE_FLAVOR: HeaderValue = HeaderValue::from_static("Google");
const DEFAULT_SCOPES: &str =
    "https://www.googleapis.com/auth/bigquery\nhttps://www.googleapis.com/auth/cloud-platform\n";

#[derive(Debug, Deserialize)]
struct MetadataQuery {
    #[serde(default)]
    recursive: Option<bool>,
}

pub(super) fn metadata_routes() -> Router<ServerState> {
    Router::new()
        .route("/", get(metadata_root))
        .route("/computeMetadata/v1/", get(metadata_v1_root))
        .route("/computeMetadata/v1/project/project-id", get(project_id))
        .route(
            "/computeMetadata/v1/project/numeric-project-id",
            get(numeric_project_id),
        )
        .route(
            "/computeMetadata/v1/universe/universe-domain",
            get(universe_domain),
        )
        .route("/computeMetadata/v1/instance/zone", get(instance_zone))
        .route(
            "/computeMetadata/v1/instance/service-accounts/",
            get(service_accounts_index),
        )
        .route(
            "/computeMetadata/v1/instance/service-accounts/{account}/",
            get(service_account_info),
        )
        .route(
            "/computeMetadata/v1/instance/service-accounts/{account}/aliases",
            get(service_account_aliases),
        )
        .route(
            "/computeMetadata/v1/instance/service-accounts/{account}/email",
            get(service_account_email),
        )
        .route(
            "/computeMetadata/v1/instance/service-accounts/{account}/scopes",
            get(service_account_scopes),
        )
        .route(
            "/computeMetadata/v1/instance/service-accounts/{account}/token",
            get(service_account_token),
        )
}

fn with_metadata_flavor(mut resp: Response) -> Response {
    resp.headers_mut().insert(METADATA_FLAVOR, GOOGLE_FLAVOR);
    resp
}

fn text_meta(body: impl Into<String>) -> Response {
    with_metadata_flavor(body.into().into_response())
}

fn default_email(state: &ServerState) -> String {
    let proj = state.engine.read().catalog().default_project().to_owned();
    format!("bq-lite@{proj}.iam.gserviceaccount.com")
}

async fn metadata_root() -> Response {
    text_meta("computeMetadata/\n")
}

async fn metadata_v1_root() -> Response {
    text_meta("instance/\nproject/\nuniverse/\n")
}

async fn project_id(State(state): State<ServerState>) -> Response {
    let proj = state.engine.read().catalog().default_project().to_owned();
    text_meta(proj)
}

async fn numeric_project_id() -> Response {
    text_meta("1234567890")
}

async fn universe_domain() -> Response {
    text_meta("googleapis.com")
}

async fn instance_zone() -> Response {
    text_meta("projects/1234567890/zones/us-central1-a")
}

async fn service_accounts_index(
    State(state): State<ServerState>,
    Query(q): Query<MetadataQuery>,
) -> Response {
    if q.recursive.unwrap_or(false) {
        let email = default_email(&state);
        let acct = json!({
            "aliases": ["default"],
            "email": email,
            "scopes": [
                "https://www.googleapis.com/auth/bigquery",
                "https://www.googleapis.com/auth/cloud-platform",
            ],
        });
        return with_metadata_flavor(
            Json(json!({
                "default": acct,
                email: acct,
            }))
            .into_response(),
        );
    }
    text_meta("default/\n")
}

async fn service_account_info(
    State(state): State<ServerState>,
    Path(_account): Path<String>,
    Query(q): Query<MetadataQuery>,
) -> Response {
    if q.recursive.unwrap_or(false) {
        return with_metadata_flavor(
            Json(json!({
                "aliases": ["default"],
                "email": default_email(&state),
                "scopes": [
                    "https://www.googleapis.com/auth/bigquery",
                    "https://www.googleapis.com/auth/cloud-platform",
                ],
            }))
            .into_response(),
        );
    }
    text_meta("aliases\nemail\nidentity\nscopes\ntoken\n")
}

async fn service_account_aliases(Path(_account): Path<String>) -> Response {
    text_meta("default\n")
}

async fn service_account_email(
    State(state): State<ServerState>,
    Path(_account): Path<String>,
) -> Response {
    text_meta(default_email(&state))
}

async fn service_account_scopes(Path(_account): Path<String>) -> Response {
    text_meta(DEFAULT_SCOPES)
}

async fn service_account_token(Path(_account): Path<String>) -> Response {
    with_metadata_flavor(
        Json(json!({
            "access_token": "bq-lite-mock-token",
            "token_type": "Bearer",
            "expires_in": 3600,
        }))
        .into_response(),
    )
}
