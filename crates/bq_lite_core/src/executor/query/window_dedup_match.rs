use crate::ast::{
    BinaryOp, Expr, Ident, Literal, Select, SelectItem, SetExpr, TableFactor, TableWithJoins,
    WindowSpec,
};
use crate::executor::context::RowSchema;

use super::agg::select_uses_grouping;
use super::window::expr_has_window;

#[derive(Clone, Copy)]
pub(super) struct DedupSpec<'a> {
    pub(super) spec: &'a WindowSpec,
    pub(super) rn_proj_idx: Option<usize>,
}

pub(super) struct DerivedDedupMatch<'a> {
    pub(super) inner_select: &'a Select,
    pub(super) alias: Option<&'a Ident>,
    pub(super) dedup: DedupSpec<'a>,
    pub(super) rn_alias: &'a str,
    pub(super) only_rn_pred: bool,
}

/// Extracts the [`DedupSpec`] when `select.qualify` is strictly
/// `ROW_NUMBER() OVER (PARTITION BY ... ORDER BY ...) = 1` (or `1 = ROW_NUMBER() ...`),
/// or `<rn_alias> = 1` where `<rn_alias>` is a projected `ROW_NUMBER() OVER (...) AS <rn_alias>`,
/// and the rest of the `SELECT` has no other window functions, grouping, or `DISTINCT`.
pub(super) fn match_qualify_row_number_eq_one(select: &Select) -> Option<DedupSpec<'_>> {
    if select.distinct
        || select.as_kind.is_some()
        || select.from.is_empty()
        || select_uses_grouping(select)
    {
        return None;
    }
    let qualify = select.qualify.as_ref()?;
    let Expr::Binary {
        left: lhs,
        op: BinaryOp::Eq,
        right: rhs,
    } = unwrap_grouped(qualify)
    else {
        return None;
    };
    let target_expr = if is_int_one(rhs) {
        unwrap_grouped(lhs)
    } else if is_int_one(lhs) {
        unwrap_grouped(rhs)
    } else {
        return None;
    };

    if let Some(spec) = extract_row_number_spec(target_expr) {
        if projection_has_any_window_or_expr_star(select, None)
            || super::qualify_alias::spec_refs_select_alias(select, spec)
        {
            return None;
        }
        return Some(DedupSpec {
            spec,
            rn_proj_idx: None,
        });
    }

    if let Expr::Ident(id) = target_expr {
        let (rn_idx, spec, rn_alias) = find_single_projected_row_number(select)?;
        if id.value.eq_ignore_ascii_case(rn_alias) {
            return Some(DedupSpec {
                spec,
                rn_proj_idx: Some(rn_idx),
            });
        }
    }
    None
}

/// Matches `FROM (SELECT ..., ROW_NUMBER() OVER (...) AS rn FROM ...) [AS sub] WHERE [sub.]rn = 1 [AND ...]`.
pub(super) fn match_derived_rn_eq_one<'a>(
    from: &'a [TableWithJoins],
    where_clause: Option<&'a Expr>,
) -> Option<DerivedDedupMatch<'a>> {
    let pred = where_clause?;
    let [only] = from else {
        return None;
    };
    if !only.joins.is_empty() {
        return None;
    }
    let TableFactor::Derived { query, alias } = &only.relation else {
        return None;
    };
    if query.with.is_some()
        || !query.order_by.is_empty()
        || query.limit.is_some()
        || query.offset.is_some()
        || !query.pipe_ops.is_empty()
    {
        return None;
    }
    let SetExpr::Select(inner_select) = &query.body else {
        return None;
    };
    if inner_select.distinct
        || inner_select.as_kind.is_some()
        || inner_select.qualify.is_some()
        || inner_select.from.is_empty()
        || select_uses_grouping(inner_select)
    {
        return None;
    }
    let (rn_idx, spec, rn_alias) = find_single_projected_row_number(inner_select)?;
    let (found, has_other) =
        extract_rn_eq_one_conjunct(pred, alias.as_ref().map(|a| a.value.as_str()), rn_alias);
    if !found {
        return None;
    }
    Some(DerivedDedupMatch {
        inner_select,
        alias: alias.as_ref(),
        dedup: DedupSpec {
            spec,
            rn_proj_idx: Some(rn_idx),
        },
        rn_alias,
        only_rn_pred: !has_other,
    })
}

