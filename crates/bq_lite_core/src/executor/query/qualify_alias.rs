use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::ast::{Expr, FunctionCall, InTarget, Select, SelectItem, WindowSpec};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowBinding};
use crate::executor::evaluator::infer_expr_col_name;
use crate::types::{BqType, BqValue};

use super::type_infer::infer_expr_type;

struct SelectAliasMaps {
    unique: BTreeMap<String, Expr>,
    ambiguous: BTreeSet<String>,
}

impl SelectAliasMaps {
    fn from_select(select: &Select) -> Self {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut raw: Vec<(String, Expr)> = Vec::new();
        for item in &select.projection {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let col_name = alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .or_else(|| infer_expr_col_name(expr));
                    if let Some(name) = col_name {
                        let key = name.to_ascii_lowercase();
                        *counts.entry(key.clone()).or_insert(0) += 1;
                        raw.push((key, (**expr).clone()));
                    }
                }
                SelectItem::Wildcard { replace, .. } => {
                    for r in replace {
                        let key = r.alias.value.to_ascii_lowercase();
                        *counts.entry(key.clone()).or_insert(0) += 1;
                        raw.push((key, r.expr.clone()));
                    }
                }
            }
        }
        let mut unique = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        for (k, e) in raw {
            if counts.get(&k).copied().unwrap_or(0) == 1 {
                unique.insert(k, e);
            } else {
                ambiguous.insert(k);
            }
        }
        Self { unique, ambiguous }
    }

    fn contains(&self, key: &str) -> bool {
        self.unique.contains_key(key) || self.ambiguous.contains(key)
    }
}

/// Returns `true` when a `QUALIFY` window spec references a `SELECT`-list alias that
/// shadows a table alias or rewrites an expression, so the raw-`FROM` streaming
/// `window_dedup` fast path must decline and defer to full `QUALIFY` evaluation.
pub(super) fn spec_refs_select_alias(select: &Select, spec: &WindowSpec) -> bool {
    let maps = SelectAliasMaps::from_select(select);
    if maps.unique.is_empty() && maps.ambiguous.is_empty() {
        return false;
    }
    let shadowed = BTreeSet::new();
    spec.partition_by
        .iter()
        .any(|e| expr_refs_shadowing_alias(e, &maps, &shadowed))
        || spec
            .order_by
            .iter()
            .any(|o| expr_refs_shadowing_alias(&o.expr, &maps, &shadowed))
}

/// Rewrites `SELECT`-list alias references inside `select.qualify` (including inside
/// `OVER (PARTITION BY ... ORDER BY ...)` clauses) so `SELECT` aliases shadow `FROM`
/// table aliases per `BigQuery` scoping rules.
///
/// Must be called after `select.projection` window calls have been rewritten to `__win_i`
/// and before `select.qualify` window calls are extracted.
pub(super) fn rewrite_qualify_aliases(select: &mut Select) -> BqResult<()> {
    if select.qualify.is_none() {
        return Ok(());
    }
    let maps = SelectAliasMaps::from_select(select);
    if maps.unique.is_empty() && maps.ambiguous.is_empty() {
        return Ok(());
    }
    if let Some(ref mut qual) = select.qualify {
        let shadowed = BTreeSet::new();
        rewrite_expr_aliases(qual, &maps, &shadowed)?;
    }
    Ok(())
}

