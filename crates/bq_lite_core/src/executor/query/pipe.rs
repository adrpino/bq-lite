use std::sync::Arc;

use crate::ast::{
    Expr, Ident, NamedWindowDef, PipeOp, Query, Select, SelectAsKind, SelectItem, SetExpr,
};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowBinding};
use crate::executor::evaluator::{eval_expr, infer_expr_col_name};
use crate::executor::result::{QueryColumn, QueryResult};
use crate::types::BqValue;

use super::from::eval_from_clause_with_schema;
use super::pipe_ops::{
    pipe_aggregate, pipe_as, pipe_distinct, pipe_join, pipe_limit, pipe_order_by, pipe_pivot,
    pipe_set_op, pipe_tablesample, pipe_unpivot, pipe_with,
};
use super::project::{has_untyped_null, project_eval_rows};
use super::schema::{infer_select_columns, null_out_eval_row};
use super::sort::{apply_limit_offset, apply_order_by};
use super::type_infer::infer_expr_type;
use super::window::{apply_windows, apply_windows_to_exprs, expr_has_window, select_has_windows};
use super::{execute_select_full, execute_set_expr};

pub(super) struct PipeState {
    pub rows: Vec<EvalRow>,
    pub schema: EvalRow,
}

impl PipeState {
    pub(super) fn from_result(qr: &QueryResult) -> Self {
        let rows = EvalRow::from_query_result(None, qr);
        let schema = rows.first().map_or_else(
            || {
                EvalRow::new(
                    qr.columns
                        .iter()
                        .map(|c| RowBinding {
                            qualifier: None,
                            name: Arc::from(c.name.as_str()),
                            ty: c.ty.clone(),
                            value: BqValue::Null,
                        })
                        .collect(),
                )
            },
            null_out_eval_row,
        );
        Self { rows, schema }
    }

