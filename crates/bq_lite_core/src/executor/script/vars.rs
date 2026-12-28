//! `DECLARE`, `SET` and `EXECUTE IMMEDIATE ... INTO`: script variables keep their declared type.

use crate::ast::{DataTypeAst, DeclareStmt, Expr, Ident, Literal, SetStmt};
use crate::catalog::Catalog;
use crate::error::{BqError, BqResult};
use crate::executor::context::EvalRow;
use crate::executor::evaluator::{apply_type_params, cast_float_literal, is_float_literal_expr};
use crate::executor::query::{execute_query, infer_expr_type_public};
use crate::executor::result::QueryResult;
use crate::parser::site::{value_after, ValueStart};
use crate::storage::StorageEngine;
use crate::types::coercion::{can_implicitly_coerce, cast_value, coerce_value};
use crate::types::{BqType, BqValue, StructField};

use super::control::eval_in_state;
use super::{FlowSignal, ScriptState};

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
fn undeclared(name: &str) -> Box<BqError> {
    BqError::query(format!("Undeclared variable: {name}"))
}

/// The value was written as a constant that also stands for other types.
fn coerce_literal(expr: &Expr, val: &BqValue, target: &BqType) -> Option<BqResult<BqValue>> {
    let from_text = matches!(
        expr,
        Expr::Literal(Literal::String(_)) | Expr::Parameter(_) | Expr::PositionalParam(_)
    );
    let is_temporal = matches!(
        target,
        BqType::Date | BqType::Datetime | BqType::Time | BqType::Timestamp
    );
    if from_text && is_temporal && matches!(val, BqValue::String(_)) {
        return Some(cast_value(val.clone(), target));
    }
    let is_decimal = matches!(target, BqType::Numeric | BqType::BigNumeric);
    (is_decimal && is_float_literal_expr(expr))
        .then(|| cast_float_literal(expr, val.clone(), target))
}

fn coerce_to_variable(
    expr: Option<&Expr>,
    val: BqValue,
    target: &BqType,
) -> BqResult<Option<BqValue>> {
    if val.is_null() || matches!(target, BqType::UntypedNull) {
        return Ok(Some(val));
    }
    if let Some(literal) = expr.and_then(|e| coerce_literal(e, &val, target)) {
        return literal.map(Some);
    }
    let source = val.infer_type()?;
    if source != *target && !can_implicitly_coerce(&source, target) {
        return Ok(None);
    }
    coerce_value(val, target).map(Some)
}

impl ScriptState<'_> {
    #[expect(
        clippy::unnecessary_box_returns,
        reason = "BqResult uses Box<BqError> directly"
    )]
    fn cannot_coerce(&self, start: ValueStart, target: &BqType) -> Box<BqError> {
        let site = self
            .current_frame
            .as_ref()
            .and_then(|frame| value_after(&frame.statement(), start));
        let text = site.as_ref().map_or("", |(text, _)| text.as_str());
        let err = BqError::query(format!("Cannot coerce expression {text} to type {target}"));
        match site {
            Some((_, span)) => err.with_span(span),
            None => err,
        }
    }

    /// Evaluates an expression for a variable of type `target`.
    fn eval_for_variable(
        &self,
        expr: &Expr,
        target: &BqType,
        start: ValueStart,
        catalog: &Catalog,
        storage: &StorageEngine,
    ) -> BqResult<BqValue> {
        let val = eval_in_state(expr, catalog, storage, self).map_err(|err| {
            // The types are checked before the expression runs.
            let ctx = self.make_ctx(catalog, storage);
            let ty = infer_expr_type_public(expr, &EvalRow::default(), &ctx);
            let is_arithmetic = matches!(expr, Expr::Binary { .. });
            if is_arithmetic
                && !matches!(ty, BqType::UntypedNull)
                && !can_implicitly_coerce(&ty, target)
            {
                self.cannot_coerce(start, target)
            } else {
                err
            }
        })?;
        coerce_to_variable(Some(expr), val, target)?
            .ok_or_else(|| self.cannot_coerce(start, target))
    }

    fn variable_type(&self, key: &str) -> BqType {
        self.var_types
            .get(key)
            .cloned()
            .unwrap_or(BqType::UntypedNull)
    }

    fn store(&mut self, key: &str, val: BqValue) -> BqResult<()> {
        let val = match self.var_params.get(key) {
            Some(ty) => apply_type_params(val, ty)?,
            None => val,
        };
        self.vars.insert(key.to_owned(), val);
        Ok(())
    }
}

