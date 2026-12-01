use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;

use crate::ast::{Expr, Literal, OrderByExpr, Select, SelectItem};
use crate::error::BqResult;
use crate::executor::context::{EvalRow, ExecContext, RowRef, RowSchema};
use crate::executor::evaluator::eval_expr_ref;
use crate::executor::result::{QueryColumn, QueryResult};
use crate::storage::Row;
use crate::types::BqValue;

use super::chunk_source::{resolve_chunk_source, ChunkSource};
use super::exec_util::expect_bool_predicate;
use super::from_unnest::validate_unique_from_aliases;
use super::project::{has_untyped_null, project_eval_rows};
use super::schema::infer_select_columns;
use super::sort::{compare_key_slices, eval_limit_offset_bounds};
use super::window_dedup::expr_idents_in_schema;

const MAX_STREAM_TOPK: usize = 100_000;

struct TopKEntry<'a> {
    keys: Vec<BqValue>,
    seq: usize,
    row: Row,
    order_by: &'a [OrderByExpr],
}

impl PartialEq for TopKEntry<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.seq == other.seq
    }
}

impl Eq for TopKEntry<'_> {}

impl PartialOrd for TopKEntry<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TopKEntry<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        // Max-heap: worst (largest under ORDER BY, or later seq on tie) sits at heap top.
        let key_ord =
            compare_key_slices(&self.keys, &other.keys, self.order_by).unwrap_or(Ordering::Equal);
        key_ord.then_with(|| self.seq.cmp(&other.seq))
    }
}

/// Streaming bounded Top-K for `SELECT ... FROM src [WHERE ...] ORDER BY ... LIMIT K [OFFSET O]`.
///
/// Retains at most `K + O` winning rows in a binary max-heap while scanning chunks one at a time,
/// skipping projection for rejected rows.
pub(super) fn try_stream_top_k_select(
    select: &Select,
    order_by: &[OrderByExpr],
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<QueryResult>> {
    if select.distinct
        || select.as_kind.is_some()
        || select.qualify.is_some()
        || order_by.is_empty()
        || limit.is_none()
        || select.from.len() != 1
    {
        return Ok(None);
    }
    let Some(only_from) = select.from.first() else {
        return Ok(None);
    };
    if !only_from.joins.is_empty() {
        return Ok(None);
    }
    if select.projection.iter().any(|i| {
        matches!(
            i,
            SelectItem::Expr { expr, .. } if matches!(expr.as_ref(), Expr::ExprStar(_))
        )
    }) {
        return Ok(None);
    }
    let (skip, take) = eval_limit_offset_bounds(limit, offset, ctx)?;
    let Some(take_n) = take else {
        return Ok(None);
    };
    let top_k = skip.saturating_add(take_n);
    if top_k > MAX_STREAM_TOPK {
        return Ok(None);
    }

    validate_unique_from_aliases(&select.from)?;
    let Some((source, schema)) = resolve_chunk_source(&only_from.relation, ctx)? else {
        return Ok(None);
    };

    let Some(resolved_order) = resolve_order_exprs_for_source(select, order_by, &schema) else {
        return Ok(None);
    };
    let schema_row =
        EvalRow::from_schema(Arc::clone(&schema), vec![BqValue::Null; schema.cols.len()]);
    let columns = infer_select_columns(select, &schema_row, ctx);
    if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
        return Ok(None);
    }
    if top_k == 0 {
        return Ok(Some(QueryResult::new(columns, Vec::new())));
    }

    let winners = collect_top_k_rows(select, &resolved_order, top_k, &source, &schema, ctx)?;
    let rows = project_top_k_winners(select, winners, skip, &schema, ctx)?;
    Ok(Some(QueryResult::new(columns, rows)))
}

