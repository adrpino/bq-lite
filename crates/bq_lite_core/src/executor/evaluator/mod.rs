mod bitwise;
mod call_args;
mod calls;
mod case_coerce;
mod cast_fmt;
mod cast_temporal;
mod error_site;
mod exists_decorr;
mod exists_scope;
mod in_list_cache;
mod lambda;
mod literal_types;
mod literals;
mod number_format;
mod ops;
mod scalar_decorr;
mod scalar_decorr_index;
mod subquery;
mod subquery_cache;

use crate::ast::{Expr, Ident, UnaryOp};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowRef};
use crate::executor::query::infer_expr_type_public;
use crate::types::coercion::cast_value;
use crate::types::{BqType, BqValue};

use calls::{eval_array_literal, eval_function_expr, eval_struct_literal};
pub(super) use calls::{is_date_part_arg_pos, lookup_udf_return_type, validate_json_extract_path};
use case_coerce::eval_case_expr;
pub(in crate::executor) use case_coerce::{coerce_to_expr_supertype, coerce_to_expr_supertype_ref};
pub(in crate::executor) use error_site::locate_error;
pub(super) use lambda::infer_expr_col_name;
pub(super) use ops::{
    combine_logical, compare_values, eval_binary, eval_is_test, eval_unary, to_opt_bool,
    values_distinct_eq, values_equal,
};
pub(in crate::executor) use ops::{no_operator_signature, reject_arrays};
pub(in crate::executor) use subquery::eval_like_quantified_values;
use subquery::{
    eval_extract, eval_in_expr, eval_like_quantified_expr, eval_subscript, eval_with_expr,
};
pub(in crate::executor) use subquery_cache::SubqueryCache;
use subquery_cache::{
    eval_array_subquery_cached, eval_exists_subquery, eval_scalar_subquery_cached,
};

pub(super) fn eval_subscript_values(
    base: BqValue,
    kind: crate::ast::ArrayAccessKind,
    idx_val: BqValue,
) -> BqResult<BqValue> {
    subquery::eval_subscript_values(base, kind, idx_val)
}

pub(super) fn eval_extract_value(
    part: &str,
    val: BqValue,
    tz_val: Option<&BqValue>,
) -> BqResult<BqValue> {
    subquery::eval_extract_value(part, val, tz_val)
}

pub(super) fn eval_in_values(
    lhs: &BqValue,
    negated: bool,
    candidates: &[BqValue],
) -> BqResult<BqValue> {
    subquery::eval_in_values(lhs, negated, candidates)
}

pub(super) fn like_match_values(text: &str, pattern: &str) -> bool {
    literals::eval_like(text, pattern)
}

pub(in crate::executor) use call_args::{
    arrange_args, eval_call_args, eval_static_call, normalization_mode,
};
pub(in crate::executor) use literal_types::{
    adapt_literal_operands, adapt_literal_types, adapt_literal_values, cast_float_literal,
    is_float_literal_expr,
};
pub(in crate::executor) use literals::apply_type_params;

pub(super) fn eval_expr(expr: &Expr, row: &EvalRow, ctx: &ExecContext<'_>) -> BqResult<BqValue> {
    eval_expr_ref(expr, RowRef::Single(row), ctx)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`eval_expr_node` covers every variant"
)]
pub(super) fn eval_expr_ref(
    expr: &Expr,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    // Runs for every expression of every row: the most common ones skip the big dispatch below,
    // and the result is not moved to add the position of an error.
    let mut result = match expr {
        Expr::Literal(lit) => literals::eval_literal(lit),
        Expr::Ident(id) => resolve_single_ident(&id.value, row, ctx),
        Expr::CompoundIdent(parts) => resolve_compound_ident(parts, row, ctx),
        Expr::Binary { left, op, right } => eval_binary_expr(*op, left, right, row, ctx),
        _ => eval_expr_node(expr, row, ctx),
    };
    if let Err(error) = &mut result {
        error_site::mark_error(expr, error);
    }
    result
}