pub(super) fn exec_declare(
    stmt: &DeclareStmt,
    catalog: &Catalog,
    storage: &StorageEngine,
    state: &mut ScriptState<'_>,
) -> BqResult<FlowSignal> {
    let declared = stmt.ty.as_ref().map(DataTypeAst::to_bq_type).transpose()?;
    let default = match (&stmt.default_expr, &declared) {
        (Some(expr), Some(ty)) => {
            state.eval_for_variable(expr, ty, ValueStart::Default, catalog, storage)?
        }
        (Some(expr), None) => eval_in_state(expr, catalog, storage, state)?,
        (None, _) => BqValue::Null,
    };
    let ty = match (declared, &stmt.default_expr) {
        (Some(ty), _) => ty,
        (None, Some(expr)) if default.is_null() => {
            let ctx = state.make_ctx(catalog, storage);
            let inferred = infer_expr_type_public(expr, &EvalRow::default(), &ctx);
            if inferred == BqType::UntypedNull {
                BqType::Int64
            } else {
                inferred
            }
        }
        (None, _) => default.infer_type()?,
    };
    for var in &stmt.vars {
        let key = var.value.to_ascii_lowercase();
        if state.vars.contains_key(&key) {
            return Err(BqError::query(format!(
                "Variable '{}' redeclaration",
                var.value
            )));
        }
        state.var_types.insert(key.clone(), ty.clone());
        if let Some(ast_ty) = &stmt.ty {
            state.var_params.insert(key.clone(), ast_ty.clone());
        }
        state.store(&key, default.clone())?;
    }
    Ok(FlowSignal::Normal)
}

pub(super) fn exec_set(
    stmt: &SetStmt,
    catalog: &Catalog,
    storage: &StorageEngine,
    state: &mut ScriptState<'_>,
) -> BqResult<FlowSignal> {
    if let [target] = stmt.targets.as_slice() {
        if let Some(sys_name) = target.value.strip_prefix("@@") {
            let val = eval_in_state(&stmt.value, catalog, storage, state)?;
            return set_system_variable(sys_name, val, state);
        }
    }
    let keys: Vec<String> = stmt
        .targets
        .iter()
        .map(|t| t.value.to_ascii_lowercase())
        .collect();
    for (key, target) in keys.iter().zip(&stmt.targets) {
        if !state.vars.contains_key(key) {
            return Err(undeclared(&target.value));
        }
    }
    if let ([key], false) = (keys.as_slice(), stmt.parenthesized) {
        let ty = state.variable_type(key);
        let val =
            state.eval_for_variable(&stmt.value, &ty, ValueStart::Assigned, catalog, storage)?;
        state.store(key, val)?;
        return Ok(FlowSignal::Normal);
    }
    let vals = eval_tuple(&stmt.value, keys.len(), catalog, storage, state)?;
    let exprs = tuple_exprs(&stmt.value);
    let mut coerced = Vec::with_capacity(keys.len());
    for (idx, (key, val)) in keys.iter().zip(vals).enumerate() {
        let expr = exprs.as_ref().and_then(|e| e.get(idx).copied());
        let Some(val) = coerce_to_variable(expr, val, &state.variable_type(key))? else {
            let fields = keys
                .iter()
                .map(|key| StructField {
                    name: None,
                    ty: state.variable_type(key),
                })
                .collect();
            return Err(state.cannot_coerce(ValueStart::Assigned, &BqType::Struct(fields)));
        };
        coerced.push(val);
    }
    for (key, val) in keys.iter().zip(coerced) {
        state.store(key, val)?;
    }
    Ok(FlowSignal::Normal)
}