/// Validates field accesses inside `qualify` against `schema_row` augmented with the
/// inferred types of projection window calls (`__win_0`, ...), so invalid field accesses
/// on `SELECT`-list aliases fail even on empty tables or `NULL` values.
pub(super) fn validate_qualify_field_accesses(
    qualify: &Expr,
    schema_row: &EvalRow,
    proj_window_calls: &[FunctionCall],
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    let aug_schema = if proj_window_calls.is_empty() {
        schema_row.clone()
    } else {
        let mut s = schema_row.clone();
        for (idx, call) in proj_window_calls.iter().enumerate() {
            let ty = infer_expr_type(&Expr::Function(Box::new(call.clone())), schema_row, ctx);
            s.push_binding(RowBinding {
                qualifier: None,
                name: Arc::from(format!("__win_{idx}")),
                ty,
                value: BqValue::Null,
            });
        }
        s
    };
    validate_expr_fields(qualify, &aug_schema, ctx)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only ident/scope variants need special handling; all other variants delegate to any_child_expr"
)]
fn expr_refs_shadowing_alias(
    expr: &Expr,
    maps: &SelectAliasMaps,
    shadowed: &BTreeSet<String>,
) -> bool {
    match expr {
        Expr::CompoundIdent(parts) => {
            matches!(parts.as_slice(), [first, rest @ ..] if !rest.is_empty()
                && !shadowed.contains(&first.value.to_ascii_lowercase())
                && maps.contains(&first.value.to_ascii_lowercase()))
        }
        Expr::Ident(id) => {
            let key = id.value.to_ascii_lowercase();
            if shadowed.contains(&key) {
                return false;
            }
            if maps.ambiguous.contains(&key) {
                return true;
            }
            maps.unique
                .get(&key)
                .is_some_and(|e| !matches!(e, Expr::Ident(i) if i.value.eq_ignore_ascii_case(&key)))
        }
        Expr::WithExpr { bindings, body } => {
            let mut inner = shadowed.clone();
            for (name, val) in bindings {
                if expr_refs_shadowing_alias(val, maps, &inner) {
                    return true;
                }
                inner.insert(name.value.to_ascii_lowercase());
            }
            expr_refs_shadowing_alias(body, maps, &inner)
        }
        Expr::Lambda { params, body } => {
            let mut inner = shadowed.clone();
            for p in params {
                inner.insert(p.value.to_ascii_lowercase());
            }
            expr_refs_shadowing_alias(body, maps, &inner)
        }
        other => any_child_expr(other, &mut |child| {
            expr_refs_shadowing_alias(child, maps, shadowed)
        }),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only ident/scope variants need special handling; all other variants delegate to visit_child_exprs_mut"
)]
fn rewrite_expr_aliases(
    expr: &mut Expr,
    maps: &SelectAliasMaps,
    shadowed: &BTreeSet<String>,
) -> BqResult<()> {
    match expr {
        Expr::CompoundIdent(parts) => {
            if let Some(replacement) = resolve_compound_alias(parts, maps, shadowed)? {
                *expr = replacement;
            }
            Ok(())
        }
        Expr::Ident(id) => {
            if let Some(replacement) = resolve_ident_alias(&id.value, maps, shadowed)? {
                *expr = replacement;
            }
            Ok(())
        }
        Expr::WithExpr { bindings, body } => {
            let mut inner = shadowed.clone();
            for (name, val) in bindings {
                rewrite_expr_aliases(val, maps, &inner)?;
                inner.insert(name.value.to_ascii_lowercase());
            }
            rewrite_expr_aliases(body, maps, &inner)
        }
        Expr::Lambda { params, body } => {
            let mut inner = shadowed.clone();
            for p in params {
                inner.insert(p.value.to_ascii_lowercase());
            }
            rewrite_expr_aliases(body, maps, &inner)
        }
        other => visit_child_exprs_mut(other, &mut |child| {
            rewrite_expr_aliases(child, maps, shadowed)
        }),
    }
}

fn resolve_compound_alias(
    parts: &[crate::ast::Ident],
    maps: &SelectAliasMaps,
    shadowed: &BTreeSet<String>,
) -> BqResult<Option<Expr>> {
    let [first, rest @ ..] = parts else {
        return Ok(None);
    };
    if rest.is_empty() {
        return Ok(None);
    }
    let key = first.value.to_ascii_lowercase();
    if shadowed.contains(&key) {
        return Ok(None);
    }
    if maps.ambiguous.contains(&key) {
        return Err(BqError::query(format!(
            "Column name {} is ambiguous",
            first.value
        )));
    }
    let Some(alias_expr) = maps.unique.get(&key) else {
        return Ok(None);
    };
    let mut acc = alias_expr.clone();
    for field in rest {
        acc = Expr::FieldAccess {
            expr: Box::new(acc),
            field: field.clone(),
        };
    }
    Ok(Some(acc))
}

