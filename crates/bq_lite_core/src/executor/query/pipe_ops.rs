use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::{
    Cte, Expr, GroupByClause, GroupByItem, Ident, Join, Literal, OrderByExpr, PipeGroupByItem,
    PipeOrderedItem, PivotSpec, Query, Select, SelectItem, SetCorrespondence, SetOpKind,
    SetQuantifier, UnpivotSpec,
};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext};
use crate::executor::evaluator::{eval_expr, values_distinct_eq};
use crate::types::BqValue;

use super::agg::{execute_pipe_grouped_select_with_order, expr_has_aggregate};
use super::agg_grouping::expr_eq_gb;
use super::exec_util::hash_value_slice;
use super::execute_query;
use super::from_unnest::validate_pipe_join_alias;
use super::governance::apply_tablesample;
use super::joins::eval_join_with_schema;
use super::pipe::{strip_synthetic_win_cols, PipeState};
use super::pivot::{apply_pivot, apply_unpivot};
use super::schema::null_out_eval_row;
use super::set_ops::{execute_set_op, literal_columns};
use super::sort::apply_order_by;
use super::window::{apply_windows_to_exprs, expr_has_window};

pub(super) fn pipe_aggregate(
    state: &PipeState,
    aggs: &[PipeOrderedItem],
    group_by: &[PipeGroupByItem],
    group_and_order_by: bool,
    ctx: &ExecContext<'_>,
) -> BqResult<PipeState> {
    validate_pipe_group_by(aggs, group_by)?;
    let mut projection = Vec::with_capacity(group_by.len() + aggs.len());
    let mut gb_items = Vec::with_capacity(group_by.len());
    let mut order_by = Vec::new();
    append_pipe_group_by_items(
        group_by,
        group_and_order_by,
        &mut gb_items,
        &mut projection,
        &mut order_by,
    );

    let gb_len = projection.len();
    for (idx, agg) in aggs.iter().enumerate() {
        let is_agg = match &agg.item {
            SelectItem::Expr { expr, .. } => expr_has_aggregate(expr),
            SelectItem::Wildcard { .. } => false,
        };
        if !is_agg {
            return Err(BqError::query(
                "Pipe AGGREGATE cannot include non-aggregate expressions",
            ));
        }
        projection.push(agg.item.clone());
        if let Some(dir) = agg.order {
            let ord = i64::try_from(gb_len + idx + 1).unwrap_or(i64::MAX);
            order_by.push(OrderByExpr {
                expr: Expr::Literal(Literal::Int(ord)),
                asc: Some(dir.asc),
                nulls_first: dir.nulls_first,
            });
        }
    }

    let dummy_sel = Select {
        distinct: false,
        as_kind: None,
        projection,
        from: Vec::new(),
        where_clause: None,
        group_by: if gb_items.is_empty() {
            None
        } else {
            Some(GroupByClause::Items(gb_items))
        },
        having: None,
        qualify: None,
        window: Vec::new(),
    };
    let (mut out_rows, _, _) = execute_pipe_grouped_select_with_order(
        &dummy_sel,
        &order_by,
        &state.rows,
        &state.schema,
        ctx,
    )?;
    if !order_by.is_empty() {
        apply_order_by(&mut out_rows, &order_by, ctx)?;
    }
    let out_schema = out_rows.first().map(null_out_eval_row).unwrap_or_default();
    Ok(PipeState {
        rows: out_rows,
        schema: out_schema,
    })
}

fn validate_pipe_group_by(aggs: &[PipeOrderedItem], group_by: &[PipeGroupByItem]) -> BqResult<()> {
    let has_empty_tuple = group_by
        .iter()
        .any(|g| matches!(&g.item, GroupByItem::Tuple(v) if v.is_empty()));
    let all_empty_tuples = !group_by.is_empty()
        && group_by
            .iter()
            .all(|g| matches!(&g.item, GroupByItem::Tuple(v) if v.is_empty()));
    if aggs.is_empty() && (group_by.is_empty() || all_empty_tuples) {
        return Err(BqError::query(
            "Pipe AGGREGATE cannot have both an empty aggregate list and an empty GROUP BY",
        ));
    }
    if has_empty_tuple && group_by.len() > 1 {
        return Err(BqError::query(
            "GROUP BY () is only allowed when there are no other grouping items",
        ));
    }
    for gb in group_by {
        validate_pipe_gb_item(&gb.item)?;
    }
    Ok(())
}

