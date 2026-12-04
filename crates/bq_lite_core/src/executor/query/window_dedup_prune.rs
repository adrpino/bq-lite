use std::collections::BTreeSet;

use crate::ast::{Expr, GroupByClause, GroupByItem, InTarget, Select, SelectItem};
use crate::executor::context::RowSchema;
use crate::executor::result::QueryColumn;

use super::join_stream_exec::{compile_fast_projection, FastProjSlot};
use super::window_dedup_match::unwrap_grouped;

pub(super) enum PrunedOutSlot {
    Compact(usize),
    ConstOne,
}

pub(super) struct ColumnPruning {
    pub(super) needed_src_indices: Vec<usize>,
    pub(super) out_slots: Vec<Option<PrunedOutSlot>>,
}

/// Collects the set of lowercase column names referenced by `select` (across its projection,
/// `WHERE`, `GROUP BY`, and `HAVING`). Returns `None` if `select` uses any wildcard, `ExprStar`,
/// or subquery so callers conservatively retain all columns.
pub(super) fn collect_select_needed_cols(select: &Select) -> Option<BTreeSet<String>> {
    let mut cols = BTreeSet::new();
    for item in &select.projection {
        match item {
            SelectItem::Wildcard { .. } => return None,
            SelectItem::Expr { expr, .. } => {
                if !collect_expr_idents(expr, &mut cols) {
                    return None;
                }
            }
        }
    }
    if let Some(ref w) = select.where_clause {
        if !collect_expr_idents(w, &mut cols) {
            return None;
        }
    }
    if let Some(GroupByClause::Items(ref items)) = select.group_by {
        for g in items {
            if !collect_group_by_idents(g, &mut cols) {
                return None;
            }
        }
    } else if select.group_by.is_some() {
        return None;
    }
    if let Some(ref h) = select.having {
        if !collect_expr_idents(h, &mut cols) {
            return None;
        }
    }
    Some(cols)
}

/// Computes source-column and output-column masks for `WindowDedupPlan` when the outer query only
/// reads a subset of the projected columns and every skipped column is infallible.
pub(super) fn compute_column_pruning(
    projected_select: &Select,
    schema: &RowSchema,
    columns: &[QueryColumn],
    outer_needed: &BTreeSet<String>,
) -> Option<ColumnPruning> {
    let fast_slots = compile_fast_projection(projected_select, schema)?;
    if fast_slots.len() != columns.len() {
        return None;
    }
    let mut needed_src_indices: Vec<usize> = Vec::new();
    let mut src_to_compact: Vec<Option<usize>> = vec![None; schema.cols.len()];
    let mut out_slots: Vec<Option<PrunedOutSlot>> = Vec::with_capacity(columns.len());
    let mut any_skipped = false;

    for (col, slot) in columns.iter().zip(&fast_slots) {
        let needed = outer_needed.contains(&col.name.to_ascii_lowercase());
        if needed {
            match slot {
                FastProjSlot::Col(src_idx) => {
                    let compact_idx = src_to_compact
                        .get(*src_idx)
                        .copied()
                        .flatten()
                        .unwrap_or_else(|| {
                            let next = needed_src_indices.len();
                            needed_src_indices.push(*src_idx);
                            if let Some(entry) = src_to_compact.get_mut(*src_idx) {
                                *entry = Some(next);
                            }
                            next
                        });
                    out_slots.push(Some(PrunedOutSlot::Compact(compact_idx)));
                }
                FastProjSlot::Expr(expr)
                    if matches!(
                        unwrap_grouped(expr),
                        Expr::Literal(crate::ast::Literal::Int(1))
                    ) =>
                {
                    out_slots.push(Some(PrunedOutSlot::ConstOne));
                }
                FastProjSlot::Expr(_) => return None,
            }
        } else {
            let infallible = match slot {
                FastProjSlot::Col(_) => true,
                FastProjSlot::Expr(expr) => matches!(
                    unwrap_grouped(expr),
                    Expr::Ident(_) | Expr::CompoundIdent(_) | Expr::Literal(_)
                ),
            };
            if !infallible {
                return None;
            }
            out_slots.push(None);
            any_skipped = true;
        }
    }

    if !any_skipped {
        return None;
    }
    Some(ColumnPruning {
        needed_src_indices,
        out_slots,
    })
}

