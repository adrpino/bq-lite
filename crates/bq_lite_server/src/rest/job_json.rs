use bq_lite_core::executor::{PlanStage, TimelineSample};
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
                json!({ "reason": err.api_reason(), "message": err.located_message() }),
            );
        }
    }

    let slot_ms = rec.started_at.map_or(0, |start| {
        let end = rec.ended_at.unwrap_or_else(Utc::now);
        end.signed_duration_since(start).num_milliseconds().max(0)
    });

    let query_stats = build_query_stats(rec, slot_ms);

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
        if let Some(ref ex) = rec.extract_stats {
            let counts: Vec<String> = ex
                .destination_uri_file_counts
                .iter()
                .map(ToString::to_string)
                .collect();
            obj.insert(
                "extract".to_owned(),
                json!({
                    "destinationUriFileCounts": counts,
                    "inputBytes": ex.input_bytes.to_string(),
                }),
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

fn build_query_stats(rec: &JobRecord, slot_ms: i64) -> JsonValue {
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
            if let Some(ref eds) = qr.export_data_stats {
                obj.insert(
                    "exportDataStatistics".to_owned(),
                    json!({
                        "fileCount": eds.file_count.to_string(),
                        "rowCount": eds.row_count.to_string(),
                    }),
                );
            }
        }
        if let Some(ref progress) = rec.query_progress {
            let now_ms = rec.ended_at.unwrap_or_else(Utc::now).timestamp_millis();
            let (stages, timeline) = progress.snapshot(now_ms);
            if !stages.is_empty() {
                obj.insert("queryPlan".to_owned(), encode_query_plan(&stages));
            }
            if !timeline.is_empty() {
                obj.insert("timeline".to_owned(), encode_timeline(&timeline));
            }
        }
    }
    query_stats
}

fn encode_query_plan(stages: &[PlanStage]) -> JsonValue {
    let encoded: Vec<JsonValue> = stages
        .iter()
        .map(|s| {
            let steps: Vec<JsonValue> = s
                .steps
                .iter()
                .map(|st| {
                    json!({
                        "kind": st.kind,
                        "substeps": st.substeps,
                    })
                })
                .collect();
            let input_stages: Vec<String> = s.input_stages.iter().map(u64::to_string).collect();
            let compute_ms = s.slot_ms;
            let mut stage = json!({
                "id": s.id.to_string(),
                "name": s.name,
                "status": s.status.as_str(),
                "parallelInputs": s.parallel_inputs.to_string(),
                "completedParallelInputs": s.completed_parallel_inputs.to_string(),
                "recordsRead": s.records_read.to_string(),
                "recordsWritten": s.records_written.to_string(),
                "slotMs": s.slot_ms.to_string(),
                "shuffleOutputBytes": s.shuffle_output_bytes.to_string(),
                "shuffleOutputBytesSpilled": "0",
                "waitMsAvg": "0",
                "waitMsMax": "0",
                "waitRatioAvg": 0.0,
                "waitRatioMax": 0.0,
                "readMsAvg": "0",
                "readMsMax": "0",
                "readRatioAvg": 0.0,
                "readRatioMax": 0.0,
                "computeMsAvg": compute_ms.to_string(),
                "computeMsMax": compute_ms.to_string(),
                "computeRatioAvg": 1.0,
                "computeRatioMax": 1.0,
                "writeMsAvg": "0",
                "writeMsMax": "0",
                "writeRatioAvg": 0.0,
                "writeRatioMax": 0.0,
                "steps": steps,
            });
            if let Some(obj) = stage.as_object_mut() {
                if !input_stages.is_empty() {
                    obj.insert("inputStages".to_owned(), json!(input_stages));
                }
                if let Some(start) = s.start_ms {
                    obj.insert("startMs".to_owned(), json!(start.to_string()));
                }
                if let Some(end) = s.end_ms {
                    obj.insert("endMs".to_owned(), json!(end.to_string()));
                }
            }
            stage
        })
        .collect();
    JsonValue::Array(encoded)
}

fn encode_timeline(samples: &[TimelineSample]) -> JsonValue {
    let encoded: Vec<JsonValue> = samples
        .iter()
        .map(|s| {
            json!({
                "elapsedMs": s.elapsed_ms.to_string(),
                "totalSlotMs": s.total_slot_ms.to_string(),
                "pendingUnits": s.pending_units.to_string(),
                "completedUnits": s.completed_units.to_string(),
                "activeUnits": s.active_units.to_string(),
                "estimatedRunnableUnits": s.estimated_runnable_units.to_string(),
            })
        })
        .collect();
    JsonValue::Array(encoded)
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
