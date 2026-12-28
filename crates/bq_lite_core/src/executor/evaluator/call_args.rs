//! Checks and reorders evaluated function arguments before the function runs.

use crate::ast::{Expr, FunctionCall};
use crate::error::{BqError, BqResult};
use crate::executor::context::{ExecContext, RowRef};
use crate::executor::query::infer_expr_type_public;
use crate::types::{BqType, BqValue};

/// Parameters that can be passed by name: position and default value.
fn named_params(upper: &str) -> &'static [(&'static str, usize)] {
    match upper {
        "JSON_STRIP_NULLS" => &[("include_arrays", 2), ("remove_empty", 3)],
        "JSON_KEYS" => &[("max_depth", 1), ("mode", 2)],
        "CONTAINS_SUBSTR" => &[("json_scope", 2)],
        "EDIT_DISTANCE" => &[("max_distance", 2)],
        "PARSE_JSON" => &[("wide_number_mode", 1)],
        _ => &[],
    }
}

fn default_arg(upper: &str, position: usize) -> BqValue {
    match (upper, position) {
        ("JSON_STRIP_NULLS", 1) => BqValue::String("$".to_owned()),
        ("JSON_STRIP_NULLS", 2) => BqValue::Bool(true),
        ("JSON_STRIP_NULLS", 3) => BqValue::Bool(false),
        _ => BqValue::Null,
    }
}

/// Checks interval units, puts named arguments in their position and gives decimal literals the
/// type of the other arguments.
pub(in crate::executor) fn arrange_args(
    upper: &str,
    call: &FunctionCall,
    args: &mut Vec<BqValue>,
) -> BqResult<()> {
    validate_date_add_sub_interval_unit(upper, call, args)?;
    if matches!(
        upper,
        "GREATEST"
            | "LEAST"
            | "SAFE_ADD"
            | "SAFE_SUBTRACT"
            | "SAFE_MULTIPLY"
            | "SAFE_DIVIDE"
            | "NULLIF"
            | "MOD"
            | "DIV"
            | "GENERATE_ARRAY"
            | "POW"
            | "POWER"
            | "LOG"
    ) {
        return super::adapt_literal_values(call.args.iter().map(|a| &a.expr), args);
    }
    let named = named_params(upper);
    if named.is_empty() || call.args.iter().all(|a| a.name.is_none()) {
        return Ok(());
    }
    let mut arranged: Vec<BqValue> = Vec::with_capacity(named.len() + 1);
    for (arg, val) in call.args.iter().zip(args.drain(..)) {
        let Some(name) = &arg.name else {
            arranged.push(val);
            continue;
        };
        let position = named
            .iter()
            .find(|(param, _)| name.value.eq_ignore_ascii_case(param))
            .map(|(_, position)| *position)
            .ok_or_else(|| {
                BqError::query(format!(
                    "Named argument {} not found in signature for call to function {upper}",
                    name.value
                ))
            })?;
        while arranged.len() <= position {
            arranged.push(default_arg(upper, arranged.len()));
        }
        if let Some(slot) = arranged.get_mut(position) {
            *slot = val;
        }
    }
    *args = arranged;
    Ok(())
}