/// Returns `(proj_idx, window_spec, alias)` if `select.projection` contains exactly one
/// `ROW_NUMBER() OVER (...) AS <alias>` item, no other window functions, and no `ExprStar`.
pub(super) fn find_single_projected_row_number(
    select: &Select,
) -> Option<(usize, &WindowSpec, &str)> {
    let mut found: Option<(usize, &WindowSpec, &str)> = None;
    for (idx, item) in select.projection.iter().enumerate() {
        match item {
            SelectItem::Expr { expr, alias } => {
                if matches!(expr.as_ref(), Expr::ExprStar(_)) {
                    return None;
                }
                if let Some(spec) = extract_row_number_spec(unwrap_grouped(expr)) {
                    if found.is_some() {
                        return None;
                    }
                    let alias_name = alias.as_ref()?.value.as_str();
                    found = Some((idx, spec, alias_name));
                } else if expr_has_window(expr) {
                    return None;
                }
            }
            SelectItem::Wildcard { replace, .. } => {
                if replace.iter().any(|r| expr_has_window(&r.expr)) {
                    return None;
                }
            }
        }
    }
    found
}

fn projection_has_any_window_or_expr_star(select: &Select, skip_idx: Option<usize>) -> bool {
    select
        .projection
        .iter()
        .enumerate()
        .any(|(idx, item)| match item {
            _ if skip_idx == Some(idx) => false,
            SelectItem::Expr { expr, .. } => {
                matches!(expr.as_ref(), Expr::ExprStar(_)) || expr_has_window(expr)
            }
            SelectItem::Wildcard { replace, .. } => {
                replace.iter().any(|r| expr_has_window(&r.expr))
            }
        })
}

fn extract_row_number_spec(expr: &Expr) -> Option<&WindowSpec> {
    let Expr::Function(fc) = unwrap_grouped(expr) else {
        return None;
    };
    let is_row_number = fc.name.normalized_parts().len() == 1
        && fc
            .name
            .normalized_parts()
            .first()
            .is_some_and(|n| n.eq_ignore_ascii_case("ROW_NUMBER"));
    if !is_row_number || !fc.args.is_empty() || fc.distinct || fc.safe_prefix {
        return None;
    }
    let spec = fc.over.as_ref()?;
    if spec.window_name.is_some() || spec.frame.is_some() {
        return None;
    }
    Some(spec)
}

/// Checks if `expr` has a top-level `AND` conjunct `[sub_alias.]rn_alias = 1` (or `1 = ...`).
/// Returns `(found_rn_eq_one, has_other_conjuncts)`.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only top-level AND and Eq expressions match an rn = 1 conjunct"
)]
pub(super) fn extract_rn_eq_one_conjunct(
    expr: &Expr,
    sub_alias: Option<&str>,
    rn_alias: &str,
) -> (bool, bool) {
    match unwrap_grouped(expr) {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => {
            let (lf, lo) = extract_rn_eq_one_conjunct(left, sub_alias, rn_alias);
            let (rf, ro) = extract_rn_eq_one_conjunct(right, sub_alias, rn_alias);
            (lf || rf, lo || ro || !(lf && rf))
        }
        Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } => {
            let col_side = if is_int_one(right) {
                unwrap_grouped(left)
            } else if is_int_one(left) {
                unwrap_grouped(right)
            } else {
                return (false, true);
            };
            let matches_col = match col_side {
                Expr::Ident(id) => id.value.eq_ignore_ascii_case(rn_alias),
                Expr::CompoundIdent(parts) => match parts.as_slice() {
                    [q, c] => {
                        sub_alias.is_some_and(|a| q.value.eq_ignore_ascii_case(a))
                            && c.value.eq_ignore_ascii_case(rn_alias)
                    }
                    _ => false,
                },
                _ => false,
            };
            if matches_col {
                (true, false)
            } else {
                (false, true)
            }
        }
        _ => (false, true),
    }
}

/// Returns true when every projection item in `select` (other than `rn_proj_idx`) is a plain
/// wildcard without `REPLACE`, column identifier, or literal — so skipping row storage when only
/// counting partitions cannot suppress any runtime evaluation error.
pub(super) fn inner_proj_is_infallible(select: &Select, rn_proj_idx: Option<usize>) -> bool {
    select
        .projection
        .iter()
        .enumerate()
        .all(|(idx, item)| match item {
            _ if rn_proj_idx == Some(idx) => true,
            SelectItem::Wildcard { replace, .. } => replace.is_empty(),
            SelectItem::Expr { expr, .. } => matches!(
                unwrap_grouped(expr),
                Expr::Ident(_) | Expr::CompoundIdent(_) | Expr::Literal(_)
            ),
        })
}

