use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bq_lite_core::executor::classify_sql;
use bq_lite_core::{BqError, QueryResult};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value as JsonValue};

use crate::state::{JobRecord, JobScriptMeta, JobStatus, ServerState};
use crate::wire_json::{bq_error_response, encode_schema, WireFormatOptions, WireRows};

use super::datasets::PaginationParams;
use super::gcs::{
    dry_run_extract_job, dry_run_uri_load_job, execute_extract_job, execute_uri_load_job,
};
use super::job_json::job_json;
use super::jobs_copy::{
    dry_run_sql_async, execute_query_parallel, ParallelQueryReq, ScriptParentCtx,
};
use super::jobs_dest::{dry_run_copy_job, execute_copy_job};
use super::params::parse_query_params;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ListJobsQuery {
    pub max_results: Option<usize>,
    pub page_token: Option<String>,
    pub state_filter: Option<String>,
    pub min_creation_time: Option<i64>,
    pub max_creation_time: Option<i64>,
    pub parent_job_id: Option<String>,
}

pub(super) async fn sync_query(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
    Query(pag): Query<PaginationParams>,
    Json(body): Json<JsonValue>,
) -> Response {
    let Some(sql) = body.get("query").and_then(JsonValue::as_str) else {
        return bq_error_response(&BqError::invalid_argument("Missing 'query' field"));
    };
    if body.get("useLegacySql").and_then(JsonValue::as_bool) == Some(true) {
        return bq_error_response(&BqError::invalid_argument(
            "Legacy SQL is not supported; set useLegacySql=false",
        ));
    }
    let dry_run = body
        .get("dryRun")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let max_results = body
        .get("maxResults")
        .and_then(JsonValue::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(10_000);
    let default_ds = body
        .get("defaultDataset")
        .and_then(|d| d.get("datasetId"))
        .and_then(JsonValue::as_str)
        .map(str::to_owned);

    let (named_params, pos_params) = match parse_query_params(&body) {
        Ok(p) => p,
        Err(err) => return bq_error_response(&err),
    };

    if dry_run {
        return match dry_run_sql_async(&state, sql.to_owned(), default_ds, named_params, pos_params)
            .await
        {
            Ok(qr) => {
                let job_id = format!("job_{}", uuid::Uuid::new_v4());
                Json(json!({
                    "kind": "bigquery#queryResponse",
                    "jobReference": { "projectId": project_id, "jobId": job_id, "location": "US" },
                    "schema": encode_schema(&qr.columns),
                    "jobComplete": true,
                    "totalBytesProcessed": "0",
                    "cacheHit": false,
                }))
                .into_response()
            }
            Err(err) => bq_error_response(&err),
        };
    }

    let (job_id, progress, cancel) =
        register_running_query_job(&state, &project_id, "US", sql, None);
    let script_parent = Some(ScriptParentCtx {
        job_id: job_id.clone(),
        project_id: project_id.clone(),
        location: "US".to_owned(),
    });
    let req = ParallelQueryReq {
        sql: sql.to_owned(),
        default_ds,
        named: named_params,
        pos: pos_params,
        dest: None,
        script_parent,
        progress,
        cancel: Some(cancel),
    };
    let outcome = execute_query_parallel(&state, req).await;
    if outcome.mutated {
        state.persist_if_enabled();
    }
    let qr = match outcome.result {
        Ok(qr) => qr,
        Err(err) => {
            state.finish_job(&job_id, None, Some((*err).clone()), 0);
            return bq_error_response(&err);
        }
    };
    let fmt_opts = sync_wire_format_options(&body, &pag);
    build_sync_query_response(&state, &project_id, &job_id, qr, max_results, fmt_opts)
}

fn sync_wire_format_options(body: &JsonValue, pag: &PaginationParams) -> WireFormatOptions {
    WireFormatOptions {
        use_int64_timestamp: body
            .pointer("/formatOptions/useInt64Timestamp")
            .and_then(JsonValue::as_bool)
            .or(pag.use_int64_timestamp)
            .unwrap_or(false),
    }
}

fn make_script_meta(sql: &str) -> JobScriptMeta {
    let (is_script, stmt_type) = classify_sql(sql);
    JobScriptMeta {
        parent_job_id: None,
        statement_type: stmt_type.map(str::to_owned),
        num_child_jobs: is_script.then_some(0),
        stack_frames: Vec::new(),
    }
}

fn register_running_query_job(
    state: &ServerState,
    project_id: &str,
    location: &str,
    sql: &str,
    configuration: Option<JsonValue>,
) -> (
    String,
    Option<std::sync::Arc<bq_lite_core::executor::QueryProgress>>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let job_id = format!("job_{}", uuid::Uuid::new_v4());
    let now = Utc::now();
    let progress = bq_lite_core::executor::QueryProgress::from_sql(sql, now.timestamp_millis())
        .map(std::sync::Arc::new);
    let cancel = state.start_running_job(JobRecord {
        job_id: job_id.clone(),
        project_id: project_id.to_owned(),
        location: location.to_owned(),
        state: JobStatus::Running,
        created_at: now,
        started_at: Some(now),
        ended_at: None,
        result: None,
        error: None,
        total_bytes_processed: 0,
        query: Some(sql.to_owned()),
        configuration,
        load_output_rows: None,
        script_meta: make_script_meta(sql),
        query_progress: progress.clone(),
        extract_stats: None,
    });
    (job_id, progress, cancel)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct JobRefPayload<'a> {
    project_id: &'a str,
    job_id: &'a str,
    location: &'a str,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct QueryResultsPayload<'a> {
    kind: &'static str,
    job_reference: JobRefPayload<'a>,
    schema: JsonValue,
    rows: WireRows<'a>,
    total_rows: String,
    job_complete: bool,
    total_bytes_processed: String,
    num_dml_affected_rows: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    page_token: Option<String>,
}

fn build_sync_query_response(
    state: &ServerState,
    project_id: &str,
    job_id: &str,
    qr: QueryResult,
    max_results: usize,
    fmt_opts: WireFormatOptions,
) -> Response {
    let qr = std::sync::Arc::new(qr);
    let total_rows = qr.rows.len();
    let page_end = max_results.min(total_rows);
    let schema = encode_schema(&qr.columns);
    let dml_affected = qr.rows_affected;

    state.finish_job(job_id, Some(std::sync::Arc::clone(&qr)), None, 0);

    let payload = QueryResultsPayload {
        kind: "bigquery#queryResponse",
        job_reference: JobRefPayload {
            project_id,
            job_id,
            location: "US",
        },
        schema,
        rows: WireRows::new(
            &qr.columns,
            qr.rows.get(..page_end).unwrap_or(&[]),
            fmt_opts,
        ),
        total_rows: total_rows.to_string(),
        job_complete: true,
        total_bytes_processed: "0".to_owned(),
        num_dml_affected_rows: dml_affected.to_string(),
        page_token: (page_end < total_rows).then(|| page_end.to_string()),
    };
    Json(payload).into_response()
}

pub(super) async fn list_jobs(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
    Query(q): Query<ListJobsQuery>,
) -> Response {
    let all_jobs: Vec<JsonValue> = {
        let map = state.jobs.read();
        map.values()
            .filter(|j| j.project_id == project_id)
            .filter(|j| j.script_meta.parent_job_id.as_deref() == q.parent_job_id.as_deref())
            .filter(|j| {
                q.state_filter
                    .as_deref()
                    .is_none_or(|sf| j.state.as_str().eq_ignore_ascii_case(sf))
            })
            .filter(|j| {
                let ms = j.created_at.timestamp_millis();
                q.min_creation_time.is_none_or(|min| ms >= min)
                    && q.max_creation_time.is_none_or(|max| ms <= max)
            })
            .map(job_json)
            .collect()
    };
    let total = all_jobs.len();
    let start = q
        .page_token
        .as_deref()
        .and_then(|t| t.parse::<usize>().ok())
        .unwrap_or(0)
        .min(total);
    let max_res = q.max_results.unwrap_or(10_000);
    let end = start.saturating_add(max_res).min(total);
    let page = all_jobs.get(start..end).unwrap_or(&[]).to_vec();
    let mut out = json!({
        "kind": "bigquery#jobList",
        "jobs": page,
    });
    if end < total {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("nextPageToken".to_owned(), json!(end.to_string()));
        }
    }
    Json(out).into_response()
}

pub(super) async fn insert_job(
    State(state): State<ServerState>,
    Path(project_id): Path<String>,
    Json(body): Json<JsonValue>,
) -> Response {
    let supplied_job_id = body
        .get("jobReference")
        .and_then(|r| r.get("jobId"))
        .and_then(JsonValue::as_str);
    let job_id =
        supplied_job_id.map_or_else(|| format!("job_{}", uuid::Uuid::new_v4()), str::to_owned);
    let dry_run = body
        .get("configuration")
        .and_then(|c| c.get("dryRun"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    if !dry_run && supplied_job_id.is_some() && state.has_job(&job_id) {
        return bq_error_response(&BqError::already_exists(format!(
            "Already Exists: Job {project_id}:{job_id}"
        )));
    }
    let location = body
        .get("jobReference")
        .and_then(|r| r.get("location"))
        .and_then(JsonValue::as_str)
        .unwrap_or("US")
        .to_owned();

    if let Some(copy_cfg) = body.get("configuration").and_then(|c| c.get("copy")) {
        let res = if dry_run {
            dry_run_copy_job(&state, &project_id, job_id, location, copy_cfg)
        } else {
            execute_copy_job(&state, &project_id, job_id, location, copy_cfg).await
        };
        return finish_sync_job_resp(&state, res, dry_run);
    }
    if let Some(load_cfg) = body.get("configuration").and_then(|c| c.get("load")) {
        let res = if dry_run {
            dry_run_uri_load_job(&state, &project_id, job_id, location, load_cfg).await
        } else {
            execute_uri_load_job(&state, &project_id, job_id, location, load_cfg).await
        };
        return finish_sync_job_resp(&state, res, dry_run);
    }
    if let Some(extract_cfg) = body.get("configuration").and_then(|c| c.get("extract")) {
        let res = if dry_run {
            dry_run_extract_job(&state, &project_id, job_id, location, extract_cfg)
        } else {
            execute_extract_job(&state, &project_id, job_id, location, extract_cfg).await
        };
        return finish_sync_job_resp(&state, res, dry_run);
    }

    let Some(query_cfg) = body.get("configuration").and_then(|c| c.get("query")) else {
        let now = Utc::now();
        let rec = JobRecord {
            job_id,
            project_id,
            location,
            state: JobStatus::Done,
            created_at: now,
            started_at: Some(now),
            ended_at: Some(now),
            result: Some(std::sync::Arc::new(QueryResult::empty())),
            error: None,
            total_bytes_processed: 0,
            query: None,
            configuration: body.get("configuration").cloned(),
            load_output_rows: None,
            script_meta: JobScriptMeta::default(),
            query_progress: None,
            extract_stats: None,
        };
        let resp = job_json(&rec);
        state.record_job(rec);
        return Json(resp).into_response();
    };

    run_insert_query_job(&state, project_id, job_id, location, &body, query_cfg).await
}

fn finish_sync_job_resp(
    state: &ServerState,
    res: bq_lite_core::BqResult<JobRecord>,
    dry_run: bool,
) -> Response {
    match res {
        Ok(rec) => {
            let resp = job_json(&rec);
            if !dry_run {
                state.record_job(rec);
            }
            Json(resp).into_response()
        }
        Err(err) => bq_error_response(&err),
    }
}

const INSERT_JOB_GRACE_WAIT: Duration = Duration::from_millis(50);

async fn run_insert_query_job(
    state: &ServerState,
    project_id: String,
    job_id: String,
    location: String,
    body: &JsonValue,
    query_cfg: &JsonValue,
) -> Response {
    let sql = query_cfg
        .get("query")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_owned();
    let dry_run = body
        .get("configuration")
        .and_then(|c| c.get("dryRun"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let default_ds = query_cfg
        .get("defaultDataset")
        .and_then(|d| d.get("datasetId"))
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let (named_params, pos_params) = match parse_query_params(query_cfg) {
        Ok(p) => p,
        Err(err) => return bq_error_response(&err),
    };

    let mut stored_cfg = body.get("configuration").cloned();
    if let Some(qobj) = stored_cfg
        .as_mut()
        .and_then(|c| c.get_mut("query"))
        .and_then(JsonValue::as_object_mut)
    {
        // Avoid retaining a second copy of the SQL text; build_job_configuration re-attaches rec.query.
        qobj.remove("query");
    }

    if dry_run {
        return run_dry_run_query_job(
            state,
            (project_id, job_id, location, sql, default_ds),
            named_params,
            pos_params,
            stored_cfg,
        )
        .await;
    }

    let initial_rec = make_running_job_record(
        job_id.clone(),
        project_id.clone(),
        location.clone(),
        sql.clone(),
        stored_cfg,
    );
    let progress = initial_rec.query_progress.clone();
    let cancel = state.start_running_job(initial_rec.clone());

    let script_parent = ScriptParentCtx {
        job_id: job_id.clone(),
        project_id: project_id.clone(),
        location,
    };
    let dest = query_cfg
        .get("destinationTable")
        .map(|_| (project_id, query_cfg.clone()));
    spawn_query_job_worker(
        state.clone(),
        script_parent,
        sql,
        default_ds,
        named_params,
        pos_params,
        dest,
        progress,
        cancel,
    );

    let _ = state.wait_for_job(&job_id, INSERT_JOB_GRACE_WAIT).await;
    let current = state
        .jobs
        .read()
        .get(&job_id)
        .cloned()
        .unwrap_or(initial_rec);
    Json(job_json(&current)).into_response()
}

fn make_running_job_record(
    job_id: String,
    project_id: String,
    location: String,
    sql: String,
    configuration: Option<JsonValue>,
) -> JobRecord {
    let now = Utc::now();
    let script_meta = make_script_meta(&sql);
    let query_progress =
        bq_lite_core::executor::QueryProgress::from_sql(&sql, now.timestamp_millis())
            .map(std::sync::Arc::new);
    JobRecord {
        job_id,
        project_id,
        location,
        state: JobStatus::Running,
        created_at: now,
        started_at: Some(now),
        ended_at: None,
        result: None,
        error: None,
        total_bytes_processed: 0,
        query: Some(sql),
        configuration,
        load_output_rows: None,
        script_meta,
        query_progress,
        extract_stats: None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Background job worker needs owned server state, parent context, SQL, dataset, params, destination, progress, and cancel flag"
)]
fn spawn_query_job_worker(
    bg_state: ServerState,
    parent_ctx: ScriptParentCtx,
    sql: String,
    default_ds: Option<String>,
    named_params: std::collections::BTreeMap<String, bq_lite_core::BqValue>,
    pos_params: Vec<bq_lite_core::BqValue>,
    dest: Option<(String, JsonValue)>,
    progress: Option<std::sync::Arc<bq_lite_core::executor::QueryProgress>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let start_epoch = bg_state.reset_epoch();
    let bg_job_id = parent_ctx.job_id.clone();
    tokio::spawn(async move {
        let req = ParallelQueryReq {
            sql,
            default_ds,
            named: named_params,
            pos: pos_params,
            dest,
            script_parent: Some(parent_ctx),
            progress,
            cancel: Some(cancel),
        };
        let outcome = execute_query_parallel(&bg_state, req).await;
        if bg_state.reset_epoch() != start_epoch {
            return;
        }
        if outcome.mutated {
            bg_state.persist_if_enabled();
        }
        let (result, error) = match outcome.result {
            Ok(qr) => (Some(std::sync::Arc::new(qr)), None),
            Err(err) => (None, Some(*err)),
        };
        bg_state.finish_job(&bg_job_id, result, error, 0);
    });
}

async fn run_dry_run_query_job(
    state: &ServerState,
    meta: (String, String, String, String, Option<String>),
    named_params: std::collections::BTreeMap<String, bq_lite_core::BqValue>,
    pos_params: Vec<bq_lite_core::BqValue>,
    stored_cfg: Option<JsonValue>,
) -> Response {
    let (project_id, job_id, location, sql, default_ds) = meta;
    let started = Utc::now();
    let (result, error) =
        match dry_run_sql_async(state, sql.clone(), default_ds, named_params, pos_params).await {
            Ok(qr) => (Some(std::sync::Arc::new(qr)), None),
            Err(err) => (None, Some(*err)),
        };
    let script_meta = make_script_meta(&sql);
    let rec = JobRecord {
        job_id,
        project_id,
        location,
        state: JobStatus::Done,
        created_at: started,
        started_at: Some(started),
        ended_at: Some(Utc::now()),
        result,
        error,
        total_bytes_processed: 0,
        query: Some(sql),
        configuration: stored_cfg,
        load_output_rows: None,
        script_meta,
        query_progress: None,
        extract_stats: None,
    };
    let resp = job_json(&rec);
    state.record_job(rec);
    Json(resp).into_response()
}

pub(super) async fn get_job(
    State(state): State<ServerState>,
    Path((project_id, job_id)): Path<(String, String)>,
) -> Response {
    state.jobs.read().get(&job_id).map_or_else(
        || {
            bq_error_response(&BqError::not_found(format!(
                "Not found: Job {project_id}:{job_id}"
            )))
        },
        |rec| Json(job_json(rec)).into_response(),
    )
}

pub(super) async fn cancel_job(
    State(state): State<ServerState>,
    Path((project_id, job_id)): Path<(String, String)>,
) -> Response {
    state.cancel_running_job(&job_id).map_or_else(
        || {
            bq_error_response(&BqError::not_found(format!(
                "Not found: Job {project_id}:{job_id}"
            )))
        },
        |rec| {
            Json(json!({
                "kind": "bigquery#jobCancelResponse",
                "job": job_json(&rec),
            }))
            .into_response()
        },
    )
}

pub(super) async fn get_query_results(
    State(state): State<ServerState>,
    Path((project_id, job_id)): Path<(String, String)>,
    Query(pag): Query<PaginationParams>,
) -> Response {
    let initial = state.jobs.read().get(&job_id).cloned();
    let Some(mut rec) = initial else {
        return bq_error_response(&BqError::not_found(format!(
            "Not found: Job {project_id}:{job_id}"
        )));
    };
    if rec.state == JobStatus::Running {
        let timeout_ms = pag.timeout_ms.unwrap_or(10_000);
        let _ = state
            .wait_for_job(&job_id, Duration::from_millis(timeout_ms))
            .await;
        let Some(updated) = state.jobs.read().get(&job_id).cloned() else {
            return bq_error_response(&BqError::not_found(format!(
                "Not found: Job {project_id}:{job_id}"
            )));
        };
        rec = updated;
        if rec.state == JobStatus::Running {
            return Json(json!({
                "kind": "bigquery#getQueryResultsResponse",
                "jobReference": {
                    "projectId": project_id,
                    "jobId": job_id,
                    "location": rec.location,
                },
                "jobComplete": false,
            }))
            .into_response();
        }
    }
    if let Some(ref err) = rec.error {
        return bq_error_response(err);
    }
    let empty = QueryResult::empty();
    let qr = rec.result.as_deref().unwrap_or(&empty);
    let total = qr.rows.len();
    let start = pag
        .page_token
        .as_deref()
        .and_then(|t| t.parse::<usize>().ok())
        .or(pag.start_index)
        .unwrap_or(0)
        .min(total);
    let max_res = pag.max_results.unwrap_or(10_000);
    let end = start.saturating_add(max_res).min(total);
    let fmt_opts = WireFormatOptions {
        use_int64_timestamp: pag.use_int64_timestamp.unwrap_or(false),
    };
    let payload = QueryResultsPayload {
        kind: "bigquery#getQueryResultsResponse",
        job_reference: JobRefPayload {
            project_id: &project_id,
            job_id: &job_id,
            location: &rec.location,
        },
        schema: encode_schema(&qr.columns),
        rows: WireRows::new(
            &qr.columns,
            qr.rows.get(start..end).unwrap_or(&[]),
            fmt_opts,
        ),
        total_rows: total.to_string(),
        job_complete: true,
        total_bytes_processed: rec.total_bytes_processed.to_string(),
        num_dml_affected_rows: qr.rows_affected.to_string(),
        page_token: (end < total).then(|| end.to_string()),
    };
    Json(payload).into_response()
}
