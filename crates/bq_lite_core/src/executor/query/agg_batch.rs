use std::collections::{BTreeMap, BTreeSet};

use crate::ast::{Expr, FunctionCall, OrderByExpr, Select, SelectItem, UnaryOp, WhenBranch};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowRef};
use crate::executor::evaluator::values_equal;
use crate::types::BqValue;

use super::agg::GroupedKeys;
use super::agg_builtins::is_aggregate_name;
use super::agg_eval::eval_grouped_expr;
use super::agg_stream_eval::StreamAggState;
use super::agg_stream_plan::{classify_stream_agg, StreamAggKind};
use super::exec_util::RowSlice;

pub(super) struct BatchAggPlan<'a> {
    having_specs: Vec<(&'a FunctionCall, StreamAggKind<'a>)>,
    post_having_specs: Vec<(&'a FunctionCall, StreamAggKind<'a>)>,
}

impl BatchAggPlan<'_> {
    pub(super) const fn empty() -> Self {
        Self {
            having_specs: Vec::new(),
            post_having_specs: Vec::new(),
        }
    }
}

pub(super) fn plan_batch_aggs<'a>(
    select: &'a Select,
    order_by: &'a [OrderByExpr],
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<BatchAggPlan<'a>> {
    let mut having_specs = Vec::new();
    if let Some(ref having) = select.having {
        collect_expr_aggs(having, schema_row, ctx, &mut having_specs)?;
    }
    let mut post_having_specs = Vec::new();
    for item in &select.projection {
        match item {
            SelectItem::Expr { expr, .. } => {
                collect_expr_aggs(expr, schema_row, ctx, &mut post_having_specs)?;
            }
            SelectItem::Wildcard { replace, .. } => {
                for r in replace {
                    collect_expr_aggs(&r.expr, schema_row, ctx, &mut post_having_specs)?;
                }
            }
        }
    }
    for ob in order_by {
        collect_expr_aggs(&ob.expr, schema_row, ctx, &mut post_having_specs)?;
    }
    Ok(BatchAggPlan {
        having_specs,
        post_having_specs,
    })
}

pub(super) fn eval_having_batch_aggs<'a>(
    plan: &BatchAggPlan<'a>,
    bucket: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<(&'a FunctionCall, BqValue)>> {
    eval_agg_specs(&plan.having_specs, bucket, ctx)
}

pub(super) fn eval_post_having_batch_aggs<'a>(
    plan: &BatchAggPlan<'a>,
    bucket: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<(&'a FunctionCall, BqValue)>> {
    eval_agg_specs(&plan.post_having_specs, bucket, ctx)
}