fn resolve_ident_alias(
    name: &str,
    maps: &SelectAliasMaps,
    shadowed: &BTreeSet<String>,
) -> BqResult<Option<Expr>> {
    let key = name.to_ascii_lowercase();
    if shadowed.contains(&key) {
        return Ok(None);
    }
    if maps.ambiguous.contains(&key) {
        return Err(BqError::query(format!("Column name {name} is ambiguous")));
    }
    Ok(maps.unique.get(&key).cloned())
}

fn validate_expr_fields(expr: &Expr, schema_row: &EvalRow, ctx: &ExecContext<'_>) -> BqResult<()> {
    if let Expr::FieldAccess { expr: inner, field } = expr {
        validate_expr_fields(inner, schema_row, ctx)?;
        return check_field_access_type(&infer_expr_type(inner, schema_row, ctx), &field.value);
    }
    let mut err: Option<Box<BqError>> = None;
    let _ = any_child_expr(expr, &mut |child| {
        if let Err(e) = validate_expr_fields(child, schema_row, ctx) {
            err = Some(e);
            true
        } else {
            false
        }
    });
    err.map_or(Ok(()), Err)
}

fn check_field_access_type(ty: &BqType, field: &str) -> BqResult<()> {
    match ty {
        BqType::Struct(fields) => {
            if fields.iter().any(|f| {
                f.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(field))
            }) {
                Ok(())
            } else {
                Err(BqError::query(format!(
                    "Field name {field} does not exist in {ty}"
                )))
            }
        }
        BqType::Json | BqType::UntypedNull => Ok(()),
        BqType::Bool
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
        | BqType::Geography
        | BqType::Range(_)
        | BqType::Array(_) => Err(BqError::query(format!(
            "Cannot access field {field} on a value with type {ty}"
        ))),
    }
}

pub(in crate::executor) fn any_child_expr(
    expr: &Expr,
    pred: &mut impl FnMut(&Expr) -> bool,
) -> bool {
    match expr {
        Expr::Function(call) => {
            call.args.iter().any(|a| pred(&a.expr))
                || call.over.as_ref().is_some_and(|spec| {
                    spec.partition_by.iter().any(&mut *pred)
                        || spec.order_by.iter().any(|o| pred(&o.expr))
                })
        }
        Expr::Binary { left, right, .. } => pred(left) || pred(right),
        Expr::Unary { expr: e, .. }
        | Expr::Grouped(e)
        | Expr::Cast { expr: e, .. }
        | Expr::Is { expr: e, .. }
        | Expr::FieldAccess { expr: e, .. }
        | Expr::ExprStar(e)
        | Expr::Extract { expr: e, .. }
        | Expr::Lambda { body: e, .. } => pred(e),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand.as_deref().is_some_and(&mut *pred)
                || whens.iter().any(|w| pred(&w.condition) || pred(&w.result))
                || else_result.as_deref().is_some_and(pred)
        }
        Expr::Between {
            expr: e, low, high, ..
        } => pred(e) || pred(low) || pred(high),
        Expr::Like {
            expr: e, pattern, ..
        } => pred(e) || pred(pattern),
        Expr::LikeQuantified {
            expr: e, target, ..
        }
        | Expr::In {
            expr: e, target, ..
        } => {
            pred(e)
                || match target {
                    InTarget::List(list) => list.iter().any(pred),
                    InTarget::Unnest(u) => pred(u),
                    InTarget::Subquery(_) => false,
                }
        }
        Expr::ArrayLiteral { elements, .. } => elements.iter().any(pred),
        Expr::StructLiteral { fields, .. } => fields.iter().any(|f| pred(&f.expr)),
        Expr::Subscript { expr: e, index, .. } => pred(e) || pred(index),
        Expr::RangeLiteral { start, end, .. } => pred(start) || pred(end),
        Expr::WithExpr { bindings, body } => bindings.iter().any(|(_, v)| pred(v)) || pred(body),
        Expr::Literal(_)
        | Expr::Ident(_)
        | Expr::CompoundIdent(_)
        | Expr::Parameter(_)
        | Expr::PositionalParam(_)
        | Expr::SystemVar(_)
        | Expr::Star
        | Expr::QualifiedStar(_)
        | Expr::Interval { .. }
        | Expr::Subquery(_)
        | Expr::Exists(_)
        | Expr::ArraySubquery(_) => false,
    }
}

