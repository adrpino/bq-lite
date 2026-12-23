use std::collections::{BTreeMap, BTreeSet};

use bq_lite_core::catalog::TableRef;
use bq_lite_core::BqValue;
use chrono::Utc;
use tonic::{Response, Status};

use crate::state::{ServerState, WriteStreamRecord, WriteStreamType};

use super::proto::{
    storage_error_code, BatchCommitWriteStreamsRequest, BatchCommitWriteStreamsResponse,
    FinalizeWriteStreamResponse, FlushRowsRequest, FlushRowsResponse, StorageError, Timestamp,
};
use super::read::{bq_err_to_status, parse_table_resource};

pub(super) fn handle_finalize(
    state: &ServerState,
    name: &str,
) -> Result<Response<FinalizeWriteStreamResponse>, Box<Status>> {
    let count = {
        let mut streams = state.write_streams.write();
        let rec = streams.get_mut(name).ok_or_else(|| {
            Box::new(Status::not_found(format!("WriteStream '{name}' not found")))
        })?;
        rec.finalized = true;
        let total = rec.flushed_count.saturating_add(rec.staged_rows.len());
        let len = i64::try_from(total).unwrap_or(i64::MAX);
        drop(streams);
        len
    };
    Ok(Response::new(FinalizeWriteStreamResponse {
        row_count: count,
    }))
}

pub(super) fn handle_flush_rows(
    state: &ServerState,
    req: &FlushRowsRequest,
) -> Result<Response<FlushRowsResponse>, Box<Status>> {
    let write_guard = state.write_lock.lock();
    let (tref, to_insert, flushed_end) = {
        let streams = state.write_streams.read();
        let rec = streams.get(&req.write_stream).ok_or_else(|| {
            Box::new(Status::not_found(format!(
                "WriteStream '{}' not found",
                req.write_stream
            )))
        })?;
        if rec.stream_type != WriteStreamType::Buffered {
            return Err(Box::new(Status::invalid_argument(
                "FlushRows is only valid on BUFFERED write streams",
            )));
        }
        let max_idx = rec.flushed_count.saturating_add(rec.staged_rows.len());
        let target_end = req.offset.as_ref().map_or(max_idx, |off| {
            let idx = usize::try_from(off.value.max(0)).unwrap_or(0);
            idx.saturating_add(1).min(max_idx)
        });
        if target_end <= rec.flushed_count {
            let last_off = i64::try_from(rec.flushed_count.saturating_sub(1)).unwrap_or(0);
            return Ok(Response::new(FlushRowsResponse { offset: last_off }));
        }
        let to_flush = target_end.saturating_sub(rec.flushed_count);
        let rows: Vec<Vec<BqValue>> = rec.staged_rows.iter().take(to_flush).cloned().collect();
        let table = rec.table.clone();
        drop(streams);
        (table, rows, target_end)
    };

    if !to_insert.is_empty() {
        let flush_len = to_insert.len();
        {
            let mut eng = state.engine.write();
            eng.insert_rows(&tref, to_insert)
                .map_err(|e| bq_err_to_status(&e))?;
        }
        {
            let mut streams = state.write_streams.write();
            if let Some(rec) = streams.get_mut(&req.write_stream) {
                let drain_n = flush_len.min(rec.staged_rows.len());
                let _ = rec.staged_rows.drain(..drain_n);
                if rec.staged_rows.is_empty() {
                    rec.staged_rows = Vec::new();
                }
                rec.flushed_count = flushed_end;
            }
        }
        drop(write_guard);
        state.persist_if_enabled();
    }
    let out_off = i64::try_from(flushed_end.saturating_sub(1)).unwrap_or(0);
    Ok(Response::new(FlushRowsResponse { offset: out_off }))
}

fn is_valid_write_stream_resource(name: &str) -> bool {
    let parts: Vec<&str> = name.split('/').collect();
    matches!(
        parts.as_slice(),
        ["projects", p, "datasets", d, "tables", t, "streams", s]
            if !p.is_empty() && !d.is_empty() && !t.is_empty() && !s.is_empty()
    )
}