/// Returns true when `select` is an ungrouped `COUNT(*)` / `COUNT(1)` query that never reads any
/// column from its input (beyond the `rn = 1` filter already enforced by deduplication).
pub(super) fn outer_is_pure_count_star(select: &Select) -> bool {
    if select.group_by.is_some() || select.having.is_some() || select.distinct {
        return false;
    }
    if select.projection.is_empty() {
        return false;
    }
    select.projection.iter().all(|item| {
        let SelectItem::Expr { expr, .. } = item else {
            return false;
        };
        let Expr::Function(fc) = unwrap_grouped(expr) else {
            return false;
        };
        let is_count = fc.name.normalized_parts().len() == 1
            && fc
                .name
                .normalized_parts()
                .first()
                .is_some_and(|n| n.eq_ignore_ascii_case("COUNT"));
        if !is_count || fc.distinct || fc.over.is_some() || fc.having.is_some() || fc.safe_prefix {
            return false;
        }
        match fc.args.as_slice() {
            [arg] => matches!(
                unwrap_grouped(&arg.expr),
                Expr::Star | Expr::Literal(Literal::Int(_))
            ),
            _ => false,
        }
    })
}

pub(super) fn unwrap_grouped(mut expr: &Expr) -> &Expr {
    while let Expr::Grouped(inner) = expr {
        expr = inner;
    }
    expr
}

pub(super) fn is_int_one(expr: &Expr) -> bool {
    matches!(unwrap_grouped(expr), Expr::Literal(Literal::Int(1)))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only simple expressions whose identifiers exist directly in the source schema qualify"
)]
pub(super) fn expr_idents_in_schema(expr: &Expr, schema: &RowSchema) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::PositionalParam(_) | Expr::SystemVar(_) => {
            true
        }
        Expr::Ident(id) => matches!(schema.lookup_ident_slot(&id.value), Ok(Some(_))),
        Expr::CompoundIdent(parts) => match parts.as_slice() {
            [q, c] => schema.lookup_qualified_slot(&q.value, &c.value).is_some(),
            _ => false,
        },
        Expr::Grouped(inner)
        | Expr::Unary { expr: inner, .. }
        | Expr::Is { expr: inner, .. }
        | Expr::FieldAccess { expr: inner, .. } => expr_idents_in_schema(inner, schema),
        Expr::Cast {
            expr: inner,
            format,
            time_zone,
            ..
        } => {
            expr_idents_in_schema(inner, schema)
                && format
                    .as_deref()
                    .is_none_or(|f| expr_idents_in_schema(f, schema))
                && time_zone
                    .as_deref()
                    .is_none_or(|tz| expr_idents_in_schema(tz, schema))
        }
        Expr::Binary { left, right, .. } => {
            expr_idents_in_schema(left, schema) && expr_idents_in_schema(right, schema)
        }
        Expr::Function(fc) => {
            fc.over.is_none()
                && fc
                    .args
                    .iter()
                    .all(|a| expr_idents_in_schema(&a.expr, schema))
        }
        _ => expr_idents_in_schema_compound(expr, schema),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only compound scalar expressions whose identifiers exist directly in schema qualify"
)]
fn expr_idents_in_schema_compound(expr: &Expr, schema: &RowSchema) -> bool {
    match expr {
        Expr::StructLiteral { fields, .. } => fields
            .iter()
            .all(|f| expr_idents_in_schema(&f.expr, schema)),
        Expr::ArrayLiteral { elements, .. } => {
            elements.iter().all(|e| expr_idents_in_schema(e, schema))
        }
        Expr::Subscript {
            expr: inner, index, ..
        } => expr_idents_in_schema(inner, schema) && expr_idents_in_schema(index, schema),
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            expr_idents_in_schema(inner, schema)
                && expr_idents_in_schema(low, schema)
                && expr_idents_in_schema(high, schema)
        }
        Expr::Like {
            expr: inner,
            pattern,
            ..
        } => expr_idents_in_schema(inner, schema) && expr_idents_in_schema(pattern, schema),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand
                .as_deref()
                .is_none_or(|o| expr_idents_in_schema(o, schema))
                && whens.iter().all(|w| {
                    expr_idents_in_schema(&w.condition, schema)
                        && expr_idents_in_schema(&w.result, schema)
                })
                && else_result
                    .as_deref()
                    .is_none_or(|e| expr_idents_in_schema(e, schema))
        }
        Expr::Extract {
            expr: inner,
            time_zone,
            ..
        } => {
            expr_idents_in_schema(inner, schema)
                && time_zone
                    .as_deref()
                    .is_none_or(|tz| expr_idents_in_schema(tz, schema))
        }
        Expr::In {
            expr: inner,
            target,
            ..
        } => {
            expr_idents_in_schema(inner, schema)
                && match target {
                    crate::ast::InTarget::List(items) => {
                        items.iter().all(|i| expr_idents_in_schema(i, schema))
                    }
                    crate::ast::InTarget::Unnest(u) => expr_idents_in_schema(u, schema),
                    crate::ast::InTarget::Subquery(_) => false,
                }
        }
        _ => false,
    }
}