#[expect(
    clippy::too_many_lines,
    reason = "Single dispatch table over all Expr AST variants"
)]
fn eval_expr_node(expr: &Expr, row: RowRef<'_>, ctx: &ExecContext<'_>) -> BqResult<BqValue> {
    match expr {
        Expr::Literal(lit) => literals::eval_literal(lit),
        Expr::Ident(id) => resolve_single_ident(&id.value, row, ctx),
        Expr::CompoundIdent(parts) => resolve_compound_ident(parts, row, ctx),
        Expr::Parameter(_) | Expr::PositionalParam(_) | Expr::SystemVar(_) => {
            eval_param_or_sysvar(expr, ctx)
        }
        Expr::Grouped(inner) => eval_expr_ref(inner, row, ctx),
        Expr::Unary { op, expr } => eval_unary_expr(*op, expr, row, ctx),
        Expr::Binary { left, op, right } => eval_binary_expr(*op, left, right, row, ctx),
        Expr::Is { expr, test } => Ok(eval_is_test(&eval_expr_ref(expr, row, ctx)?, *test)),
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => eval_between(expr, *negated, low, high, row, ctx),
        Expr::Like {
            expr,
            negated,
            pattern,
        } => eval_like_expr(expr, *negated, pattern, row, ctx),
        Expr::LikeQuantified {
            expr,
            negated,
            quantifier,
            target,
        } => eval_like_quantified_expr(expr, *negated, *quantifier, target, row, ctx),
        Expr::In {
            expr,
            negated,
            target,
        } => eval_in_expr(expr, *negated, target, row, ctx),
        Expr::Cast {
            expr,
            ty,
            safe,
            format,
            time_zone,
        } => eval_cast_expr(
            (expr, ty, *safe, format.as_deref(), time_zone.as_deref()),
            row,
            ctx,
        ),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => eval_case_expr(operand.as_deref(), whens, else_result.as_deref(), row, ctx),
        Expr::Function(call) => eval_function_expr(call, row, ctx),
        Expr::ArrayLiteral {
            elem_type,
            elements,
        } => eval_array_literal(elem_type.as_ref(), elements, row, ctx),
        Expr::StructLiteral {
            explicit_type,
            fields,
        } => eval_struct_literal(explicit_type.as_ref(), fields, row, ctx),
        Expr::Subscript { expr, kind, index } => eval_subscript(expr, *kind, index, row, ctx),
        Expr::FieldAccess { expr, field } => {
            access_struct_field(&eval_expr_ref(expr, row, ctx)?, &field.value)
        }
        Expr::Extract {
            part,
            expr,
            time_zone,
        } => eval_extract(&part.value, expr, time_zone.as_deref(), row, ctx),
        Expr::Exists(q) => eval_exists_subquery(q, row, ctx),
        Expr::Subquery(q) => eval_scalar_subquery_cached(q, row, ctx),
        Expr::ArraySubquery(q) => eval_array_subquery_cached(q, row, ctx),
        Expr::Interval {
            value,
            unit,
            end_unit,
        } => eval_interval_expr(
            value,
            &unit.value,
            end_unit.as_ref().map(|e| e.value.as_str()),
            row,
            ctx,
        ),
        Expr::RangeLiteral {
            elem_type,
            start,
            end,
        } => literals::eval_range_literal(elem_type, start, end, row.as_eval_row().as_ref(), ctx),
        Expr::WithExpr { bindings, body } => {
            eval_with_expr(bindings, body, row.as_eval_row().as_ref(), ctx)
        }
        Expr::Star | Expr::QualifiedStar(_) | Expr::ExprStar(_) => {
            Err(BqError::query("Unexpected '*' in expression"))
        }
        Expr::Lambda { .. } => Err(BqError::query(
            "Lambda expression is only valid inside ARRAY_TRANSFORM / ARRAY_FILTER",
        )),
    }
}

/// Kept out of `eval_binary_expr`, which runs for every row.
#[cold]
fn check_null_factor(
    op: crate::ast::BinaryOp,
    factor: &Expr,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    let ty = infer_expr_type_public(factor, row.as_eval_row().as_ref(), ctx);
    ops::check_interval_factor(op, &ty)
}

