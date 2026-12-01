use std::borrow::Cow;
use std::sync::Arc;

use serde_json::{Map, Value as JsonValue};

use crate::error::{BqError, BqResult};
use crate::types::BqValue;

use super::json_fast::{extract_json_scalar_str, parse_json_path_cached};
use super::json_path::{
    append_json_array_path, insert_json_array_path, remove_json_path, resolve_json_path,
    resolve_json_query_path, set_json_path, write_bq_json_string,
};

pub(super) const JSON_FUNCTIONS: &[&str] = &[
    "BOOL",
    "FLOAT64",
    "INT64",
    "JSON_ARRAY",
    "JSON_ARRAY_APPEND",
    "JSON_ARRAY_INSERT",
    "JSON_EXTRACT",
    "JSON_EXTRACT_ARRAY",
    "JSON_EXTRACT_SCALAR",
    "JSON_EXTRACT_STRING_ARRAY",
    "JSON_FLATTEN",
    "JSON_KEYS",
    "JSON_OBJECT",
    "JSON_QUERY",
    "JSON_QUERY_ARRAY",
    "JSON_REMOVE",
    "JSON_SET",
    "JSON_TYPE",
    "JSON_VALUE",
    "JSON_VALUE_ARRAY",
    "PARSE_JSON",
    "STRING",
    "TO_JSON",
    "TO_JSON_STRING",
];

pub(super) fn eval_json_fn(name: &str, args: Vec<BqValue>) -> BqResult<Option<BqValue>> {
    match name {
        "PARSE_JSON" => eval_parse_json(&args).map(Some),
        "TO_JSON" => eval_to_json(&args).map(Some),
        "TO_JSON_STRING" => eval_to_json_string(&args).map(Some),
        "JSON_QUERY" => eval_json_query(args, false).map(Some),
        "JSON_EXTRACT" => eval_json_query(args, true).map(Some),
        "JSON_VALUE" => eval_json_value(args, false).map(Some),
        "JSON_EXTRACT_SCALAR" => eval_json_value(args, true).map(Some),
        "JSON_QUERY_ARRAY" => eval_json_array_query(args, false, false).map(Some),
        "JSON_EXTRACT_ARRAY" => eval_json_array_query(args, false, true).map(Some),
        "JSON_VALUE_ARRAY" => eval_json_array_query(args, true, false).map(Some),
        "JSON_EXTRACT_STRING_ARRAY" => eval_json_array_query(args, true, true).map(Some),
        "JSON_TYPE" => eval_json_type(args).map(Some),
        "JSON_OBJECT" => eval_json_object(args).map(Some),
        "JSON_ARRAY" => Ok(Some(BqValue::Json(Arc::new(JsonValue::Array(
            args.iter().map(bq_to_json).collect(),
        ))))),
        "JSON_FLATTEN" => eval_json_flatten(&args).map(Some),
        "JSON_KEYS" => eval_json_keys(&args).map(Some),
        "JSON_SET" | "JSON_REMOVE" | "JSON_ARRAY_INSERT" | "JSON_ARRAY_APPEND" => {
            eval_json_mutate(name, args).map(Some)
        }
        "INT64" | "FLOAT64" | "BOOL" | "STRING" => eval_json_typed_accessor(name, args).map(Some),
        _ => Ok(None),
    }
}