fn set_system_variable(
    name: &str,
    val: BqValue,
    state: &mut ScriptState<'_>,
) -> BqResult<FlowSignal> {
    if !name.eq_ignore_ascii_case("time_zone") {
        state.sys_vars.insert(name.to_ascii_lowercase(), val);
        return Ok(FlowSignal::Normal);
    }
    let BqValue::String(zone) = val else {
        return Err(BqError::query("@@time_zone must be a STRING"));
    };
    let zone = zone.trim().to_owned();
    let parsed = crate::types::BqTimezone::parse(&zone)?;
    state.governance.default_time_zone.clone_from(&zone);
    state.governance.default_tz = parsed;
    let _ = crate::types::set_current_default_tz(parsed);
    state
        .sys_vars
        .insert("time_zone".to_owned(), BqValue::String(zone));
    Ok(FlowSignal::Normal)
}

/// The expressions of `(a, b)`, so that constants can be coerced one by one.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only struct literals have separate values"
)]
fn tuple_exprs(expr: &Expr) -> Option<Vec<&Expr>> {
    match expr {
        Expr::StructLiteral { fields, .. } => Some(fields.iter().map(|f| &f.expr).collect()),
        Expr::Grouped(inner) => tuple_exprs(inner),
        _ => None,
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only structs have separate values"
)]
fn struct_values(val: BqValue) -> Result<Vec<BqValue>, BqValue> {
    match val {
        BqValue::Struct(fields) => Ok(fields.into_iter().map(|f| f.value).collect()),
        other => Err(other),
    }
}

fn eval_tuple(
    expr: &Expr,
    count: usize,
    catalog: &Catalog,
    storage: &StorageEngine,
    state: &ScriptState<'_>,
) -> BqResult<Vec<BqValue>> {
    let vals = if let Expr::Subquery(query) = expr {
        let ctx = state.make_ctx(catalog, storage);
        let Some(mut row) = execute_query(query, &ctx)?.rows.into_iter().next() else {
            return Ok(vec![BqValue::Null; count]);
        };
        match (row.pop(), row.is_empty()) {
            (Some(only), true) => struct_values(only).unwrap_or_else(|val| vec![val]),
            (last, _) => row.into_iter().chain(last).collect(),
        }
    } else {
        match struct_values(eval_in_state(expr, catalog, storage, state)?) {
            Ok(vals) => vals,
            Err(val) if count == 1 => vec![val],
            Err(_) => {
                return Err(BqError::query(
                    "Multi-variable SET requires a STRUCT or subquery value",
                ))
            }
        }
    };
    if vals.len() == count {
        Ok(vals)
    } else {
        Err(BqError::query("Multi-variable SET field count mismatch"))
    }
}

/// Stores the only row of a dynamic query; without a row the variables become NULL.
pub(super) fn assign_into(
    targets: &[Ident],
    result: &QueryResult,
    state: &mut ScriptState<'_>,
) -> BqResult<()> {
    if result.rows.len() > 1 {
        return Err(BqError::query(
            "DynamicSQL may only return 0 or 1 rows with INTO clause",
        ));
    }
    if result.columns.len() != targets.len() {
        return Err(BqError::query(format!(
            "Variables returned by Dynamic SQL do not match number of variables in INTO clause, \
             expected {} columns, but got {}",
            targets.len(),
            result.columns.len()
        )));
    }
    let row = result.rows.first();
    for (idx, target) in targets.iter().enumerate() {
        let key = target.value.to_ascii_lowercase();
        if !state.vars.contains_key(&key) {
            return Err(undeclared(&target.value));
        }
        let ty = state.variable_type(&key);
        let val = row
            .and_then(|row| row.get(idx).cloned())
            .unwrap_or(BqValue::Null);
        let source = val.infer_type()?;
        let val = coerce_to_variable(None, val, &ty)?.ok_or_else(|| {
            BqError::query(format!(
                "Value returned by Dynamic SQL has type {source} which is not assignable to variable {} of type {ty}",
                target.value
            ))
        })?;
        state.store(&key, val)?;
    }
    Ok(())
}
