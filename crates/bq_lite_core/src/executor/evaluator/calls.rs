use crate::ast::{Expr, FunctionCall, StructFieldExpr};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowRef};
use crate::executor::query::infer_expr_type_public;
use crate::executor::scalar::{
    eval_format_typed, eval_json_value_borrowed, eval_scalar_builtin, is_scalar_registered,
};
use crate::types::coercion::{coerce_value, common_supertype};
use crate::types::{BqStructFieldValue, BqType, BqValue};

use super::lambda::infer_expr_col_name;
use super::{coerce_to_expr_supertype_ref, eval_expr, eval_node, is_float_literal_expr};

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only literal, parameter, and constant scalar expressions are valid JSON path constants"
)]
fn is_constant_json_path_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::PositionalParam(_) => true,
        Expr::Grouped(inner) | Expr::Cast { expr: inner, .. } => is_constant_json_path_expr(inner),
        Expr::Binary { left, right, .. } => {
            is_constant_json_path_expr(left) && is_constant_json_path_expr(right)
        }
        Expr::Function(fc) => fc.args.iter().all(|a| is_constant_json_path_expr(&a.expr)),
        _ => false,
    }
}

pub(in crate::executor) fn validate_json_extract_path(
    upper: &str,
    call: &FunctionCall,
) -> BqResult<()> {
    if matches!(
        upper,
        "JSON_EXTRACT" | "JSON_EXTRACT_SCALAR" | "JSON_EXTRACT_ARRAY" | "JSON_EXTRACT_STRING_ARRAY"
    ) {
        if let Some(path_arg) = call.args.get(1) {
            if !is_constant_json_path_expr(&path_arg.expr) {
                return Err(BqError::query(format!(
                    "Argument 2 to {upper} must be a literal or query parameter"
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn eval_function_expr(
    call: &FunctionCall,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    if call.over.is_some() {
        return Err(BqError::query(
            "Window function cannot be evaluated outside SELECT/QUALIFY window pass",
        ));
    }
    let mut stack_buf = [0_u8; 40];
    let (owned_fn_name, owned_upper);
    let (fn_name, upper): (&str, &str) = match call.name.parts.as_slice() {
        [single] if single.value.len() <= stack_buf.len() && single.value.is_ascii() => {
            let s = single.value.as_str();
            for (d, b) in stack_buf.iter_mut().zip(s.as_bytes()) {
                *d = b.to_ascii_uppercase();
            }
            (
                s,
                std::str::from_utf8(stack_buf.get(..s.len()).unwrap_or(&[])).unwrap_or(""),
            )
        }
        [single] => {
            owned_upper = single.value.to_ascii_uppercase();
            (single.value.as_str(), owned_upper.as_str())
        }
        _ => {
            owned_fn_name = call.name.normalized_parts().join(".");
            owned_upper = owned_fn_name.to_ascii_uppercase();
            (owned_fn_name.as_str(), owned_upper.as_str())
        }
    };
    if let Some(val) = super::eval_static_call(upper, call, row, ctx)? {
        return Ok(val);
    }
    validate_json_extract_path(upper, call)?;
    if matches!(
        upper,
        "ARRAY_TRANSFORM" | "ARRAY_FILTER" | "ARRAY_INCLUDES" | "ARRAY_FIND" | "ARRAY_OFFSET"
    ) && call
        .args
        .get(1)
        .is_some_and(|a| matches!(a.expr, Expr::Lambda { .. }))
    {
        return super::lambda::eval_array_lambda_call(upper, call, row.as_eval_row().as_ref(), ctx);
    }
    if matches!(upper, "IF" | "COALESCE" | "IFNULL" | "NULLIF" | "RANGE") {
        return eval_short_circuit_fn(upper, call, row, ctx);
    }
    if upper == "MAKE_INTERVAL" && call.args.iter().any(|a| a.name.is_some()) {
        return super::lambda::eval_make_interval_named(
            fn_name,
            call,
            row.as_eval_row().as_ref(),
            ctx,
        );
    }
    if let Some(res) = try_eval_json_value_borrowed(upper, call, row, ctx) {
        return apply_safe_prefix(res, call.safe_prefix);
    }
    let args = super::eval_call_args(upper, call, row, ctx)?;
    let res = if upper == "FORMAT" && args.iter().any(BqValue::is_null) {
        let types = super::call_args::format_arg_types(call, row, ctx);
        eval_format_typed(args, &types)
    } else if is_scalar_registered(upper) {
        eval_scalar_builtin(upper, args, ctx).and_then(|opt| {
            opt.ok_or_else(|| {
                BqError::unimplemented(format!("Function '{fn_name}' is not implemented"))
            })
        })
    } else {
        eval_user_scalar_udf(call, &args, ctx)
    };
    apply_safe_prefix(res, call.safe_prefix)
}

fn apply_safe_prefix(res: BqResult<BqValue>, safe_prefix: bool) -> BqResult<BqValue> {
    match res {
        Ok(val) => Ok(val),
        Err(err) if safe_prefix && err.is_safe_suppressible() => Ok(BqValue::Null),
        Err(err) => Err(err),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only direct Ident and 2-part CompoundIdent column refs can be borrowed zero-copy"
)]
fn try_eval_json_value_borrowed(
    upper: &str,
    call: &FunctionCall,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> Option<BqResult<BqValue>> {
    if !matches!(upper, "JSON_VALUE" | "JSON_EXTRACT_SCALAR")
        || !(call.args.len() == 1 || call.args.len() == 2)
    {
        return None;
    }
    let doc_ref = match &call.args.first()?.expr {
        Expr::Ident(id) => match row.resolve_ident(&id.value) {
            Ok(Some(b)) => b.value,
            Ok(None) => return None,
            Err(e) => return Some(Err(e)),
        },
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            let (Some(q), Some(c)) = (parts.first(), parts.get(1)) else {
                return None;
            };
            row.resolve_qualified(&q.value, &c.value)?.value
        }
        _ => return None,
    };
    let legacy = upper == "JSON_EXTRACT_SCALAR";
    let Some(path_arg) = call.args.get(1) else {
        return Some(eval_json_value_borrowed(doc_ref, "$", legacy));
    };
    if let Expr::Literal(crate::ast::Literal::String(path)) = &path_arg.expr {
        return Some(eval_json_value_borrowed(doc_ref, path, legacy));
    }
    let path_val = match eval_node(&path_arg.expr, row, ctx) {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    if doc_ref.is_null() || path_val.is_null() {
        return Some(Ok(BqValue::Null));
    }
    let BqValue::String(path) = path_val else {
        return Some(Err(BqError::query("JSONPath must be STRING")));
    };
    Some(eval_json_value_borrowed(doc_ref, &path, legacy))
}

fn eval_short_circuit_fn(
    upper: &str,
    call: &FunctionCall,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let res = match upper {
        "IF" => eval_if_short_circuit(call, row, ctx),
        "COALESCE" => eval_coalesce_short_circuit(call, row, ctx),
        "IFNULL" => eval_ifnull_short_circuit(call, row, ctx),
        "NULLIF" => eval_nullif_typed(call, row, ctx),
        _ => eval_range_call_typed(call, row, ctx),
    };
    match res {
        Ok(val) => Ok(val),
        Err(err) if call.safe_prefix && err.is_safe_suppressible() => Ok(BqValue::Null),
        Err(err) => Err(err),
    }
}

pub(in crate::executor) fn is_date_part_arg_pos(upper_fn: &str, idx: usize) -> bool {
    matches!(
        (upper_fn, idx),
        (
            "DATE_TRUNC" | "DATETIME_TRUNC" | "TIMESTAMP_TRUNC" | "TIME_TRUNC" | "LAST_DAY",
            1
        ) | (
            "DATE_DIFF" | "DATETIME_DIFF" | "TIMESTAMP_DIFF" | "TIME_DIFF",
            2
        )
    )
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only Ident and WEEK(dow) function calls represent date parts"
)]
pub(super) fn extract_date_part_arg(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Ident(id) => Some(id.value.clone()),
        Expr::Function(fc)
            if fc.name.normalized_parts().len() == 1
                && fc
                    .name
                    .normalized_parts()
                    .first()
                    .is_some_and(|n| n.eq_ignore_ascii_case("WEEK"))
                && fc.args.len() == 1 =>
        {
            if let Some(Expr::Ident(dow)) = fc.args.first().map(|a| &a.expr) {
                return Some(format!("WEEK({})", dow.value.to_ascii_uppercase()));
            }
            None
        }
        _ => None,
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only BOOL and NULL are valid IF conditions"
)]
fn eval_if_short_circuit(
    call: &FunctionCall,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let [cond_arg, t_arg, f_arg] = call.args.as_slice() else {
        return Err(BqError::query("IF expects 3 arguments"));
    };
    let cond = eval_node(&cond_arg.expr, row, ctx)?;
    let val = match cond {
        BqValue::Bool(true) => eval_node(&t_arg.expr, row, ctx)?,
        BqValue::Bool(false) | BqValue::Null => eval_node(&f_arg.expr, row, ctx)?,
        other => {
            return Err(BqError::query(format!(
                "IF condition must be BOOL, got {}",
                other.infer_type()?
            )))
        }
    };
    coerce_to_expr_supertype_ref(val, &[&t_arg.expr, &f_arg.expr], row, ctx)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only Date, Datetime, and Timestamp are valid RANGE element types"
)]
fn eval_range_call_typed(
    call: &FunctionCall,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let [s_arg, e_arg] = call.args.as_slice() else {
        return Err(BqError::query("RANGE expects 2 arguments"));
    };
    let start = eval_node(&s_arg.expr, row, ctx)?;
    let end = eval_node(&e_arg.expr, row, ctx)?;
    if start.is_null() && end.is_null() {
        let owned = row.as_eval_row();
        let t1 = infer_expr_type_public(&s_arg.expr, owned.as_ref(), ctx);
        let t2 = infer_expr_type_public(&e_arg.expr, owned.as_ref(), ctx);
        let inferred = if matches!(t1, BqType::UntypedNull) {
            t2
        } else {
            t1
        };
        let rt = match inferred {
            BqType::Date => crate::types::RangeElementType::Date,
            BqType::Datetime => crate::types::RangeElementType::Datetime,
            BqType::Timestamp => crate::types::RangeElementType::Timestamp,
            _ => {
                return Err(BqError::query(
                    "RANGE(NULL, NULL) requires explicit RANGE<T> literal",
                ))
            }
        };
        return Ok(BqValue::Range(Box::new(crate::types::BqRange::new(
            rt, None, None,
        )?)));
    }
    eval_scalar_builtin("RANGE", vec![start, end], ctx)?
        .ok_or_else(|| BqError::internal("RANGE scalar missing"))
}

fn eval_coalesce_short_circuit(
    call: &FunctionCall,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    for arg in &call.args {
        let val = eval_node(&arg.expr, row, ctx)?;
        if !val.is_null() {
            if call
                .args
                .iter()
                .all(|a| super::case_coerce::expr_matches_value_type(&val, &a.expr, row))
            {
                return Ok(val);
            }
            let branch_exprs: Vec<&Expr> = call.args.iter().map(|a| &a.expr).collect();
            return coerce_to_expr_supertype_ref(val, &branch_exprs, row, ctx);
        }
    }
    Ok(BqValue::Null)
}

fn eval_ifnull_short_circuit(
    call: &FunctionCall,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let [a_arg, b_arg] = call.args.as_slice() else {
        return Err(BqError::query("IFNULL expects 2 arguments"));
    };
    let a = eval_node(&a_arg.expr, row, ctx)?;
    let val = if a.is_null() {
        eval_node(&b_arg.expr, row, ctx)?
    } else {
        a
    };
    coerce_to_expr_supertype_ref(val, &[&a_arg.expr, &b_arg.expr], row, ctx)
}

fn eval_nullif_typed(
    call: &FunctionCall,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let [a_arg, b_arg] = call.args.as_slice() else {
        return Err(BqError::query("NULLIF expects 2 arguments"));
    };
    let a = eval_node(&a_arg.expr, row, ctx)?;
    let b = eval_node(&b_arg.expr, row, ctx)?;
    super::reject_arrays("NULLIF", &a)?;
    if matches!(a, BqValue::Interval(_)) {
        return Err(BqError::query("Unsupported type in function NULL_IF"));
    }
    let val = if a.is_null() || b.is_null() {
        a
    } else if super::values_equal(&a, &b)? {
        BqValue::Null
    } else {
        a
    };
    coerce_to_expr_supertype_ref(val, &[&a_arg.expr, &b_arg.expr], row, ctx)
}

/// Declared return type, or the type of the body with the declared parameter types. A parameter of
/// type `ANY TYPE` has the type of its argument.
pub(in crate::executor) fn lookup_udf_return_type(
    call: &FunctionCall,
    row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> Option<BqType> {
    let (routine_ref, routine) = resolve_routine_meta(&call.name, ctx)?;
    let crate::catalog::RoutineMeta::Function(cf) = routine.as_ref() else {
        return None;
    };
    let declared = cf.returns.as_ref().and_then(|rt| rt.to_bq_type().ok());
    let crate::ast::FunctionBody::Expr(body) = &cf.body else {
        return declared;
    };
    if declared.is_some() {
        return declared;
    }
    let _guard = ctx
        .enter_frame(crate::executor::context::FrameKey::udf(&routine_ref))
        .ok()?;
    let bindings = cf
        .params
        .iter()
        .enumerate()
        .map(|(idx, param)| {
            let declared = param.ty.to_bq_type().ok();
            let ty = declared
                .filter(|ty| *ty != BqType::UntypedNull)
                .or_else(|| {
                    call.args
                        .get(idx)
                        .map(|a| infer_expr_type_public(&a.expr, row, ctx))
                });
            crate::executor::context::RowBinding {
                qualifier: None,
                name: std::sync::Arc::from(param.name.value.as_str()),
                ty: ty.unwrap_or(BqType::UntypedNull),
                value: BqValue::Null,
            }
        })
        .collect();
    let ty = infer_expr_type_public(body, &EvalRow::new(bindings), ctx);
    // An untyped NULL is an INT64.
    Some(if matches!(ty, BqType::UntypedNull) {
        BqType::Int64
    } else {
        ty
    })
}

fn resolve_routine_meta(
    name: &crate::ast::ObjectName,
    ctx: &ExecContext<'_>,
) -> Option<(
    crate::catalog::TableRef,
    std::sync::Arc<crate::catalog::RoutineMeta>,
)> {
    let parts = name.normalized_parts();
    if let [single] = parts.as_slice() {
        let temp_ref =
            crate::catalog::TableRef::new(ctx.catalog.default_project(), "__temp", single);
        ctx.catalog
            .get_dataset(&temp_ref.project, &temp_ref.dataset)
            .ok()
            .and_then(|ds| ds.routines.get(&temp_ref.table).cloned())
            .map(|r| (temp_ref, r))
            .or_else(|| {
                ctx.catalog.resolve_table_name(name).ok().and_then(|tr| {
                    ctx.catalog
                        .get_dataset(&tr.project, &tr.dataset)
                        .ok()
                        .and_then(|ds| ds.routines.get(&tr.table).cloned())
                        .map(|r| (tr, r))
                })
            })
    } else {
        ctx.catalog.resolve_table_name(name).ok().and_then(|tr| {
            ctx.catalog
                .get_dataset(&tr.project, &tr.dataset)
                .ok()
                .and_then(|ds| ds.routines.get(&tr.table).cloned())
                .map(|r| (tr, r))
        })
    }
}

fn resolve_udf_args(
    fn_name: &str,
    cf: &crate::ast::CreateFunctionStmt,
    call: &FunctionCall,
    args: &[BqValue],
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<BqValue>> {
    let min_args = cf.params.iter().take_while(|p| p.default.is_none()).count();
    if args.len() < min_args || args.len() > cf.params.len() {
        return Err(BqError::query(format!(
            "Function '{fn_name}' expects {} arguments, got {}",
            cf.params.len(),
            args.len()
        )));
    }
    let empty = EvalRow::default();
    let mut resolved = Vec::with_capacity(cf.params.len());
    for (idx, param) in cf.params.iter().enumerate() {
        let (raw_val, arg_expr_opt) = if let Some(v) = args.get(idx) {
            (v.clone(), call.args.get(idx).map(|a| &a.expr))
        } else if let Some(def_expr) = &param.default {
            (eval_expr(def_expr, &empty, ctx)?, Some(def_expr.as_ref()))
        } else {
            return Err(BqError::query(format!(
                "Missing required argument '{}' for function '{fn_name}'",
                param.name.value
            )));
        };
        let coerced = if matches!(param.ty, crate::ast::DataTypeAst::AnyType) {
            raw_val
        } else {
            let target = param.ty.to_bq_type()?;
            let is_float_lit = arg_expr_opt.is_some_and(is_float_literal_expr);
            let is_str_lit = arg_expr_opt
                .is_some_and(|e| matches!(e, Expr::Literal(crate::ast::Literal::String(_))));
            let is_decimal = matches!(target, BqType::Numeric | BqType::BigNumeric);
            let literal = arg_expr_opt.filter(|_| is_float_lit && is_decimal);
            let c = if let Some(literal) = literal {
                super::cast_float_literal(literal, raw_val, &target)?
            } else if is_str_lit
                && matches!(
                    target,
                    BqType::Date | BqType::Datetime | BqType::Time | BqType::Timestamp
                )
            {
                crate::types::coercion::cast_value(raw_val, &target)?
            } else {
                coerce_value(raw_val, &target)?
            };
            super::literals::apply_type_params(c, &param.ty)?
        };
        resolved.push(coerced);
    }
    Ok(resolved)
}

fn eval_user_scalar_udf(
    call: &FunctionCall,
    args: &[BqValue],
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let fn_name = call.name.normalized_parts().join(".");
    let routine = resolve_routine_meta(&call.name, ctx);

    let Some((routine_ref, r)) = routine else {
        return Err(BqError::unimplemented(format!(
            "Function '{fn_name}' is not implemented yet"
        )));
    };
    let crate::catalog::RoutineMeta::Function(cf) = r.as_ref() else {
        return Err(BqError::query(format!(
            "'{fn_name}' is not a scalar function"
        )));
    };
    let resolved_args = resolve_udf_args(&fn_name, cf, call, args, ctx)?;
    let empty = EvalRow::default();
    match &cf.body {
        crate::ast::FunctionBody::Expr(body_expr) => {
            let _guard = ctx.enter_frame(crate::executor::context::FrameKey::udf(&routine_ref))?;
            let mut sub_ctx = ctx.with_outer(&empty);
            for (param, val) in cf.params.iter().zip(resolved_args.iter()) {
                sub_ctx
                    .vars
                    .insert(param.name.value.to_ascii_lowercase(), val.clone());
            }
            let result = eval_expr(body_expr, &empty, &sub_ctx)?;
            match &cf.returns {
                Some(ret_ty) if !matches!(ret_ty, crate::ast::DataTypeAst::AnyType) => {
                    let coerced = coerce_value(result, &ret_ty.to_bq_type()?)?;
                    super::literals::validate_type_params(&coerced, ret_ty)?;
                    Ok(coerced)
                }
                _ => Ok(result),
            }
        }
        crate::ast::FunctionBody::Code(js_code) => {
            ctx.mark_impure();
            eval_js_udf_dispatch(
                &fn_name,
                &cf.params,
                &resolved_args,
                js_code,
                cf.returns.as_ref(),
            )
        }
        crate::ast::FunctionBody::Query(_) => Err(BqError::query(format!(
            "'{fn_name}' is a table-valued function"
        ))),
    }
}

#[cfg(feature = "js-udf")]
fn eval_js_udf_dispatch(
    _fn_name: &str,
    params: &[crate::ast::RoutineParam],
    args: &[BqValue],
    js_code: &str,
    returns: Option<&crate::ast::DataTypeAst>,
) -> BqResult<BqValue> {
    crate::executor::js_udf::eval_js_udf(params, args, js_code, returns)
}

#[cfg(not(feature = "js-udf"))]
fn eval_js_udf_dispatch(
    fn_name: &str,
    _params: &[crate::ast::RoutineParam],
    _args: &[BqValue],
    _js_code: &str,
    _returns: Option<&crate::ast::DataTypeAst>,
) -> BqResult<BqValue> {
    Err(BqError::unimplemented(format!(
        "Non-SQL UDF '{fn_name}' requires js-udf feature"
    )))
}

pub(super) fn eval_array_literal(
    elem_type: Option<&crate::ast::DataTypeAst>,
    elements: &[Expr],
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let mut values = Vec::with_capacity(elements.len());
    let mut types = Vec::with_capacity(elements.len());
    for el in elements {
        let v = eval_node(el, row, ctx)?;
        let ty = v.infer_type()?;
        if matches!(ty, BqType::Array(_)) {
            return Err(super::static_check::nested_array(el, &ty));
        }
        types.push(ty);
        values.push(v);
    }
    let target_elem = match elem_type {
        Some(ast_ty) => ast_ty.to_bq_type()?,
        None => infer_array_elem_type(&mut types, elements)?,
    };
    if matches!(target_elem, BqType::Array(_)) {
        return Err(BqError::query("Arrays of arrays are not supported"));
    }
    let coerced = values
        .into_iter()
        .zip(elements.iter())
        .map(|(v, el)| {
            let is_str_lit = matches!(el, Expr::Literal(crate::ast::Literal::String(_)));
            let is_float_lit = is_float_literal_expr(el);
            let val = if is_float_lit && matches!(target_elem, BqType::Numeric | BqType::BigNumeric)
            {
                super::cast_float_literal(el, v, &target_elem)?
            } else if is_str_lit
                && matches!(
                    target_elem,
                    BqType::Date | BqType::Datetime | BqType::Time | BqType::Timestamp
                )
            {
                crate::types::coercion::cast_value(v, &target_elem)?
            } else {
                coerce_value(v, &target_elem)?
            };
            if let Some(ast_ty) = elem_type {
                super::literals::apply_type_params(val, ast_ty)
            } else {
                Ok(val)
            }
        })
        .collect::<BqResult<Vec<_>>>()?;
    Ok(BqValue::Array(coerced))
}

fn infer_array_elem_type(types: &mut [BqType], elements: &[Expr]) -> BqResult<BqType> {
    super::adapt_literal_types(elements.iter(), types);
    if let Ok(t) = common_supertype(types) {
        return Ok(t);
    }
    let temporal = types.iter().find(|t| {
        matches!(
            t,
            BqType::Date | BqType::Datetime | BqType::Time | BqType::Timestamp
        )
    });
    if let Some(temp_ty) = temporal {
        let adjusted: Vec<BqType> = types
            .iter()
            .zip(elements.iter())
            .map(|(t, el)| {
                if *t == BqType::String
                    && matches!(el, Expr::Literal(crate::ast::Literal::String(_)))
                {
                    temp_ty.clone()
                } else {
                    t.clone()
                }
            })
            .collect();
        return common_supertype(&adjusted);
    }
    common_supertype(types)
}

pub(super) fn eval_struct_literal(
    explicit_type: Option<&crate::ast::DataTypeAst>,
    fields: &[StructFieldExpr],
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let mut out = Vec::with_capacity(fields.len());
    for field in fields {
        let value = eval_node(&field.expr, row, ctx)?;
        let name = field
            .name
            .as_ref()
            .map(|id| id.value.clone())
            .or_else(|| infer_expr_col_name(&field.expr));
        out.push(BqStructFieldValue { name, value });
    }
    let val = BqValue::Struct(out);
    if let Some(ast_ty) = explicit_type {
        let target = ast_ty.to_bq_type()?;
        coerce_value(val, &target)
    } else {
        Ok(val)
    }
}
