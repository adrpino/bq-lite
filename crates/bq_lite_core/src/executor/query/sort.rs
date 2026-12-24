use std::cmp::Ordering;
use std::sync::Arc;

use crate::ast::{Expr, Literal, OrderByExpr, UnaryOp};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowSchema};
use crate::executor::evaluator::{compare_values, eval_expr};
use crate::types::BqValue;

/// Returns true when every `ORDER BY` expression can be evaluated purely from `schema`
/// (with integer ordinals validated within `1..=schema.cols.len()`).
pub(super) fn order_by_resolved_by_schema(order_by: &[OrderByExpr], schema: &RowSchema) -> bool {
    order_by.iter().all(|ob| {
        if let Expr::Literal(lit) = &ob.expr {
            matches!(lit, Literal::Int(pos) if usize::try_from(*pos - 1).is_ok_and(|idx| idx < schema.cols.len()))
        } else {
            expr_resolved_by_schema(&ob.expr, schema)
        }
    })
}

/// Returns true when every `ORDER BY` expression can be evaluated purely from `projected`
/// without retaining or merging the pre-projection source rows.
pub(super) fn order_by_resolved_by_projection(
    order_by: &[OrderByExpr],
    projected: &[EvalRow],
) -> bool {
    let Some(first) = projected.first() else {
        return true;
    };
    if !projected
        .iter()
        .skip(1)
        .all(|r| Arc::ptr_eq(&r.schema, &first.schema))
    {
        return false;
    }
    order_by
        .iter()
        .all(|ob| expr_resolved_by_schema(&ob.expr, &first.schema))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Complex expressions conservatively keep source rows for ORDER BY resolution"
)]
fn expr_resolved_by_schema(expr: &Expr, schema: &RowSchema) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::PositionalParam(_) | Expr::SystemVar(_) => {
            true
        }
        Expr::Ident(id) => matches!(schema.lookup_ident_slot(&id.value), Ok(Some(_))),
        Expr::Grouped(inner)
        | Expr::Unary { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::Is { expr: inner, .. }
        | Expr::FieldAccess { expr: inner, .. }
        | Expr::Extract { expr: inner, .. } => expr_resolved_by_schema(inner, schema),
        Expr::Binary { left, right, .. } => {
            expr_resolved_by_schema(left, schema) && expr_resolved_by_schema(right, schema)
        }
        _ => false,
    }
}

pub(super) fn sort_with_order_keys<T>(
    items: &mut [(T, Vec<BqValue>)],
    order_by: &[OrderByExpr],
) -> BqResult<()> {
    let mut sort_err: Option<Box<BqError>> = None;
    items.sort_by(|(_, ka), (_, kb)| {
        if sort_err.is_some() {
            return Ordering::Equal;
        }
        match compare_key_slices(ka, kb, order_by) {
            Ok(ord) => ord,
            Err(e) => {
                sort_err = Some(e);
                Ordering::Equal
            }
        }
    });
    sort_err.map_or(Ok(()), Err)
}

pub(super) fn compare_single_order_key(
    va: &BqValue,
    vb: &BqValue,
    ob: &OrderByExpr,
) -> BqResult<Ordering> {
    let asc = ob.asc.unwrap_or(true);
    let nulls_first = ob.nulls_first.unwrap_or(asc);
    match (va.is_null(), vb.is_null()) {
        (true, true) => Ok(Ordering::Equal),
        (true, false) => Ok(if nulls_first {
            Ordering::Less
        } else {
            Ordering::Greater
        }),
        (false, true) => Ok(if nulls_first {
            Ordering::Greater
        } else {
            Ordering::Less
        }),
        (false, false) => {
            super::key_types::check_order_key(va)?;
            let a_nan = matches!(va, BqValue::Float64(f) if f.is_nan());
            let b_nan = matches!(vb, BqValue::Float64(f) if f.is_nan());
            let raw = match (a_nan, b_nan) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                (false, false) => compare_values(va, vb)?.unwrap_or(Ordering::Equal),
            };
            Ok(if asc { raw } else { raw.reverse() })
        }
    }
}

pub(super) fn compare_key_slices(
    ka: &[BqValue],
    kb: &[BqValue],
    order_by: &[OrderByExpr],
) -> BqResult<Ordering> {
    for (idx, ob) in order_by.iter().enumerate() {
        let va = ka.get(idx).unwrap_or(&BqValue::Null);
        let vb = kb.get(idx).unwrap_or(&BqValue::Null);
        let ord = compare_single_order_key(va, vb, ob)?;
        if ord != Ordering::Equal {
            return Ok(ord);
        }
    }
    Ok(Ordering::Equal)
}

pub(super) fn apply_order_by(
    rows: &mut [EvalRow],
    order_by: &[OrderByExpr],
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    apply_order_by_with_source(rows, &[], order_by, None, ctx)
}

pub(super) fn apply_order_by_with_source(
    projected: &mut [EvalRow],
    source_rows: &[EvalRow],
    order_by: &[OrderByExpr],
    top_k: Option<usize>,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    if projected.is_empty() {
        return Ok(());
    }
    let mut keyed: Vec<(usize, Vec<BqValue>)> = Vec::with_capacity(projected.len());
    for (idx, proj_row) in projected.iter().enumerate() {
        let mut merged_cache: Option<EvalRow> = None;
        let mut keys = Vec::with_capacity(order_by.len());
        for ob in order_by {
            let val =
                eval_order_by_expr(ob, proj_row, source_rows.get(idx), &mut merged_cache, ctx)?;
            super::key_types::check_order_key(&val)?;
            keys.push(val);
        }
        keyed.push((idx, keys));
    }
    sort_indexed_keys(&mut keyed, order_by, top_k)?;
    let mut moved: Vec<EvalRow> = projected.iter_mut().map(std::mem::take).collect();
    for (slot, (orig_idx, _)) in projected.iter_mut().zip(keyed) {
        if let Some(row) = moved.get_mut(orig_idx) {
            *slot = std::mem::take(row);
        }
    }
    Ok(())
}

