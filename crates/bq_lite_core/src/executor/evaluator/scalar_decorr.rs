use std::cell::{Cell, RefCell};

use crate::ast::{Expr, OrderByExpr, Query, Select, SelectAsKind, SelectItem, SetExpr};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowRef, RowSchema};
use crate::executor::query::{
    eval_from_clause_with_schema_public, eval_grouped_bucket_expr, eval_limit_offset_bounds_public,
    eval_non_agg_bucket, eval_with_clause_public, expr_has_window_public,
    infer_select_columns_public, select_has_windows_public, select_uses_grouping_public,
};
use crate::types::BqValue;

use super::exists_scope::{expr_is_const, expr_is_inner_or_const, split_where_predicates};
use super::ops::to_opt_bool;
use super::scalar_decorr_index::{
    build_scalar_index, probe_multi_keys, probe_single_key, ScalarKeyIndex,
};
use super::{eval_expr, eval_node};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SubqueryKind {
    Scalar,
    Array,
}

#[derive(Debug, Clone)]
pub(super) enum BucketVal {
    Value(BqValue),
    TooManyRows,
}

impl BucketVal {
    pub(super) fn resolve(&self) -> BqResult<BqValue> {
        match self {
            Self::Value(v) => Ok(v.clone()),
            Self::TooManyRows => Err(BqError::semantic(
                "Scalar subquery produced more than one element",
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct BucketEvalSpec {
    kind: SubqueryKind,
    select: Select,
    order_by: Vec<OrderByExpr>,
    skip: usize,
    take: Option<usize>,
    agg_expr: Option<Expr>,
}

impl BucketEvalSpec {
    fn eval_empty(&self, ctx: &ExecContext<'_>) -> BqResult<BqValue> {
        if self.take == Some(0) || self.skip >= 1 {
            return Ok(self.zero_row_value());
        }
        if let Some(ref expr) = self.agg_expr {
            let val = eval_grouped_bucket_expr(expr, &[], None, ctx)?;
            return Ok(match self.kind {
                SubqueryKind::Scalar => val,
                SubqueryKind::Array => BqValue::Array(vec![val]),
            });
        }
        Ok(self.zero_row_value())
    }

    pub(super) fn eval_bucket(
        &self,
        all_rows: &[EvalRow],
        indices: Option<&[usize]>,
        ctx: &ExecContext<'_>,
    ) -> BqResult<BucketVal> {
        if self.take == Some(0) {
            return Ok(BucketVal::Value(self.zero_row_value()));
        }
        if let Some(ref expr) = self.agg_expr {
            if self.skip >= 1 {
                return Ok(BucketVal::Value(self.zero_row_value()));
            }
            let val = eval_grouped_bucket_expr(expr, all_rows, indices, ctx)?;
            return Ok(BucketVal::Value(match self.kind {
                SubqueryKind::Scalar => val,
                SubqueryKind::Array => BqValue::Array(vec![val]),
            }));
        }
        let vals = eval_non_agg_bucket(
            &self.select,
            &self.order_by,
            (self.skip, self.take),
            all_rows,
            indices,
            ctx,
        )?;
        Ok(match self.kind {
            SubqueryKind::Scalar => match vals.len() {
                0 => BucketVal::Value(BqValue::Null),
                1 => BucketVal::Value(vals.into_iter().next().unwrap_or(BqValue::Null)),
                _ => BucketVal::TooManyRows,
            },
            SubqueryKind::Array => BucketVal::Value(BqValue::Array(vals)),
        })
    }

    const fn zero_row_value(&self) -> BqValue {
        match self.kind {
            SubqueryKind::Scalar => BqValue::Null,
            SubqueryKind::Array => BqValue::Array(Vec::new()),
        }
    }
}

#[derive(Debug)]
pub(super) struct CorrelatedScalarPlan {
    outer_key_exprs: Vec<Expr>,
    outer_filters: Vec<Expr>,
    residual_filters: Vec<Expr>,
    empty_result: BqValue,
    index: ScalarKeyIndex,
}

fn make_local_ctx<'a>(ctx: &ExecContext<'a>, local_impure: &'a Cell<bool>) -> ExecContext<'a> {
    ExecContext {
        catalog: ctx.catalog,
        storage: ctx.storage,
        ctes: ctx.ctes.clone(),
        params: ctx.params.clone(),
        positional_params: ctx.positional_params.clone(),
        vars: ctx.vars.clone(),
        var_types: ctx.var_types.clone(),
        sys_vars: ctx.sys_vars.clone(),
        outer_rows: Vec::new(),
        now: ctx.now,
        governance: ctx.governance.clone(),
        impure: Some(local_impure),
        subquery_cache: RefCell::default(),
        active_frames: RefCell::new(ctx.active_frames.borrow().clone()),
    }
}

/// Attempts to decorrelate a correlated scalar or `ARRAY(SELECT ...)` subquery into a grouped
/// hash build-and-probe plan. Returns `None` whenever the subquery is uncorrelated, non-equi,
/// impure, or uses constructs that should fall back to standard row-by-row execution.
pub(super) fn try_build_correlated_scalar(
    q: &Query,
    kind: SubqueryKind,
    outer_schema: &RowSchema,
    ctx: &ExecContext<'_>,
) -> Option<CorrelatedScalarPlan> {
    let (sel, is_agg, agg_expr) = eligible_scalar_select(q, ctx)?;
    let where_expr = sel.where_clause.as_ref()?;

    let local_impure = Cell::new(false);
    let mut local_ctx = make_local_ctx(ctx, &local_impure);

    if let Some(ref with) = q.with {
        if eval_with_clause_public(with, Some(q), &mut local_ctx).is_err() {
            return None;
        }
    }
    let Ok((inner_rows, schema_row)) = eval_from_clause_with_schema_public(&sel.from, &local_ctx)
    else {
        return None;
    };
    if local_impure.get() {
        ctx.mark_impure();
        return None;
    }

    if !is_agg && sel.as_kind != Some(SelectAsKind::Struct) {
        let cols = infer_select_columns_public(sel, &schema_row, &local_ctx);
        if cols.len() != 1 {
            return None;
        }
    }

    if !clauses_are_decorrelatable(q, sel, &schema_row.schema, outer_schema, &local_ctx) {
        return None;
    }

    let Ok((skip, take)) =
        eval_limit_offset_bounds_public(q.limit.as_ref(), q.offset.as_ref(), &local_ctx)
    else {
        return None;
    };

    let split = split_where_predicates(where_expr, &schema_row.schema, outer_schema, &local_ctx)?;
    if split.eq_pairs.is_empty() {
        return None;
    }

    let Ok(filtered_rows) = filter_inner_rows(inner_rows, &split.inner_filters, &local_ctx) else {
        return None;
    };
    if local_impure.get() {
        ctx.mark_impure();
        return None;
    }

    let spec = BucketEvalSpec {
        kind,
        select: sel.clone(),
        order_by: q.order_by.clone(),
        skip,
        take,
        agg_expr,
    };
    let Ok(empty_result) = spec.eval_empty(&local_ctx) else {
        return None;
    };
    if local_impure.get() {
        ctx.mark_impure();
        return None;
    }

    let (inner_key_exprs, outer_key_exprs): (Vec<Expr>, Vec<Expr>) =
        split.eq_pairs.into_iter().unzip();
    let Ok(Some(index)) = build_scalar_index(
        filtered_rows,
        &inner_key_exprs,
        !split.residual_filters.is_empty(),
        spec,
        &local_ctx,
    ) else {
        return None;
    };
    if local_impure.get() {
        ctx.mark_impure();
        return None;
    }

    Some(CorrelatedScalarPlan {
        outer_key_exprs,
        outer_filters: split.outer_filters,
        residual_filters: split.residual_filters,
        empty_result,
        index,
    })
}

impl CorrelatedScalarPlan {
    /// `None` when the index cannot answer: it holds exact text and a key has a collation.
    pub(super) fn probe(
        &self,
        outer_row: RowRef<'_>,
        ctx: &ExecContext<'_>,
    ) -> BqResult<Option<BqValue>> {
        for pred in &self.outer_filters {
            let val = eval_node(pred, outer_row, ctx)?;
            if !matches!(to_opt_bool(&val)?, Some(true)) {
                return Ok(Some(self.empty_result.clone()));
            }
        }
        if matches!(self.index, ScalarKeyIndex::Empty) {
            return Ok(Some(self.empty_result.clone()));
        }
        if let [only_key] = self.outer_key_exprs.as_slice() {
            let val = eval_node(only_key, outer_row, ctx)?;
            if matches!(val, BqValue::StringCi(_)) {
                return Ok(None);
            }
            return probe_single_key(
                &val,
                &self.index,
                &self.empty_result,
                &self.residual_filters,
                outer_row,
                ctx,
            )
            .map(Some);
        }
        let mut keys = Vec::with_capacity(self.outer_key_exprs.len());
        for expr in &self.outer_key_exprs {
            let val = eval_node(expr, outer_row, ctx)?;
            if val.is_null() {
                return Ok(Some(self.empty_result.clone()));
            }
            if matches!(val, BqValue::StringCi(_)) {
                return Ok(None);
            }
            keys.push(val);
        }
        probe_multi_keys(
            &keys,
            &self.index,
            &self.empty_result,
            &self.residual_filters,
            outer_row,
            ctx,
        )
        .map(Some)
    }
}

fn eligible_scalar_select<'a>(
    q: &'a Query,
    ctx: &ExecContext<'_>,
) -> Option<(&'a Select, bool, Option<Expr>)> {
    if !ctx.outer_rows.is_empty() || !q.pipe_ops.is_empty() {
        return None;
    }
    let SetExpr::Select(ref sel) = q.body else {
        return None;
    };
    if sel.from.is_empty()
        || sel.where_clause.is_none()
        || sel.group_by.is_some()
        || sel.having.is_some()
        || sel.qualify.is_some()
        || select_has_windows_public(sel)
        || q.order_by.iter().any(|ob| expr_has_window_public(&ob.expr))
    {
        return None;
    }
    let is_agg = select_uses_grouping_public(sel);
    if is_agg {
        if sel.as_kind.is_some() || !q.order_by.is_empty() {
            return None;
        }
        let [SelectItem::Expr { expr, .. }] = sel.projection.as_slice() else {
            return None;
        };
        return Some((sel, true, Some(expr.as_ref().clone())));
    }
    if sel.as_kind != Some(SelectAsKind::Struct) && sel.projection.len() != 1 {
        return None;
    }
    Some((sel, false, None))
}

fn clauses_are_decorrelatable(
    q: &Query,
    sel: &Select,
    inner_schema: &RowSchema,
    outer_schema: &RowSchema,
    ctx: &ExecContext<'_>,
) -> bool {
    let single_alias = match sel.projection.as_slice() {
        [SelectItem::Expr {
            alias: Some(id), ..
        }] => Some(id.value.as_str()),
        _ => None,
    };
    let proj_ok = sel.projection.iter().all(|item| match item {
        SelectItem::Expr { expr, .. } => {
            expr_is_inner_or_const(expr, inner_schema, outer_schema, ctx, None)
        }
        SelectItem::Wildcard { replace, .. } => replace
            .iter()
            .all(|r| expr_is_inner_or_const(&r.expr, inner_schema, outer_schema, ctx, None)),
    });
    if !proj_ok {
        return false;
    }
    let order_ok = q
        .order_by
        .iter()
        .all(|ob| expr_is_inner_or_const(&ob.expr, inner_schema, outer_schema, ctx, single_alias));
    if !order_ok {
        return false;
    }
    if let Some(ref lim) = q.limit {
        if !expr_is_const(lim, inner_schema, outer_schema, ctx) {
            return false;
        }
    }
    if let Some(ref off) = q.offset {
        if !expr_is_const(off, inner_schema, outer_schema, ctx) {
            return false;
        }
    }
    true
}

fn filter_inner_rows(
    inner_rows: Vec<EvalRow>,
    inner_filters: &[Expr],
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    if inner_filters.is_empty() {
        return Ok(inner_rows);
    }
    let mut out = Vec::with_capacity(inner_rows.len());
    for row in inner_rows {
        let mut keep = true;
        for pred in inner_filters {
            let val = eval_expr(pred, &row, ctx)?;
            if !matches!(to_opt_bool(&val)?, Some(true)) {
                keep = false;
                break;
            }
        }
        if keep {
            out.push(row);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::executor::context::RowBinding;
    use crate::parser::parse_query;
    use crate::storage::StorageEngine;
    use crate::types::BqType;
    use std::sync::Arc;

    fn extract_first_subquery(sql: &str) -> Query {
        let q = parse_query(sql).expect("parse query");
        let SetExpr::Select(sel) = &q.body else {
            panic!("expected select");
        };
        let SelectItem::Expr { expr, .. } = &sel.projection[0] else {
            panic!("expected expr item");
        };
        let (Expr::Subquery(sub) | Expr::ArraySubquery(sub)) = expr.as_ref() else {
            panic!("expected subquery expr, got {expr:?}");
        };
        (**sub).clone()
    }

    fn schema_for(qualifier: &str, cols: &[(&str, BqType)]) -> Arc<RowSchema> {
        let bindings = cols
            .iter()
            .map(|(name, ty)| RowBinding {
                qualifier: Some(Arc::from(qualifier)),
                name: Arc::from(*name),
                ty: ty.clone(),
                value: BqValue::Null,
            })
            .collect();
        EvalRow::new(bindings).schema
    }

    #[test]
    fn builds_correlated_plan_for_scalar_agg_array_and_alias_collision() {
        let catalog = Catalog::new("test");
        let storage = StorageEngine::new();
        let ctx = ExecContext::new(&catalog, &storage);
        let outer = schema_for("a", &[("id", BqType::Int64), ("s", BqType::Int64)]);

        let q_max = extract_first_subquery(
            "SELECT (SELECT MAX(b.x) FROM UNNEST([STRUCT(1 AS x, 1 AS r)]) b WHERE b.r = a.id) FROM t a",
        );
        assert!(try_build_correlated_scalar(&q_max, SubqueryKind::Scalar, &outer, &ctx).is_some());

        let q_count = extract_first_subquery(
            "SELECT (SELECT COUNT(*) FROM UNNEST([STRUCT(1 AS x, 1 AS r)]) b WHERE b.r = a.id) FROM t a",
        );
        assert!(
            try_build_correlated_scalar(&q_count, SubqueryKind::Scalar, &outer, &ctx).is_some()
        );

        let q_arr = extract_first_subquery(
            "SELECT ARRAY(SELECT b.x FROM UNNEST([STRUCT(1 AS x, 1 AS r)]) b WHERE b.r = a.id ORDER BY b.x DESC LIMIT 1) FROM t a",
        );
        assert!(try_build_correlated_scalar(&q_arr, SubqueryKind::Array, &outer, &ctx).is_some());

        // Table alias `s` collides with outer column `s`: must still build a correlated plan.
        let q_collide = extract_first_subquery(
            "SELECT (SELECT MAX(s.x) FROM UNNEST([STRUCT(1 AS x, 1 AS r)]) s WHERE s.r = a.s) FROM t a",
        );
        assert!(
            try_build_correlated_scalar(&q_collide, SubqueryKind::Scalar, &outer, &ctx).is_some()
        );

        // Outer reference inside projection must fall back (return None).
        let q_outer_proj = extract_first_subquery(
            "SELECT (SELECT MAX(b.x) + a.id FROM UNNEST([STRUCT(1 AS x, 1 AS r)]) b WHERE b.r = a.id) FROM t a",
        );
        assert!(
            try_build_correlated_scalar(&q_outer_proj, SubqueryKind::Scalar, &outer, &ctx)
                .is_none()
        );
    }
}
