use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bq_lite_core::{BqError, BqResult};

use crate::state::ServerState;
use crate::wire_json::bq_error_response;

#[derive(Debug, PartialEq, Eq)]
enum ContentRange {
    Query {
        total: Option<usize>,
    },
    Chunk {
        start: usize,
        end: usize,
        total: Option<usize>,
    },
}

fn parse_content_range(raw: &str) -> BqResult<ContentRange> {
    let rest = raw
        .trim()
        .strip_prefix("bytes ")
        .ok_or_else(|| BqError::invalid_argument(format!("Invalid Content-Range: {raw}")))?;
    let (range_part, total_part) = rest
        .split_once('/')
        .ok_or_else(|| BqError::invalid_argument(format!("Invalid Content-Range: {raw}")))?;
    let total = if total_part.trim() == "*" {
        None
    } else {
        Some(total_part.trim().parse::<usize>().map_err(|_| {
            BqError::invalid_argument(format!("Invalid Content-Range total: {raw}"))
        })?)
    };
    if range_part.trim() == "*" {
        return Ok(ContentRange::Query { total });
    }
    let (start_s, end_s) = range_part
        .split_once('-')
        .ok_or_else(|| BqError::invalid_argument(format!("Invalid Content-Range: {raw}")))?;
    let start = start_s
        .trim()
        .parse::<usize>()
        .map_err(|_| BqError::invalid_argument(format!("Invalid Content-Range start: {raw}")))?;
    let end = end_s
        .trim()
        .parse::<usize>()
        .map_err(|_| BqError::invalid_argument(format!("Invalid Content-Range end: {raw}")))?;
    if start > end {
        return Err(BqError::invalid_argument(format!(
            "Invalid Content-Range start > end: {raw}"
        )));
    }
    Ok(ContentRange::Chunk { start, end, total })
}

fn resume_incomplete_response(uploaded_len: usize) -> Response {
    if uploaded_len == 0 {
        return StatusCode::PERMANENT_REDIRECT.into_response();
    }
    let range_hdr = format!("bytes=0-{}", uploaded_len - 1);
    HeaderValue::from_str(&range_hdr).map_or_else(
        |_| StatusCode::PERMANENT_REDIRECT.into_response(),
        |val| (StatusCode::PERMANENT_REDIRECT, [(header::RANGE, val)]).into_response(),
    )
}

pub(super) enum ResumableOutcome {
    Complete(serde_json::Value, Vec<u8>),
    Respond(Response),
}

pub(super) fn process_resumable_put(
    state: &ServerState,
    upload_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> ResumableOutcome {
    let parsed_range = match headers.get(header::CONTENT_RANGE) {
        None => None,
        Some(hdr) => match hdr.to_str() {
            Ok(s) => match parse_content_range(s) {
                Ok(r) => Some(r),
                Err(err) => return ResumableOutcome::Respond(bq_error_response(&err)),
            },
            Err(_) => {
                return ResumableOutcome::Respond(bq_error_response(&BqError::invalid_argument(
                    "Invalid Content-Range header encoding",
                )));
            }
        },
    };

    let mut sessions = state.resumable_uploads.write();
    match parsed_range {
        None => {
            let Some(mut session) = sessions.remove(upload_id) else {
                return ResumableOutcome::Respond(bq_error_response(&BqError::not_found(format!(
                    "Resumable upload session '{upload_id}' not found"
                ))));
            };
            if session.buffer.len().saturating_add(body.len()) > state.max_upload_bytes {
                return ResumableOutcome::Respond(
                    (StatusCode::PAYLOAD_TOO_LARGE, "Upload exceeds maximum size").into_response(),
                );
            }
            session.buffer.extend_from_slice(body);
            ResumableOutcome::Complete(session.meta, session.buffer)
        }
        Some(ContentRange::Query { total }) => {
            let Some(cur_len) = sessions.get(upload_id).map(|s| s.buffer.len()) else {
                return ResumableOutcome::Respond(bq_error_response(&BqError::not_found(format!(
                    "Resumable upload session '{upload_id}' not found"
                ))));
            };
            if total.is_some_and(|t| cur_len >= t) {
                if let Some(done) = sessions.remove(upload_id) {
                    return ResumableOutcome::Complete(done.meta, done.buffer);
                }
            }
            ResumableOutcome::Respond(resume_incomplete_response(cur_len))
        }
        Some(ContentRange::Chunk { start, end, total }) => {
            let Some(session) = sessions.get_mut(upload_id) else {
                return ResumableOutcome::Respond(bq_error_response(&BqError::not_found(format!(
                    "Resumable upload session '{upload_id}' not found"
                ))));
            };
            let expected_len = end.saturating_sub(start).saturating_add(1);
            if body.len() != expected_len {
                return ResumableOutcome::Respond(bq_error_response(&BqError::invalid_argument(
                    format!(
                        "Content-Range length ({expected_len}) does not match body length ({})",
                        body.len()
                    ),
                )));
            }
            if start > session.buffer.len() {
                return ResumableOutcome::Respond(resume_incomplete_response(session.buffer.len()));
            }
            let overlap = session.buffer.len().saturating_sub(start);
            let new_slice = body.get(overlap..).unwrap_or(&[]);
            if session.buffer.len().saturating_add(new_slice.len()) > state.max_upload_bytes {
                sessions.remove(upload_id);
                return ResumableOutcome::Respond(
                    (StatusCode::PAYLOAD_TOO_LARGE, "Upload exceeds maximum size").into_response(),
                );
            }
            session.buffer.extend_from_slice(new_slice);
            let cur_len = session.buffer.len();
            if total.is_some_and(|t| cur_len >= t) {
                if let Some(done) = sessions.remove(upload_id) {
                    return ResumableOutcome::Complete(done.meta, done.buffer);
                }
            }
            ResumableOutcome::Respond(resume_incomplete_response(cur_len))
        }
    }
}