fn eval_order_by_expr(
    ob: &OrderByExpr,
    proj_row: &EvalRow,
    src_row: Option<&EvalRow>,
    merged_cache: &mut Option<EvalRow>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    if let Expr::Literal(lit) = &ob.expr {
        if let Literal::Int(pos) = lit {
            let col_idx = usize::try_from(*pos - 1)
                .map_err(|_| BqError::query(format!("ORDER BY position {pos} is out of range")))?;
            return proj_row
                .values
                .get(col_idx)
                .cloned()
                .ok_or_else(|| BqError::query(format!("ORDER BY position {pos} out of range")));
        }
        return Err(BqError::query("Cannot ORDER BY literal values"));
    }
    if let Expr::Unary {
        op: UnaryOp::Minus,
        expr,
    } = &ob.expr
    {
        if matches!(expr.as_ref(), Expr::Literal(Literal::Int(_))) {
            return Err(BqError::query(
                "ORDER BY column number item is out of range",
            ));
        }
    }
    check_order_by_select_ambiguity(&ob.expr, proj_row)?;
    if let Ok(v) = eval_expr(&ob.expr, proj_row, ctx) {
        return Ok(v);
    }
    let fallback = merged_cache.get_or_insert_with(|| {
        src_row.map_or_else(
            || proj_row.clone(),
            |src| merge_proj_and_source(proj_row, src),
        )
    });
    eval_expr(&ob.expr, fallback, ctx)
}

fn check_order_by_select_ambiguity(expr: &Expr, proj_row: &EvalRow) -> BqResult<()> {
    let lead_name = if let Expr::Ident(id) = expr {
        Some(id.value.as_str())
    } else if let Expr::CompoundIdent(parts) = expr {
        parts.first().map(|p| p.value.as_str())
    } else if let Expr::FieldAccess { expr: base, .. } = expr {
        if let Expr::Ident(id) = base.as_ref() {
            Some(id.value.as_str())
        } else {
            None
        }
    } else {
        None
    };
    if let Some(name) = lead_name {
        let count = proj_row
            .schema
            .cols
            .iter()
            .filter(|c| c.name.eq_ignore_ascii_case(name))
            .count();
        if count > 1 {
            return Err(BqError::query(format!("Column name {name} is ambiguous")));
        }
    }
    Ok(())
}

fn sort_indexed_keys(
    items: &mut Vec<(usize, Vec<BqValue>)>,
    order_by: &[OrderByExpr],
    top_k: Option<usize>,
) -> BqResult<()> {
    let mut sort_err: Option<Box<BqError>> = None;
    let mut cmp = |(ia, ka): &(usize, Vec<BqValue>), (ib, kb): &(usize, Vec<BqValue>)| {
        if sort_err.is_some() {
            return Ordering::Equal;
        }
        match compare_key_slices(ka, kb, order_by) {
            Ok(Ordering::Equal) => ia.cmp(ib),
            Ok(ord) => ord,
            Err(e) => {
                sort_err = Some(e);
                Ordering::Equal
            }
        }
    };
    if let Some(k) = top_k {
        if k == 0 {
            items.clear();
            return Ok(());
        }
        if k < items.len() {
            items.select_nth_unstable_by(k - 1, &mut cmp);
            items.truncate(k);
        }
    }
    items.sort_unstable_by(&mut cmp);
    sort_err.map_or(Ok(()), Err)
}

pub(super) fn eval_limit_offset_bounds(
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    ctx: &ExecContext<'_>,
) -> BqResult<(usize, Option<usize>)> {
    let empty = EvalRow::default();
    let const_ctx = ctx.without_outer();
    let skip = if let Some(off_expr) = offset {
        let BqValue::Int64(n) = eval_expr(off_expr, &empty, &const_ctx)? else {
            return Err(BqError::query("OFFSET must evaluate to INT64"));
        };
        if n < 0 {
            return Err(BqError::query("OFFSET must be non-negative"));
        }
        usize::try_from(n).unwrap_or(usize::MAX)
    } else {
        0
    };
    let take = if let Some(lim_expr) = limit {
        let BqValue::Int64(n) = eval_expr(lim_expr, &empty, &const_ctx)? else {
            return Err(BqError::query("LIMIT must evaluate to INT64"));
        };
        if n < 0 {
            return Err(BqError::query("LIMIT must be non-negative"));
        }
        Some(usize::try_from(n).unwrap_or(usize::MAX))
    } else {
        None
    };
    Ok((skip, take))
}

pub(super) fn merge_proj_and_source(proj_row: &EvalRow, src_row: &EvalRow) -> EvalRow {
    let mut combined = src_row.clone();
    for pcol in proj_row.iter_cols() {
        if !combined
            .schema
            .cols
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(pcol.name))
        {
            combined.push_binding(pcol.to_owned_binding());
        }
    }
    combined
}

pub(super) fn apply_limit_offset(
    rows: &mut Vec<EvalRow>,
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    let (skip, take) = eval_limit_offset_bounds(limit, offset, ctx)?;
    if skip > 0 {
        rows.drain(..skip.min(rows.len()));
    }
    if let Some(lim) = take {
        rows.truncate(lim);
    }
    Ok(())
}
