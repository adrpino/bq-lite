//! Analysis-time type check for `JOIN ... USING (...)` columns.
//!
//! `BigQuery` rejects a `USING` column whose left and right types cannot be compared with `=`,
//! before reading any row. Running the check on the join schemas keeps the error independent
//! of the join strategy (nested loop, hash, streaming) and of whether either side has rows.

use crate::ast::{Ident, JoinConstraint};
use crate::error::{BqError, BqResult};
use crate::executor::context::RowSchema;
use crate::types::coercion::common_supertype;
use crate::types::BqType;

/// Fails with `BigQuery`'s analysis error when a `USING` column has incomparable types.
pub(super) fn validate_using_column_types(
    constraint: &JoinConstraint,
    left: &RowSchema,
    right: &RowSchema,
) -> BqResult<()> {
    let JoinConstraint::Using(cols) = constraint else {
        return Ok(());
    };
    for col in cols {
        let (Some(left_ty), Some(right_ty)) =
            (using_col_type(left, col), using_col_type(right, col))
        else {
            continue;
        };
        if matches!(left_ty, BqType::Array(_)) {
            return Err(BqError::query(format!(
                "Column '{}' in USING has types that do not support equality comparison: {left_ty}",
                col.value
            )));
        }
        if is_checked_scalar(left_ty)
            && is_checked_scalar(right_ty)
            && common_supertype(&[left_ty.clone(), right_ty.clone()]).is_err()
        {
            return Err(BqError::query(format!(
                "Column '{}' in USING has incompatible types that cannot be directly compared \
                 using equality on either side of the join: {left_ty} and {right_ty}",
                col.value
            )));
        }
    }
    Ok(())
}

fn using_col_type<'a>(schema: &'a RowSchema, col: &Ident) -> Option<&'a BqType> {
    schema
        .cols
        .iter()
        .find(|c| !c.is_range_var && c.name.eq_ignore_ascii_case(&col.value))
        .map(|c| &c.ty)
}

/// Only plain scalar types are checked: an untyped `NULL` column carries no type to compare,
/// and `ARRAY`/`STRUCT` comparability is left to row evaluation.
const fn is_checked_scalar(ty: &BqType) -> bool {
    !matches!(
        ty,
        BqType::UntypedNull | BqType::Array(_) | BqType::Struct(_)
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::error::BqErrorKind;
    use crate::executor::context::ColMeta;

    fn schema(cols: &[(&str, BqType)]) -> Arc<RowSchema> {
        let metas = cols
            .iter()
            .map(|(name, ty)| ColMeta {
                qualifier: None,
                name: Arc::from(*name),
                ty: ty.clone(),
                is_range_var: false,
            })
            .collect();
        RowSchema::from_cols(metas)
    }

    fn using(names: &[&str]) -> JoinConstraint {
        JoinConstraint::Using(names.iter().map(|n| Ident::unquoted(*n)).collect())
    }

    #[test]
    fn string_and_int64_are_rejected_with_bigquery_message() {
        let left = schema(&[("v", BqType::String)]);
        let right = schema(&[("v", BqType::Int64)]);
        let err = validate_using_column_types(&using(&["v"]), &left, &right).unwrap_err();
        assert_eq!(err.kind, BqErrorKind::Query);
        assert_eq!(err.http_status(), 400);
        assert_eq!(
            err.message,
            "Column 'v' in USING has incompatible types that cannot be directly compared \
             using equality on either side of the join: STRING and INT64"
        );
    }

    #[test]
    fn coercible_pairs_are_accepted() {
        for (l, r) in [
            (BqType::Int64, BqType::Float64),
            (BqType::Int64, BqType::Numeric),
            (BqType::Date, BqType::Datetime),
            (BqType::String, BqType::String),
        ] {
            let left = schema(&[("v", l.clone())]);
            let right = schema(&[("v", r.clone())]);
            assert!(
                validate_using_column_types(&using(&["v"]), &left, &right).is_ok(),
                "{l} vs {r} must be accepted"
            );
        }
    }

    #[test]
    fn second_using_column_is_checked_case_insensitively() {
        let left = schema(&[("w", BqType::Int64), ("V", BqType::Int64)]);
        let right = schema(&[("w", BqType::Int64), ("v", BqType::String)]);
        let err = validate_using_column_types(&using(&["w", "v"]), &left, &right).unwrap_err();
        assert!(err.message.contains("INT64 and STRING"), "{}", err.message);
    }

    #[test]
    fn untyped_missing_and_nested_columns_are_skipped() {
        let right = schema(&[("v", BqType::String)]);
        for left_ty in [BqType::UntypedNull, BqType::Struct(Vec::new())] {
            let left = schema(&[("v", left_ty)]);
            assert!(validate_using_column_types(&using(&["v"]), &left, &right).is_ok());
        }
        let missing = schema(&[("other", BqType::Int64)]);
        assert!(validate_using_column_types(&using(&["v"]), &missing, &right).is_ok());
        assert!(validate_using_column_types(&JoinConstraint::None, &missing, &right).is_ok());
    }
}
