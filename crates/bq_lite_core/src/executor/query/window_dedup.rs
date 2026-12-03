use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::{BinaryOp, Expr, Literal, Select, SelectItem, WindowSpec};
use crate::error::BqResult;
use crate::executor::context::{EvalRow, ExecContext, RowRef, RowSchema};
use crate::executor::evaluator::{eval_expr_ref, values_distinct_eq};
use crate::executor::result::QueryColumn;
use crate::storage::Row;
use crate::types::BqValue;

use super::agg::select_uses_grouping;
use super::chunk_source::{resolve_chunk_source, ChunkSource};
use super::exec_util::{expect_bool_predicate, hash_value_slice};
use super::from_unnest::validate_unique_from_aliases;
use super::project::{has_untyped_null, project_eval_rows};
use super::schema::infer_select_columns;
use super::sort::compare_key_slices;
use super::window::expr_has_window;

struct WinnerSlot {
    pkeys: Vec<BqValue>,
    okeys: Vec<BqValue>,
    row: Row,
}

/// Extracts the [`WindowSpec`] when `select.qualify` is strictly
/// `ROW_NUMBER() OVER (PARTITION BY ... ORDER BY ...) = 1` (or `1 = ROW_NUMBER() ...`),
/// and the rest of the `SELECT` has no other window functions, grouping, or `DISTINCT`.
pub(super) fn match_qualify_row_number_eq_one(select: &Select) -> Option<&WindowSpec> {
    if select.distinct
        || select.as_kind.is_some()
        || select.from.len() != 1
        || select_uses_grouping(select)
    {
        return None;
    }
    let only_from = select.from.first()?;
    if !only_from.joins.is_empty() {
        return None;
    }
    let proj_has_win = select.projection.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => {
            matches!(expr.as_ref(), Expr::ExprStar(_)) || expr_has_window(expr)
        }
        SelectItem::Wildcard { replace, .. } => replace.iter().any(|r| expr_has_window(&r.expr)),
    });
    if proj_has_win {
        return None;
    }
    let qualify = select.qualify.as_ref()?;
    let unwrapped = unwrap_grouped(qualify);
    let Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = unwrapped
    else {
        return None;
    };
    let fn_expr = if is_int_one(right) {
        unwrap_grouped(left)
    } else if is_int_one(left) {
        unwrap_grouped(right)
    } else {
        return None;
    };
    let Expr::Function(fc) = fn_expr else {
        return None;
    };
    let is_row_number = fc.name.normalized_parts().len() == 1
        && fc
            .name
            .normalized_parts()
            .first()
            .is_some_and(|n| n.eq_ignore_ascii_case("ROW_NUMBER"));
    if !is_row_number || !fc.args.is_empty() || fc.distinct || fc.safe_prefix {
        return None;
    }
    let spec = fc.over.as_ref()?;
    if spec.window_name.is_some() || spec.frame.is_some() {
        return None;
    }
    Some(spec)
}

fn unwrap_grouped(mut expr: &Expr) -> &Expr {
    while let Expr::Grouped(inner) = expr {
        expr = inner;
    }
    expr
}