fn validate_write_stream_names(names: &[String]) -> Result<(), Box<Status>> {
    if names.is_empty() {
        return Err(Box::new(Status::invalid_argument(
            "write_streams must not be empty",
        )));
    }
    let mut seen = BTreeSet::new();
    for sname in names {
        if !is_valid_write_stream_resource(sname) {
            return Err(Box::new(Status::invalid_argument(format!(
                "Invalid stream name: '{sname}'"
            ))));
        }
        if !seen.insert(sname.as_str()) {
            return Err(Box::new(Status::invalid_argument(format!(
                "Duplicate stream name: '{sname}'"
            ))));
        }
    }
    Ok(())
}

fn validate_commit_streams(
    streams: &BTreeMap<String, WriteStreamRecord>,
    tref: &TableRef,
    names: &[String],
) -> Vec<StorageError> {
    let mut errors = Vec::new();
    for sname in names {
        let Some(rec) = streams.get(sname) else {
            errors.push(StorageError {
                code: storage_error_code::STREAM_NOT_FOUND,
                entity: sname.clone(),
                error_message: format!("WriteStream '{sname}' not found"),
            });
            continue;
        };
        if rec.stream_type != WriteStreamType::Pending {
            errors.push(StorageError {
                code: storage_error_code::INVALID_STREAM_TYPE,
                entity: sname.clone(),
                error_message: "Stream must be of type PENDING.".to_owned(),
            });
        } else if rec.commit_time.is_some() {
            errors.push(StorageError {
                code: storage_error_code::STREAM_ALREADY_COMMITTED,
                entity: sname.clone(),
                error_message: "Stream is already committed.".to_owned(),
            });
        } else if !rec.finalized {
            errors.push(StorageError {
                code: storage_error_code::INVALID_STREAM_STATE,
                entity: sname.clone(),
                error_message: "Stream is not finalized.".to_owned(),
            });
        } else if rec.table != *tref {
            errors.push(StorageError {
                code: storage_error_code::INVALID_STREAM_STATE,
                entity: sname.clone(),
                error_message: "Stream does not belong to target table.".to_owned(),
            });
        }
    }
    errors
}

pub(super) fn handle_batch_commit(
    state: &ServerState,
    req: &BatchCommitWriteStreamsRequest,
) -> Result<Response<BatchCommitWriteStreamsResponse>, Box<Status>> {
    let tref = parse_table_resource(&req.parent)?;
    validate_write_stream_names(&req.write_streams)?;

    let _write_guard = state.write_lock.lock();

    // Pass 1: read-only validation of all streams; clone rows only if every stream is valid.
    let commit_rows = {
        let streams = state.write_streams.read();
        let errors = validate_commit_streams(&streams, &tref, &req.write_streams);
        if !errors.is_empty() {
            return Ok(Response::new(BatchCommitWriteStreamsResponse {
                commit_time: None,
                stream_errors: errors,
            }));
        }
        let mut rows = Vec::new();
        for sname in &req.write_streams {
            if let Some(rec) = streams.get(sname) {
                rows.extend(rec.staged_rows.iter().cloned());
            }
        }
        drop(streams);
        rows
    };

    // Pass 2: insert rows before mutating stream state so a failed insert cannot drop rows.
    let inserted = !commit_rows.is_empty();
    if inserted {
        let mut eng = state.engine.write();
        eng.insert_rows(&tref, commit_rows)
            .map_err(|e| bq_err_to_status(&e))?;
    }

    let now = Utc::now();
    {
        let mut streams = state.write_streams.write();
        for sname in &req.write_streams {
            if let Some(rec) = streams.get_mut(sname) {
                rec.flushed_count = rec.flushed_count.saturating_add(rec.staged_rows.len());
                rec.staged_rows = Vec::new();
                rec.commit_time = Some(now);
            }
        }
        drop(streams);
    }

    if inserted {
        state.persist_if_enabled();
    }

    Ok(Response::new(BatchCommitWriteStreamsResponse {
        commit_time: Some(Timestamp {
            seconds: now.timestamp(),
            nanos: 0,
        }),
        stream_errors: Vec::new(),
    }))
}
