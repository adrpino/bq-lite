//! Types that cannot be grouped, made distinct, ordered or compared.

use crate::error::{BqError, BqResult};
use crate::executor::evaluator::reject_arrays;
use crate::types::{BqType, BqValue};

/// `JSON`, `GEOGRAPHY`, or a struct that contains one.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Every other type can be a grouping key"
)]
fn ungroupable(ty: &BqType) -> Option<String> {
    match ty {
        BqType::Json | BqType::Geography => Some(ty.to_string()),
        BqType::Array(inner) => ungroupable(inner).map(|name| format!("ARRAY containing {name}")),
        BqType::Struct(fields) => fields
            .iter()
            .find_map(|field| ungroupable(&field.ty))
            .map(|name| format!("STRUCT containing {name}")),
        _ => None,
    }
}

pub(super) fn check_distinct_column(name: &str, ty: &BqType) -> BqResult<()> {
    ungroupable(ty).map_or(Ok(()), |found| {
        Err(BqError::query(format!(
            "Column {name} of type {found} cannot be used in SELECT DISTINCT"
        )))
    })
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Scalar values other than JSON and GEOGRAPHY are grouping keys"
)]
pub(super) fn check_group_key(val: &BqValue) -> BqResult<()> {
    let found = match val {
        BqValue::Json(_) | BqValue::Geography(_) | BqValue::Struct(_) | BqValue::Array(_) => {
            ungroupable(&val.infer_type()?)
        }
        _ => None,
    };
    found.map_or(Ok(()), |found| {
        Err(BqError::query(format!(
            "Grouping by expressions of type {found} is not allowed"
        )))
    })
}

const fn is_nested(val: &BqValue) -> bool {
    matches!(val, BqValue::Array(_) | BqValue::Struct(_))
}

pub(super) fn check_order_key(val: &BqValue) -> BqResult<()> {
    if is_nested(val) && reject_arrays("", val).is_err() {
        return Err(BqError::query(format!(
            "ORDER BY does not support expressions of type {}",
            val.infer_type()?
        )));
    }
    Ok(())
}

pub(super) fn check_min_max_arg(val: &BqValue, is_min: bool) -> BqResult<()> {
    if is_nested(val) {
        return Err(BqError::query(format!(
            "{} is not defined for arguments of type {}",
            if is_min { "MIN" } else { "MAX" },
            val.infer_type()?
        )));
    }
    Ok(())
}