fn validate_pipe_gb_item(item: &GroupByItem) -> BqResult<()> {
    match item {
        GroupByItem::Expr(e) => validate_pipe_gb_expr(e),
        GroupByItem::Tuple(exprs) => {
            for e in exprs {
                validate_pipe_gb_expr(e)?;
            }
            Ok(())
        }
        GroupByItem::Rollup(groups) | GroupByItem::Cube(groups) => {
            for g in groups {
                for e in g {
                    validate_pipe_gb_expr(e)?;
                }
            }
            Ok(())
        }
        GroupByItem::GroupingSets(subs) => {
            for s in subs {
                validate_pipe_gb_item(s)?;
            }
            Ok(())
        }
    }
}

fn validate_pipe_gb_expr(expr: &Expr) -> BqResult<()> {
    if let Expr::Literal(lit) = super::agg_grouping::unwrap_grouped(expr) {
        return if matches!(lit, Literal::Int(_)) {
            Err(BqError::query(
                "GROUP BY ordinal not allowed in pipe AGGREGATE",
            ))
        } else {
            Err(BqError::query("Cannot GROUP BY literal values"))
        };
    }
    Ok(())
}

pub(super) fn pipe_order_by(
    mut state: PipeState,
    order: &[OrderByExpr],
    ctx: &ExecContext<'_>,
) -> BqResult<PipeState> {
    let has_win = order.iter().any(|ob| expr_has_window(&ob.expr));
    if has_win {
        let mut exprs: Vec<Expr> = order.iter().map(|ob| ob.expr.clone()).collect();
        apply_windows_to_exprs(&mut exprs, &[], &mut state.rows, ctx)?;
        let rewritten: Vec<OrderByExpr> = order
            .iter()
            .zip(exprs)
            .map(|(ob, expr)| OrderByExpr {
                expr,
                asc: ob.asc,
                nulls_first: ob.nulls_first,
            })
            .collect();
        apply_order_by(&mut state.rows, &rewritten, ctx)?;
        strip_synthetic_win_cols(&mut state.rows);
    } else {
        apply_order_by(&mut state.rows, order, ctx)?;
    }
    Ok(state)
}

pub(super) fn pipe_limit(
    mut state: PipeState,
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    ctx: &ExecContext<'_>,
) -> BqResult<PipeState> {
    let empty = EvalRow::default();
    if let Some(off_expr) = offset {
        let BqValue::Int64(n) = eval_expr(off_expr, &empty, ctx)? else {
            return Err(BqError::query("OFFSET must evaluate to INT64"));
        };
        if n < 0 {
            return Err(BqError::query("OFFSET must be non-negative"));
        }
        let skip = usize::try_from(n)
            .unwrap_or(usize::MAX)
            .min(state.rows.len());
        state.rows.drain(..skip);
    }
    if let Some(lim_expr) = limit {
        match eval_expr(lim_expr, &empty, ctx)? {
            BqValue::Null => {}
            BqValue::Int64(n) => {
                if n < 0 {
                    return Err(BqError::query("LIMIT must be non-negative"));
                }
                let take = usize::try_from(n).unwrap_or(usize::MAX);
                state.rows.truncate(take);
            }
            BqValue::Bool(_)
            | BqValue::Float64(_)
            | BqValue::Numeric(_)
            | BqValue::BigNumeric(_)
            | BqValue::String(_)
            | BqValue::StringCi(_)
            | BqValue::Bytes(_)
            | BqValue::Date(_)
            | BqValue::Datetime(_)
            | BqValue::Time(_)
            | BqValue::Timestamp(_)
            | BqValue::Interval(_)
            | BqValue::Json(_)
            | BqValue::Geography(_)
            | BqValue::Range(_)
            | BqValue::Array(_)
            | BqValue::Struct(_) => return Err(BqError::query("LIMIT must evaluate to INT64")),
        }
    }
    Ok(state)
}

