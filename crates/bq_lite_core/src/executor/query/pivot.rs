use std::collections::BTreeSet;

use crate::ast::{Expr, PivotSpec, UnpivotSpec};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowBinding};
use crate::executor::evaluator::{eval_expr, values_distinct_eq};
use crate::types::{BqType, BqValue};

use super::agg::eval_aggregate_expr;

struct PivotRowParams<'a> {
    group_cols: &'a [String],
    pivot_vals: &'a [(BqValue, String, bool)],
    spec: &'a PivotSpec,
    alias: Option<&'a str>,
}

pub(super) fn apply_pivot(
    rows: Vec<EvalRow>,
    schema_row: Option<&EvalRow>,
    spec: &PivotSpec,
    alias: Option<&str>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    validate_pivot_aggregates(spec)?;
    let sample = rows.first().or(schema_row);
    let for_ty = infer_pivot_for_type(sample, spec, ctx)?;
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
    let params = PivotRowParams {
        group_cols: &group_cols,
        pivot_vals: &pivot_vals,
        spec,
        alias,
    };

    let mut out = Vec::with_capacity(buckets.len());
    for (key, bucket) in buckets {
        out.push(build_pivot_row(&params, key, &bucket, ctx)?);
    }
    Ok(out)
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

fn bucket_pivot_rows(
    rows: Vec<EvalRow>,
    group_cols: &[String],
) -> Vec<(Vec<BqValue>, Vec<EvalRow>)> {
    let mut buckets: Vec<(Vec<BqValue>, Vec<EvalRow>)> = Vec::new();
    for row in rows {
        let key: Vec<BqValue> = group_cols
            .iter()
            .map(|c| {
                row.resolve_ident(c)
                    .ok()
                    .flatten()
                    .map_or(BqValue::Null, |b| b.value.clone())
            })
            .collect();
        if let Some((_, bucket)) = buckets.iter_mut().find(|(k, _)| k == &key) {
            bucket.push(row);
        } else {
            buckets.push((key, vec![row]));
        }
    }
    buckets
}

fn build_pivot_row(
    params: &PivotRowParams<'_>,
    key: Vec<BqValue>,
    bucket: &[EvalRow],
    ctx: &ExecContext<'_>,
) -> BqResult<EvalRow> {
    let qual_arc: Option<std::sync::Arc<str>> = params.alias.map(std::sync::Arc::from);
    let mut bindings: Vec<RowBinding> = params
        .group_cols
        .iter()
        .zip(key)
        .map(|(name, val)| RowBinding {
            qualifier: qual_arc.clone(),
            name: std::sync::Arc::from(name.as_str()),
            ty: val.infer_type().unwrap_or(BqType::UntypedNull),
            value: val,
        })
        .collect();

    // Evaluate the FOR expression once per row so non-deterministic expressions assign each row cleanly.
    let row_for_vals: Vec<BqValue> = bucket
        .iter()
        .map(|r| eval_expr(&params.spec.for_expr, r, ctx))
        .collect::<BqResult<Vec<_>>>()?;

    // Pre-evaluate aggregate function arguments once per row so non-deterministic expressions
    // (e.g. SUM(RAND())) yield identical results for duplicate FOR IN values.
    let (pre_bucket, rewritten_aggs) =
        pre_eval_pivot_agg_args(bucket, &params.spec.aggregates, ctx)?;

    for (pval, plabel, has_val_alias) in params.pivot_vals {
        let matching: Vec<EvalRow> = pre_bucket
            .iter()
            .zip(row_for_vals.iter())
            .filter(|(_, fv)| values_distinct_eq(fv, pval).unwrap_or(false))
            .map(|(r, _)| r.clone())
            .collect();
        for (agg_expr, agg_alias) in &rewritten_aggs {
            let val = if matching.is_empty() {
                eval_empty_pivot_agg(agg_expr)
            } else {
                eval_aggregate_expr(agg_expr, &matching, ctx)?
            };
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
            bindings.push(RowBinding {
                qualifier: qual_arc.clone(),
                name: std::sync::Arc::from(col_name),
                ty: val.infer_type()?,
                value: val,
            });
        }
    }
    Ok(EvalRow::new(bindings))
}

type PivotAggItem = (Expr, Option<crate::ast::Ident>);

fn pre_eval_pivot_agg_args(
    bucket: &[EvalRow],
    aggs: &[PivotAggItem],
    ctx: &ExecContext<'_>,
) -> BqResult<(Vec<EvalRow>, Vec<PivotAggItem>)> {
    if bucket.is_empty() {
        return Ok((Vec::new(), aggs.to_vec()));
    }
    let mut synth_cols: Vec<(String, Vec<BqValue>)> = Vec::new();
    let mut rewritten = Vec::with_capacity(aggs.len());
    for (agg_idx, (agg_expr, agg_alias)) in aggs.iter().enumerate() {
        if let Expr::Function(call) = agg_expr {
            let mut new_call = call.as_ref().clone();
            for (arg_idx, arg) in new_call.args.iter_mut().enumerate() {
                if matches!(arg.expr, Expr::Star | Expr::Literal(_)) {
                    continue;
                }
                let vals: Vec<BqValue> = bucket
                    .iter()
                    .map(|r| eval_expr(&arg.expr, r, ctx))
                    .collect::<BqResult<Vec<_>>>()?;
                let col_name = format!("__pivot_arg_{agg_idx}_{arg_idx}");
                arg.expr = Expr::Ident(crate::ast::Ident::unquoted(col_name.clone()));
                synth_cols.push((col_name, vals));
            }
            rewritten.push((Expr::Function(Box::new(new_call)), agg_alias.clone()));
        } else {
            rewritten.push((agg_expr.clone(), agg_alias.clone()));
        }
    }
    if synth_cols.is_empty() {
        return Ok((bucket.to_vec(), rewritten));
    }
    let mut out_rows = Vec::with_capacity(bucket.len());
    for (row_idx, row) in bucket.iter().enumerate() {
        let mut row_bindings = row.to_bindings();
        for (col_name, vals) in &synth_cols {
            let val = vals.get(row_idx).cloned().unwrap_or(BqValue::Null);
            row_bindings.push(RowBinding {
                qualifier: None,
                name: std::sync::Arc::from(col_name.as_str()),
                ty: val.infer_type().unwrap_or(BqType::UntypedNull),
                value: val,
            });
        }
        out_rows.push(EvalRow::new(row_bindings));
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

pub(super) fn apply_unpivot(
    rows: Vec<EvalRow>,
    spec: &UnpivotSpec,
    alias: Option<&str>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    let mut unpivoted_names: BTreeSet<String> = BTreeSet::new();
    for (cols, _) in &spec.in_cols {
        if cols.len() != spec.value_cols.len() {
            return Err(BqError::query("UNPIVOT IN column count mismatch"));
        }
        for c in cols {
            if !unpivoted_names.insert(c.value.to_ascii_lowercase()) {
                return Err(BqError::query(
                    "Column names in UNPIVOT IN clause cannot be repeated",
                ));
            }
        }
    }
    let label_vals = eval_unpivot_labels(spec, ctx)?;
    if let Some(sample) = rows.first() {
        validate_unpivot_column_types(sample, spec)?;
    }

    let mut out = Vec::new();
    for row in rows {
        let base_cols = base_unpivot_cols(&row, &unpivoted_names, alias);
        for ((src_cols, _), (label_val, label_ty)) in spec.in_cols.iter().zip(&label_vals) {
            if let Some(unpivoted) = build_unpivot_row(
                &row,
                &base_cols,
                src_cols,
                (label_val, label_ty),
                spec,
                alias,
            )? {
                out.push(unpivoted);
            }
        }
    }
    Ok(out)
}

fn eval_unpivot_labels(
    spec: &UnpivotSpec,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<(BqValue, BqType)>> {
    let mut raw = Vec::with_capacity(spec.in_cols.len());
    let mut common_ty = BqType::UntypedNull;
    for (src_cols, label_expr) in &spec.in_cols {
        let val = match label_expr {
            Some(expr) => eval_expr(expr, &EvalRow::default(), ctx)?,
            None => BqValue::String(
                src_cols
                    .iter()
                    .map(|c| c.value.as_str())
                    .collect::<Vec<_>>()
                    .join("_"),
            ),
        };
        let vty = val.infer_type()?;
        if !matches!(vty, BqType::UntypedNull) {
            common_ty = if matches!(common_ty, BqType::UntypedNull) {
                vty
            } else {
                crate::types::coercion::common_supertype(&[common_ty, vty])?
            };
        }
        raw.push(val);
    }
    let final_ty = if matches!(common_ty, BqType::UntypedNull) {
        BqType::String
    } else {
        common_ty
    };
    raw.into_iter()
        .map(|v| {
            let coerced = if v.is_null() {
                v
            } else {
                crate::types::coercion::cast_value(v, &final_ty)?
            };
            Ok((coerced, final_ty.clone()))
        })
        .collect()
}

fn validate_unpivot_column_types(sample: &EvalRow, spec: &UnpivotSpec) -> BqResult<()> {
    for pos in 0..spec.value_cols.len() {
        let mut expected_ty: Option<BqType> = None;
        for (src_cols, _) in &spec.in_cols {
            let Some(col_ident) = src_cols.get(pos) else {
                continue;
            };
            let b = sample.resolve_ident(&col_ident.value)?.ok_or_else(|| {
                BqError::query(format!("Column '{}' not found in UNPIVOT", col_ident.value))
            })?;
            let ty = b.ty.clone();
            if matches!(ty, BqType::UntypedNull) {
                continue;
            }
            if let Some(ref prev) = expected_ty {
                if !unpivot_types_compatible(prev, &ty) {
                    return Err(BqError::query(format!(
                        "The datatype of column '{}' ({ty}) does not match other datatypes ({prev}) in the IN clause",
                        col_ident.value
                    )));
                }
            } else {
                expected_ty = Some(ty);
            }
        }
    }
    Ok(())
}

fn unpivot_types_compatible(a: &BqType, b: &BqType) -> bool {
    if a == b {
        return true;
    }
    match (a, b) {
        (BqType::Struct(fa), BqType::Struct(fb)) => {
            fa.len() == fb.len()
                && fa.iter().zip(fb.iter()).all(|(x, y)| {
                    let names_ok = match (&x.name, &y.name) {
                        (Some(na), Some(nb)) => na.eq_ignore_ascii_case(nb),
                        _ => true,
                    };
                    names_ok && unpivot_types_compatible(&x.ty, &y.ty)
                })
        }
        (BqType::Array(ea), BqType::Array(eb)) => unpivot_types_compatible(ea, eb),
        _ => crate::types::coercion::common_supertype(&[a.clone(), b.clone()]).is_ok(),
    }
}

fn base_unpivot_cols(
    row: &EvalRow,
    excluded: &BTreeSet<String>,
    alias: Option<&str>,
) -> Vec<RowBinding> {
    let qual_arc: Option<std::sync::Arc<str>> = alias.map(std::sync::Arc::from);
    row.iter_cols()
        .filter(|c| !excluded.contains(&c.name.to_ascii_lowercase()))
        .map(|c| RowBinding {
            qualifier: qual_arc.clone(),
            name: std::sync::Arc::clone(c.name),
            ty: c.ty.clone(),
            value: c.value.clone(),
        })
        .collect()
}

fn build_unpivot_row(
    row: &EvalRow,
    base_cols: &[RowBinding],
    src_cols: &[crate::ast::Ident],
    label: (&BqValue, &BqType),
    spec: &UnpivotSpec,
    alias: Option<&str>,
) -> BqResult<Option<EvalRow>> {
    let (label_val, label_ty) = label;
    if src_cols.len() != spec.value_cols.len() {
        return Err(BqError::query("UNPIVOT IN column count mismatch"));
    }
    let mut vals = Vec::with_capacity(src_cols.len());
    for sc in src_cols {
        let b = row
            .resolve_ident(&sc.value)?
            .ok_or_else(|| BqError::query(format!("Column '{}' not found in UNPIVOT", sc.value)))?;
        vals.push(b);
    }
    if !spec.include_nulls && vals.iter().all(|b| b.value.is_null()) {
        return Ok(None);
    }
    let qual_arc: Option<std::sync::Arc<str>> = alias.map(std::sync::Arc::from);
    let mut new_cols = base_cols.to_vec();
    for (dst_ident, src_binding) in spec.value_cols.iter().zip(vals) {
        new_cols.push(RowBinding {
            qualifier: qual_arc.clone(),
            name: std::sync::Arc::from(dst_ident.value.as_str()),
            ty: src_binding.ty.clone(),
            value: src_binding.value.clone(),
        });
    }
    new_cols.push(RowBinding {
        qualifier: qual_arc,
        name: std::sync::Arc::from(spec.name_col.value.as_str()),
        ty: label_ty.clone(),
        value: label_val.clone(),
    });
    Ok(Some(EvalRow::new(new_cols)))
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::wildcard_enum_match_arm,
    reason = "TABLESAMPLE computes row sample count from numeric percentage/count"
)]
pub(super) fn apply_tablesample(
    rows: Vec<EvalRow>,
    amount_expr: &Expr,
    is_percent: bool,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    let val = eval_expr(amount_expr, &EvalRow::default(), ctx)?;
    if val.is_null() {
        return Err(BqError::semantic("TABLESAMPLE size cannot be NULL"));
    }
    let amt = match val {
        BqValue::Int64(n) => n as f64,
        BqValue::Float64(f) => f,
        BqValue::Numeric(n) => n.to_f64(),
        BqValue::BigNumeric(bn) => bn.to_f64(),
        _ => return Err(BqError::query("TABLESAMPLE size must be numeric")),
    };
    if is_percent {
        if !(0.0..=100.0).contains(&amt) {
            return Err(BqError::semantic(
                "TABLESAMPLE PERCENT must be between 0 and 100",
            ));
        }
        if amt <= 0.0 {
            return Ok(Vec::new());
        }
        if amt >= 100.0 {
            return Ok(rows);
        }
        let total = rows.len();
        let target = ((total as f64) * (amt / 100.0)).round() as usize;
        Ok(rows.into_iter().take(target.min(total)).collect())
    } else {
        if amt < 0.0 {
            return Err(BqError::semantic("TABLESAMPLE ROWS cannot be negative"));
        }
        let total = rows.len();
        let cap = amt.trunc() as usize;
        Ok(rows.into_iter().take(cap.min(total)).collect())
    }
}
