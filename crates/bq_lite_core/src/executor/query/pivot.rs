use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::{Expr, PivotSpec};
use crate::error::{BqError, BqResult};
use crate::executor::context::{ColMeta, EvalRow, ExecContext, RowSchema};
use crate::executor::evaluator::{eval_expr, values_distinct_eq};
use crate::types::{BqType, BqValue};

use super::agg::eval_aggregate_expr_slice;
use super::exec_util::{hash_value_slice, RowSlice};

pub(super) use super::unpivot::{apply_tablesample, apply_unpivot};

struct PivotRowParams<'a> {
    pivot_vals: &'a [(BqValue, String, bool)],
    spec: &'a PivotSpec,
    needs_pre_eval: bool,
}

pub(super) fn apply_pivot(
    rows: &[EvalRow],
    schema_row: Option<&EvalRow>,
    spec: &PivotSpec,
    alias: Option<&str>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    validate_pivot_aggregates(spec)?;
    let sample = rows.first().or(schema_row);
    let for_ty = infer_pivot_for_type(sample, spec, ctx)?;
    if for_ty == BqType::StringCi {
        let error = BqError::query("Collation is not supported in a PIVOT clause yet");
        return Err(crate::executor::evaluator::error_at(&spec.for_expr, error));
    }
    if is_ungroupable_type(&for_ty) {
        return Err(BqError::query(format!(
            "Type {for_ty} cannot be used as a FOR expression because it is not groupable"
        )));
    }
    let pivot_vals = eval_pivot_values(spec, &for_ty, ctx)?;
    let group_cols = collect_pivot_group_cols(sample, spec);
    let mut buckets = bucket_pivot_rows(rows, &group_cols);
    if buckets.is_empty() && group_cols.is_empty() && schema_row.is_some() {
        buckets.push((Vec::new(), Vec::new()));
    }
    let col_names = build_pivot_col_names(&group_cols, &pivot_vals, &spec.aggregates);
    let mut col_types = vec![BqType::UntypedNull; col_names.len()];
    let params = PivotRowParams {
        pivot_vals: &pivot_vals,
        spec,
        needs_pre_eval: aggs_need_pre_eval(&spec.aggregates),
    };

    let mut row_vals_list = Vec::with_capacity(buckets.len());
    for (key, bucket_indices) in buckets {
        let vals = build_pivot_row_values(&params, key, rows, &bucket_indices, ctx)?;
        update_pivot_col_types(&mut col_types, &vals)?;
        row_vals_list.push(vals);
    }
    let qual_arc: Option<Arc<str>> = alias.map(Arc::from);
    let metas: Vec<ColMeta> = col_names
        .into_iter()
        .zip(col_types)
        .map(|(name, ty)| ColMeta {
            qualifier: qual_arc.clone(),
            name,
            ty,
            is_range_var: false,
        })
        .collect();
    let out_schema = RowSchema::from_cols(metas);
    Ok(row_vals_list
        .into_iter()
        .map(|vals| EvalRow::from_schema(Arc::clone(&out_schema), vals))
        .collect())
}

fn build_pivot_col_names(
    group_cols: &[String],
    pivot_vals: &[(BqValue, String, bool)],
    aggs: &[PivotAggItem],
) -> Vec<Arc<str>> {
    let mut names = Vec::with_capacity(group_cols.len() + pivot_vals.len() * aggs.len());
    for g in group_cols {
        names.push(Arc::from(g.as_str()));
    }
    for (_, plabel, has_val_alias) in pivot_vals {
        for (_, agg_alias) in aggs {
            let col_name = agg_alias.as_ref().map_or_else(
                || {
                    if !has_val_alias
                        && plabel
                            .as_bytes()
                            .first()
                            .is_some_and(|b| b.is_ascii_digit() || *b == b'-')
                    {
                        format!("_{plabel}")
                    } else {
                        plabel.clone()
                    }
                },
                |a| format!("{}_{plabel}", a.value),
            );
            names.push(Arc::from(col_name));
        }
    }
    names
}

