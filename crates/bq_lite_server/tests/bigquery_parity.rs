//! Replays queries whose answers were recorded on real `BigQuery`.
//!
//! `bigquery_parity/cases.jsonl` has one case per line: the SQL and either the schema and rows or
//! the error message. `position` is the `line:column` of the error, empty when `BigQuery` gives
//! none. `our_wording` marks errors that `bq-lite` reports in its own words.

use bq_lite_server::{build_router, ServerState};
use reqwest::Client;
use serde_json::{json, Value};
use tokio::net::TcpListener;

type TestErr = Box<dyn std::error::Error + Send + Sync>;

const CASES: &str = include_str!("bigquery_parity/cases.jsonl");

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `name:TYPE`, with `[]` for repeated fields.
fn column(field: &Value) -> String {
    let repeated = if text(field, "mode") == "REPEATED" {
        "[]"
    } else {
        ""
    };
    format!("{}:{}{repeated}", text(field, "name"), text(field, "type"))
}

/// Replaces `{"v": x}` and `{"f": [..]}` by the value and the list of values.
fn plain(cell: &Value) -> Value {
    if let Some(value) = cell.get("v") {
        return plain(value);
    }
    if let Some(fields) = cell.get("f").or(Some(cell)).and_then(Value::as_array) {
        return fields.iter().map(plain).collect();
    }
    cell.clone()
}

/// `1.0E7` and `10000000.0` are the same `FLOAT` or `TIMESTAMP`.
fn same_value(got: &Value, want: &Value, is_float: bool) -> bool {
    match (got, want) {
        (Value::String(a), Value::String(b)) if is_float => {
            a == b
                || matches!((a.parse::<f64>(), b.parse::<f64>()), (Ok(x), Ok(y)) if x.to_bits() == y.to_bits())
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_value(x, y, is_float))
        }
        _ => got == want,
    }
}

/// First line of the message without ` at [line:column]`.
fn without_position(message: &str) -> String {
    let mut out = message.lines().next().unwrap_or_default().to_owned();
    while let Some(start) = out.find(" at [") {
        let Some(len) = out.get(start..).and_then(|rest| rest.find(']')) else {
            break;
        };
        out.replace_range(start..=start + len, "");
    }
    out
}

/// `line:column` at the end of the message, or nothing.
fn position(message: &str) -> &str {
    message
        .rsplit_once(" at [")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map_or("", |(found, _)| found)
}

fn difference(case: &Value, body: &Value) -> Option<String> {
    let error = body.pointer("/error/message").and_then(Value::as_str);
    if let Some(want) = case.get("error").and_then(Value::as_str) {
        let Some(got) = error else {
            return Some(format!("expected the error {want:?}, got rows"));
        };
        if case.get("our_wording").is_some() {
            return None;
        }
        let place = text(case, "position");
        return (without_position(got) != want || position(got) != place)
            .then(|| format!("expected the error {want:?} at {place:?}, got {got:?}"));
    }
    if let Some(got) = error {
        return Some(format!("unexpected error {got:?}"));
    }
    let schema: Vec<String> = body
        .pointer("/schema/fields")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(column)
        .collect();
    if json!(schema) != json!(list(case, "schema")) {
        return Some(format!(
            "expected the schema {:?}, got {schema:?}",
            list(case, "schema")
        ));
    }
    let rows: Vec<Value> = list(body, "rows").iter().map(plain).collect();
    let want = list(case, "rows");
    let same = rows.len() == want.len()
        && rows.iter().zip(want).all(|(got, want)| {
            let cells = got.as_array().into_iter().flatten();
            let wanted = want.as_array().into_iter().flatten();
            cells.zip(wanted).zip(&schema).all(|((g, w), col)| {
                let is_float = col.contains(":FLOAT") || col.contains(":TIMESTAMP");
                same_value(g, w, is_float)
            })
        });
    (!same).then(|| format!("expected {want:?}, got {rows:?}"))
}

#[tokio::test]
async fn answers_match_the_recorded_ones() -> Result<(), TestErr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let _server = tokio::spawn(async move {
        let _ = axum::serve(listener, build_router(ServerState::new("demo"))).await;
    });
    let client = Client::new();
    let mut failures = Vec::new();
    for line in CASES.lines() {
        let case: Value = serde_json::from_str(line)?;
        let sql = text(&case, "sql");
        let body: Value = client
            .post(format!("http://{addr}/bigquery/v2/projects/demo/queries"))
            .json(&json!({ "useLegacySql": false, "query": sql }))
            .send()
            .await?
            .json()
            .await?;
        if let Some(problem) = difference(&case, &body) {
            failures.push(format!("{sql}\n  {problem}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} answers differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    Ok(())
}