fn collect_group_by_idents(g: &GroupByItem, out: &mut BTreeSet<String>) -> bool {
    match g {
        GroupByItem::Expr(e) => collect_expr_idents(e, out),
        GroupByItem::Tuple(es) => es.iter().all(|e| collect_expr_idents(e, out)),
        GroupByItem::Rollup(groups) | GroupByItem::Cube(groups) => groups
            .iter()
            .flat_map(|grp| grp.iter())
            .all(|e| collect_expr_idents(e, out)),
        GroupByItem::GroupingSets(items) => items
            .iter()
            .all(|inner| collect_group_by_idents(inner, out)),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only simple scalar/aggregate expressions are pruned; subqueries and exotic forms bail out"
)]
fn collect_expr_idents(expr: &Expr, out: &mut BTreeSet<String>) -> bool {
    match expr {
        Expr::Literal(_)
        | Expr::Star
        | Expr::Parameter(_)
        | Expr::PositionalParam(_)
        | Expr::SystemVar(_) => true,
        Expr::Ident(id) => {
            out.insert(id.value.to_ascii_lowercase());
            true
        }
        Expr::CompoundIdent(parts) => {
            if let Some(first) = parts.first() {
                out.insert(first.value.to_ascii_lowercase());
            }
            if let Some(second) = parts.get(1) {
                out.insert(second.value.to_ascii_lowercase());
            }
            true
        }
        Expr::Grouped(inner)
        | Expr::Unary { expr: inner, .. }
        | Expr::Is { expr: inner, .. }
        | Expr::FieldAccess { expr: inner, .. } => collect_expr_idents(inner, out),
        Expr::Cast {
            expr: inner,
            format,
            time_zone,
            ..
        } => {
            collect_expr_idents(inner, out)
                && format
                    .as_deref()
                    .is_none_or(|f| collect_expr_idents(f, out))
                && time_zone
                    .as_deref()
                    .is_none_or(|tz| collect_expr_idents(tz, out))
        }
        Expr::Binary { left, right, .. } => {
            collect_expr_idents(left, out) && collect_expr_idents(right, out)
        }
        _ => collect_expr_idents_compound(expr, out),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Subqueries and exotic expression variants conservatively disable column pruning"
)]
fn collect_expr_idents_compound(expr: &Expr, out: &mut BTreeSet<String>) -> bool {
    match expr {
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            collect_expr_idents(inner, out)
                && collect_expr_idents(low, out)
                && collect_expr_idents(high, out)
        }
        Expr::Like {
            expr: inner,
            pattern,
            ..
        } => collect_expr_idents(inner, out) && collect_expr_idents(pattern, out),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand
                .as_deref()
                .is_none_or(|o| collect_expr_idents(o, out))
                && whens.iter().all(|w| {
                    collect_expr_idents(&w.condition, out) && collect_expr_idents(&w.result, out)
                })
                && else_result
                    .as_deref()
                    .is_none_or(|e| collect_expr_idents(e, out))
        }
        Expr::Function(fc) => {
            fc.over.is_none()
                && fc.args.iter().all(|a| collect_expr_idents(&a.expr, out))
                && fc
                    .order_by
                    .iter()
                    .all(|o| collect_expr_idents(&o.expr, out))
                && fc
                    .limit
                    .as_deref()
                    .is_none_or(|l| collect_expr_idents(l, out))
                && fc
                    .having
                    .as_ref()
                    .is_none_or(|h| collect_expr_idents(&h.1, out))
        }
        Expr::ArrayLiteral { elements, .. } => elements.iter().all(|e| collect_expr_idents(e, out)),
        Expr::StructLiteral { fields, .. } => {
            fields.iter().all(|f| collect_expr_idents(&f.expr, out))
        }
        Expr::Subscript {
            expr: inner, index, ..
        } => collect_expr_idents(inner, out) && collect_expr_idents(index, out),
        Expr::Extract {
            expr: inner,
            time_zone,
            ..
        } => {
            collect_expr_idents(inner, out)
                && time_zone
                    .as_deref()
                    .is_none_or(|tz| collect_expr_idents(tz, out))
        }
        Expr::In {
            expr: inner,
            target,
            ..
        } => {
            collect_expr_idents(inner, out)
                && match target {
                    InTarget::List(items) => items.iter().all(|i| collect_expr_idents(i, out)),
                    InTarget::Unnest(u) => collect_expr_idents(u, out),
                    InTarget::Subquery(_) => false,
                }
        }
        _ => false,
    }
}