fn eval_binary_expr(
    op: crate::ast::BinaryOp,
    left: &Expr,
    right: &Expr,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    if matches!(op, crate::ast::BinaryOp::And | crate::ast::BinaryOp::Or) {
        let l = eval_expr_ref(left, row, ctx)?;
        let lb = to_opt_bool(&l)?;
        if (op == crate::ast::BinaryOp::And && lb == Some(false))
            || (op == crate::ast::BinaryOp::Or && lb == Some(true))
        {
            return Ok(BqValue::Bool(lb.unwrap_or(false)));
        }
        let r = eval_expr_ref(right, row, ctx)?;
        let rb = to_opt_bool(&r)?;
        return Ok(combine_logical(op, lb, rb));
    }
    let mut l = eval_expr_ref(left, row, ctx)?;
    let mut r = eval_expr_ref(right, row, ctx)?;
    if matches!(
        op,
        crate::ast::BinaryOp::Eq
            | crate::ast::BinaryOp::Neq
            | crate::ast::BinaryOp::Lt
            | crate::ast::BinaryOp::Lte
            | crate::ast::BinaryOp::Gt
            | crate::ast::BinaryOp::Gte
            | crate::ast::BinaryOp::Sub
    ) {
        let is_lit_str = |e: &Expr| matches!(e, Expr::Literal(crate::ast::Literal::String(_)));
        let is_temporal = |v: &BqValue| {
            matches!(
                v,
                BqValue::Date(_) | BqValue::Datetime(_) | BqValue::Time(_) | BqValue::Timestamp(_)
            )
        };
        if is_lit_str(right) && is_temporal(&l) {
            r = cast_value(r, &l.infer_type()?)?;
        } else if is_lit_str(left) && is_temporal(&r) {
            l = cast_value(l, &r.infer_type()?)?;
        }
    }
    let (l, r) = adapt_literal_operands(left, right, l, r)?;
    if matches!(l, BqValue::Interval(_)) && r.is_null() {
        check_null_factor(op, right, row, ctx)?;
    }
    eval_binary(op, l, r)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only parameter and system var Expr variants reach eval_param_or_sysvar"
)]
fn eval_param_or_sysvar(expr: &Expr, ctx: &ExecContext<'_>) -> BqResult<BqValue> {
    match expr {
        Expr::Parameter(name) => ctx
            .resolve_param(name)
            .cloned()
            .ok_or_else(|| BqError::query(format!("Query parameter @{name} not provided"))),
        Expr::PositionalParam(idx) => ctx
            .positional_params
            .get(idx.saturating_sub(1))
            .cloned()
            .ok_or_else(|| BqError::query(format!("Positional parameter ?{idx} not provided"))),
        Expr::SystemVar(name) => {
            let lower = name.to_ascii_lowercase();
            ctx.sys_vars.get(&lower).map_or_else(
                || {
                    if lower == "time_zone" {
                        Ok(BqValue::String(ctx.governance.default_time_zone.clone()))
                    } else if lower == "project_id" {
                        Ok(BqValue::String(ctx.catalog.default_project().to_owned()))
                    } else if lower == "dataset_id" {
                        Ok(ctx
                            .catalog
                            .default_dataset()
                            .map_or(BqValue::Null, |ds| BqValue::String(ds.to_owned())))
                    } else if lower.starts_with("error.") {
                        Ok(BqValue::Null)
                    } else {
                        Err(BqError::query(format!("Unknown system variable @@{name}")))
                    }
                },
                |v| Ok(v.clone()),
            )
        }
        _ => Err(BqError::internal("unexpected expr in eval_param_or_sysvar")),
    }
}

fn eval_interval_expr(
    value: &Expr,
    unit: &str,
    end_unit: Option<&str>,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let is_str_literal = matches!(value, Expr::Literal(crate::ast::Literal::String(_)))
        || matches!(value, Expr::Ident(id) if ctx.catalog.get_constant(&id.value).is_some());
    let val = eval_expr_ref(value, row, ctx)?;
    if val.is_null() {
        return Ok(BqValue::Null);
    }
    if let BqValue::String(s) = val {
        if !is_str_literal {
            return Err(BqError::query(
                "Invalid interval literal. Expected INTERVAL keyword to be followed by string literal or integer expression",
            ));
        }
        let iv = crate::executor::scalar::parse_compound_interval(&s, unit, end_unit)?;
        return Ok(BqValue::Interval(iv));
    }
    if end_unit.is_some() {
        return Err(BqError::query(
            "The INTERVAL keyword followed by an integer expression can only specify a single datetime part",
        ));
    }
    let BqValue::Int64(n) = val else {
        return Err(BqError::query("INTERVAL quantity must be INT64 or STRING"));
    };
    let iv = crate::executor::scalar::single_unit_interval(n, &unit.to_ascii_uppercase())?;
    Ok(BqValue::Interval(iv))
}

fn eval_unary_expr(
    op: UnaryOp,
    expr: &Expr,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let val = eval_expr_ref(expr, row, ctx)?;
    eval_unary(op, val)
}