pub(super) fn pipe_as(mut state: PipeState, alias: &Ident) -> PipeState {
    let qual: Option<Arc<str>> = Some(Arc::from(alias.value.as_str()));
    let mut cached: Option<(
        Arc<crate::executor::context::RowSchema>,
        Arc<crate::executor::context::RowSchema>,
    )> = None;
    let rebind = |schema: &Arc<crate::executor::context::RowSchema>| {
        let mut next = (**schema).clone();
        for col in &mut next.cols {
            col.qualifier.clone_from(&qual);
        }
        next.pseudo_cols.clear();
        next.rebuild_indexes();
        Arc::new(next)
    };
    for row in &mut state.rows {
        let new_schema = match &cached {
            Some((old, new_s)) if Arc::ptr_eq(old, &row.schema) => Arc::clone(new_s),
            _ => {
                let ns = rebind(&row.schema);
                cached = Some((Arc::clone(&row.schema), Arc::clone(&ns)));
                ns
            }
        };
        row.schema = new_schema;
        row.pseudo_values.clear();
    }
    state.schema.schema = rebind(&state.schema.schema);
    state.schema.pseudo_values.clear();
    state
}

pub(super) fn pipe_distinct(state: PipeState) -> BqResult<PipeState> {
    let mut out: Vec<EvalRow> = Vec::with_capacity(state.rows.len());
    let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();
    for row in state.rows {
        let h = hash_value_slice(&row.values);
        let entry = buckets.entry(h).or_default();
        let mut dup = false;
        for &existing_idx in entry.iter() {
            if let Some(existing) = out.get(existing_idx) {
                if existing.values.len() == row.values.len() {
                    let mut all_eq = true;
                    for (a, b) in existing.values.iter().zip(row.values.iter()) {
                        if !values_distinct_eq(a, b)? {
                            all_eq = false;
                            break;
                        }
                    }
                    if all_eq {
                        dup = true;
                        break;
                    }
                }
            }
        }
        if !dup {
            entry.push(out.len());
            out.push(row);
        }
    }
    Ok(PipeState {
        rows: out,
        schema: state.schema,
    })
}

pub(super) fn pipe_join(
    state: &PipeState,
    join: &Join,
    ctx: &ExecContext<'_>,
) -> BqResult<PipeState> {
    validate_pipe_join_alias(&state.schema, &join.relation)?;
    let (rows, schema) = eval_join_with_schema(&state.rows, &state.schema, join, ctx)?;
    Ok(PipeState { rows, schema })
}

fn append_pipe_group_by_items(
    group_by: &[PipeGroupByItem],
    group_and_order_by: bool,
    gb_items: &mut Vec<GroupByItem>,
    projection: &mut Vec<SelectItem>,
    order_by: &mut Vec<OrderByExpr>,
) {
    for gb in group_by {
        gb_items.push(gb.item.clone());
        match &gb.item {
            GroupByItem::Expr(gb_expr) => {
                let ord_idx = projection.len();
                projection.push(SelectItem::Expr {
                    expr: gb_expr.clone(),
                    alias: gb.alias.clone(),
                });
                if group_and_order_by || gb.order.is_some() {
                    let dir = gb.order;
                    let ord = i64::try_from(ord_idx + 1).unwrap_or(i64::MAX);
                    order_by.push(OrderByExpr {
                        expr: Expr::Literal(Literal::Int(ord)),
                        asc: Some(dir.is_none_or(|d| d.asc)),
                        nulls_first: dir.and_then(|d| d.nulls_first),
                    });
                }
            }
            GroupByItem::Tuple(exprs) => {
                for e in exprs {
                    push_unique_gb_proj(projection, e);
                }
            }
            GroupByItem::Rollup(groups) | GroupByItem::Cube(groups) => {
                for g in groups {
                    for e in g {
                        push_unique_gb_proj(projection, e);
                    }
                }
            }
            GroupByItem::GroupingSets(sub_items) => {
                collect_gb_item_exprs(sub_items, projection);
            }
        }
    }
}