fn parse_json_first_key_wins(s: &str) -> BqResult<JsonValue> {
    struct FirstKeyVal(JsonValue);

    impl<'de> serde::Deserialize<'de> for FirstKeyVal {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct ValVisitor;

            impl<'de> serde::de::Visitor<'de> for ValVisitor {
                type Value = FirstKeyVal;

                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("any valid JSON value")
                }

                fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                    Ok(FirstKeyVal(JsonValue::Bool(v)))
                }

                fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                    Ok(FirstKeyVal(JsonValue::from(v)))
                }

                fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                    Ok(FirstKeyVal(JsonValue::from(v)))
                }

                fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                    Ok(FirstKeyVal(
                        serde_json::Number::from_f64(v).map_or(JsonValue::Null, JsonValue::Number),
                    ))
                }

                fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(FirstKeyVal(JsonValue::String(v.to_owned())))
                }

                fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                    Ok(FirstKeyVal(JsonValue::String(v)))
                }

                fn visit_unit<E>(self) -> Result<Self::Value, E> {
                    Ok(FirstKeyVal(JsonValue::Null))
                }

                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut out = Vec::new();
                    while let Some(FirstKeyVal(v)) = seq.next_element()? {
                        out.push(v);
                    }
                    Ok(FirstKeyVal(JsonValue::Array(out)))
                }

                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut out = Map::new();
                    while let Some((k, FirstKeyVal(v))) = map.next_entry::<String, FirstKeyVal>()? {
                        out.entry(k).or_insert(v);
                    }
                    Ok(FirstKeyVal(JsonValue::Object(out)))
                }
            }

            deserializer.deserialize_any(ValVisitor)
        }
    }

    serde_json::from_str::<FirstKeyVal>(s)
        .map(|v| v.0)
        .map_err(|e| BqError::semantic(format!("Invalid JSON: {e}")))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "PARSE_JSON expects STRING or NULL"
)]
fn eval_parse_json(args: &[BqValue]) -> BqResult<BqValue> {
    let Some(first) = args.first() else {
        return Err(BqError::query("PARSE_JSON expects 1 or 2 arguments"));
    };
    match first {
        BqValue::Null => Ok(BqValue::Null),
        BqValue::String(s) => parse_json_first_key_wins(s).map(|v| BqValue::Json(Arc::new(v))),
        _ => Err(BqError::query("PARSE_JSON expects STRING")),
    }
}

fn eval_to_json(args: &[BqValue]) -> BqResult<BqValue> {
    let Some(first) = args.first() else {
        return Err(BqError::query("TO_JSON expects 1 or 2 arguments"));
    };
    Ok(BqValue::Json(Arc::new(bq_to_json(first))))
}

fn eval_to_json_string(args: &[BqValue]) -> BqResult<BqValue> {
    let Some(first) = args.first() else {
        return Err(BqError::query("TO_JSON_STRING expects 1 or 2 arguments"));
    };
    let pretty = matches!(args.get(1), Some(BqValue::Bool(true)));
    let mut out = String::new();
    write_bq_json_string(first, pretty, 0, &mut out, &bq_to_json)?;
    Ok(BqValue::String(out))
}

fn bq_to_json(val: &BqValue) -> JsonValue {
    crate::types::bq_value_to_json(val, false).unwrap_or(JsonValue::Null)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "JSON functions accept JSON or STRING input"
)]
fn extract_json_input(val: &BqValue) -> BqResult<Option<Cow<'_, JsonValue>>> {
    match val {
        BqValue::Null => Ok(None),
        BqValue::Json(j) => Ok(Some(Cow::Borrowed(j.as_ref()))),
        BqValue::String(s) => parse_json_first_key_wins(s).map(|v| Some(Cow::Owned(v))),
        _ => Err(BqError::query("JSON function expects JSON or STRING input")),
    }
}

fn eval_json_query(args: Vec<BqValue>, legacy_brackets: bool) -> BqResult<BqValue> {
    let [doc_v, path_v]: [BqValue; 2] = args
        .try_into()
        .map_err(|_| BqError::query("JSON_QUERY expects 2 arguments"))?;
    let Some(doc) = extract_json_input(&doc_v)? else {
        return Ok(BqValue::Null);
    };
    let BqValue::String(path) = path_v else {
        return if path_v.is_null() {
            Ok(BqValue::Null)
        } else {
            Err(BqError::query("JSONPath must be STRING"))
        };
    };
    let Some(target) = resolve_json_query_path(doc.as_ref(), &path, legacy_brackets)? else {
        return Ok(BqValue::Null);
    };
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "Return JSON when input is JSON, STRING otherwise"
    )]
    match doc_v {
        BqValue::Json(_) => Ok(BqValue::Json(Arc::new(target))),
        _ => Ok(BqValue::String(target.to_string())),
    }
}

