//! `NORMALIZE`, `NORMALIZE_AND_CASEFOLD`, `CONTAINS_SUBSTR`, `EDIT_DISTANCE`, base32 and `TYPEOF`.

use icu_normalizer::{ComposingNormalizerBorrowed, DecomposingNormalizerBorrowed};

use crate::error::{BqError, BqResult};
use crate::types::{json_to_text, BqType, BqValue};

pub(super) const TEXT_EXTRA_FUNCTIONS: &[&str] = &[
    "CONTAINS_SUBSTR",
    "EDIT_DISTANCE",
    "FROM_BASE32",
    "NORMALIZE",
    "NORMALIZE_AND_CASEFOLD",
    "TO_BASE32",
    "TYPEOF",
];

pub(super) fn eval_text_extra_fn(name: &str, args: &[BqValue]) -> BqResult<Option<BqValue>> {
    match name {
        "NORMALIZE" => eval_normalize(name, args, false),
        "NORMALIZE_AND_CASEFOLD" => eval_normalize(name, args, true),
        "CONTAINS_SUBSTR" => eval_contains_substr(args),
        "EDIT_DISTANCE" => eval_edit_distance(args),
        "TO_BASE32" => match args {
            [BqValue::Null] => Ok(BqValue::Null),
            [BqValue::Bytes(b)] => Ok(BqValue::String(super::encode_base32(b))),
            _ => Err(no_signature(name, args)),
        },
        "FROM_BASE32" => match args {
            [BqValue::Null] => Ok(BqValue::Null),
            [BqValue::String(s)] => super::decode_base32(s)
                .map(BqValue::Bytes)
                .map_err(|_| BqError::semantic("Failed to decode invalid base32 string")),
            _ => Err(no_signature(name, args)),
        },
        "TYPEOF" => match args {
            [arg] => Ok(BqValue::String(type_name(&arg.infer_type()?))),
            _ => Err(no_signature(name, args)),
        },
        _ => return Ok(None),
    }
    .map(Some)
}

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
fn no_signature(name: &str, args: &[BqValue]) -> Box<BqError> {
    let types: Vec<String> = args
        .iter()
        .map(|arg| {
            arg.infer_type()
                .map_or_else(|_| "NULL".to_owned(), |ty| type_name(&ty))
        })
        .collect();
    BqError::query(format!(
        "No matching signature for function {name}\n  Argument types: {}",
        types.join(", ")
    ))
}

/// SQL name of a type; an untyped NULL is an `INT64`.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only untyped NULL and the types that can contain it need a rule"
)]
pub(in crate::executor) fn type_name(ty: &BqType) -> String {
    match ty {
        BqType::UntypedNull => BqType::Int64.to_string(),
        BqType::Array(elem) => format!("ARRAY<{}>", type_name(elem)),
        BqType::Struct(fields) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|f| {
                    let ty = type_name(&f.ty);
                    f.name
                        .as_ref()
                        .filter(|name| !name.is_empty())
                        .map_or_else(|| ty.clone(), |name| format!("{name} {ty}"))
                })
                .collect();
            format!("STRUCT<{}>", fields.join(", "))
        }
        other => other.to_string(),
    }
}

fn normalize(text: &str, mode: &str) -> BqResult<String> {
    let normalized = match mode {
        "NFC" => ComposingNormalizerBorrowed::new_nfc().normalize(text),
        "NFKC" => ComposingNormalizerBorrowed::new_nfkc().normalize(text),
        "NFD" => DecomposingNormalizerBorrowed::new_nfd().normalize(text),
        "NFKD" => DecomposingNormalizerBorrowed::new_nfkd().normalize(text),
        _ => {
            return Err(BqError::query(format!(
                "Invalid normalization mode: {mode}"
            )))
        }
    };
    Ok(normalized.into_owned())
}

/// Unicode full case folding.
fn casefold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            // Dotless i folds to itself, and Cherokee folds to upper case.
            'ı' | '\u{13A0}'..='\u{13F5}' => out.push(c),
            '\u{13F8}'..='\u{13FD}' | '\u{AB70}'..='\u{ABBF}' => out.extend(c.to_uppercase()),
            _ => out.extend(
                c.to_lowercase()
                    .flat_map(char::to_uppercase)
                    .flat_map(char::to_lowercase),
            ),
        }
    }
    out
}

fn normalize_and_casefold(text: &str, mode: &str) -> BqResult<String> {
    normalize(text, mode).map(|normal| casefold(&normal))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only STRING values can be normalized"
)]
fn eval_normalize(name: &str, args: &[BqValue], fold: bool) -> BqResult<BqValue> {
    let (text, mode) = match args {
        [text] => (text, "NFC"),
        [text, BqValue::String(mode)] => (text, mode.as_str()),
        _ => return Err(no_signature(name, args)),
    };
    match text {
        BqValue::Null => Ok(BqValue::Null),
        BqValue::String(s) if fold => normalize_and_casefold(s, mode).map(BqValue::String),
        BqValue::String(s) => normalize(s, mode).map(BqValue::String),
        _ => Err(no_signature(name, args)),
    }
}