fn push_unique_gb_proj(projection: &mut Vec<SelectItem>, expr: &Expr) {
    let exists = projection.iter().any(|item| match item {
        SelectItem::Expr { expr: existing, .. } => expr_eq_gb(existing, expr),
        SelectItem::Wildcard { .. } => false,
    });
    if !exists {
        projection.push(SelectItem::Expr {
            expr: Box::new(expr.clone()),
            alias: None,
        });
    }
}

fn collect_gb_item_exprs(items: &[GroupByItem], projection: &mut Vec<SelectItem>) {
    for item in items {
        match item {
            GroupByItem::Expr(e) => push_unique_gb_proj(projection, e),
            GroupByItem::Tuple(exprs) => {
                for e in exprs {
                    push_unique_gb_proj(projection, e);
                }
            }
            GroupByItem::Rollup(groups) | GroupByItem::Cube(groups) => {
                for g in groups {
                    for e in g {
                        push_unique_gb_proj(projection, e);
                    }
                }
            }
            GroupByItem::GroupingSets(nested) => collect_gb_item_exprs(nested, projection),
        }
    }
}

pub(super) fn pipe_set_op(
    state: PipeState,
    op: SetOpKind,
    quantifier: SetQuantifier,
    correspondence: &SetCorrespondence,
    queries: &[Query],
    ctx: &ExecContext<'_>,
) -> BqResult<PipeState> {
    let mut acc = state.into_result();
    for q in queries {
        let right = execute_query(q, ctx)?;
        let r_lits = literal_columns(&q.body);
        acc = execute_set_op(op, quantifier, correspondence, acc, right, (&[], &r_lits))?;
    }
    Ok(PipeState::from_result(&acc))
}

pub(super) fn pipe_pivot(
    state: &PipeState,
    spec: &PivotSpec,
    alias: Option<&Ident>,
    ctx: &ExecContext<'_>,
) -> BqResult<PipeState> {
    let rows = apply_pivot(
        &state.rows,
        Some(&state.schema),
        spec,
        alias.map(|a| a.value.as_str()),
        ctx,
    )?;
    let schema = rows.first().map(null_out_eval_row).unwrap_or_default();
    Ok(PipeState { rows, schema })
}

pub(super) fn pipe_unpivot(
    state: PipeState,
    spec: &UnpivotSpec,
    alias: Option<&Ident>,
    ctx: &ExecContext<'_>,
) -> BqResult<PipeState> {
    let rows = apply_unpivot(state.rows, spec, alias.map(|a| a.value.as_str()), ctx)?;
    let schema = rows.first().map(null_out_eval_row).unwrap_or_default();
    Ok(PipeState { rows, schema })
}

pub(super) fn pipe_tablesample(
    mut state: PipeState,
    amount: &Expr,
    is_rows: bool,
    ctx: &ExecContext<'_>,
) -> BqResult<PipeState> {
    if is_rows {
        let BqValue::Int64(n) = eval_expr(amount, &EvalRow::default(), ctx)? else {
            return Err(BqError::query("TABLESAMPLE ROWS expects INT64"));
        };
        if n < 0 {
            return Err(BqError::semantic("TABLESAMPLE ROWS must be non-negative"));
        }
        let keep = usize::try_from(n)
            .unwrap_or(usize::MAX)
            .min(state.rows.len());
        state.rows.truncate(keep);
        return Ok(state);
    }
    let rows = apply_tablesample(state.rows, amount, ctx)?;
    Ok(PipeState {
        rows,
        schema: state.schema,
    })
}

pub(super) fn pipe_with(
    state: PipeState,
    ctes: &[Cte],
    ctx: &mut ExecContext<'_>,
) -> BqResult<PipeState> {
    for cte in ctes {
        let mut qr = execute_query(&cte.query, ctx)?;
        if !cte.columns.is_empty() {
            if cte.columns.len() != qr.columns.len() {
                return Err(BqError::query(format!(
                    "CTE '{}' column alias count mismatch",
                    cte.name.value
                )));
            }
            for (col, alias) in qr.columns.iter_mut().zip(&cte.columns) {
                col.name.clone_from(&alias.value);
            }
        }
        ctx.ctes.insert(
            cte.name.value.to_ascii_lowercase(),
            crate::executor::context::CteData::in_memory(qr),
        );
    }
    Ok(state)
}