/// Zero-clone `JSON_VALUE` / `JSON_EXTRACT_SCALAR` evaluator taking a borrowed document value
/// and `JSONPath` string slice.
pub(in crate::executor) fn eval_json_value_borrowed(
    doc_v: &BqValue,
    path: &str,
    legacy_brackets: bool,
) -> BqResult<BqValue> {
    if doc_v.is_null() {
        return Ok(BqValue::Null);
    }
    if let BqValue::String(raw) = doc_v {
        let segs = parse_json_path_cached(path, legacy_brackets)?;
        return Ok(extract_json_scalar_str(raw, &segs)?.map_or(BqValue::Null, BqValue::String));
    }
    let Some(doc) = extract_json_input(doc_v)? else {
        return Ok(BqValue::Null);
    };
    let Some(target) = resolve_json_path(doc.as_ref(), path, legacy_brackets)? else {
        return Ok(BqValue::Null);
    };
    Ok(json_scalar_to_string(target).map_or(BqValue::Null, BqValue::String))
}

fn eval_json_value(args: Vec<BqValue>, legacy_brackets: bool) -> BqResult<BqValue> {
    if args.is_empty() || args.len() > 2 {
        return Err(BqError::query("JSON_VALUE expects 1 or 2 arguments"));
    }
    let mut it = args.into_iter();
    let doc_v = it.next().unwrap_or(BqValue::Null);
    let path_v = it.next().unwrap_or_else(|| BqValue::String("$".to_owned()));
    if doc_v.is_null() {
        return Ok(BqValue::Null);
    }
    let BqValue::String(path) = path_v else {
        return if path_v.is_null() {
            Ok(BqValue::Null)
        } else {
            Err(BqError::query("JSONPath must be STRING"))
        };
    };
    eval_json_value_borrowed(&doc_v, &path, legacy_brackets)
}

fn eval_json_array_query(
    args: Vec<BqValue>,
    scalar_only: bool,
    legacy_brackets: bool,
) -> BqResult<BqValue> {
    if args.is_empty() || args.len() > 2 {
        return Err(BqError::query("JSON_*_ARRAY expects 1 or 2 arguments"));
    }
    let mut it = args.into_iter();
    let doc_v = it.next().unwrap_or(BqValue::Null);
    let path_v = it.next().unwrap_or_else(|| BqValue::String("$".to_owned()));
    let Some(doc) = extract_json_input(&doc_v)? else {
        return Ok(BqValue::Null);
    };
    let BqValue::String(path) = path_v else {
        return Ok(BqValue::Null);
    };
    let Some(JsonValue::Array(arr)) = resolve_json_path(doc.as_ref(), &path, legacy_brackets)?
    else {
        return Ok(BqValue::Null);
    };
    let items: Vec<BqValue> = arr
        .iter()
        .map(|el| {
            if scalar_only {
                json_scalar_to_string(el).map_or(BqValue::Null, BqValue::String)
            } else if matches!(doc_v, BqValue::Json(_)) {
                BqValue::Json(Arc::new(el.clone()))
            } else {
                BqValue::String(el.to_string())
            }
        })
        .collect();
    Ok(BqValue::Array(items))
}

fn json_scalar_to_string(v: &JsonValue) -> Option<String> {
    match v {
        JsonValue::String(s) => Some(s.clone()),
        JsonValue::Number(n) => Some(n.to_string()),
        JsonValue::Bool(b) => Some(b.to_string()),
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) => None,
    }
}

fn eval_json_type(args: Vec<BqValue>) -> BqResult<BqValue> {
    let [arg]: [BqValue; 1] = args
        .try_into()
        .map_err(|_| BqError::query("JSON_TYPE expects 1 argument"))?;
    let BqValue::Json(j) = arg else {
        return if arg.is_null() {
            Ok(BqValue::Null)
        } else {
            Err(BqError::query("JSON_TYPE expects JSON"))
        };
    };
    let label = match &*j {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "boolean",
        JsonValue::Number(_) => "number",
        JsonValue::String(_) => "string",
        JsonValue::Array(_) => "array",
        JsonValue::Object(_) => "object",
    };
    Ok(BqValue::String(label.to_owned()))
}