/// Evaluates the arguments; date parts and normalization modes are names, not columns.
pub(in crate::executor) fn eval_call_args(
    upper: &str,
    call: &FunctionCall,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<BqValue>> {
    let mut args = Vec::with_capacity(call.args.len());
    for (idx, arg) in call.args.iter().enumerate() {
        if super::calls::is_date_part_arg_pos(upper, idx) {
            if let Some(part_str) = super::calls::extract_date_part_arg(&arg.expr) {
                args.push(BqValue::String(part_str));
                continue;
            }
        }
        if let Some(mode) = normalization_mode(upper, idx, &arg.expr) {
            args.push(mode);
            continue;
        }
        let value = super::eval_node(&arg.expr, row, ctx);
        let is_single_part = matches!(
            (upper.rsplit_once('_'), &arg.expr),
            (Some((_, "ADD" | "SUB")), Expr::Interval { .. })
        );
        args.push(value.map_err(|mut error| {
            if is_single_part && error.message.starts_with("Invalid interval literal. ") {
                "Interval value must be coercible to INT64 type".clone_into(&mut error.message);
                super::error_site::mark_error(&arg.expr, &mut error);
            }
            error
        })?);
    }
    arrange_args(upper, call, &mut args)?;
    Ok(args)
}

/// Functions that depend on more than the values of their arguments.
pub(in crate::executor) fn eval_static_call(
    upper: &str,
    call: &FunctionCall,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<BqValue>> {
    match (upper, call.args.as_slice()) {
        ("TYPEOF", [arg]) => {
            let ty = infer_expr_type_public(&arg.expr, row.as_eval_row().as_ref(), ctx);
            Ok(Some(BqValue::String(crate::executor::scalar::type_name(
                &ty,
            ))))
        }
        ("HLL_COUNT.EXTRACT", [arg]) => {
            let sketch = super::eval_node(&arg.expr, row, ctx)?;
            crate::executor::query::eval_hll_extract(&sketch).map(Some)
        }
        ("PERCENTILE_CONT" | "PERCENTILE_DISC", _) => Err(BqError::query(format!(
            "{} aggregate function is not supported.",
            upper.to_ascii_lowercase()
        ))),
        _ => Ok(None),
    }
}

/// Normalization mode of `NORMALIZE(text, NFD)`: written like a column name.
pub(in crate::executor) fn normalization_mode(
    upper: &str,
    idx: usize,
    expr: &Expr,
) -> Option<BqValue> {
    let Expr::Ident(id) = expr else {
        return None;
    };
    (idx == 1 && matches!(upper, "NORMALIZE" | "NORMALIZE_AND_CASEFOLD"))
        .then(|| BqValue::String(id.value.to_ascii_uppercase()))
}

fn validate_date_add_sub_interval_unit(
    upper: &str,
    call: &FunctionCall,
    args: &[BqValue],
) -> BqResult<()> {
    let is_date = matches!(args.first(), Some(BqValue::Date(_)));
    let is_datetime = matches!(args.first(), Some(BqValue::Datetime(_)));
    if matches!(upper, "TIMESTAMP_ADD" | "TIMESTAMP_SUB") && !is_date {
        if is_datetime {
            return Ok(());
        }
        if let Some(Expr::Interval { unit, .. }) = call.args.get(1).map(|a| &a.expr) {
            let p = unit.value.to_ascii_uppercase();
            if matches!(p.as_str(), "WEEK" | "MONTH" | "QUARTER" | "YEAR") {
                return Err(BqError::query(format!(
                    "{upper} does not support the {p} date part when the argument is TIMESTAMP type"
                )));
            }
        }
        return Ok(());
    }
    if !matches!(
        upper,
        "DATE_ADD" | "DATE_SUB" | "TIMESTAMP_ADD" | "TIMESTAMP_SUB"
    ) || matches!(args.first(), Some(BqValue::Datetime(_) | BqValue::Null))
    {
        return Ok(());
    }
    if let Some(Expr::Interval { unit, end_unit, .. }) = call.args.get(1).map(|a| &a.expr) {
        for part in [Some(unit), end_unit.as_ref()].into_iter().flatten() {
            let p = part.value.to_ascii_uppercase();
            if !matches!(p.as_str(), "DAY" | "WEEK" | "MONTH" | "QUARTER" | "YEAR") {
                return Err(BqError::query(format!(
                    "{upper} does not support the {p} date part when the argument is DATE type"
                )));
            }
        }
    }
    Ok(())
}

/// Types of the arguments of `FORMAT`. A literal NULL counts as `INT64`.
pub(super) fn format_arg_types(
    call: &FunctionCall,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> Vec<BqType> {
    let row = row.as_eval_row();
    call.args
        .iter()
        .map(|arg| {
            let ty = infer_expr_type_public(&arg.expr, row.as_ref(), ctx);
            if ty == BqType::UntypedNull {
                BqType::Int64
            } else {
                ty
            }
        })
        .collect()
}
