use std::sync::Arc;

use crate::ast::{Expr, Select, SelectItem};
use crate::error::BqResult;
use crate::executor::context::{ColSlot, EvalRow, ExecContext, RowSchema};
use crate::executor::evaluator::eval_expr;
use crate::executor::result::{QueryColumn, QueryResult};
use crate::types::BqValue;

use super::chunk_source::StreamBounds;
use super::exec_util::expect_bool_predicate;
use super::from_unnest::validate_unique_from_aliases;
use super::join_stream::{plan_join_stream, JoinStreamPlan};
use super::project::{has_untyped_null, project_eval_rows};
use super::schema::infer_select_columns;

pub(super) enum FastProjSlot<'a> {
    Col(usize),
    Expr(&'a Expr),
}

pub(super) fn compile_fast_projection<'a>(
    select: &'a Select,
    schema: &RowSchema,
) -> Option<Vec<FastProjSlot<'a>>> {
    let mut slots = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        match item {
            SelectItem::Expr { expr, .. } => {
                if matches!(expr.as_ref(), Expr::ExprStar(_)) {
                    return None;
                }
                if let Some(idx) = resolve_direct_slot(expr, schema) {
                    slots.push(FastProjSlot::Col(idx));
                } else {
                    slots.push(FastProjSlot::Expr(expr));
                }
            }
            SelectItem::Wildcard {
                qualifier,
                except,
                replace,
            } => {
                if !replace.is_empty() || (qualifier.is_some() && !schema.pseudo_cols.is_empty()) {
                    return None;
                }
                let qual_str = match qualifier {
                    None => None,
                    Some(name) if name.parts.len() == 1 => {
                        name.parts.first().map(|p| p.value.as_str())
                    }
                    Some(_) => return None,
                };
                let mut matched_any = false;
                for (idx, col) in schema.cols.iter().enumerate() {
                    if col.is_range_var {
                        continue;
                    }
                    if let Some(q) = qual_str {
                        if !col
                            .qualifier
                            .as_deref()
                            .is_some_and(|cq| cq.eq_ignore_ascii_case(q))
                        {
                            continue;
                        }
                    }
                    matched_any = true;
                    if except
                        .iter()
                        .any(|ex| ex.value.eq_ignore_ascii_case(&col.name))
                    {
                        continue;
                    }
                    slots.push(FastProjSlot::Col(idx));
                }
                if qual_str.is_some() && !matched_any {
                    return None;
                }
            }
        }
    }
    Some(slots)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only plain column idents and table.col paths resolve to direct column slots"
)]
fn resolve_direct_slot(expr: &Expr, schema: &RowSchema) -> Option<usize> {
    match expr {
        Expr::Ident(id) => match schema.lookup_ident_slot(&id.value) {
            Ok(Some(ColSlot::Col(slot))) => Some(slot),
            _ => None,
        },
        Expr::CompoundIdent(parts) => {
            if let [first, second] = parts.as_slice() {
                if let Some(ColSlot::Col(slot)) =
                    schema.lookup_qualified_slot(&first.value, &second.value)
                {
                    return Some(slot);
                }
            }
            None
        }
        _ => None,
    }
}

pub(super) fn plan_join_branch<'a>(
    select: &'a Select,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<(Vec<QueryColumn>, JoinStreamPlan<'a>)>> {
    let Some(plan) = plan_join_stream(&select.from, ctx)? else {
        return Ok(None);
    };
    let schema_row = EvalRow::from_schema(
        Arc::clone(plan.out_schema()),
        vec![BqValue::Null; plan.out_schema().cols.len()],
    );
    let columns = infer_select_columns(select, &schema_row, ctx);
    if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
        return Ok(None);
    }
    Ok(Some((columns, plan)))
}

pub(super) fn execute_join_branch(
    select: &Select,
    plan: &JoinStreamPlan<'_>,
    ctx: &ExecContext<'_>,
    bounds: &mut StreamBounds,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<()> {
    let fast = compile_fast_projection(select, plan.out_schema());
    plan.for_each_row(ctx, |row| {
        if bounds.done() {
            return Ok(false);
        }
        if let Some(ref pred) = select.where_clause {
            if !expect_bool_predicate(&eval_expr(pred, row, ctx)?, "WHERE")? {
                return Ok(true);
            }
        }
        if !bounds.accept() {
            return Ok(!bounds.done());
        }
        let vals = if let Some(ref slots) = fast {
            let mut out = Vec::with_capacity(slots.len());
            for slot in slots {
                match slot {
                    FastProjSlot::Col(idx) => {
                        out.push(row.values.get(*idx).cloned().unwrap_or(BqValue::Null));
                    }
                    FastProjSlot::Expr(expr) => {
                        out.push(eval_expr(expr, row, ctx)?);
                    }
                }
            }
            out
        } else {
            let mut proj = project_eval_rows(select, std::slice::from_ref(row), ctx)?;
            proj.pop().map_or_else(Vec::new, |r| r.values)
        };
        emit(vals)?;
        Ok(!bounds.done())
    })
}

/// Streams a plain non-grouped, non-windowed, non-ORDER-BY `SELECT ... FROM t LEFT/INNER JOIN ...`
/// directly into the final `QueryResult` without materializing intermediate join tables.
pub(super) fn try_stream_join_select(
    select: &Select,
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<QueryResult>> {
    if select.distinct
        || select.as_kind.is_some()
        || select.qualify.is_some()
        || select.from.is_empty()
        || select.projection.iter().any(|i| {
            matches!(
                i,
                SelectItem::Expr { expr, .. } if matches!(expr.as_ref(), Expr::ExprStar(_))
            )
        })
    {
        return Ok(None);
    }
    validate_unique_from_aliases(&select.from)?;
    let Some((columns, plan)) = plan_join_branch(select, ctx)? else {
        return Ok(None);
    };
    let mut bounds = StreamBounds::from_limit_offset(limit, offset, ctx)?;
    let mut rows = Vec::new();
    execute_join_branch(select, &plan, ctx, &mut bounds, &mut |vals| {
        rows.push(vals);
        Ok(())
    })?;
    Ok(Some(QueryResult::new(columns, rows)))
}