fn resolve_single_ident(name: &str, row: RowRef<'_>, ctx: &ExecContext<'_>) -> BqResult<BqValue> {
    if let Some(val) = resolve_ident_or_range_var(name, row)? {
        return Ok(val);
    }
    if let Some(var_val) = ctx.vars.get(&name.to_ascii_lowercase()) {
        return Ok(var_val.clone());
    }
    if let Some(const_val) = ctx.catalog.get_constant(name) {
        return Ok(const_val.clone());
    }
    for outer in ctx.outer_rows.iter().rev() {
        match resolve_ident_or_range_var(name, RowRef::Single(outer.row)) {
            Ok(Some(val)) => {
                outer.mark_touched();
                return Ok(val);
            }
            Err(err) => {
                outer.mark_touched();
                return Err(err);
            }
            Ok(None) => {}
        }
    }
    match name.to_ascii_uppercase().as_str() {
        "CURRENT_DATE" => {
            return Ok(BqValue::Date(
                ctx.governance.default_tz.utc_to_local(ctx.now).date(),
            ))
        }
        "CURRENT_DATETIME" => {
            return Ok(BqValue::Datetime(
                ctx.governance.default_tz.utc_to_local(ctx.now),
            ))
        }
        "CURRENT_TIME" => {
            return Ok(BqValue::Time(
                ctx.governance.default_tz.utc_to_local(ctx.now).time(),
            ))
        }
        "CURRENT_TIMESTAMP" => return Ok(BqValue::Timestamp(ctx.now)),
        _ => {}
    }
    Err(BqError::query(format!("Unrecognized name: {name}")))
}

fn resolve_ident_or_range_var(name: &str, row: RowRef<'_>) -> BqResult<Option<BqValue>> {
    match row.resolve_ident(name) {
        Ok(Some(binding)) => {
            // A same-named column on its own table (`SELECT a FROM a`) or UNNEST range variable
            // (`UNNEST(...) AS x`) resolves directly; otherwise an active table range variable
            // with this name takes precedence over columns from other scans in the FROM clause.
            let owns_col = binding.is_range_var
                || binding
                    .qualifier
                    .is_some_and(|q| q.eq_ignore_ascii_case(name));
            if !owns_col {
                if let Some(struct_val) = row.resolve_range_var_struct(name) {
                    return Ok(Some(struct_val));
                }
            }
            Ok(Some(binding.value.clone()))
        }
        Ok(None) => Ok(row.resolve_range_var_struct(name)),
        Err(err) => {
            if let Some(struct_val) = row.resolve_range_var_struct(name) {
                return Ok(Some(struct_val));
            }
            Err(err)
        }
    }
}

fn resolve_compound_ident(
    parts: &[Ident],
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let [first, rest @ ..] = parts else {
        return Err(BqError::query("Empty compound identifier"));
    };
    if let Some(second) = rest.first() {
        let tail = rest.get(1..).unwrap_or(&[]);
        if let Some(val) = resolve_qualified_from_row(first, second, tail, row)? {
            return Ok(val);
        }
        for outer in ctx.outer_rows.iter().rev() {
            match resolve_qualified_from_row(first, second, tail, RowRef::Single(outer.row)) {
                Ok(Some(val)) => {
                    outer.mark_touched();
                    return Ok(val);
                }
                Err(err) => {
                    outer.mark_touched();
                    return Err(err);
                }
                Ok(None) => {}
            }
        }
    }
    let mut current = resolve_single_ident(&first.value, row, ctx)?;
    for field in rest {
        current = access_struct_field(&current, &field.value)?;
    }
    Ok(current)
}

fn resolve_qualified_from_row(
    first: &Ident,
    second: &Ident,
    tail: &[Ident],
    row: RowRef<'_>,
) -> BqResult<Option<BqValue>> {
    let Some(binding) = row.resolve_qualified(&first.value, &second.value) else {
        return Ok(None);
    };
    let mut current = binding.value.clone();
    for field in tail {
        current = access_struct_field(&current, &field.value)?;
    }
    Ok(Some(current))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only Struct and Json support field access"
)]
pub(super) fn access_struct_field(base: &BqValue, field: &str) -> BqResult<BqValue> {
    match base {
        BqValue::Null => Ok(BqValue::Null),
        BqValue::Struct(fields) => fields
            .iter()
            .find(|f| {
                f.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(field))
            })
            .map(|f| f.value.clone())
            .ok_or_else(|| BqError::query(format!("Field name {field} does not exist in STRUCT"))),
        BqValue::Json(j) => Ok(j.get(field).map_or(BqValue::Null, |v| {
            BqValue::Json(std::sync::Arc::new(v.clone()))
        })),
        other => Err(BqError::query(format!(
            "Cannot access field {field} on a value with type {}",
            other.infer_type()?
        ))),
    }
}

