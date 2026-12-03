use chrono::Utc;
use serde_json::{json, Value as JsonValue};

use crate::state::JobRecord;
use crate::wire_json::encode_schema;

pub(super) fn job_json(rec: &JobRecord) -> JsonValue {
    let mut status = json!({ "state": rec.state.as_str() });
    if let Some(ref err) = rec.error {
        if let Some(obj) = status.as_object_mut() {
            obj.insert(
                "errorResult".to_owned(),
                json!({ "reason": err.api_reason(), "message": err.message }),
            );
        }
    }

    let slot_ms = rec.started_at.map_or(0, |start| {
        let end = rec.ended_at.unwrap_or_else(Utc::now);
        end.signed_duration_since(start).num_milliseconds().max(0)
    });

    let mut query_stats = json!({
        "totalBytesProcessed": rec.total_bytes_processed.to_string(),
        "totalSlotMs": slot_ms.to_string(),
    });
    if let Some(obj) = query_stats.as_object_mut() {
        if let Some(ref st) = rec.script_meta.statement_type {
            obj.insert("statementType".to_owned(), json!(st));
        }
        if let Some(ref qr) = rec.result {
            if !qr.columns.is_empty() {
                obj.insert("schema".to_owned(), encode_schema(&qr.columns));
            }
        }
    }

    let mut job_stats = json!({
        "creationTime": rec.created_at.timestamp_millis().to_string(),
        "totalBytesProcessed": rec.total_bytes_processed.to_string(),
        "totalSlotMs": slot_ms.to_string(),
        "query": query_stats,
    });
    if let Some(obj) = job_stats.as_object_mut() {
        if let Some(start) = rec.started_at {
            obj.insert(
                "startTime".to_owned(),
                json!(start.timestamp_millis().to_string()),
            );
        }
        if let Some(end) = rec.ended_at {
            obj.insert(
                "endTime".to_owned(),
                json!(end.timestamp_millis().to_string()),
            );
        }
        if let Some(ref parent_id) = rec.script_meta.parent_job_id {
            obj.insert("parentJobId".to_owned(), json!(parent_id));
        }
        if let Some(n) = rec.script_meta.num_child_jobs {
            obj.insert("numChildJobs".to_owned(), json!(n.to_string()));
        }
        if !rec.script_meta.stack_frames.is_empty() {
            obj.insert(
                "scriptStatistics".to_owned(),
                encode_script_statistics(&rec.script_meta.stack_frames),
            );
        }
        if let Some(out_rows) = rec.load_output_rows {
            obj.insert(
                "load".to_owned(),
                json!({ "outputRows": out_rows.to_string() }),
            );
        }
    }

    let config = build_job_configuration(rec);
    json!({
        "kind": "bigquery#job",
        "id": format!("{}:{}.{}", rec.project_id, rec.location, rec.job_id),
        "jobReference": {
            "projectId": rec.project_id,
            "jobId": rec.job_id,
            "location": rec.location,
        },
        "status": status,
        "statistics": job_stats,
        "configuration": config,
    })
}

fn encode_script_statistics(frames: &[crate::state::JobStackFrame]) -> JsonValue {
    let encoded: Vec<JsonValue> = frames
        .iter()
        .map(|f| {
            let mut entry = json!({
                "startLine": f.start_line,
                "startColumn": f.start_column,
                "endLine": f.end_line,
                "endColumn": f.end_column,
                "text": f.text,
            });
            if let Some(ref proc_id) = f.procedure_id {
                if let Some(eobj) = entry.as_object_mut() {
                    eobj.insert("procedureId".to_owned(), json!(proc_id));
                }
            }
            entry
        })
        .collect();
    json!({
        "evaluationKind": "STATEMENT",
        "stackFrames": encoded,
    })
}

fn build_job_configuration(rec: &JobRecord) -> JsonValue {
    if let Some(mut cfg) = rec.configuration.clone() {
        if let Some(qobj) = cfg.get_mut("query").and_then(JsonValue::as_object_mut) {
            if !qobj.contains_key("query") {
                if let Some(ref sql) = rec.query {
                    qobj.insert("query".to_owned(), json!(sql));
                }
            }
            if !qobj.contains_key("destinationTable") {
                qobj.insert(
                    "destinationTable".to_owned(),
                    json!({
                        "projectId": rec.project_id,
                        "datasetId": "_bqlite_jobs",
                        "tableId": format!("_anon_{}", rec.job_id),
                    }),
                );
            }
        }
        return cfg;
    }
    json!({
        "query": {
            "query": rec.query.as_deref().unwrap_or(""),
            "destinationTable": {
                "projectId": rec.project_id,
                "datasetId": "_bqlite_jobs",
                "tableId": format!("_anon_{}", rec.job_id),
            }
        }
    })
}
