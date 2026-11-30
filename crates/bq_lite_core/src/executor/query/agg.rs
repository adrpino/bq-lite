use std::collections::{BTreeMap, BTreeSet};

use crate::ast::{Expr, Ident, OrderByExpr, Select, SelectItem};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowBinding};
use crate::executor::evaluator::{eval_expr, infer_expr_col_name, values_distinct_eq};
use crate::types::BqValue;

use super::exec_util::RowSlice;

type BucketList<'a> = Vec<(Vec<BqValue>, BucketRows<'a>)>;
pub(super) type GroupedSelectOut = (Vec<EvalRow>, Vec<EvalRow>, Vec<OrderByExpr>);

pub(super) enum BucketRows<'a> {
    All(&'a [EvalRow]),
    Indexed {
        all_rows: &'a [EvalRow],
        indices: Vec<usize>,
    },
}

impl BucketRows<'_> {
    #[must_use]
    pub(super) fn as_slice(&self) -> RowSlice<'_> {
        match self {
            Self::All(rows) => RowSlice::Owned(rows),
            Self::Indexed { all_rows, indices } => RowSlice::Indexed {
                rows: all_rows,
                indices,
            },
        }
    }
}

pub(super) struct GroupedBucket<'a> {
    pub active_keys: Vec<(Expr, BqValue)>,
    pub rolled_up_keys: Vec<Expr>,
    pub direct_select_keys: Vec<Expr>,
    pub rows: BucketRows<'a>,
}

#[derive(Default)]
pub(super) struct GroupedKeys<'a> {
    pub active: &'a [(Expr, BqValue)],
    pub rolled_up: &'a [Expr],
    pub direct_select: &'a [Expr],
    pub select_aliases: Option<&'a BTreeMap<String, Expr>>,
}

impl GroupedBucket<'_> {
    pub(super) fn keys(&self) -> GroupedKeys<'_> {
        GroupedKeys {
            active: &self.active_keys,
            rolled_up: &self.rolled_up_keys,
            direct_select: &self.direct_select_keys,
            select_aliases: None,
        }
    }
}

use super::agg_builtins::is_aggregate_name;
use super::agg_eval::eval_grouped_expr;
use super::agg_grouping::{attach_grouped_order_by, expand_group_by, expr_eq_gb};
use super::project::{has_untyped_null, merge_inferred_type};
use super::project_eval_rows;
use super::type_infer::infer_expr_type;

#[must_use]
pub(super) fn select_uses_grouping(select: &Select) -> bool {
    if select.group_by.is_some() || select.having.is_some() {
        return true;
    }
    select_has_any_aggregate(select)
}

#[must_use]
fn select_has_any_aggregate(select: &Select) -> bool {
    let proj_agg = select.projection.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => expr_has_aggregate(expr),
        SelectItem::Wildcard { replace, .. } => replace.iter().any(|r| expr_has_aggregate(&r.expr)),
    });
    proj_agg
        || select.having.as_ref().is_some_and(expr_has_aggregate)
        || select.qualify.as_ref().is_some_and(expr_has_aggregate)
}