fn is_int_one(expr: &Expr) -> bool {
    matches!(unwrap_grouped(expr), Expr::Literal(Literal::Int(1)))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only simple expressions whose identifiers exist directly in the source schema qualify"
)]
pub(super) fn expr_idents_in_schema(expr: &Expr, schema: &RowSchema) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::PositionalParam(_) | Expr::SystemVar(_) => {
            true
        }
        Expr::Ident(id) => matches!(schema.lookup_ident_slot(&id.value), Ok(Some(_))),
        Expr::CompoundIdent(parts) => match parts.as_slice() {
            [q, c] => schema.lookup_qualified_slot(&q.value, &c.value).is_some(),
            _ => false,
        },
        Expr::Grouped(inner)
        | Expr::Unary { expr: inner, .. }
        | Expr::Is { expr: inner, .. }
        | Expr::FieldAccess { expr: inner, .. } => expr_idents_in_schema(inner, schema),
        Expr::Cast {
            expr: inner,
            format,
            time_zone,
            ..
        } => {
            expr_idents_in_schema(inner, schema)
                && format
                    .as_deref()
                    .is_none_or(|f| expr_idents_in_schema(f, schema))
                && time_zone
                    .as_deref()
                    .is_none_or(|tz| expr_idents_in_schema(tz, schema))
        }
        Expr::Binary { left, right, .. } => {
            expr_idents_in_schema(left, schema) && expr_idents_in_schema(right, schema)
        }
        Expr::Function(fc) => {
            fc.over.is_none()
                && fc
                    .args
                    .iter()
                    .all(|a| expr_idents_in_schema(&a.expr, schema))
        }
        _ => expr_idents_in_schema_compound(expr, schema),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only compound scalar expressions whose identifiers exist directly in schema qualify"
)]
fn expr_idents_in_schema_compound(expr: &Expr, schema: &RowSchema) -> bool {
    match expr {
        Expr::StructLiteral { fields, .. } => fields
            .iter()
            .all(|f| expr_idents_in_schema(&f.expr, schema)),
        Expr::ArrayLiteral { elements, .. } => {
            elements.iter().all(|e| expr_idents_in_schema(e, schema))
        }
        Expr::Subscript {
            expr: inner, index, ..
        } => expr_idents_in_schema(inner, schema) && expr_idents_in_schema(index, schema),
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            expr_idents_in_schema(inner, schema)
                && expr_idents_in_schema(low, schema)
                && expr_idents_in_schema(high, schema)
        }
        Expr::Like {
            expr: inner,
            pattern,
            ..
        } => expr_idents_in_schema(inner, schema) && expr_idents_in_schema(pattern, schema),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand
                .as_deref()
                .is_none_or(|o| expr_idents_in_schema(o, schema))
                && whens.iter().all(|w| {
                    expr_idents_in_schema(&w.condition, schema)
                        && expr_idents_in_schema(&w.result, schema)
                })
                && else_result
                    .as_deref()
                    .is_none_or(|e| expr_idents_in_schema(e, schema))
        }
        Expr::Extract {
            expr: inner,
            time_zone,
            ..
        } => {
            expr_idents_in_schema(inner, schema)
                && time_zone
                    .as_deref()
                    .is_none_or(|tz| expr_idents_in_schema(tz, schema))
        }
        Expr::In {
            expr: inner,
            target,
            ..
        } => {
            expr_idents_in_schema(inner, schema)
                && match target {
                    crate::ast::InTarget::List(items) => {
                        items.iter().all(|i| expr_idents_in_schema(i, schema))
                    }
                    crate::ast::InTarget::Unnest(u) => expr_idents_in_schema(u, schema),
                    crate::ast::InTarget::Subquery(_) => false,
                }
        }
        _ => false,
    }
}

/// Streams a single concrete table or chunked CTE through a `QUALIFY ROW_NUMBER() = 1`
/// deduplicator, retaining at most one winning row per partition key in RAM and streaming the
/// projected winners directly to `emit`.
pub(super) fn try_stream_qualify_dedup(
    select: &Select,
    ctx: &ExecContext<'_>,
    mut emit: impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<Option<Vec<QueryColumn>>> {
    let Some(spec) = match_qualify_row_number_eq_one(select) else {
        return Ok(None);
    };
    validate_unique_from_aliases(&select.from)?;
    let Some(only_from) = select.from.first() else {
        return Ok(None);
    };
    let Some((source, schema)) = resolve_chunk_source(&only_from.relation, ctx)? else {
        return Ok(None);
    };
    let keys_in_src = spec
        .partition_by
        .iter()
        .all(|e| expr_idents_in_schema(e, &schema))
        && spec
            .order_by
            .iter()
            .all(|o| expr_idents_in_schema(&o.expr, &schema));
    if !keys_in_src {
        return Ok(None);
    }
    let schema_row =
        EvalRow::from_schema(Arc::clone(&schema), vec![BqValue::Null; schema.cols.len()]);
    let columns = infer_select_columns(select, &schema_row, ctx);
    if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
        return Ok(None);
    }

    let winners = collect_partition_winners(select, spec, &source, &schema, ctx)?;
    emit_dedup_winners(select, winners, &schema, ctx, &mut emit)?;
    Ok(Some(columns))
}