fn update_pivot_col_types(col_types: &mut [BqType], vals: &[BqValue]) -> BqResult<()> {
    for (ty_slot, val) in col_types.iter_mut().zip(vals) {
        if matches!(ty_slot, BqType::UntypedNull) {
            let ty = val.infer_type()?;
            if !matches!(ty, BqType::UntypedNull) {
                *ty_slot = ty;
            }
        }
    }
    Ok(())
}

fn aggs_need_pre_eval(aggs: &[PivotAggItem]) -> bool {
    aggs.iter().any(|(expr, _)| {
        let Expr::Function(call) = expr else {
            return false;
        };
        call.args.iter().any(|arg| {
            !matches!(
                arg.expr,
                Expr::Star | Expr::Literal(_) | Expr::Ident(_) | Expr::CompoundIdent(_)
            )
        })
    })
}

fn validate_pivot_aggregates(spec: &PivotSpec) -> BqResult<()> {
    for (agg_expr, _) in &spec.aggregates {
        let Expr::Function(call) = agg_expr else {
            return Err(BqError::query(
                "PIVOT expression must be an aggregate function call",
            ));
        };
        let name = call.name.normalized_parts().join(".");
        if call.over.is_some() || !super::agg_builtins::is_aggregate_name(&name) {
            return Err(BqError::query(
                "PIVOT expression must be an aggregate function call",
            ));
        }
    }
    Ok(())
}

fn infer_pivot_for_type(
    sample: Option<&EvalRow>,
    spec: &PivotSpec,
    ctx: &ExecContext<'_>,
) -> BqResult<BqType> {
    let Some(row) = sample else {
        return Ok(BqType::UntypedNull);
    };
    let inferred = super::type_infer::infer_expr_type(&spec.for_expr, row, ctx);
    if !matches!(inferred, BqType::UntypedNull) {
        return Ok(inferred);
    }
    let val = eval_expr(&spec.for_expr, row, ctx)?;
    val.infer_type()
}

fn is_ungroupable_type(ty: &BqType) -> bool {
    match ty {
        BqType::Geography | BqType::Array(_) | BqType::Json => true,
        BqType::Struct(fields) => fields.iter().any(|f| is_ungroupable_type(&f.ty)),
        BqType::UntypedNull
        | BqType::Bool
        | BqType::Int64
        | BqType::Float64
        | BqType::Numeric
        | BqType::BigNumeric
        | BqType::String
        | BqType::StringCi
        | BqType::Bytes
        | BqType::Date
        | BqType::Datetime
        | BqType::Time
        | BqType::Timestamp
        | BqType::Interval
        | BqType::Range(_) => false,
    }
}

