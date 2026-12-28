use std::cell::Cell;

use crate::ast::{Expr, InTarget, Literal};
use crate::error::{BqError, BqResult};
use crate::executor::context::{ExecContext, RowRef};
use crate::types::{BqType, BqValue};

use super::subquery::eval_in_values;
use super::subquery_cache::{build_in_index_from_values, probe_in_index, CachedSubquery};
use super::{cast_float_literal, eval_node, is_float_literal_expr};

/// Evaluates `IN (<list>)` and `IN UNNEST(<array>)` with one-time `InLookupIndex`
/// caching whenever the target expressions are row-independent and pure.
pub(super) fn eval_in_list_or_unnest_cached(
    lhs: &BqValue,
    negated: bool,
    target: &InTarget,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let key = std::ptr::from_ref(target) as usize;
    let literal_type = match target {
        InTarget::List(_) => literal_target_type(lhs),
        InTarget::Unnest(_) | InTarget::Subquery(_) => None,
    };

    if let Ok(cache) = ctx.subquery_cache.try_borrow() {
        match cache.entries.get(&key) {
            Some(CachedSubquery::InList {
                literal_type: cached_t,
                index,
            }) if *cached_t == literal_type || lhs.is_null() => {
                return probe_in_index(lhs, negated, index);
            }
            Some(CachedSubquery::Uncacheable) => {
                let candidates =
                    eval_in_target_candidates(target, literal_type.as_ref(), row, ctx)?;
                return eval_in_values(lhs, negated, &candidates);
            }
            _ => {}
        }
    }

    if !is_cacheable_in_target(target) {
        if let Ok(mut cache) = ctx.subquery_cache.try_borrow_mut() {
            cache.entries.insert(key, CachedSubquery::Uncacheable);
        }
        let candidates = eval_in_target_candidates(target, literal_type.as_ref(), row, ctx)?;
        return eval_in_values(lhs, negated, &candidates);
    }

    let local_impure = Cell::new(false);
    let tracked_ctx = ctx.with_impure_tracker(&local_impure);
    let candidates = eval_in_target_candidates(target, literal_type.as_ref(), row, &tracked_ctx)?;
    if local_impure.get() {
        ctx.mark_impure();
        if let Ok(mut cache) = ctx.subquery_cache.try_borrow_mut() {
            cache.entries.insert(key, CachedSubquery::Uncacheable);
        }
        return eval_in_values(lhs, negated, &candidates);
    }

    let index = build_in_index_from_values(candidates);
    let result = probe_in_index(lhs, negated, &index);
    if let Ok(mut cache) = ctx.subquery_cache.try_borrow_mut() {
        cache.entries.insert(
            key,
            CachedSubquery::InList {
                literal_type,
                index,
            },
        );
    }
    result
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only these values give their type to the literals of an IN list"
)]
const fn literal_target_type(lhs: &BqValue) -> Option<BqType> {
    match lhs {
        BqValue::Date(_) => Some(BqType::Date),
        BqValue::Datetime(_) => Some(BqType::Datetime),
        BqValue::Time(_) => Some(BqType::Time),
        BqValue::Timestamp(_) => Some(BqType::Timestamp),
        BqValue::Numeric(_) => Some(BqType::Numeric),
        BqValue::BigNumeric(_) => Some(BqType::BigNumeric),
        _ => None,
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "UNNEST target must evaluate to Null or Array"
)]
fn eval_in_target_candidates(
    target: &InTarget,
    literal_type: Option<&BqType>,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<BqValue>> {
    match target {
        InTarget::List(exprs) => exprs
            .iter()
            .map(|e| {
                let v = eval_node(e, row, ctx)?;
                if let Some(tty) = literal_type {
                    if matches!(tty, BqType::Numeric | BqType::BigNumeric)
                        && is_float_literal_expr(e)
                    {
                        return cast_float_literal(e, v, tty);
                    }
                    if matches!(e, Expr::Literal(Literal::String(_))) && !v.is_null() {
                        return crate::types::coercion::cast_value(v, tty);
                    }
                }
                Ok(v)
            })
            .collect(),
        InTarget::Unnest(arr_expr) => match eval_node(arr_expr, row, ctx)? {
            BqValue::Null => Ok(Vec::new()),
            BqValue::Array(items) => Ok(items),
            other => Err(BqError::query(format!(
                "UNNEST expects ARRAY, got {}",
                other.infer_type()?
            ))),
        },
        InTarget::Subquery(_) => Ok(Vec::new()),
    }
}

fn is_cacheable_in_target(target: &InTarget) -> bool {
    match target {
        InTarget::List(exprs) => exprs.iter().all(is_row_independent_expr),
        InTarget::Unnest(arr_expr) => is_row_independent_expr(arr_expr),
        InTarget::Subquery(_) => false,
    }
}

/// Returns true only when `expr` contains no column/identifier/subquery references
/// that could vary across rows. Impurity (e.g. `RAND()`) is checked dynamically on first eval.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Conservative allowlist: any unrecognized/row-referencing Expr returns false"
)]
fn is_row_independent_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::PositionalParam(_) | Expr::SystemVar(_) => {
            true
        }
        Expr::Unary { expr: inner, .. } => is_row_independent_expr(inner),
        Expr::Binary { left, right, .. } => {
            is_row_independent_expr(left) && is_row_independent_expr(right)
        }
        Expr::Cast {
            expr: inner,
            format,
            time_zone,
            ..
        } => {
            is_row_independent_expr(inner)
                && format.as_deref().is_none_or(is_row_independent_expr)
                && time_zone.as_deref().is_none_or(is_row_independent_expr)
        }
        Expr::ArrayLiteral { elements, .. } => elements.iter().all(is_row_independent_expr),
        Expr::StructLiteral { fields, .. } => {
            fields.iter().all(|f| is_row_independent_expr(&f.expr))
        }
        Expr::Function(fc) => {
            fc.over.is_none()
                && fc.order_by.is_empty()
                && fc.having.is_none()
                && fc.limit.as_deref().is_none_or(is_row_independent_expr)
                && fc.args.iter().all(|a| is_row_independent_expr(&a.expr))
        }
        Expr::Extract {
            expr: inner,
            time_zone,
            ..
        } => {
            is_row_independent_expr(inner)
                && time_zone.as_deref().is_none_or(is_row_independent_expr)
        }
        _ => false,
    }
}