fn eval_json_object(args: Vec<BqValue>) -> BqResult<BqValue> {
    if args.len() == 2
        && (matches!(args.first(), Some(BqValue::Array(_)))
            || (matches!(args.first(), Some(BqValue::Null))
                && matches!(args.get(1), Some(BqValue::Array(_) | BqValue::Null))))
    {
        let [keys_v, vals_v]: [BqValue; 2] = args
            .try_into()
            .map_err(|_| BqError::query("JSON_OBJECT expects 2 array arguments"))?;
        return eval_json_object_arrays(keys_v, vals_v);
    }
    if args.len() % 2 != 0 {
        return Err(BqError::query(
            "JSON_OBJECT expects an even number of arguments",
        ));
    }
    let mut map = Map::new();
    let mut it = args.into_iter();
    while let (Some(k), Some(v)) = (it.next(), it.next()) {
        if k.is_null() {
            return Err(BqError::semantic("JSON_OBJECT key cannot be NULL"));
        }
        let BqValue::String(key) = k else {
            return Err(BqError::query("JSON_OBJECT keys must be STRING"));
        };
        map.entry(key).or_insert_with(|| bq_to_json(&v));
    }
    Ok(BqValue::Json(Arc::new(JsonValue::Object(map))))
}

fn eval_json_object_arrays(keys_v: BqValue, vals_v: BqValue) -> BqResult<BqValue> {
    if keys_v.is_null() {
        return Err(BqError::semantic(
            "Invalid input to JSON_OBJECT: The keys array cannot be NULL",
        ));
    }
    if vals_v.is_null() {
        return Err(BqError::semantic(
            "Invalid input to JSON_OBJECT: The values array cannot be NULL",
        ));
    }
    let BqValue::Array(keys) = keys_v else {
        return Err(BqError::query(
            "JSON_OBJECT first argument must be ARRAY<STRING>",
        ));
    };
    let BqValue::Array(vals) = vals_v else {
        return Err(BqError::query("JSON_OBJECT second argument must be ARRAY"));
    };
    if keys.len() != vals.len() {
        return Err(BqError::semantic(
            "JSON_OBJECT key and value arrays must have the same length",
        ));
    }
    let mut map = Map::new();
    for (k, v) in keys.into_iter().zip(vals) {
        if k.is_null() {
            return Err(BqError::semantic("JSON_OBJECT key cannot be NULL"));
        }
        let BqValue::String(key) = k else {
            return Err(BqError::query(
                "JSON_OBJECT key array elements must be STRING",
            ));
        };
        map.entry(key).or_insert_with(|| bq_to_json(&v));
    }
    Ok(BqValue::Json(Arc::new(JsonValue::Object(map))))
}

fn eval_json_keys(args: &[BqValue]) -> BqResult<BqValue> {
    let Some(first) = args.first() else {
        return Err(BqError::query("JSON_KEYS expects 1 argument"));
    };
    let BqValue::Json(j) = first else {
        return if first.is_null() {
            Ok(BqValue::Null)
        } else {
            Err(BqError::query("JSON_KEYS expects JSON"))
        };
    };
    let JsonValue::Object(map) = &**j else {
        return Ok(BqValue::Null);
    };
    Ok(BqValue::Array(
        map.keys().map(|k| BqValue::String(k.clone())).collect(),
    ))
}

fn eval_json_flatten(args: &[BqValue]) -> BqResult<BqValue> {
    let [arg] = args else {
        return Err(BqError::query("JSON_FLATTEN expects 1 argument"));
    };
    if arg.is_null() {
        return Ok(BqValue::Null);
    }
    let BqValue::Json(j) = arg else {
        return Err(BqError::query("JSON_FLATTEN expects JSON"));
    };
    let mut out = Vec::new();
    flatten_json_rec(j, &mut out);
    Ok(BqValue::Array(out))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Non-array JSON values are leaf nodes for JSON_FLATTEN"
)]
fn flatten_json_rec(val: &JsonValue, out: &mut Vec<BqValue>) {
    match val {
        JsonValue::Array(items) => {
            for item in items {
                flatten_json_rec(item, out);
            }
        }
        other => out.push(BqValue::Json(Arc::new(other.clone()))),
    }
}