fn eval_between(
    expr: &Expr,
    negated: bool,
    low: &Expr,
    high: &Expr,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let mut v = eval_expr_ref(expr, row, ctx)?;
    let mut l = eval_expr_ref(low, row, ctx)?;
    let mut h = eval_expr_ref(high, row, ctx)?;
    let is_lit_str = |e: &Expr| matches!(e, Expr::Literal(crate::ast::Literal::String(_)));
    let temporal_ty = [&v, &l, &h].iter().find_map(|val| {
        #[expect(
            clippy::wildcard_enum_match_arm,
            reason = "Only temporal scalar variants trigger string-literal coercion in BETWEEN"
        )]
        match val {
            BqValue::Date(_) => Some(BqType::Date),
            BqValue::Datetime(_) => Some(BqType::Datetime),
            BqValue::Time(_) => Some(BqType::Time),
            BqValue::Timestamp(_) => Some(BqType::Timestamp),
            _ => None,
        }
    });
    if let Some(ref tty) = temporal_ty {
        if is_lit_str(expr) && !v.is_null() {
            v = cast_value(v, tty)?;
        }
        if is_lit_str(low) && !l.is_null() {
            l = cast_value(l, tty)?;
        }
        if is_lit_str(high) && !h.is_null() {
            h = cast_value(h, tty)?;
        }
    }
    reject_arrays("BETWEEN", &v)?;
    let ge_low = eval_binary(crate::ast::BinaryOp::Gte, v.clone(), l)?;
    let le_high = eval_binary(crate::ast::BinaryOp::Lte, v, h)?;
    let in_range = eval_binary(crate::ast::BinaryOp::And, ge_low, le_high)?;
    if negated {
        eval_unary(UnaryOp::Not, in_range)
    } else {
        Ok(in_range)
    }
}

fn eval_like_expr(
    expr: &Expr,
    negated: bool,
    pattern: &Expr,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    if let Some(res) = literals::try_eval_like_borrowed(expr, negated, pattern, row) {
        return res;
    }
    let val = eval_expr_ref(expr, row, ctx)?;
    let pat = eval_expr_ref(pattern, row, ctx)?;
    if val.is_null() || pat.is_null() {
        return Ok(BqValue::Null);
    }
    let (BqValue::String(s), BqValue::String(p)) = (val, pat) else {
        return Err(BqError::query("LIKE requires STRING operands"));
    };
    let matched = literals::eval_like(&s, &p);
    Ok(BqValue::Bool(if negated { !matched } else { matched }))
}

/// Only JSON itself and a literal NULL can be cast to JSON.
fn reject_cast_to_json(
    expr: &Expr,
    val: &BqValue,
    target: &crate::ast::DataTypeAst,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    if !matches!(target, crate::ast::DataTypeAst::Json) || matches!(val, BqValue::Json(_)) {
        return Ok(());
    }
    let source = if val.is_null() {
        infer_expr_type_public(expr, row.as_eval_row().as_ref(), ctx)
    } else {
        val.infer_type()?
    };
    if matches!(source, BqType::Json | BqType::UntypedNull) {
        return Ok(());
    }
    Err(BqError::query(format!(
        "Invalid cast from {source} to JSON"
    )))
}

fn eval_cast_expr(
    cast: (
        &Expr,
        &crate::ast::DataTypeAst,
        bool,
        Option<&Expr>,
        Option<&Expr>,
    ),
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let (expr, ty, safe, format, time_zone) = cast;
    let val = eval_expr_ref(expr, row, ctx)?;
    let fmt_val = format.map(|f| eval_expr_ref(f, row, ctx)).transpose()?;
    let tz_val = time_zone.map(|z| eval_expr_ref(z, row, ctx)).transpose()?;
    reject_cast_to_json(expr, &val, ty, row, ctx)?;
    match cast_fmt::eval_cast_with_format(val, ty, fmt_val, tz_val) {
        Ok(v) => Ok(v),
        Err(err) if safe && err.is_safe_suppressible() => Ok(BqValue::Null),
        Err(err) => Err(err),
    }
}