#[must_use]
pub(super) fn expr_has_aggregate(expr: &Expr) -> bool {
    match expr {
        Expr::Function(call) => {
            if let Some(ref over) = call.over {
                return call.args.iter().any(|a| expr_has_aggregate(&a.expr))
                    || over.partition_by.iter().any(expr_has_aggregate)
                    || over.order_by.iter().any(|o| expr_has_aggregate(&o.expr));
            }
            let name = call.name.normalized_parts().join(".");
            name.eq_ignore_ascii_case("GROUPING")
                || is_aggregate_name(&name)
                || call.args.iter().any(|a| expr_has_aggregate(&a.expr))
        }
        Expr::Binary { left, right, .. } => expr_has_aggregate(left) || expr_has_aggregate(right),
        Expr::Unary { expr: inner, .. }
        | Expr::Grouped(inner)
        | Expr::Cast { expr: inner, .. }
        | Expr::Is { expr: inner, .. }
        | Expr::FieldAccess { expr: inner, .. }
        | Expr::Extract { expr: inner, .. }
        | Expr::ExprStar(inner) => expr_has_aggregate(inner),
        Expr::WithExpr { bindings, body } => {
            bindings.iter().any(|(_, e)| expr_has_aggregate(e)) || expr_has_aggregate(body)
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand.as_deref().is_some_and(expr_has_aggregate)
                || whens
                    .iter()
                    .any(|w| expr_has_aggregate(&w.condition) || expr_has_aggregate(&w.result))
                || else_result.as_deref().is_some_and(expr_has_aggregate)
        }
        Expr::Between {
            expr: e, low, high, ..
        } => expr_has_aggregate(e) || expr_has_aggregate(low) || expr_has_aggregate(high),
        Expr::Like {
            expr: e, pattern, ..
        } => expr_has_aggregate(e) || expr_has_aggregate(pattern),
        Expr::ArrayLiteral { elements, .. } => elements.iter().any(expr_has_aggregate),
        Expr::StructLiteral { fields, .. } => fields.iter().any(|f| expr_has_aggregate(&f.expr)),
        Expr::Subscript { expr: e, index, .. } => {
            expr_has_aggregate(e) || expr_has_aggregate(index)
        }
        Expr::In {
            expr: e, target, ..
        }
        | Expr::LikeQuantified {
            expr: e, target, ..
        } => {
            expr_has_aggregate(e)
                || match target {
                    crate::ast::InTarget::List(items) => items.iter().any(expr_has_aggregate),
                    crate::ast::InTarget::Unnest(u) => expr_has_aggregate(u),
                    crate::ast::InTarget::Subquery(_) => false,
                }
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
        | Expr::RangeLiteral { .. }
        | Expr::Lambda { .. }
        | Expr::Exists(_)
        | Expr::Subquery(_)
        | Expr::ArraySubquery(_) => false,
    }
}

pub(super) fn eval_aggregate_expr(
    expr: &Expr,
    bucket: &[EvalRow],
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    eval_grouped_expr(expr, RowSlice::Owned(bucket), &GroupedKeys::default(), ctx)
}

pub(super) fn execute_grouped_select_with_order(
    select: &Select,
    order_by: &[OrderByExpr],
    rows: &[EvalRow],
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<GroupedSelectOut> {
    execute_grouped_select_inner(select, order_by, rows, schema_row, false, ctx)
}

pub(super) fn execute_pipe_grouped_select_with_order(
    select: &Select,
    order_by: &[OrderByExpr],
    rows: &[EvalRow],
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<GroupedSelectOut> {
    execute_grouped_select_inner(select, order_by, rows, schema_row, true, ctx)
}

fn execute_grouped_select_inner(
    select: &Select,
    order_by: &[OrderByExpr],
    rows: &[EvalRow],
    schema_row: &EvalRow,
    is_pipe: bool,
    ctx: &ExecContext<'_>,
) -> BqResult<GroupedSelectOut> {
    let alias_map = build_select_alias_map(select);
    let buckets = execute_grouped_buckets_inner(select, rows, schema_row, is_pipe, ctx)?;
    let mut projected = Vec::with_capacity(buckets.len());
    for b in &buckets {
        projected.push(project_grouped_row(
            select,
            b.rows.as_slice(),
            schema_row,
            &b.keys(),
            ctx,
        )?);
    }
    let (src_rows, rewritten_order) = if order_by.is_empty() {
        (Vec::new(), Vec::new())
    } else if select.distinct || super::sort::order_by_resolved_by_projection(order_by, &projected)
    {
        (Vec::new(), order_by.to_vec())
    } else {
        let mut s = projected.clone();
        let ro = attach_grouped_order_by(&buckets, &mut s, order_by, &alias_map, ctx);
        (s, ro)
    };
    Ok((projected, src_rows, rewritten_order))
}

pub(super) fn execute_grouped_buckets<'a>(
    select: &Select,
    rows: &'a [EvalRow],
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<GroupedBucket<'a>>> {
    execute_grouped_buckets_inner(select, rows, schema_row, false, ctx)
}

fn execute_grouped_buckets_inner<'a>(
    select: &Select,
    rows: &'a [EvalRow],
    schema_row: &EvalRow,
    is_pipe: bool,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<GroupedBucket<'a>>> {
    let (alias_map, mut ambiguous_select) = build_select_alias_maps(select);
    if is_pipe {
        ambiguous_select.clear();
    }
    if select.having.is_some() && select.group_by.is_none() && !select_has_any_aggregate(select) {
        return Err(BqError::query(
            "The HAVING clause requires GROUP BY or aggregation to be present",
        ));
    }
    if let Some(ref having) = select.having {
        validate_having_alias_rules(having, &alias_map, &ambiguous_select, false)?;
    }
    let effective_schema = rows.first().unwrap_or(schema_row);
    let (grouping_sets, direct_select_keys) = match &select.group_by {
        Some(gb) => expand_group_by(
            gb,
            select,
            &alias_map,
            &ambiguous_select,
            effective_schema,
            ctx,
        )?,
        None => (vec![Vec::new()], Vec::new()),
    };
    let mut all_keys: Vec<Expr> = Vec::new();
    for set in &grouping_sets {
        for k in set {
            if !all_keys.iter().any(|existing| expr_eq_gb(existing, k)) {
                all_keys.push(k.clone());
            }
        }
    }

    let mut out = Vec::new();
    for key_exprs in grouping_sets {
        let rolled_up: Vec<Expr> = all_keys
            .iter()
            .filter(|k| !key_exprs.iter().any(|ek| expr_eq_gb(ek, k)))
            .cloned()
            .collect();
        let buckets = bucket_rows(rows, &key_exprs, ctx)?;
        let buckets = if buckets.is_empty() && key_exprs.is_empty() {
            vec![(Vec::new(), BucketRows::All(&[]))]
        } else {
            buckets
        };
        for (key_vals, bucket) in buckets {
            let mut active_pairs: Vec<(Expr, BqValue)> =
                key_exprs.iter().cloned().zip(key_vals).collect();
            append_alias_keys(&alias_map, &mut active_pairs);
            let mut rolled_full = rolled_up.clone();
            for (alias, target) in &alias_map {
                if rolled_up.iter().any(|r| expr_eq_gb(r, target)) {
                    rolled_full.push(Expr::Ident(Ident::unquoted(alias.clone())));
                }
            }
            if let Some(ref having) = select.having {
                let keys = GroupedKeys {
                    active: &active_pairs,
                    rolled_up: &rolled_full,
                    direct_select: &direct_select_keys,
                    select_aliases: Some(&alias_map),
                };
                let hval = eval_grouped_expr(having, bucket.as_slice(), &keys, ctx)?;
                if !super::exec_util::expect_bool_predicate(&hval, "HAVING")? {
                    continue;
                }
            }
            out.push(GroupedBucket {
                active_keys: active_pairs,
                rolled_up_keys: rolled_full,
                direct_select_keys: direct_select_keys.clone(),
                rows: bucket,
            });
        }
    }
    Ok(out)
}

pub(super) fn build_select_alias_map(select: &Select) -> BTreeMap<String, Expr> {
    build_select_alias_maps(select).0
}

fn build_select_alias_maps(select: &Select) -> (BTreeMap<String, Expr>, BTreeSet<String>) {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut raw: Vec<(String, Expr)> = Vec::new();
    for item in &select.projection {
        if let SelectItem::Expr { expr, alias } = item {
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
    }
    let mut map = BTreeMap::new();
    let mut ambiguous = BTreeSet::new();
    for (k, e) in raw {
        if counts.get(&k).copied().unwrap_or(0) == 1 {
            map.insert(k, e);
        } else {
            ambiguous.insert(k);
        }
    }
    (map, ambiguous)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Leaf expressions cannot reference ambiguous aliases or nested aggregate aliases"
)]
fn validate_having_alias_rules(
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
            if inside_agg && alias_map.get(&lower).is_some_and(expr_has_aggregate) {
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

fn is_ungroupable_value(val: &BqValue) -> bool {
    match val {
        BqValue::Array(_) | BqValue::Json(_) | BqValue::Geography(_) => true,
        BqValue::Struct(fields) => fields.iter().any(|f| is_ungroupable_value(&f.value)),
        BqValue::Null
        | BqValue::Bool(_)
        | BqValue::Int64(_)
        | BqValue::Float64(_)
        | BqValue::Numeric(_)
        | BqValue::BigNumeric(_)
        | BqValue::String(_)
        | BqValue::Bytes(_)
        | BqValue::Date(_)
        | BqValue::Datetime(_)
        | BqValue::Time(_)
        | BqValue::Timestamp(_)
        | BqValue::Interval(_)
        | BqValue::Range(_) => false,
    }
}

fn append_alias_keys(alias_map: &BTreeMap<String, Expr>, active_pairs: &mut Vec<(Expr, BqValue)>) {
    let mut extra = Vec::new();
    for (alias, target_expr) in alias_map {
        if let Some((_, val)) = active_pairs
            .iter()
            .find(|(k, _)| expr_eq_gb(k, target_expr))
        {
            let ident_expr = Expr::Ident(Ident::unquoted(alias.clone()));
            if !active_pairs.iter().any(|(k, _)| expr_eq_gb(k, &ident_expr)) {
                extra.push((ident_expr, val.clone()));
            }
        }
    }
    active_pairs.extend(extra);
}

fn bucket_rows<'a>(
    rows: &'a [EvalRow],
    key_exprs: &[Expr],
    ctx: &ExecContext<'_>,
) -> BqResult<BucketList<'a>> {
    if key_exprs.is_empty() {
        return Ok(if rows.is_empty() {
            Vec::new()
        } else {
            vec![(Vec::new(), BucketRows::All(rows))]
        });
    }
    let mut raw_buckets: Vec<(Vec<BqValue>, Vec<usize>)> = Vec::new();
    let mut index: std::collections::HashMap<u64, Vec<usize>> = std::collections::HashMap::new();
    for (row_idx, row) in rows.iter().enumerate() {
        let mut key_vals = Vec::with_capacity(key_exprs.len());
        for expr in key_exprs {
            let val = eval_expr(expr, row, ctx)?;
            if is_ungroupable_value(&val) {
                return Err(BqError::query(
                    "Grouping by expressions of type ARRAY/JSON/GEOGRAPHY is not allowed",
                ));
            }
            key_vals.push(val);
        }
        let h = super::exec_util::hash_value_slice(&key_vals);
        let cands = index.entry(h).or_default();
        let mut found_idx = None;
        for &b_idx in cands.iter() {
            if let Some((existing, _)) = raw_buckets.get(b_idx) {
                if existing.len() == key_vals.len()
                    && existing
                        .iter()
                        .zip(key_vals.iter())
                        .all(|(a, b)| values_distinct_eq(a, b).unwrap_or(false))
                {
                    found_idx = Some(b_idx);
                    break;
                }
            }
        }
        if let Some(b_idx) = found_idx {
            if let Some((_, bucket)) = raw_buckets.get_mut(b_idx) {
                bucket.push(row_idx);
            }
        } else {
            let new_idx = raw_buckets.len();
            raw_buckets.push((key_vals, vec![row_idx]));
            cands.push(new_idx);
        }
    }
    Ok(raw_buckets
        .into_iter()
        .map(|(k, indices)| {
            (
                k,
                BucketRows::Indexed {
                    all_rows: rows,
                    indices,
                },
            )
        })
        .collect())
}

pub(super) fn project_grouped_row(
    select: &Select,
    bucket: RowSlice<'_>,
    schema_row: &EvalRow,
    keys: &GroupedKeys<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<EvalRow> {
    let mut cols = Vec::new();
    let mut anon_idx = 0_usize;
    let effective_row = bucket.first().unwrap_or(schema_row);
    for item in &select.projection {
        match item {
            SelectItem::Expr { expr, alias } => {
                if let Expr::ExprStar(inner) = expr.as_ref() {
                    let val = eval_grouped_expr(inner, bucket, keys, ctx)?;
                    super::project::expand_struct_star_value(val, &mut cols, &mut anon_idx)?;
                    continue;
                }
                let val = eval_grouped_expr(expr, bucket, keys, ctx)?;
                let raw_ty = val.infer_type()?;
                let ty = if has_untyped_null(&raw_ty) {
                    merge_inferred_type(raw_ty, infer_expr_type(expr, effective_row, ctx))
                } else {
                    raw_ty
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
                cols.push(RowBinding {
                    qualifier: None,
                    name: std::sync::Arc::from(name),
                    ty,
                    value: val,
                });
            }
            SelectItem::Wildcard {
                qualifier,
                except,
                replace,
            } => {
                project_grouped_wildcard(
                    qualifier.as_ref(),
                    except,
                    replace,
                    bucket,
                    keys,
                    ctx,
                    &mut cols,
                )?;
            }
        }
    }
    Ok(EvalRow::new(cols))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Wildcard projection in grouped SELECT needs qualifier, exclusions, replacements, bucket, keys, context, and output"
)]
fn project_grouped_wildcard(
    qualifier: Option<&crate::ast::ObjectName>,
    except: &[Ident],
    replace: &[crate::ast::ReplaceItem],
    bucket: RowSlice<'_>,
    keys: &GroupedKeys<'_>,
    ctx: &ExecContext<'_>,
    cols: &mut Vec<RowBinding>,
) -> BqResult<()> {
    let sample = bucket.first().cloned().unwrap_or_default();
    let single_wc = Select {
        distinct: false,
        as_kind: None,
        projection: vec![SelectItem::Wildcard {
            qualifier: qualifier.cloned(),
            except: except.to_vec(),
            replace: replace.to_vec(),
        }],
        from: Vec::new(),
        where_clause: None,
        group_by: None,
        having: None,
        qualify: None,
        window: Vec::new(),
    };
    let qual_expr = qualifier.and_then(|q| {
        let parts = q.normalized_parts();
        match parts.as_slice() {
            [single] => Some(Expr::Ident(Ident::unquoted(single.clone()))),
            many if !many.is_empty() => Some(Expr::CompoundIdent(
                many.iter().map(|p| Ident::unquoted(p.clone())).collect(),
            )),
            _ => None,
        }
    });
    let qual_grouped = qual_expr.as_ref().is_some_and(|qe| {
        keys.active.iter().any(|(k, _)| expr_eq_gb(k, qe))
            || keys.rolled_up.iter().any(|k| expr_eq_gb(k, qe))
    });
    let expanded = project_eval_rows(&single_wc, std::slice::from_ref(&sample), ctx)?;
    if let Some(first) = expanded.into_iter().next() {
        for binding in first.to_bindings() {
            let replaced = replace
                .iter()
                .any(|r| r.alias.value.eq_ignore_ascii_case(binding.name.as_ref()));
            if !replaced && !qual_grouped {
                validate_grouped_star_col(&binding, qualifier, &sample, keys)?;
            }
            cols.push(binding);
        }
    }
    Ok(())
}

fn validate_grouped_star_col(
    binding: &RowBinding,
    qualifier: Option<&crate::ast::ObjectName>,
    sample: &EvalRow,
    keys: &GroupedKeys<'_>,
) -> BqResult<()> {
    let col_expr = Expr::Ident(Ident::unquoted(binding.name.as_ref()));
    let sample_qual = sample
        .schema
        .cols
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(binding.name.as_ref()))
        .and_then(|c| c.qualifier.as_deref());
    let qcol_expr = qualifier
        .map(|q| {
            let mut parts: Vec<Ident> = q
                .normalized_parts()
                .into_iter()
                .map(Ident::unquoted)
                .collect();
            parts.push(Ident::unquoted(binding.name.as_ref()));
            Expr::CompoundIdent(parts)
        })
        .or_else(|| {
            binding.qualifier.as_deref().or(sample_qual).map(|q| {
                Expr::CompoundIdent(vec![
                    Ident::unquoted(q),
                    Ident::unquoted(binding.name.as_ref()),
                ])
            })
        });
    let in_keys = keys.active.iter().any(|(k, _)| {
        expr_eq_gb(k, &col_expr) || qcol_expr.as_ref().is_some_and(|qc| expr_eq_gb(k, qc))
    }) || keys.rolled_up.iter().any(|k| {
        expr_eq_gb(k, &col_expr) || qcol_expr.as_ref().is_some_and(|qc| expr_eq_gb(k, qc))
    });
    if !in_keys {
        return Err(BqError::query(format!(
            "Star expansion expression references column {} which is neither grouped nor aggregated",
            binding.name
        )));
    }
    Ok(())
}