/// What `CONTAINS_SUBSTR` looks at in a JSON value.
#[derive(Clone, Copy)]
struct JsonScope {
    keys: bool,
    values: bool,
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "The searched text is a STRING"
)]
fn eval_contains_substr(args: &[BqValue]) -> BqResult<BqValue> {
    let (value, needle, scope) = match args {
        [value, needle] => (value, needle, "JSON_VALUES"),
        [value, needle, BqValue::String(scope)] => (value, needle, scope.as_str()),
        _ => return Err(no_signature("CONTAINS_SUBSTR", args)),
    };
    let needle = match needle {
        BqValue::String(s) => normalize_and_casefold(s, "NFKC")?,
        BqValue::Null => {
            return Err(BqError::query(
                "The second argument of CONTAINS_SUBSTR() must not be null.",
            ))
        }
        _ => return Err(no_signature("CONTAINS_SUBSTR", args)),
    };
    let scope = match scope.to_ascii_uppercase().as_str() {
        "JSON_VALUES" => JsonScope {
            keys: false,
            values: true,
        },
        "JSON_KEYS" => JsonScope {
            keys: true,
            values: false,
        },
        "JSON_KEYS_AND_VALUES" => JsonScope {
            keys: true,
            values: true,
        },
        _ => return Err(BqError::query(format!("Invalid json_scope: {scope}"))),
    };
    Ok(contains(value, &needle, scope)?.map_or(BqValue::Null, BqValue::Bool))
}

/// `None` when nothing matches and a part of the value is NULL.
fn contains(value: &BqValue, needle: &str, scope: JsonScope) -> BqResult<Option<bool>> {
    let parts: Vec<&BqValue> = match value {
        BqValue::Null | BqValue::Bytes(_) => return Ok(None),
        BqValue::Array(items) => items.iter().collect(),
        BqValue::Struct(fields) => fields.iter().map(|f| &f.value).collect(),
        BqValue::Json(json) => return json_contains(json, needle, scope).map(Some),
        BqValue::Bool(_)
        | BqValue::Int64(_)
        | BqValue::Float64(_)
        | BqValue::Numeric(_)
        | BqValue::BigNumeric(_)
        | BqValue::String(_)
        | BqValue::StringCi(_)
        | BqValue::Date(_)
        | BqValue::Datetime(_)
        | BqValue::Time(_)
        | BqValue::Timestamp(_)
        | BqValue::Interval(_)
        | BqValue::Geography(_)
        | BqValue::Range(_) => {
            return Ok(Some(
                normalize_and_casefold(&value.to_string(), "NFKC")?.contains(needle),
            ))
        }
    };
    let mut result = Some(false);
    for part in parts {
        match contains(part, needle, scope)? {
            Some(true) => return Ok(Some(true)),
            Some(false) => {}
            None => result = None,
        }
    }
    Ok(result)
}

fn json_contains(json: &serde_json::Value, needle: &str, scope: JsonScope) -> BqResult<bool> {
    let text_matches =
        |text: &str| normalize_and_casefold(text, "NFKC").map(|text| text.contains(needle));
    match json {
        serde_json::Value::Array(items) => {
            for item in items {
                if json_contains(item, needle, scope)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                if (scope.keys && text_matches(key)?) || json_contains(item, needle, scope)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        serde_json::Value::String(s) => Ok(scope.values && text_matches(s)?),
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            Ok(scope.values && text_matches(&json_to_text(json))?)
        }
    }
}

fn eval_edit_distance(args: &[BqValue]) -> BqResult<BqValue> {
    let (a, b, max) = match args {
        [a, b] => (a, b, i64::MAX),
        [_, _, BqValue::Null] => return Ok(BqValue::Null),
        [a, b, BqValue::Int64(max)] => (a, b, *max),
        _ => return Err(no_signature("EDIT_DISTANCE", args)),
    };
    if max < 0 {
        return Err(BqError::semantic(
            "max_distance must be non-negative; error in EDIT_DISTANCE expression",
        ));
    }
    let distance = match (a, b) {
        (BqValue::Null, _) | (_, BqValue::Null) => return Ok(BqValue::Null),
        (BqValue::String(a), BqValue::String(b)) => levenshtein(
            &a.chars().collect::<Vec<_>>(),
            &b.chars().collect::<Vec<_>>(),
        ),
        (BqValue::Bytes(a), BqValue::Bytes(b)) => levenshtein(a, b),
        _ => return Err(no_signature("EDIT_DISTANCE", args)),
    };
    Ok(BqValue::Int64(distance.min(max)))
}

fn levenshtein<T: PartialEq>(a: &[T], b: &[T]) -> i64 {
    let mut costs: Vec<i64> = (0..).take(b.len() + 1).collect();
    for (row, x) in (1_i64..).zip(a) {
        let mut diagonal = row - 1;
        let mut left = row;
        for (slot, y) in costs.iter_mut().skip(1).zip(b) {
            let substituted = diagonal + i64::from(x != y);
            diagonal = *slot;
            left = substituted.min(left + 1).min(*slot + 1);
            *slot = left;
        }
        if let Some(first) = costs.first_mut() {
            *first = row;
        }
    }
    costs.last().copied().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn casefold_keeps_dotless_i_and_folds_cherokee_to_upper_case() {
        assert_eq!(casefold("ıẞꭰᏸŉΣς"), "ıssᎠᏰʼnσσ");
    }

    #[test]
    fn levenshtein_counts_single_edits() {
        assert_eq!(levenshtein(b"kitten", b"sitting"), 3);
        assert_eq!(levenshtein(b"", b"abc"), 3);
        assert_eq!(levenshtein(b"abc", b""), 3);
    }
}
