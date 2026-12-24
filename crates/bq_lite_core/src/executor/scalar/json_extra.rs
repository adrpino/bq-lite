//! `JSON_KEYS`, `JSON_STRIP_NULLS` and the `LAX_*` conversions.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{Number, Value as JsonValue};

use crate::error::{BqError, BqResult};
use crate::types::coercion::cast_value;
use crate::types::{format_float64, BqType, BqValue};

use super::json_path::update_json_path;

pub(super) const JSON_EXTRA_FUNCTIONS: &[&str] = &[
    "JSON_KEYS",
    "JSON_STRIP_NULLS",
    "LAX_BOOL",
    "LAX_FLOAT64",
    "LAX_INT64",
    "LAX_STRING",
];

pub(super) fn eval_json_extra_fn(name: &str, args: &[BqValue]) -> BqResult<Option<BqValue>> {
    let Some(first) = args.first() else {
        return Err(BqError::query(format!("{name} expects a JSON argument")));
    };
    let BqValue::Json(json) = first else {
        return if first.is_null() {
            Ok(Some(BqValue::Null))
        } else {
            Err(BqError::query(format!("{name} expects JSON")))
        };
    };
    match name {
        "JSON_KEYS" => json_keys(json, args).map(Some),
        "JSON_STRIP_NULLS" => json_strip_nulls(json, args).map(Some),
        "LAX_BOOL" => Ok(Some(lax_bool(json))),
        "LAX_FLOAT64" => Ok(Some(lax_float64(json))),
        "LAX_INT64" => Ok(Some(lax_int64(json))),
        "LAX_STRING" => Ok(Some(lax_string(json))),
        _ => Ok(None),
    }
}

struct KeyWalk {
    /// `lax`: enter arrays. `recursive`: also enter arrays directly inside arrays.
    lax: bool,
    recursive: bool,
    max_depth: i64,
    keys: BTreeSet<String>,
}

fn json_keys(json: &JsonValue, args: &[BqValue]) -> BqResult<BqValue> {
    let fail = |detail: String| {
        Err(BqError::semantic(format!(
            "{detail}; error in JSON_KEYS expression"
        )))
    };
    let mut walk = KeyWalk {
        lax: false,
        recursive: false,
        max_depth: i64::MAX,
        keys: BTreeSet::new(),
    };
    for arg in args.iter().skip(1) {
        if let BqValue::Int64(depth) = arg {
            if *depth <= 0 {
                return fail(format!(
                    "max_depth must be positive. provided value: {depth}"
                ));
            }
            walk.max_depth = *depth;
        } else if let BqValue::String(mode) = arg {
            match mode.to_ascii_lowercase().as_str() {
                "strict" => {}
                "lax" => walk.lax = true,
                "lax recursive" | "recursive lax" => {
                    walk.lax = true;
                    walk.recursive = true;
                }
                _ => return fail(format!("Invalid JSON mode specified: {mode}")),
            }
        }
    }
    walk.visit(json, "", 0, false);
    Ok(BqValue::Array(
        walk.keys.into_iter().map(BqValue::String).collect(),
    ))
}

impl KeyWalk {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "Only objects and arrays contain keys"
    )]
    fn visit(&mut self, json: &JsonValue, prefix: &str, depth: i64, in_array: bool) {
        match json {
            JsonValue::Object(map) if depth < self.max_depth => {
                for (key, item) in map {
                    let step = if key.contains(['.', '"']) {
                        JsonValue::from(key.as_str()).to_string()
                    } else {
                        key.clone()
                    };
                    let path = if depth == 0 {
                        step
                    } else {
                        format!("{prefix}.{step}")
                    };
                    self.visit(item, &path, depth + 1, false);
                    self.keys.insert(path);
                }
            }
            JsonValue::Array(items) if self.lax && (self.recursive || !in_array) => {
                for item in items {
                    self.visit(item, prefix, depth, true);
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
struct StripRules {
    arrays: bool,
    empty: bool,
}

fn json_strip_nulls(json: &JsonValue, args: &[BqValue]) -> BqResult<BqValue> {
    if args.iter().skip(1).any(BqValue::is_null) {
        return Ok(BqValue::Null);
    }
    let path = match args.get(1) {
        Some(BqValue::String(path)) => path.as_str(),
        _ => "$",
    };
    let rules = StripRules {
        arrays: !matches!(args.get(2), Some(BqValue::Bool(false))),
        empty: matches!(args.get(3), Some(BqValue::Bool(true))),
    };
    let mut out = json.clone();
    update_json_path(&mut out, path, |target| {
        strip_nulls(target, rules);
        if rules.empty && is_empty(target) {
            *target = JsonValue::Null;
        }
    })?;
    Ok(BqValue::Json(Arc::new(out)))
}

fn is_empty(json: &JsonValue) -> bool {
    json.as_object().is_some_and(serde_json::Map::is_empty)
        || json.as_array().is_some_and(Vec::is_empty)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Scalars have nothing inside to strip"
)]
fn strip_nulls(json: &mut JsonValue, rules: StripRules) {
    // With `include_arrays => FALSE` arrays keep every element, and empty arrays stay.
    let drops = |item: &JsonValue| {
        item.is_null() || (rules.empty && is_empty(item) && (rules.arrays || item.is_object()))
    };
    match json {
        JsonValue::Object(map) => {
            for item in map.values_mut() {
                strip_nulls(item, rules);
            }
            map.retain(|_, item| !drops(item));
        }
        JsonValue::Array(items) => {
            for item in items.iter_mut() {
                strip_nulls(item, rules);
            }
            if rules.arrays {
                items.retain(|item| !drops(item));
            }
        }
        _ => {}
    }
}

fn lax_bool(json: &JsonValue) -> BqValue {
    match json {
        JsonValue::Bool(b) => BqValue::Bool(*b),
        JsonValue::Number(n) => BqValue::Bool(n.as_f64() != Some(0.0)),
        JsonValue::String(s) if s.eq_ignore_ascii_case("true") => BqValue::Bool(true),
        JsonValue::String(s) if s.eq_ignore_ascii_case("false") => BqValue::Bool(false),
        JsonValue::Null | JsonValue::String(_) | JsonValue::Array(_) | JsonValue::Object(_) => {
            BqValue::Null
        }
    }
}

fn lax_float64(json: &JsonValue) -> BqValue {
    let value = match json {
        JsonValue::Number(n) => n.as_f64(),
        JsonValue::String(s) => s.trim().parse().ok(),
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Array(_) | JsonValue::Object(_) => None,
    };
    value.map_or(BqValue::Null, BqValue::Float64)
}

/// Rounds half away from zero; `NULL` when the value does not fit.
fn lax_int64(json: &JsonValue) -> BqValue {
    let exact = match json {
        JsonValue::Bool(b) => Some(i64::from(*b)),
        JsonValue::Number(n) => n.as_i64(),
        JsonValue::String(s) => s.trim().parse().ok(),
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) => return BqValue::Null,
    };
    exact.map_or_else(
        || cast_value(lax_float64(json), &BqType::Int64).unwrap_or(BqValue::Null),
        BqValue::Int64,
    )
}

fn lax_string(json: &JsonValue) -> BqValue {
    let text = match json {
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::String(s) => s.clone(),
        JsonValue::Number(n) => number_text(n),
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) => return BqValue::Null,
    };
    BqValue::String(text)
}

fn number_text(n: &Number) -> String {
    match n.as_f64() {
        Some(v) if n.is_f64() => format_float64(v),
        _ => n.to_string(),
    }
}