fn visit_child_exprs_mut(
    expr: &mut Expr,
    f: &mut impl FnMut(&mut Expr) -> BqResult<()>,
) -> BqResult<()> {
    match expr {
        Expr::Function(call) => visit_function_mut(call, f),
        Expr::Binary { left, right, .. } => {
            f(left)?;
            f(right)
        }
        Expr::Unary { expr: e, .. }
        | Expr::Grouped(e)
        | Expr::Cast { expr: e, .. }
        | Expr::Is { expr: e, .. }
        | Expr::FieldAccess { expr: e, .. }
        | Expr::ExprStar(e)
        | Expr::Extract { expr: e, .. }
        | Expr::Lambda { body: e, .. } => f(e),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand.as_deref_mut().map_or(Ok(()), &mut *f)?;
            whens
                .iter_mut()
                .try_for_each(|w| f(&mut w.condition).and_then(|()| f(&mut w.result)))?;
            else_result.as_deref_mut().map_or(Ok(()), f)
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            f(e)?;
            f(low)?;
            f(high)
        }
        Expr::Like {
            expr: e, pattern, ..
        } => {
            f(e)?;
            f(pattern)
        }
        Expr::LikeQuantified {
            expr: e, target, ..
        }
        | Expr::In {
            expr: e, target, ..
        } => {
            f(e)?;
            match target {
                InTarget::List(list) => list.iter_mut().try_for_each(f),
                InTarget::Unnest(u) => f(u),
                InTarget::Subquery(_) => Ok(()),
            }
        }
        Expr::ArrayLiteral { elements, .. } => elements.iter_mut().try_for_each(f),
        Expr::StructLiteral { fields, .. } => fields.iter_mut().try_for_each(|x| f(&mut x.expr)),
        Expr::Subscript { expr: e, index, .. } => {
            f(e)?;
            f(index)
        }
        Expr::RangeLiteral { start, end, .. } => {
            f(start)?;
            f(end)
        }
        Expr::WithExpr { bindings, body } => {
            bindings.iter_mut().try_for_each(|(_, v)| f(v))?;
            f(body)
        }
        Expr::Literal(_)
        | Expr::Ident(_)
        | Expr::CompoundIdent(_)
        | Expr::Parameter(_)
        | Expr::PositionalParam(_)
        | Expr::SystemVar(_)
        | Expr::Star
        | Expr::QualifiedStar(_)
        | Expr::Interval { .. }
        | Expr::Subquery(_)
        | Expr::Exists(_)
        | Expr::ArraySubquery(_) => Ok(()),
    }
}

fn visit_function_mut(
    call: &mut FunctionCall,
    f: &mut impl FnMut(&mut Expr) -> BqResult<()>,
) -> BqResult<()> {
    for arg in &mut call.args {
        f(&mut arg.expr)?;
    }
    if let Some(ref mut spec) = call.over {
        for p in &mut spec.partition_by {
            f(p)?;
        }
        for o in &mut spec.order_by {
            f(&mut o.expr)?;
        }
    }
    Ok(())
}