fn eval_pivot_values(
    spec: &PivotSpec,
    for_ty: &BqType,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<(BqValue, String, bool)>> {
    let mut out = Vec::with_capacity(spec.in_values.len());
    for (expr, col_alias) in &spec.in_values {
        let raw_val = eval_expr(expr, &EvalRow::default(), ctx)?;
        let val = coerce_pivot_in_value(raw_val, for_ty)?;
        let has_alias = col_alias.is_some();
        let label = col_alias
            .as_ref()
            .map_or_else(|| val.to_string(), |a| a.value.clone());
        out.push((val, label, has_alias));
    }
    Ok(out)
}

fn coerce_pivot_in_value(val: BqValue, for_ty: &BqType) -> BqResult<BqValue> {
    if val.is_null() || matches!(for_ty, BqType::UntypedNull) {
        return Ok(val);
    }
    let val_ty = val.infer_type()?;
    if val_ty == *for_ty {
        return Ok(val);
    }
    if matches!(val, BqValue::String(_))
        && matches!(
            for_ty,
            BqType::Date | BqType::Datetime | BqType::Time | BqType::Timestamp
        )
    {
        return crate::types::coercion::cast_value(val, for_ty);
    }
    let super_ty =
        crate::types::coercion::common_supertype(&[for_ty.clone(), val_ty]).map_err(|_| {
            BqError::query(format!(
                "PIVOT IN list item must be type {for_ty} to match the PIVOT FOR expression"
            ))
        })?;
    if super_ty == *for_ty {
        crate::types::coercion::cast_value(val, for_ty)
    } else {
        Ok(val)
    }
}

fn collect_pivot_group_cols(sample: Option<&EvalRow>, spec: &PivotSpec) -> Vec<String> {
    sample
        .map(|r| {
            r.schema
                .cols
                .iter()
                .filter(|c| {
                    !expr_mentions(&spec.for_expr, &c.name)
                        && !agg_references_col(&spec.aggregates, &c.name)
                })
                .map(|c| c.name.as_ref().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn resolve_group_col_slots(
    schema: &RowSchema,
    group_cols: &[String],
) -> Vec<Option<crate::executor::row::ColSlot>> {
    group_cols
        .iter()
        .map(|c| schema.lookup_ident_slot(c).ok().flatten())
        .collect()
}

fn extract_group_key(
    row: &EvalRow,
    group_cols: &[String],
    cached_schema: &Arc<RowSchema>,
    cached_slots: &[Option<crate::executor::row::ColSlot>],
) -> Vec<BqValue> {
    if Arc::ptr_eq(&row.schema, cached_schema) {
        cached_slots
            .iter()
            .map(|slot| match *slot {
                Some(crate::executor::row::ColSlot::Col(i)) => {
                    row.values.get(i).cloned().unwrap_or(BqValue::Null)
                }
                Some(crate::executor::row::ColSlot::Pseudo(i)) => {
                    row.pseudo_values.get(i).cloned().unwrap_or(BqValue::Null)
                }
                None => BqValue::Null,
            })
            .collect()
    } else {
        group_cols
            .iter()
            .map(|c| {
                row.resolve_ident(c)
                    .ok()
                    .flatten()
                    .map_or(BqValue::Null, |b| b.value.clone())
            })
            .collect()
    }
}

fn keys_distinct_eq(a: &[BqValue], b: &[BqValue]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| values_distinct_eq(x, y).unwrap_or(false))
}

enum BucketSlot {
    One(usize),
    Many(Vec<usize>),
}

impl BucketSlot {
    fn find_key(&self, buckets: &[(Vec<BqValue>, Vec<usize>)], key: &[BqValue]) -> Option<usize> {
        match self {
            Self::One(bi) => buckets
                .get(*bi)
                .is_some_and(|(k, _)| keys_distinct_eq(k, key))
                .then_some(*bi),
            Self::Many(v) => v.iter().copied().find(|&bi| {
                buckets
                    .get(bi)
                    .is_some_and(|(k, _)| keys_distinct_eq(k, key))
            }),
        }
    }

    fn push(&mut self, bi: usize) {
        match self {
            Self::One(first) => {
                let f = *first;
                *self = Self::Many(vec![f, bi]);
            }
            Self::Many(v) => v.push(bi),
        }
    }
}

fn bucket_pivot_rows(rows: &[EvalRow], group_cols: &[String]) -> Vec<(Vec<BqValue>, Vec<usize>)> {
    let Some(first) = rows.first() else {
        return Vec::new();
    };
    let cached_schema = Arc::clone(&first.schema);
    let cached_slots = resolve_group_col_slots(&cached_schema, group_cols);
    let mut buckets: Vec<(Vec<BqValue>, Vec<usize>)> = Vec::new();
    let mut index: HashMap<u64, BucketSlot> = HashMap::new();
    for (row_idx, row) in rows.iter().enumerate() {
        let key = extract_group_key(row, group_cols, &cached_schema, &cached_slots);
        let h = hash_value_slice(&key);
        let existing = index.get(&h).and_then(|slot| slot.find_key(&buckets, &key));
        if let Some(bi) = existing {
            if let Some((_, bucket)) = buckets.get_mut(bi) {
                bucket.push(row_idx);
            }
        } else {
            let bi = buckets.len();
            buckets.push((key, vec![row_idx]));
            index
                .entry(h)
                .and_modify(|s| s.push(bi))
                .or_insert(BucketSlot::One(bi));
        }
    }
    buckets
}

fn build_pivot_row_values(
    params: &PivotRowParams<'_>,
    key: Vec<BqValue>,
    all_rows: &[EvalRow],
    bucket_indices: &[usize],
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<BqValue>> {
    let mut vals =
        Vec::with_capacity(key.len() + params.pivot_vals.len() * params.spec.aggregates.len());
    vals.extend(key);

    // Evaluate the FOR expression once per row so non-deterministic expressions assign each row cleanly.
    let mut row_for_vals = Vec::with_capacity(bucket_indices.len());
    for &idx in bucket_indices {
        if let Some(r) = all_rows.get(idx) {
            row_for_vals.push(eval_expr(&params.spec.for_expr, r, ctx)?);
        }
    }

    // Pre-evaluate non-trivial aggregate arguments once per row so non-deterministic expressions
    // (e.g. SUM(RAND())) yield identical results for duplicate FOR IN values.
    let pre_eval = if params.needs_pre_eval && !bucket_indices.is_empty() {
        Some(pre_eval_pivot_agg_args(
            all_rows,
            bucket_indices,
            &params.spec.aggregates,
            ctx,
        )?)
    } else {
        None
    };

    let (source_rows, aggs): (&[EvalRow], &[PivotAggItem]) = match &pre_eval {
        Some((pre_rows, rewritten)) => (pre_rows.as_slice(), rewritten.as_slice()),
        None => (all_rows, &params.spec.aggregates),
    };
    let use_local_indices = pre_eval.is_some();
    let mut matching = Vec::with_capacity(bucket_indices.len());

    for (pval, _, _) in params.pivot_vals {
        matching.clear();
        for (pos, fv) in row_for_vals.iter().enumerate() {
            if values_distinct_eq(fv, pval).unwrap_or(false) {
                if use_local_indices {
                    matching.push(pos);
                } else if let Some(&row_idx) = bucket_indices.get(pos) {
                    matching.push(row_idx);
                }
            }
        }
        for (agg_expr, _) in aggs {
            let val = if matching.is_empty() {
                eval_empty_pivot_agg(agg_expr)
            } else {
                let slice = RowSlice::Indexed {
                    rows: source_rows,
                    indices: &matching,
                };
                eval_aggregate_expr_slice(agg_expr, slice, ctx)?
            };
            vals.push(val);
        }
    }
    Ok(vals)
}

type PivotAggItem = (Expr, Option<crate::ast::Ident>);

fn pre_eval_pivot_agg_args(
    all_rows: &[EvalRow],
    bucket_indices: &[usize],
    aggs: &[PivotAggItem],
    ctx: &ExecContext<'_>,
) -> BqResult<(Vec<EvalRow>, Vec<PivotAggItem>)> {
    let mut synth_cols: Vec<(String, Vec<BqValue>)> = Vec::new();
    let mut rewritten = Vec::with_capacity(aggs.len());
    for (agg_idx, (agg_expr, agg_alias)) in aggs.iter().enumerate() {
        if let Expr::Function(call) = agg_expr {
            let mut new_call = call.as_ref().clone();
            for (arg_idx, arg) in new_call.args.iter_mut().enumerate() {
                if matches!(
                    arg.expr,
                    Expr::Star | Expr::Literal(_) | Expr::Ident(_) | Expr::CompoundIdent(_)
                ) {
                    continue;
                }
                let mut vals = Vec::with_capacity(bucket_indices.len());
                for &row_idx in bucket_indices {
                    if let Some(r) = all_rows.get(row_idx) {
                        vals.push(eval_expr(&arg.expr, r, ctx)?);
                    }
                }
                let col_name = format!("__pivot_arg_{agg_idx}_{arg_idx}");
                arg.expr = Expr::Ident(crate::ast::Ident::unquoted(col_name.clone()));
                synth_cols.push((col_name, vals));
            }
            rewritten.push((Expr::Function(Box::new(new_call)), agg_alias.clone()));
        } else {
            rewritten.push((agg_expr.clone(), agg_alias.clone()));
        }
    }
    let Some(first_row) = bucket_indices.first().and_then(|&i| all_rows.get(i)) else {
        return Ok((Vec::new(), rewritten));
    };
    let mut new_metas = first_row.schema.cols.clone();
    for (col_name, vals) in &synth_cols {
        let ty = vals
            .iter()
            .find_map(|v| {
                let t = v.infer_type().ok()?;
                (!matches!(t, BqType::UntypedNull)).then_some(t)
            })
            .unwrap_or(BqType::UntypedNull);
        new_metas.push(ColMeta {
            qualifier: None,
            name: Arc::from(col_name.as_str()),
            ty,
            is_range_var: false,
        });
    }
    let shared_schema = Arc::new(RowSchema::new(
        new_metas,
        first_row.schema.pseudo_cols.clone(),
    ));
    let mut out_rows = Vec::with_capacity(bucket_indices.len());
    for (pos, &row_idx) in bucket_indices.iter().enumerate() {
        let Some(row) = all_rows.get(row_idx) else {
            continue;
        };
        let mut row_vals = Vec::with_capacity(row.values.len() + synth_cols.len());
        row_vals.extend(row.values.iter().cloned());
        for (_, vals) in &synth_cols {
            row_vals.push(vals.get(pos).cloned().unwrap_or(BqValue::Null));
        }
        out_rows.push(EvalRow::from_schema_with_pseudo(
            Arc::clone(&shared_schema),
            row_vals,
            row.pseudo_values.clone(),
        ));
    }
    Ok((out_rows, rewritten))
}

fn eval_empty_pivot_agg(expr: &Expr) -> BqValue {
    if let Expr::Function(call) = expr {
        let name = call.name.normalized_parts().join(".").to_ascii_uppercase();
        if name == "COUNT" || name == "COUNTIF" {
            return BqValue::Int64(0);
        }
    }
    BqValue::Null
}

fn agg_references_col(aggs: &[(Expr, Option<crate::ast::Ident>)], col: &str) -> bool {
    aggs.iter().any(|(e, _)| expr_mentions(e, col))
}

fn expr_mentions(expr: &Expr, col: &str) -> bool {
    match expr {
        Expr::Ident(id) => id.value.eq_ignore_ascii_case(col),
        Expr::CompoundIdent(parts) => {
            parts
                .first()
                .is_some_and(|p| p.value.eq_ignore_ascii_case(col))
                || parts
                    .last()
                    .is_some_and(|p| p.value.eq_ignore_ascii_case(col))
        }
        Expr::Function(call) => {
            call.args.iter().any(|a| expr_mentions(&a.expr, col))
                || call.order_by.iter().any(|o| expr_mentions(&o.expr, col))
                || call
                    .having
                    .as_ref()
                    .is_some_and(|(_, e)| expr_mentions(e, col))
        }
        Expr::Binary { left, right, .. } => expr_mentions(left, col) || expr_mentions(right, col),
        Expr::Grouped(inner)
        | Expr::Unary { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::Is { expr: inner, .. }
        | Expr::FieldAccess { expr: inner, .. }
        | Expr::Extract { expr: inner, .. }
        | Expr::ExprStar(inner) => expr_mentions(inner, col),
        Expr::Between {
            expr: e, low, high, ..
        } => expr_mentions(e, col) || expr_mentions(low, col) || expr_mentions(high, col),
        Expr::Like {
            expr: e, pattern, ..
        } => expr_mentions(e, col) || expr_mentions(pattern, col),
        Expr::In { expr: e, .. } | Expr::LikeQuantified { expr: e, .. } => expr_mentions(e, col),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand.as_deref().is_some_and(|o| expr_mentions(o, col))
                || whens
                    .iter()
                    .any(|w| expr_mentions(&w.condition, col) || expr_mentions(&w.result, col))
                || else_result
                    .as_deref()
                    .is_some_and(|e| expr_mentions(e, col))
        }
        Expr::ArrayLiteral { elements, .. } => elements.iter().any(|e| expr_mentions(e, col)),
        Expr::StructLiteral { fields, .. } => fields.iter().any(|f| expr_mentions(&f.expr, col)),
        Expr::Subscript { expr: e, index, .. } => {
            expr_mentions(e, col) || expr_mentions(index, col)
        }
        Expr::Literal(_)
        | Expr::Parameter(_)
        | Expr::PositionalParam(_)
        | Expr::SystemVar(_)
        | Expr::Star
        | Expr::QualifiedStar(_)
        | Expr::WithExpr { .. }
        | Expr::ArraySubquery(_)
        | Expr::Interval { .. }
        | Expr::RangeLiteral { .. }
        | Expr::Lambda { .. }
        | Expr::Exists(_)
        | Expr::Subquery(_) => false,
    }
}