    pub(super) fn into_result(self) -> QueryResult {
        if self.rows.is_empty() {
            let cols = self
                .schema
                .schema
                .cols
                .iter()
                .map(|c| QueryColumn::new(c.name.as_ref().to_owned(), c.ty.clone()))
                .collect();
            return QueryResult::new(cols, Vec::new());
        }
        let mut cols: Vec<QueryColumn> = self
            .rows
            .first()
            .map(|r| {
                r.schema
                    .cols
                    .iter()
                    .map(|c| QueryColumn::new(c.name.as_ref().to_owned(), c.ty.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (idx, col) in cols.iter_mut().enumerate() {
            if has_untyped_null(&col.ty) {
                if let Some(found) = self
                    .rows
                    .iter()
                    .filter_map(|r| r.schema.cols.get(idx))
                    .find(|c| !has_untyped_null(&c.ty))
                {
                    col.ty = found.ty.clone();
                } else if let Some(sc) = self.schema.schema.cols.get(idx) {
                    if !has_untyped_null(&sc.ty) {
                        col.ty = sc.ty.clone();
                    }
                }
            }
        }
        let out_rows = self.rows.into_iter().map(|r| r.values).collect();
        QueryResult::new(cols, out_rows)
    }
}

pub(super) fn execute_query_with_pipes(
    query: &Query,
    ctx: &mut ExecContext<'_>,
) -> BqResult<QueryResult> {
    let mut state = init_pipe_state(query, ctx)?;
    for op in &query.pipe_ops {
        state = apply_single_pipe_op(state, op, ctx)?;
    }
    Ok(state.into_result())
}

fn init_pipe_state(query: &Query, ctx: &ExecContext<'_>) -> BqResult<PipeState> {
    if let SetExpr::Select(ref sel) = query.body {
        if is_bare_from_select(sel, query) {
            let (rows, schema) = eval_from_clause_with_schema(&sel.from, ctx)?;
            return Ok(PipeState { rows, schema });
        }
        let qr = execute_select_full(
            sel,
            &query.order_by,
            query.limit.as_ref(),
            query.offset.as_ref(),
            ctx,
        )?;
        return Ok(PipeState::from_result(&qr));
    }
    let mut qr = execute_set_expr(&query.body, ctx)?;
    if !query.order_by.is_empty() || query.limit.is_some() || query.offset.is_some() {
        let mut eval_rows = EvalRow::from_query_result(None, &qr);
        if !query.order_by.is_empty() {
            apply_order_by(&mut eval_rows, &query.order_by, ctx)?;
        }
        apply_limit_offset(
            &mut eval_rows,
            query.limit.as_ref(),
            query.offset.as_ref(),
            ctx,
        )?;
        qr.rows = eval_rows.into_iter().map(|r| r.values).collect();
    }
    Ok(PipeState::from_result(&qr))
}

fn is_bare_from_select(sel: &Select, query: &Query) -> bool {
    !sel.distinct
        && sel.as_kind.is_none()
        && !sel.from.is_empty()
        && sel.where_clause.is_none()
        && sel.group_by.is_none()
        && sel.having.is_none()
        && sel.qualify.is_none()
        && sel.window.is_empty()
        && query.order_by.is_empty()
        && query.limit.is_none()
        && query.offset.is_none()
        && matches!(
            sel.projection.as_slice(),
            [SelectItem::Wildcard {
                qualifier: None,
                except,
                replace,
            }] if except.is_empty() && replace.is_empty()
        )
}

fn apply_single_pipe_op(
    state: PipeState,
    op: &PipeOp,
    ctx: &mut ExecContext<'_>,
) -> BqResult<PipeState> {
    match op {
        PipeOp::Where(pred) => pipe_where(state, pred, ctx),
        PipeOp::Select {
            distinct,
            as_kind,
            items,
            window,
        } => pipe_select(state, *distinct, *as_kind, items, window, ctx),
        PipeOp::Extend { items, window } | PipeOp::Window { items, window } => {
            pipe_extend(state, items, window, ctx)
        }
        PipeOp::Set(assignments) => pipe_set(state, assignments, ctx),
        PipeOp::Drop(cols) => pipe_drop(state, cols),
        PipeOp::Rename(pairs) => pipe_rename(state, pairs),
        PipeOp::Aggregate {
            aggs,
            group_by,
            group_and_order_by,
        } => pipe_aggregate(&state, aggs, group_by, *group_and_order_by, ctx),
        PipeOp::OrderBy(order) => pipe_order_by(state, order, ctx),
        PipeOp::Limit { limit, offset } => {
            pipe_limit(state, limit.as_deref(), offset.as_deref(), ctx)
        }
        PipeOp::As(alias) => Ok(pipe_as(state, alias)),
        PipeOp::Distinct => pipe_distinct(state),
        PipeOp::Join(join) => pipe_join(&state, join, ctx),
        PipeOp::SetOp {
            op: set_op,
            quantifier,
            correspondence,
            queries,
        } => pipe_set_op(state, *set_op, *quantifier, correspondence, queries, ctx),
        PipeOp::Pivot { spec, alias } => pipe_pivot(&state, spec, alias.as_ref(), ctx),
        PipeOp::Unpivot { spec, alias } => pipe_unpivot(state, spec, alias.as_ref(), ctx),
        PipeOp::TableSample { amount, is_rows } => pipe_tablesample(state, amount, *is_rows, ctx),
        PipeOp::With(ctes) => pipe_with(state, ctes, ctx),
    }
}

pub(super) fn strip_synthetic_win_cols(rows: &mut [EvalRow]) {
    for row in rows {
        let keep_indices: Vec<usize> = row
            .schema
            .cols
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.name.starts_with("__win_"))
            .map(|(i, _)| i)
            .collect();
        if keep_indices.len() == row.schema.cols.len() {
            continue;
        }
        let metas = keep_indices
            .iter()
            .filter_map(|&i| row.schema.cols.get(i).cloned())
            .collect();
        let vals = keep_indices
            .iter()
            .filter_map(|&i| row.values.get(i).cloned())
            .collect();
        let pcols = row.schema.pseudo_cols.clone();
        row.schema = Arc::new(crate::executor::context::RowSchema::new(metas, pcols));
        row.values = vals;
    }
}

fn pipe_where(mut state: PipeState, pred: &Expr, ctx: &ExecContext<'_>) -> BqResult<PipeState> {
    let mut pred_expr = pred.clone();
    let has_win = expr_has_window(&pred_expr);
    if has_win {
        apply_windows_to_exprs(
            std::slice::from_mut(&mut pred_expr),
            &[],
            &mut state.rows,
            ctx,
        )?;
    }
    let mut kept = Vec::new();
    for row in state.rows {
        if super::exec_util::expect_bool_predicate(&eval_expr(&pred_expr, &row, ctx)?, "WHERE")? {
            kept.push(row);
        }
    }
    if has_win {
        strip_synthetic_win_cols(&mut kept);
    }
    Ok(PipeState {
        rows: kept,
        schema: state.schema,
    })
}

fn pipe_select(
    state: PipeState,
    distinct: bool,
    as_kind: Option<SelectAsKind>,
    items: &[SelectItem],
    window: &[NamedWindowDef],
    ctx: &ExecContext<'_>,
) -> BqResult<PipeState> {
    for item in items {
        if let SelectItem::Wildcard { replace, .. } = item {
            if replace.iter().any(|r| expr_has_window(&r.expr)) {
                return Err(BqError::query(
                    "Cannot use analytic functions inside SELECT * REPLACE",
                ));
            }
        }
    }
    let mut dummy_sel = Select {
        distinct,
        as_kind,
        projection: items.to_vec(),
        from: Vec::new(),
        where_clause: None,
        group_by: None,
        having: None,
        qualify: None,
        window: window.to_vec(),
    };
    let rows_for_proj = if select_has_windows(&dummy_sel) {
        let (rewritten, augmented) =
            apply_windows(&dummy_sel, state.rows, &EvalRow::default(), ctx)?;
        dummy_sel = rewritten;
        augmented
    } else {
        state.rows
    };
    let mut out_rows = project_eval_rows(&dummy_sel, &rows_for_proj, ctx)?;
    if as_kind == Some(SelectAsKind::Struct) {
        out_rows = out_rows
            .into_iter()
            .map(|r| {
                let sv = r.to_struct_value();
                let sty = sv.infer_type().unwrap_or(crate::types::BqType::UntypedNull);
                EvalRow::new(vec![RowBinding {
                    qualifier: None,
                    name: Arc::from("f0_"),
                    ty: sty,
                    value: sv,
                }])
            })
            .collect();
    } else if as_kind == Some(SelectAsKind::Value) {
        for r in &out_rows {
            if r.values.len() != 1 {
                return Err(BqError::query(
                    "SELECT AS VALUE requires exactly 1 expression",
                ));
            }
        }
    }
    let out_schema = out_rows.first().map_or_else(
        || {
            let cols = infer_select_columns(&dummy_sel, &state.schema, ctx);
            EvalRow::new(
                cols.into_iter()
                    .map(|c| RowBinding {
                        qualifier: None,
                        name: Arc::from(c.name),
                        ty: c.ty,
                        value: BqValue::Null,
                    })
                    .collect(),
            )
        },
        null_out_eval_row,
    );
    let next = PipeState {
        rows: out_rows,
        schema: out_schema,
    };
    if distinct {
        pipe_distinct(next)
    } else {
        Ok(next)
    }
}

fn pipe_extend(
    mut state: PipeState,
    items: &[SelectItem],
    window: &[NamedWindowDef],
    ctx: &ExecContext<'_>,
) -> BqResult<PipeState> {
    let mut exprs: Vec<Expr> = Vec::with_capacity(items.len());
    let mut names: Vec<Arc<str>> = Vec::with_capacity(items.len());
    let mut anon_idx = 0_usize;
    for item in items {
        let SelectItem::Expr { expr, alias } = item else {
            return Err(BqError::query("EXTEND/WINDOW expects expression items"));
        };
        let name = alias
            .as_ref()
            .map(|a| a.value.clone())
            .or_else(|| infer_expr_col_name(expr))
            .unwrap_or_else(|| {
                let n = format!("f{anon_idx}_");
                anon_idx += 1;
                n
            });
        exprs.push(expr.as_ref().clone());
        names.push(Arc::from(name));
    }
    let has_win = exprs.iter().any(expr_has_window);
    if has_win {
        apply_windows_to_exprs(&mut exprs, window, &mut state.rows, ctx)?;
    }
    for row in &mut state.rows {
        let mut additions = Vec::with_capacity(exprs.len());
        for (expr, name) in exprs.iter().zip(names.iter()) {
            let val = eval_expr(expr, row, ctx)?;
            let ty = val.infer_type()?;
            additions.push(RowBinding {
                qualifier: None,
                name: name.clone(),
                ty,
                value: val,
            });
        }
        for add in additions {
            row.push_binding(add);
        }
    }
    if has_win {
        strip_synthetic_win_cols(&mut state.rows);
    }
    for (expr, name) in exprs.iter().zip(names.iter()) {
        let ty = infer_expr_type(expr, &state.schema, ctx);
        state.schema.push_binding(RowBinding {
            qualifier: None,
            name: name.clone(),
            ty,
            value: BqValue::Null,
        });
    }
    Ok(state)
}

fn validate_pipe_target_cols(
    schema: &EvalRow,
    names: &[&Ident],
    op_name: &str,
) -> BqResult<Vec<usize>> {
    let mut seen: Vec<&str> = Vec::with_capacity(names.len());
    let mut positions = Vec::with_capacity(names.len());
    for col in names {
        if seen.iter().any(|s| s.eq_ignore_ascii_case(&col.value)) {
            return Err(BqError::query(format!(
                "Duplicate column name in pipe {op_name}: {}",
                col.value
            )));
        }
        seen.push(&col.value);
        let matches: Vec<usize> = schema
            .schema
            .cols
            .iter()
            .enumerate()
            .filter(|(_, c)| c.name.eq_ignore_ascii_case(&col.value))
            .map(|(i, _)| i)
            .collect();
        if matches.len() > 1 {
            return Err(BqError::query(format!(
                "Column name in pipe {op_name} exists more than once in input table: {}",
                col.value
            )));
        }
        let Some(&pos) = matches.first() else {
            let is_alias = schema.schema.cols.iter().any(|c| {
                c.qualifier
                    .as_deref()
                    .is_some_and(|q| q.eq_ignore_ascii_case(&col.value))
            }) || schema
                .schema
                .pseudo_cols
                .iter()
                .any(|c| c.is_range_var && c.name.eq_ignore_ascii_case(&col.value));
            if is_alias {
                return Err(BqError::query(format!(
                    "Name in pipe {op_name} is a table alias; {op_name} can only target columns: {}",
                    col.value
                )));
            }
            return Err(BqError::query(format!(
                "Column '{}' not found in {op_name}",
                col.value
            )));
        };
        positions.push(pos);
    }
    Ok(positions)
}

fn snapshot_alias_range_vars(row: &mut EvalRow) {
    let mut quals: Vec<Arc<str>> = Vec::new();
    for c in &row.schema.cols {
        if let Some(ref q) = c.qualifier {
            if !quals.iter().any(|x| x.eq_ignore_ascii_case(q)) {
                quals.push(Arc::clone(q));
            }
        }
    }
    if quals.is_empty() {
        return;
    }
    let mut snapshots = Vec::new();
    for q in &quals {
        if row
            .schema
            .pseudo_cols
            .iter()
            .any(|p| p.is_range_var && p.name.eq_ignore_ascii_case(q))
        {
            continue;
        }
        let mut sfields = Vec::new();
        let mut stypes = Vec::new();
        for c in row.iter_cols() {
            if c.qualifier.is_some_and(|cq| cq.eq_ignore_ascii_case(q)) {
                sfields.push(crate::types::BqStructFieldValue {
                    name: Some(c.name.as_ref().to_owned()),
                    value: c.value.clone(),
                });
                stypes.push(crate::types::StructField::named(
                    c.name.as_ref(),
                    c.ty.clone(),
                ));
            }
        }
        snapshots.push((
            Arc::clone(q),
            crate::types::BqType::Struct(stypes),
            BqValue::Struct(sfields),
        ));
    }
    let rs = Arc::make_mut(&mut row.schema);
    for col in &mut rs.cols {
        col.qualifier = None;
    }
    for (q, sty, sval) in snapshots {
        rs.pseudo_cols.push(crate::executor::context::ColMeta {
            qualifier: None,
            name: q,
            ty: sty,
            is_range_var: true,
        });
        row.pseudo_values.push(sval);
    }
    rs.rebuild_indexes();
}

fn pipe_set(
    mut state: PipeState,
    assignments: &[(Ident, Expr)],
    ctx: &ExecContext<'_>,
) -> BqResult<PipeState> {
    let col_refs: Vec<&Ident> = assignments.iter().map(|(c, _)| c).collect();
    let positions = validate_pipe_target_cols(&state.schema, &col_refs, "SET")?;
    let mut exprs: Vec<Expr> = assignments.iter().map(|(_, e)| e.clone()).collect();
    let has_win = exprs.iter().any(expr_has_window);
    if has_win {
        apply_windows_to_exprs(&mut exprs, &[], &mut state.rows, ctx)?;
    }
    for row in &mut state.rows {
        let new_vals: Vec<(usize, BqValue, crate::types::BqType)> = positions
            .iter()
            .zip(exprs.iter())
            .map(|(&pos, expr)| {
                let val = eval_expr(expr, row, ctx)?;
                let ty = val.infer_type()?;
                Ok((pos, val, ty))
            })
            .collect::<BqResult<Vec<_>>>()?;
        snapshot_alias_range_vars(row);
        let rs = Arc::make_mut(&mut row.schema);
        for (pos, val, ty) in new_vals {
            if let Some(meta) = rs.cols.get_mut(pos) {
                meta.ty = ty;
            }
            if let Some(slot) = row.values.get_mut(pos) {
                *slot = val;
            }
        }
        rs.rebuild_indexes();
    }
    if has_win {
        strip_synthetic_win_cols(&mut state.rows);
    }
    if let Some(first) = state.rows.first() {
        state.schema = null_out_eval_row(first);
    }
    Ok(state)
}

fn pipe_drop(mut state: PipeState, drops: &[Ident]) -> BqResult<PipeState> {
    let mut seen: Vec<String> = Vec::new();
    for d in drops {
        if d.value.starts_with('$') {
            return Err(BqError::query(format!(
                "Cannot use pipe DROP with internal alias `{}`",
                d.value
            )));
        }
        if seen.iter().any(|s| s.eq_ignore_ascii_case(&d.value)) {
            return Err(BqError::query(format!(
                "Duplicate column name in pipe DROP: {}",
                d.value
            )));
        }
        seen.push(d.value.clone());
        let matches = state
            .schema
            .schema
            .cols
            .iter()
            .filter(|c| c.name.eq_ignore_ascii_case(&d.value))
            .count();
        if matches > 1 {
            return Err(BqError::query(format!(
                "Name in pipe DROP is ambiguous; DROP can only drop columns: {}",
                d.value
            )));
        }
        if matches == 0 {
            let is_alias = state.schema.schema.cols.iter().any(|c| {
                c.qualifier
                    .as_deref()
                    .is_some_and(|q| q.eq_ignore_ascii_case(&d.value))
            });
            if is_alias {
                return Err(BqError::query(format!(
                    "Name in pipe DROP is a table alias; DROP can only drop columns: {}",
                    d.value
                )));
            }
            return Err(BqError::query(format!(
                "Column name in pipe DROP not found in input table: {}",
                d.value
            )));
        }
    }
    if !state.schema.schema.cols.is_empty() && seen.len() >= state.schema.schema.cols.len() {
        return Err(BqError::query(
            "Pipe DROP dropped all columns in the input table",
        ));
    }
    let retain_row = |row: &mut EvalRow| {
        let keep_idx: Vec<usize> = row
            .schema
            .cols
            .iter()
            .enumerate()
            .filter(|(_, c)| !drops.iter().any(|d| d.value.eq_ignore_ascii_case(&c.name)))
            .map(|(i, _)| i)
            .collect();
        let metas = keep_idx
            .iter()
            .filter_map(|&i| row.schema.cols.get(i).cloned())
            .collect();
        let vals = keep_idx
            .iter()
            .filter_map(|&i| row.values.get(i).cloned())
            .collect();
        let pcols = row.schema.pseudo_cols.clone();
        row.schema = Arc::new(crate::executor::context::RowSchema::new(metas, pcols));
        row.values = vals;
    };
    for row in &mut state.rows {
        retain_row(row);
    }
    retain_row(&mut state.schema);
    Ok(state)
}

fn pipe_rename(mut state: PipeState, pairs: &[(Ident, Ident)]) -> BqResult<PipeState> {
    let old_refs: Vec<&Ident> = pairs.iter().map(|(o, _)| o).collect();
    let positions = validate_pipe_target_cols(&state.schema, &old_refs, "RENAME")?;
    let targets: Vec<(usize, Arc<str>)> = positions
        .into_iter()
        .zip(pairs.iter())
        .map(|(pos, (_, new))| (pos, Arc::from(new.value.as_str())))
        .collect();
    snapshot_alias_range_vars(&mut state.schema);
    let schema_mut = Arc::make_mut(&mut state.schema.schema);
    for (pos, new_name) in &targets {
        if let Some(col) = schema_mut.cols.get_mut(*pos) {
            col.name = new_name.clone();
        }
    }
    schema_mut.rebuild_indexes();
    for row in &mut state.rows {
        snapshot_alias_range_vars(row);
        let rs_mut = Arc::make_mut(&mut row.schema);
        for (pos, new_name) in &targets {
            if let Some(col) = rs_mut.cols.get_mut(*pos) {
                col.name = new_name.clone();
            }
        }
        rs_mut.rebuild_indexes();
    }
    Ok(state)
}