fn eval_json_mutate(name: &str, args: Vec<BqValue>) -> BqResult<BqValue> {
    let Some(doc_v) = args.first() else {
        return Err(BqError::query(format!(
            "{name} expects at least 2 arguments"
        )));
    };
    let BqValue::Json(doc) = doc_v else {
        return if doc_v.is_null() {
            Ok(BqValue::Null)
        } else {
            Err(BqError::query(format!(
                "{name} expects JSON first argument"
            )))
        };
    };
    let mut cloned = (**doc).clone();
    if name == "JSON_REMOVE" {
        for path_v in args.iter().skip(1) {
            if let BqValue::String(p) = path_v {
                remove_json_path(&mut cloned, p)?;
            }
        }
    } else {
        let mut it = args.into_iter().skip(1);
        while let (Some(p_v), Some(val_v)) = (it.next(), it.next()) {
            if let BqValue::String(p) = p_v {
                let jv = bq_to_json(&val_v);
                match name {
                    "JSON_ARRAY_INSERT" => insert_json_array_path(&mut cloned, &p, jv)?,
                    "JSON_ARRAY_APPEND" => append_json_array_path(&mut cloned, &p, jv)?,
                    _ => set_json_path(&mut cloned, &p, jv)?,
                }
            }
        }
    }
    Ok(BqValue::Json(Arc::new(cloned)))
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "JSON float is verified finite, integral, and within exact i64 range before cast"
)]
fn json_number_to_i64(n: &serde_json::Number) -> BqResult<BqValue> {
    if let Some(i) = n.as_i64() {
        return Ok(BqValue::Int64(i));
    }
    if let Some(f) = n.as_f64() {
        let min_b = -(2.0_f64.powi(63));
        let max_b = 2.0_f64.powi(63);
        if f.is_finite() && f.trunc().to_bits() == f.to_bits() && f >= min_b && f < max_b {
            return Ok(BqValue::Int64(f as i64));
        }
    }
    Err(BqError::semantic("JSON number out of INT64 range"))
}

fn eval_json_typed_accessor(name: &str, args: Vec<BqValue>) -> BqResult<BqValue> {
    if name == "STRING" && !args.is_empty() && args.len() <= 2 {
        if let Some(res) = try_eval_string_temporal(&args)? {
            return Ok(res);
        }
    }
    let [arg]: [BqValue; 1] = args
        .try_into()
        .map_err(|_| BqError::query(format!("{name} expects 1 JSON argument")))?;
    let BqValue::Json(j) = arg else {
        return if arg.is_null() {
            Ok(BqValue::Null)
        } else {
            Err(BqError::query(format!("{name} expects JSON")))
        };
    };
    match (name, &*j) {
        ("INT64", JsonValue::Number(n)) => json_number_to_i64(n),
        ("FLOAT64", JsonValue::Number(n)) => n
            .as_f64()
            .map(BqValue::Float64)
            .ok_or_else(|| BqError::semantic("JSON number out of FLOAT64 range")),
        ("BOOL", JsonValue::Bool(b)) => Ok(BqValue::Bool(*b)),
        ("STRING", JsonValue::String(s)) => Ok(BqValue::String(s.clone())),
        _ => Err(BqError::semantic(format!(
            "JSON value cannot be converted to {name}"
        ))),
    }
}

fn try_eval_string_temporal(args: &[BqValue]) -> BqResult<Option<BqValue>> {
    let Some(first) = args.first() else {
        return Ok(None);
    };
    if args.len() == 2 && (first.is_null() || args.get(1).is_some_and(BqValue::is_null)) {
        return Ok(Some(BqValue::Null));
    }
    match (first, args.get(1)) {
        (BqValue::Date(d), None) => Ok(Some(BqValue::String(d.format("%Y-%m-%d").to_string()))),
        (BqValue::Datetime(dt), None) => Ok(Some(BqValue::String(
            dt.format("%Y-%m-%d %H:%M:%S%.f").to_string(),
        ))),
        (BqValue::Time(t), None) => Ok(Some(BqValue::String(t.format("%H:%M:%S%.f").to_string()))),
        (BqValue::Timestamp(ts), None) => Ok(Some(BqValue::String(
            crate::types::current_default_tz().format_bq_timestamp_string(*ts),
        ))),
        (BqValue::Timestamp(ts), Some(BqValue::String(tz_s))) => {
            let tz = crate::types::BqTimezone::parse(tz_s)?;
            Ok(Some(BqValue::String(tz.format_bq_timestamp_string(*ts))))
        }
        _ => Ok(None),
    }
}
