use crate::ast::{Expr, OrderByExpr, Select, SelectItem};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext};
use crate::executor::evaluator::eval_expr;
use crate::types::BqValue;

use super::agg::{select_uses_grouping, GroupedKeys};
use super::agg_eval::eval_grouped_expr;
use super::dedup_eval_rows_with_sources;
use super::exec_util::RowSlice;
use super::project::project_eval_rows;
use super::sort::{
    apply_order_by_with_source, eval_limit_offset_bounds, order_by_resolved_by_projection,
};
use super::window::{expr_has_window, select_has_windows};

#[must_use]
pub(in crate::executor) fn select_uses_grouping_public(select: &Select) -> bool {
    select_uses_grouping(select)
}

#[must_use]
pub(in crate::executor) fn select_has_windows_public(select: &Select) -> bool {
    select_has_windows(select)
}

#[must_use]
pub(in crate::executor) fn expr_has_window_public(expr: &Expr) -> bool {
    expr_has_window(expr)
}

pub(in crate::executor) fn eval_limit_offset_bounds_public(
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    ctx: &ExecContext<'_>,
) -> BqResult<(usize, Option<usize>)> {
    eval_limit_offset_bounds(limit, offset, ctx)
}

pub(in crate::executor) fn eval_grouped_bucket_expr(
    expr: &Expr,
    all_rows: &[EvalRow],
    indices: Option<&[usize]>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let slice = indices.map_or(RowSlice::Owned(all_rows), |idx| RowSlice::Indexed {
        rows: all_rows,
        indices: idx,
    });
    eval_grouped_expr(expr, slice, &GroupedKeys::default(), ctx)
}

pub(in crate::executor) fn eval_non_agg_bucket(
    select: &Select,
    order_by: &[OrderByExpr],
    bounds: (usize, Option<usize>),
    all_rows: &[EvalRow],
    indices: Option<&[usize]>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<BqValue>> {
    let (skip, take) = bounds;
    if take == Some(0) {
        return Ok(Vec::new());
    }
    if order_by.is_empty() && !select.distinct && select.as_kind.is_none() {
        if let [SelectItem::Expr { expr, .. }] = select.projection.as_slice() {
            return eval_simple_single_expr_bucket(expr, skip, take, all_rows, indices, ctx);
        }
    }
    let bucket_rows: std::borrow::Cow<'_, [EvalRow]> =
        indices.map_or(std::borrow::Cow::Borrowed(all_rows), |idx| {
            std::borrow::Cow::Owned(
                idx.iter()
                    .filter_map(|&i| all_rows.get(i).cloned())
                    .collect(),
            )
        });
    let mut projected = project_eval_rows(select, &bucket_rows, ctx)?;
    let mut src = if !order_by.is_empty() && !order_by_resolved_by_projection(order_by, &projected)
    {
        bucket_rows.to_vec()
    } else {
        Vec::new()
    };
    if select.distinct {
        let (deduped, _) = dedup_eval_rows_with_sources(projected, src)?;
        projected = deduped;
        src = Vec::new();
    }
    if !order_by.is_empty() {
        let top_k = take.map(|t| skip.saturating_add(t));
        apply_order_by_with_source(&mut projected, &src, order_by, top_k, ctx)?;
        if let Some(k) = top_k {
            projected.truncate(k);
        }
    }
    if skip > 0 {
        projected.drain(..skip.min(projected.len()));
    }
    if let Some(lim) = take {
        projected.truncate(lim);
    }
    let mut out = Vec::with_capacity(projected.len());
    for row in projected {
        if row.col_len() != 1 {
            return Err(BqError::query("Subquery must produce exactly 1 column"));
        }
        out.push(row.values.into_iter().next().unwrap_or(BqValue::Null));
    }
    Ok(out)
}

fn eval_simple_single_expr_bucket(
    expr: &Expr,
    skip: usize,
    take: Option<usize>,
    all_rows: &[EvalRow],
    indices: Option<&[usize]>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<BqValue>> {
    let total = indices.map_or(all_rows.len(), <[usize]>::len);
    let start = skip.min(total);
    let end = take.map_or(total, |t| start.saturating_add(t).min(total));
    let mut out = Vec::with_capacity(end.saturating_sub(start));
    if let Some(idx) = indices {
        for &row_idx in idx.get(start..end).unwrap_or(&[]) {
            if let Some(row) = all_rows.get(row_idx) {
                out.push(eval_expr(expr, row, ctx)?);
            }
        }
    } else {
        for row in all_rows.get(start..end).unwrap_or(&[]) {
            out.push(eval_expr(expr, row, ctx)?);
        }
    }
    Ok(out)
}