fn eval_agg_specs<'a>(
    specs: &[(&'a FunctionCall, StreamAggKind<'a>)],
    bucket: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<(&'a FunctionCall, BqValue)>> {
    if specs.len() < 2 {
        return Ok(Vec::new());
    }
    let mut states: Vec<StreamAggState> = specs
        .iter()
        .map(|(_, kind)| StreamAggState::new(kind))
        .collect();
    for row in bucket.iter() {
        let rref = RowRef::Single(row);
        for ((_, kind), state) in specs.iter().zip(states.iter_mut()) {
            state.update_row(kind, rref, ctx)?;
        }
    }
    let mut out = Vec::with_capacity(specs.len());
    for ((fc, kind), state) in specs.iter().zip(states) {
        out.push((*fc, state.finalize(kind)?));
    }
    Ok(out)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only expression nodes that may contain aggregate calls need traversal"
)]
fn collect_expr_aggs<'a>(
    expr: &'a Expr,
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
    specs: &mut Vec<(&'a FunctionCall, StreamAggKind<'a>)>,
) -> BqResult<()> {
    match expr {
        Expr::Function(fc) if fc.over.is_none() => {
            if let [single] = fc.name.parts.as_slice() {
                let upper = single.value.to_ascii_uppercase();
                if is_aggregate_name(&upper) {
                    let fc_ref: &FunctionCall = fc.as_ref();
                    if !specs.iter().any(|(ex, _)| std::ptr::eq(*ex, fc_ref)) {
                        if let Some(kind) = classify_stream_agg(
                            fc_ref,
                            &upper,
                            &schema_row.schema,
                            schema_row,
                            ctx,
                        )? {
                            specs.push((fc_ref, kind));
                        }
                    }
                    return Ok(());
                }
                if matches!(upper.as_str(), "IF" | "COALESCE" | "IFNULL") {
                    if let Some(first) = fc.args.first() {
                        collect_expr_aggs(&first.expr, schema_row, ctx, specs)?;
                    }
                    return Ok(());
                }
            }
            for a in &fc.args {
                collect_expr_aggs(&a.expr, schema_row, ctx, specs)?;
            }
        }
        Expr::Binary { left, op, right } => {
            collect_expr_aggs(left, schema_row, ctx, specs)?;
            if !matches!(op, crate::ast::BinaryOp::And | crate::ast::BinaryOp::Or) {
                collect_expr_aggs(right, schema_row, ctx, specs)?;
            }
        }
        Expr::Unary { expr: inner, .. }
        | Expr::Grouped(inner)
        | Expr::Cast { expr: inner, .. }
        | Expr::Is { expr: inner, .. }
        | Expr::FieldAccess { expr: inner, .. }
        | Expr::Extract { expr: inner, .. } => {
            collect_expr_aggs(inner, schema_row, ctx, specs)?;
        }
        Expr::Subscript {
            expr: inner, index, ..
        } => {
            collect_expr_aggs(inner, schema_row, ctx, specs)?;
            collect_expr_aggs(index, schema_row, ctx, specs)?;
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            collect_expr_aggs(e, schema_row, ctx, specs)?;
            collect_expr_aggs(low, schema_row, ctx, specs)?;
            collect_expr_aggs(high, schema_row, ctx, specs)?;
        }
        Expr::Case { operand, whens, .. } => {
            if let Some(op) = operand {
                collect_expr_aggs(op, schema_row, ctx, specs)?;
            } else if let Some(first_w) = whens.first() {
                collect_expr_aggs(&first_w.condition, schema_row, ctx, specs)?;
            }
        }
        Expr::StructLiteral { fields, .. } => {
            for f in fields {
                collect_expr_aggs(&f.expr, schema_row, ctx, specs)?;
            }
        }
        Expr::ArrayLiteral { elements, .. } => {
            for el in elements {
                collect_expr_aggs(el, schema_row, ctx, specs)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn eval_unary_val(op: UnaryOp, val: BqValue) -> BqResult<BqValue> {
    if val.is_null() {
        return Ok(BqValue::Null);
    }
    match (op, val) {
        (UnaryOp::Not, BqValue::Bool(b)) => Ok(BqValue::Bool(!b)),
        (UnaryOp::Minus, BqValue::Int64(n)) => Ok(BqValue::Int64(-n)),
        (UnaryOp::Minus, BqValue::Float64(f)) => Ok(BqValue::Float64(-f)),
        (UnaryOp::Plus, v) => Ok(v),
        _ => Err(BqError::query(
            "Unsupported unary operator in grouped expression",
        )),
    }
}

pub(super) fn eval_grouped_case(
    operand: Option<&Expr>,
    whens: &[WhenBranch],
    else_result: Option<&Expr>,
    bucket: RowSlice<'_>,
    keys: &GroupedKeys<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let op_val = operand
        .map(|e| eval_grouped_expr(e, bucket, keys, ctx))
        .transpose()?;
    let empty_row = EvalRow::default();
    let sample = bucket.first().unwrap_or(&empty_row);
    let mut result_exprs: Vec<&Expr> = whens.iter().map(|w| &w.result).collect();
    if let Some(e) = else_result {
        result_exprs.push(e);
    }
    for w in whens {
        let cond = eval_grouped_expr(&w.condition, bucket, keys, ctx)?;
        let matched = match &op_val {
            Some(ov) => !ov.is_null() && !cond.is_null() && values_equal(ov, &cond)?,
            None => matches!(cond, BqValue::Bool(true)),
        };
        if matched {
            let val = eval_grouped_expr(&w.result, bucket, keys, ctx)?;
            return crate::executor::evaluator::coerce_to_expr_supertype(
                val,
                &result_exprs,
                sample,
                ctx,
            );
        }
    }
    let val = else_result.map_or(Ok(BqValue::Null), |e| {
        eval_grouped_expr(e, bucket, keys, ctx)
    })?;
    crate::executor::evaluator::coerce_to_expr_supertype(val, &result_exprs, sample, ctx)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Leaf expressions cannot reference ambiguous aliases or nested aggregate aliases"
)]
pub(super) fn validate_having_alias_rules(
    expr: &Expr,
    alias_map: &BTreeMap<String, Expr>,
    ambiguous: &BTreeSet<String>,
    inside_agg: bool,
) -> BqResult<()> {
    match expr {
        Expr::Ident(id) => {
            let lower = id.value.to_ascii_lowercase();
            if ambiguous.contains(&lower) {
                return Err(BqError::query(format!(
                    "Column name {} is ambiguous",
                    id.value
                )));
            }
            if inside_agg
                && alias_map
                    .get(&lower)
                    .is_some_and(super::agg::expr_has_aggregate)
            {
                return Err(BqError::query(
                    "Aggregations of aggregations are not allowed",
                ));
            }
            Ok(())
        }
        Expr::Function(call) => {
            let name = call.name.normalized_parts().join(".");
            let is_agg = call.over.is_none() && is_aggregate_name(&name);
            for arg in &call.args {
                validate_having_alias_rules(&arg.expr, alias_map, ambiguous, inside_agg || is_agg)?;
            }
            Ok(())
        }
        Expr::Binary { left, right, .. } => {
            validate_having_alias_rules(left, alias_map, ambiguous, inside_agg)?;
            validate_having_alias_rules(right, alias_map, ambiguous, inside_agg)
        }
        Expr::Unary { expr: e, .. }
        | Expr::Grouped(e)
        | Expr::Cast { expr: e, .. }
        | Expr::Is { expr: e, .. }
        | Expr::FieldAccess { expr: e, .. }
        | Expr::Extract { expr: e, .. } => {
            validate_having_alias_rules(e, alias_map, ambiguous, inside_agg)
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            validate_having_alias_rules(e, alias_map, ambiguous, inside_agg)?;
            validate_having_alias_rules(low, alias_map, ambiguous, inside_agg)?;
            validate_having_alias_rules(high, alias_map, ambiguous, inside_agg)
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            if let Some(op) = operand {
                validate_having_alias_rules(op, alias_map, ambiguous, inside_agg)?;
            }
            for w in whens {
                validate_having_alias_rules(&w.condition, alias_map, ambiguous, inside_agg)?;
                validate_having_alias_rules(&w.result, alias_map, ambiguous, inside_agg)?;
            }
            if let Some(el) = else_result {
                validate_having_alias_rules(el, alias_map, ambiguous, inside_agg)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
