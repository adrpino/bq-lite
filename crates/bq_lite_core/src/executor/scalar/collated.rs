//! String functions with arguments that have the collation `und:ci`.

use std::ops::Range;

use crate::error::{BqError, BqResult};
use crate::executor::context::ExecContext;
use crate::types::collation::{find_ci, UND_CI};
use crate::types::BqValue;

/// Functions that reject a collation on their first argument.
const REJECTED: &[&str] = &[
    "INITCAP",
    "TRANSLATE",
    "REGEXP_CONTAINS",
    "REGEXP_EXTRACT",
    "REGEXP_EXTRACT_ALL",
    "REGEXP_INSTR",
    "REGEXP_REPLACE",
    "JSON_VALUE",
    "JSON_VALUE_ARRAY",
    "JSON_QUERY",
    "JSON_QUERY_ARRAY",
    "JSON_EXTRACT",
    "JSON_EXTRACT_ARRAY",
    "JSON_EXTRACT_SCALAR",
];

/// Functions whose text result does not take the collation of the arguments.
const WITHOUT_RESULT: &[&str] = &[
    "FORMAT",
    "TO_JSON_STRING",
    "TO_HEX",
    "TO_BASE64",
    "TO_BASE32",
];

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
pub(in crate::executor) fn collation_not_supported(function: &str) -> Box<BqError> {
    BqError::query(format!(
        "Function '{function}' with collation '{UND_CI}' is not supported."
    ))
}

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
pub(in crate::executor) fn collation_not_allowed() -> Box<BqError> {
    BqError::query(format!(
        "Collation is not allowed on argument 1 (\"{UND_CI}\"). \
         Use COLLATE(arg, '') to remove collation"
    ))
}

/// Whether the text that the function returns takes the collation of its arguments.
pub(in crate::executor) fn keeps_collation(upper: &str) -> bool {
    !WITHOUT_RESULT.contains(&upper)
}

fn reject_collation(upper: &str, args: &[BqValue]) -> BqResult<()> {
    if REJECTED.contains(&upper) && matches!(args.first(), Some(BqValue::StringCi(_))) {
        return Err(collation_not_allowed());
    }
    if upper == "RANGE_BUCKET" && args.iter().any(has_collation) {
        return Err(collation_not_supported("range_bucket"));
    }
    Ok(())
}

pub(in crate::executor) fn has_collation(value: &BqValue) -> bool {
    match value {
        BqValue::StringCi(_) => true,
        // All elements have the same type.
        BqValue::Array(items) => matches!(
            items.iter().find(|item| !item.is_null()),
            Some(BqValue::StringCi(_))
        ),
        BqValue::Null
        | BqValue::Bool(_)
        | BqValue::Int64(_)
        | BqValue::Float64(_)
        | BqValue::Numeric(_)
        | BqValue::BigNumeric(_)
        | BqValue::String(_)
        | BqValue::Bytes(_)
        | BqValue::Date(_)
        | BqValue::Datetime(_)
        | BqValue::Time(_)
        | BqValue::Timestamp(_)
        | BqValue::Interval(_)
        | BqValue::Json(_)
        | BqValue::Geography(_)
        | BqValue::Range(_)
        | BqValue::Struct(_) => false,
    }
}

/// Runs the function on plain text and gives the result the collation again.
pub(super) fn eval_collated(
    name: &str,
    args: Vec<BqValue>,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<BqValue>> {
    reject_collation(name, &args)?;
    if let Some(found) = search(name, &args) {
        return Ok(Some(found));
    }
    let plain = args.into_iter().map(BqValue::without_collation).collect();
    let result = super::eval_scalar_plain(name, plain, ctx)?;
    Ok(result.map(|value| {
        if keeps_collation(name) {
            with_collation(value)
        } else {
            value
        }
    }))
}

fn with_collation(value: BqValue) -> BqValue {
    if let BqValue::Array(items) = value {
        BqValue::Array(items.into_iter().map(BqValue::with_und_ci).collect())
    } else {
        value.with_und_ci()
    }
}

fn matches_in(text: &str, needle: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(range) = find_ci(text, needle, from).filter(|range| !range.is_empty()) {
        from = range.end;
        found.push(range);
    }
    found
}

/// The parts of the text between the matches.
fn pieces<'a>(text: &'a str, needle: &str) -> Vec<&'a str> {
    let mut from = 0;
    let mut parts = Vec::new();
    for range in matches_in(text, needle) {
        parts.push(text.get(from..range.start).unwrap_or_default());
        from = range.end;
    }
    parts.push(text.get(from..).unwrap_or_default());
    parts
}

/// 1-based position in characters, or 0.
fn position(text: &str, needle: &str) -> BqValue {
    let found = find_ci(text, needle, 0).map_or(0, |range| {
        text.get(..range.start)
            .map_or(0, |before| before.chars().count() + 1)
    });
    BqValue::Int64(i64::try_from(found).unwrap_or(i64::MAX))
}

fn starts_with(text: &str, prefix: &str) -> bool {
    find_ci(text, prefix, 0).is_some_and(|range| range.start == 0)
}

fn ends_with(text: &str, suffix: &str) -> bool {
    suffix.is_empty()
        || text.char_indices().any(|(start, _)| {
            text.get(start..)
                .is_some_and(|tail| crate::types::collation::equal_ci(tail, suffix))
        })
}

/// Functions that look for text. `None` when the plain function gives the same answer.
fn search(name: &str, args: &[BqValue]) -> Option<BqValue> {
    let text = args.first()?.as_text()?;
    if name == "SPLIT" {
        let delimiter = args.get(1).map_or(Some(","), BqValue::as_text)?;
        if delimiter.is_empty() {
            return None;
        }
        let parts = pieces(text, delimiter);
        let values = parts
            .into_iter()
            .map(|part| BqValue::StringCi(part.to_owned()));
        return Some(BqValue::Array(values.collect()));
    }
    let needle = args.get(1)?.as_text()?;
    match (name, args) {
        ("STRPOS" | "INSTR", [_, _]) => Some(position(text, needle)),
        ("STARTS_WITH", [_, _]) => Some(BqValue::Bool(starts_with(text, needle))),
        ("ENDS_WITH", [_, _]) => Some(BqValue::Bool(ends_with(text, needle))),
        ("REPLACE", [_, _, with]) if !needle.is_empty() => Some(BqValue::StringCi(
            pieces(text, needle).join(with.as_text()?),
        )),
        _ => None,
    }
}