fn resolve_order_exprs_for_source(
    select: &Select,
    order_by: &[OrderByExpr],
    schema: &RowSchema,
) -> Option<Vec<OrderByExpr>> {
    let mut out = Vec::with_capacity(order_by.len());
    for ob in order_by {
        if let Expr::Literal(Literal::Int(ord)) = ob.expr {
            if ord <= 0 {
                return None;
            }
            let idx = usize::try_from(ord - 1).ok()?;
            let SelectItem::Expr { expr, .. } = select.projection.get(idx)? else {
                return None;
            };
            if !expr_idents_in_schema(expr, schema) {
                return None;
            }
            out.push(OrderByExpr {
                expr: (**expr).clone(),
                asc: ob.asc,
                nulls_first: ob.nulls_first,
            });
            continue;
        }
        if expr_idents_in_schema(&ob.expr, schema) {
            out.push(ob.clone());
            continue;
        }
        // Check if it's a direct SELECT alias whose expression only references source columns.
        if let Expr::Ident(id) = &ob.expr {
            let aliased = select.projection.iter().find_map(|item| match item {
                SelectItem::Expr {
                    expr,
                    alias: Some(a),
                } if a.value.eq_ignore_ascii_case(&id.value) => Some(expr.as_ref()),
                SelectItem::Expr { .. } | SelectItem::Wildcard { .. } => None,
            });
            if let Some(expr) = aliased {
                if expr_idents_in_schema(expr, schema) {
                    out.push(OrderByExpr {
                        expr: expr.clone(),
                        asc: ob.asc,
                        nulls_first: ob.nulls_first,
                    });
                    continue;
                }
            }
        }
        return None;
    }
    Some(out)
}

fn collect_top_k_rows<'a>(
    select: &Select,
    order_by: &'a [OrderByExpr],
    top_k: usize,
    source: &ChunkSource,
    schema: &Arc<RowSchema>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<TopKEntry<'a>>> {
    let mut heap: BinaryHeap<TopKEntry<'a>> = BinaryHeap::with_capacity(top_k.min(1024));
    let mut seq = 0_usize;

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
        let mut keys = Vec::with_capacity(order_by.len());
        for ob in order_by {
            keys.push(eval_expr_ref(&ob.expr, borrowed, ctx)?);
        }
        // Always validate key orderability (catches ARRAY/JSON/STRUCT even after a NULL row).
        let _ = compare_key_slices(&keys, &keys, order_by)?;
        if let Some(worst) = heap.peek() {
            let ord = compare_key_slices(&keys, &worst.keys, order_by)?;
            if heap.len() >= top_k && ord != Ordering::Less {
                seq = seq.saturating_add(1);
                return Ok(true);
            }
        }
        let entry = TopKEntry {
            keys,
            seq,
            row: raw_row.clone(),
            order_by,
        };
        seq = seq.saturating_add(1);
        if heap.len() >= top_k {
            heap.pop();
        }
        heap.push(entry);
        Ok(true)
    })?;

    Ok(heap.into_sorted_vec())
}

fn project_top_k_winners(
    select: &Select,
    winners: Vec<TopKEntry<'_>>,
    skip: usize,
    schema: &Arc<RowSchema>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<Row>> {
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
    let mut rows = Vec::with_capacity(winners.len().saturating_sub(skip));
    for entry in winners.into_iter().skip(skip) {
        if is_plain_star {
            rows.push(entry.row);
            continue;
        }
        if has_wildcard {
            let eval_row = EvalRow::from_schema(Arc::clone(schema), entry.row);
            let mut proj = project_eval_rows(select, &[eval_row], ctx)?;
            if let Some(r) = proj.pop() {
                rows.push(r.values);
            }
        } else {
            let borrowed = RowRef::Borrowed {
                schema,
                values: entry.row.as_slice(),
                pseudo_values: &[],
            };
            let mut vals = Vec::with_capacity(select.projection.len());
            for item in &select.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    vals.push(eval_expr_ref(expr, borrowed, ctx)?);
                }
            }
            rows.push(vals);
        }
    }
    Ok(rows)
}

/// Convenience helper for streaming `ORDER BY ... LIMIT K` directly into a sink (e.g., CTAS/CTE).
pub(super) fn try_stream_top_k_to_sink(
    select: &Select,
    order_by: &[OrderByExpr],
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    ctx: &ExecContext<'_>,
    mut emit: impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<Option<Vec<QueryColumn>>> {
    let Some(qr) = try_stream_top_k_select(select, order_by, limit, offset, ctx)? else {
        return Ok(None);
    };
    let cols = qr.columns;
    for row in qr.rows {
        emit(row)?;
    }
    Ok(Some(cols))
}