fn collect_partition_winners(
    select: &Select,
    spec: &WindowSpec,
    source: &ChunkSource,
    schema: &Arc<RowSchema>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<WinnerSlot>> {
    let mut winners: Vec<WinnerSlot> = Vec::new();
    let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();

    source.for_each_row(ctx.storage, |raw_row| {
        let borrowed = RowRef::Borrowed {
            schema,
            values: raw_row.as_slice(),
            pseudo_values: &[],
        };
        if let Some(ref pred) = select.where_clause {
            if !expect_bool_predicate(&eval_expr_ref(pred, borrowed, ctx)?, "WHERE")? {
                return Ok(true);
            }
        }
        let mut pkeys = Vec::with_capacity(spec.partition_by.len());
        for pe in &spec.partition_by {
            pkeys.push(eval_expr_ref(pe, borrowed, ctx)?);
        }
        let mut okeys = Vec::with_capacity(spec.order_by.len());
        for oe in &spec.order_by {
            okeys.push(eval_expr_ref(&oe.expr, borrowed, ctx)?);
        }
        let hash = hash_value_slice(&pkeys);
        let cands = buckets.entry(hash).or_default();
        let mut matched_idx = None;
        for &idx in cands.iter() {
            if let Some(existing) = winners.get(idx) {
                if pkeys_equal(&existing.pkeys, &pkeys) {
                    matched_idx = Some(idx);
                    break;
                }
            }
        }
        if let Some(idx) = matched_idx {
            if let Some(existing) = winners.get_mut(idx) {
                if compare_key_slices(&okeys, &existing.okeys, &spec.order_by)? == Ordering::Less {
                    existing.okeys = okeys;
                    existing.row.clone_from(raw_row);
                }
            }
        } else {
            let new_idx = winners.len();
            winners.push(WinnerSlot {
                pkeys,
                okeys,
                row: raw_row.clone(),
            });
            cands.push(new_idx);
        }
        Ok(true)
    })?;
    Ok(winners)
}

fn pkeys_equal(a: &[BqValue], b: &[BqValue]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| values_distinct_eq(x, y).unwrap_or(false))
}

fn emit_dedup_winners(
    select: &Select,
    winners: Vec<WinnerSlot>,
    schema: &Arc<RowSchema>,
    ctx: &ExecContext<'_>,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<()> {
    let has_wildcard = select
        .projection
        .iter()
        .any(|i| matches!(i, SelectItem::Wildcard { .. }));
    let is_plain_star = matches!(
        select.projection.as_slice(),
        [SelectItem::Wildcard {
            qualifier: None,
            except,
            replace,
        }] if except.is_empty() && replace.is_empty()
    );
    for slot in winners {
        if is_plain_star {
            emit(slot.row)?;
            continue;
        }
        if has_wildcard {
            let eval_row = EvalRow::from_schema(Arc::clone(schema), slot.row);
            let mut proj = project_eval_rows(select, &[eval_row], ctx)?;
            if let Some(r) = proj.pop() {
                emit(r.values)?;
            }
        } else {
            let borrowed = RowRef::Borrowed {
                schema,
                values: slot.row.as_slice(),
                pseudo_values: &[],
            };
            let mut vals = Vec::with_capacity(select.projection.len());
            for item in &select.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    vals.push(eval_expr_ref(expr, borrowed, ctx)?);
                }
            }
            emit(vals)?;
        }
    }
    Ok(())
}
