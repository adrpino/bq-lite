use std::collections::BTreeSet;

use crate::ast::{
    Cte, Expr, GroupByClause, GroupByItem, InTarget, JoinConstraint, PipeOp, Query, Select,
    SelectItem, SetExpr, TableFactor, TableWithJoins,
};

use super::agg::select_uses_grouping;
use super::window::select_has_windows;
use super::window_dedup_match::{
    extract_rn_eq_one_conjunct, find_single_projected_row_number, match_qualify_row_number_eq_one,
};

#[derive(Clone, Copy)]
enum InlineKind<'a> {
    WindowRn { rn_alias: &'a str },
    StreamableExp,
}

/// Rewrites single-use non-recursive CTEs that participate in a `ROW_NUMBER() = 1` deduplication
/// pipeline into inline derived subqueries so `WindowDedupPlan` and `StreamedFrom` can stream them
/// without eagerly materializing the full CTE in RAM.
///
/// Returns `None` (without cloning `query`) when no CTE qualifies.
pub(super) fn inline_single_use_dedup_ctes(query: &Query) -> Option<Query> {
    let with = query.with.as_ref()?;
    if with.recursive || with.ctes.is_empty() {
        return None;
    }
    let mut seen = BTreeSet::new();
    for c in &with.ctes {
        if !seen.insert(c.name.value.to_ascii_lowercase()) {
            return None;
        }
    }
    if !with.ctes.iter().any(|c| classify_cte(c).is_some()) {
        return None;
    }

    let mut rewritten = query.clone();
    let mut changed = false;
    let mut idx = rewritten.with.as_ref().map_or(0, |w| w.ctes.len());
    while idx > 0 {
        idx -= 1;
        let can_inline = {
            let Some(ref w) = rewritten.with else {
                break;
            };
            let Some(cte) = w.ctes.get(idx) else {
                continue;
            };
            let Some(kind) = classify_cte(cte) else {
                continue;
            };
            let key = cte.name.value.to_ascii_lowercase();
            let refs = count_refs_after(&rewritten, idx, &key);
            if refs != 1 {
                continue;
            }
            let kind_owned = match kind {
                InlineKind::WindowRn { rn_alias } => Some(rn_alias.to_owned()),
                InlineKind::StreamableExp => None,
            };
            Some((key, kind_owned))
        };
        let Some((key, rn_alias_opt)) = can_inline else {
            continue;
        };
        let Some(ref mut w) = rewritten.with else {
            break;
        };
        let cte = w.ctes.remove(idx);
        let inlined =
            try_inline_into_after(&mut rewritten, idx, &key, rn_alias_opt.as_deref(), &cte);
        if inlined {
            changed = true;
        } else if let Some(ref mut w_back) = rewritten.with {
            w_back.ctes.insert(idx, cte);
        }
    }

    if !changed {
        return None;
    }
    if rewritten.with.as_ref().is_some_and(|w| w.ctes.is_empty()) {
        rewritten.with = None;
    }
    Some(rewritten)
}

fn classify_cte(cte: &Cte) -> Option<InlineKind<'_>> {
    if !cte.columns.is_empty()
        || cte.query.with.is_some()
        || !cte.query.order_by.is_empty()
        || cte.query.limit.is_some()
        || cte.query.offset.is_some()
        || !cte.query.pipe_ops.is_empty()
    {
        return None;
    }
    let SetExpr::Select(sel) = &cte.query.body else {
        return None;
    };
    if sel.distinct || sel.as_kind.is_some() || sel.qualify.is_some() || sel.from.is_empty() {
        return None;
    }
    if select_uses_grouping(sel) {
        return None;
    }
    if let Some((_, _, rn_alias)) = find_single_projected_row_number(sel) {
        return Some(InlineKind::WindowRn { rn_alias });
    }
    if !select_has_windows(sel) {
        return Some(InlineKind::StreamableExp);
    }
    None
}

fn try_inline_into_after(
    query: &mut Query,
    after_idx: usize,
    target_lower: &str,
    rn_alias: Option<&str>,
    cte: &Cte,
) -> bool {
    if let Some(ref mut w) = query.with {
        for later in w.ctes.iter_mut().skip(after_idx) {
            if later.query.with.is_none()
                && try_inline_in_set_expr(&mut later.query.body, target_lower, rn_alias, cte)
            {
                return true;
            }
        }
    }
    try_inline_in_set_expr(&mut query.body, target_lower, rn_alias, cte)
}

fn try_inline_in_set_expr(
    body: &mut SetExpr,
    target_lower: &str,
    rn_alias: Option<&str>,
    cte: &Cte,
) -> bool {
    match body {
        SetExpr::Select(sel) => try_inline_in_select(sel, target_lower, rn_alias, cte),
        SetExpr::Query(q) => {
            q.with.is_none() && try_inline_in_set_expr(&mut q.body, target_lower, rn_alias, cte)
        }
        SetExpr::SetOperation { left, right, .. } => {
            try_inline_in_set_expr(left, target_lower, rn_alias, cte)
                || try_inline_in_set_expr(right, target_lower, rn_alias, cte)
        }
        SetExpr::Values(_) => false,
    }
}

fn try_inline_in_select(
    sel: &mut Select,
    target_lower: &str,
    rn_alias: Option<&str>,
    cte: &Cte,
) -> bool {
    let is_window_consumer = rn_alias.is_none()
        && (find_single_projected_row_number(sel).is_some()
            || match_qualify_row_number_eq_one(sel).is_some());
    if let [only] = sel.from.as_mut_slice() {
        if only.joins.is_empty() {
            if let TableFactor::Table {
                name,
                alias,
                system_time: None,
                tablesample_percent: None,
            } = &only.relation
            {
                let matches_name = matches!(
                    name.normalized_parts().as_slice(),
                    [single] if single.eq_ignore_ascii_case(target_lower)
                );
                if matches_name {
                    let consumer_ok = match rn_alias {
                        Some(rn) => sel.where_clause.as_ref().is_some_and(|pred| {
                            let eff_alias = alias
                                .as_ref()
                                .map_or(cte.name.value.as_str(), |a| a.value.as_str());
                            let (found, _) = extract_rn_eq_one_conjunct(pred, Some(eff_alias), rn);
                            found
                        }),
                        None => is_window_consumer,
                    };
                    if consumer_ok {
                        let derived_alias = alias.clone().unwrap_or_else(|| cte.name.clone());
                        only.relation = TableFactor::Derived {
                            query: cte.query.clone(),
                            alias: Some(derived_alias),
                        };
                        return true;
                    }
                    return false;
                }
            }
            if let TableFactor::Derived { query, .. } = &mut only.relation {
                if query.with.is_none()
                    && try_inline_in_set_expr(&mut query.body, target_lower, rn_alias, cte)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn count_refs_after(query: &Query, cte_idx: usize, target_lower: &str) -> usize {
    let mut count = 0;
    if let Some(ref w) = query.with {
        for later in w.ctes.iter().skip(cte_idx + 1) {
            count += count_refs_query(&later.query, target_lower);
        }
    }
    count += count_refs_set_expr(&query.body, target_lower);
    for ob in &query.order_by {
        count += count_refs_expr(&ob.expr, target_lower);
    }
    if let Some(ref lim) = query.limit {
        count += count_refs_expr(lim, target_lower);
    }
    if let Some(ref off) = query.offset {
        count += count_refs_expr(off, target_lower);
    }
    for op in &query.pipe_ops {
        count += count_refs_pipe_op(op, target_lower);
    }
    count
}

fn count_refs_query(query: &Query, target_lower: &str) -> usize {
    let mut count = 0;
    if let Some(ref w) = query.with {
        for c in &w.ctes {
            count += count_refs_query(&c.query, target_lower);
        }
    }
    count += count_refs_set_expr(&query.body, target_lower);
    for ob in &query.order_by {
        count += count_refs_expr(&ob.expr, target_lower);
    }
    if let Some(ref lim) = query.limit {
        count += count_refs_expr(lim, target_lower);
    }
    if let Some(ref off) = query.offset {
        count += count_refs_expr(off, target_lower);
    }
    for op in &query.pipe_ops {
        count += count_refs_pipe_op(op, target_lower);
    }
    count
}

fn count_refs_set_expr(expr: &SetExpr, target_lower: &str) -> usize {
    match expr {
        SetExpr::Select(sel) => count_refs_select(sel, target_lower),
        SetExpr::Query(q) => count_refs_query(q, target_lower),
        SetExpr::SetOperation { left, right, .. } => {
            count_refs_set_expr(left, target_lower) + count_refs_set_expr(right, target_lower)
        }
        SetExpr::Values(rows) => rows
            .iter()
            .flat_map(|r| r.iter())
            .map(|e| count_refs_expr(e, target_lower))
            .sum(),
    }
}

fn count_refs_select(sel: &Select, target_lower: &str) -> usize {
    let mut count = 0;
    for twj in &sel.from {
        count += count_refs_twj(twj, target_lower);
    }
    for item in &sel.projection {
        count += count_refs_select_item(item, target_lower);
    }
    if let Some(ref w) = sel.where_clause {
        count += count_refs_expr(w, target_lower);
    }
    if let Some(GroupByClause::Items(ref items)) = sel.group_by {
        for g in items {
            count += count_refs_group_by(g, target_lower);
        }
    }
    if let Some(ref h) = sel.having {
        count += count_refs_expr(h, target_lower);
    }
    if let Some(ref q) = sel.qualify {
        count += count_refs_expr(q, target_lower);
    }
    count
}

fn count_refs_select_item(item: &SelectItem, target_lower: &str) -> usize {
    match item {
        SelectItem::Expr { expr, .. } => count_refs_expr(expr, target_lower),
        SelectItem::Wildcard { replace, .. } => replace
            .iter()
            .map(|r| count_refs_expr(&r.expr, target_lower))
            .sum(),
    }
}

fn count_refs_group_by(g: &GroupByItem, target_lower: &str) -> usize {
    match g {
        GroupByItem::Expr(e) => count_refs_expr(e, target_lower),
        GroupByItem::Tuple(es) => es.iter().map(|e| count_refs_expr(e, target_lower)).sum(),
        GroupByItem::Rollup(groups) | GroupByItem::Cube(groups) => groups
            .iter()
            .flat_map(|grp| grp.iter())
            .map(|e| count_refs_expr(e, target_lower))
            .sum(),
        GroupByItem::GroupingSets(items) => items
            .iter()
            .map(|inner| count_refs_group_by(inner, target_lower))
            .sum(),
    }
}

fn count_refs_twj(twj: &TableWithJoins, target_lower: &str) -> usize {
    let mut count = count_refs_factor(&twj.relation, target_lower);
    for j in &twj.joins {
        count += count_refs_factor(&j.relation, target_lower);
        if let JoinConstraint::On(ref e) = j.constraint {
            count += count_refs_expr(e, target_lower);
        }
    }
    count
}

fn count_refs_factor(factor: &TableFactor, target_lower: &str) -> usize {
    match factor {
        TableFactor::Table { name, .. } => usize::from(matches!(
            name.normalized_parts().as_slice(),
            [single] if single.eq_ignore_ascii_case(target_lower)
        )),
        TableFactor::Derived { query, .. } => count_refs_query(query, target_lower),
        TableFactor::Unnest { expr, .. } => count_refs_expr(expr, target_lower),
        TableFactor::NestedJoin(inner) => count_refs_twj(inner, target_lower),
        TableFactor::Pivot { source, .. }
        | TableFactor::Unpivot { source, .. }
        | TableFactor::TableSample { source, .. } => count_refs_factor(source, target_lower),
        TableFactor::TableFunction { args, .. } => args
            .iter()
            .map(|a| count_refs_expr(&a.expr, target_lower))
            .sum(),
    }
}

fn count_refs_pipe_op(op: &PipeOp, target_lower: &str) -> usize {
    match op {
        PipeOp::Where(e) => count_refs_expr(e, target_lower),
        PipeOp::Select { items, .. }
        | PipeOp::Extend { items, .. }
        | PipeOp::Window { items, .. } => items
            .iter()
            .map(|i| count_refs_select_item(i, target_lower))
            .sum(),
        PipeOp::Set(pairs) => pairs
            .iter()
            .map(|(_, e)| count_refs_expr(e, target_lower))
            .sum(),
        PipeOp::Aggregate { aggs, group_by, .. } => {
            let a: usize = aggs
                .iter()
                .map(|x| count_refs_select_item(&x.item, target_lower))
                .sum();
            let g: usize = group_by
                .iter()
                .map(|x| count_refs_group_by(&x.item, target_lower))
                .sum();
            a + g
        }
        PipeOp::OrderBy(obs) => obs
            .iter()
            .map(|ob| count_refs_expr(&ob.expr, target_lower))
            .sum(),
        PipeOp::Limit { limit, offset } => {
            limit
                .as_ref()
                .map_or(0, |e| count_refs_expr(e, target_lower))
                + offset
                    .as_ref()
                    .map_or(0, |e| count_refs_expr(e, target_lower))
        }
        PipeOp::Join(j) => {
            let mut c = count_refs_factor(&j.relation, target_lower);
            if let JoinConstraint::On(ref e) = j.constraint {
                c += count_refs_expr(e, target_lower);
            }
            c
        }
        PipeOp::SetOp { queries, .. } => queries
            .iter()
            .map(|q| count_refs_query(q, target_lower))
            .sum(),
        PipeOp::With(ctes) => ctes
            .iter()
            .map(|c| count_refs_query(&c.query, target_lower))
            .sum(),
        PipeOp::TableSample { amount, .. } => count_refs_expr(amount, target_lower),
        PipeOp::Drop(_)
        | PipeOp::Rename(_)
        | PipeOp::As(_)
        | PipeOp::Distinct
        | PipeOp::Pivot { .. }
        | PipeOp::Unpivot { .. } => 0,
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Non-compound leaf expressions contain no nested table references"
)]
fn count_refs_expr(expr: &Expr, target_lower: &str) -> usize {
    match expr {
        Expr::Subquery(q) | Expr::ArraySubquery(q) | Expr::Exists(q) => {
            count_refs_query(q, target_lower)
        }
        Expr::In {
            expr: inner,
            target,
            ..
        } => {
            let base = count_refs_expr(inner, target_lower);
            base + match target {
                InTarget::Subquery(q) => count_refs_query(q, target_lower),
                InTarget::List(items) => {
                    items.iter().map(|i| count_refs_expr(i, target_lower)).sum()
                }
                InTarget::Unnest(u) => count_refs_expr(u, target_lower),
            }
        }
        Expr::Binary { left, right, .. } => {
            count_refs_expr(left, target_lower) + count_refs_expr(right, target_lower)
        }
        Expr::Unary { expr: inner, .. }
        | Expr::Grouped(inner)
        | Expr::Is { expr: inner, .. }
        | Expr::FieldAccess { expr: inner, .. }
        | Expr::ExprStar(inner) => count_refs_expr(inner, target_lower),
        Expr::Cast {
            expr: inner,
            format,
            time_zone,
            ..
        } => {
            count_refs_expr(inner, target_lower)
                + format
                    .as_deref()
                    .map_or(0, |f| count_refs_expr(f, target_lower))
                + time_zone
                    .as_deref()
                    .map_or(0, |tz| count_refs_expr(tz, target_lower))
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            count_refs_expr(inner, target_lower)
                + count_refs_expr(low, target_lower)
                + count_refs_expr(high, target_lower)
        }
        Expr::Like {
            expr: inner,
            pattern,
            ..
        } => count_refs_expr(inner, target_lower) + count_refs_expr(pattern, target_lower),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand
                .as_deref()
                .map_or(0, |o| count_refs_expr(o, target_lower))
                + whens
                    .iter()
                    .map(|w| {
                        count_refs_expr(&w.condition, target_lower)
                            + count_refs_expr(&w.result, target_lower)
                    })
                    .sum::<usize>()
                + else_result
                    .as_deref()
                    .map_or(0, |e| count_refs_expr(e, target_lower))
        }
        Expr::Function(fc) => count_refs_function(fc, target_lower),
        _ => count_refs_expr_compound(expr, target_lower),
    }
}

fn count_refs_function(fc: &crate::ast::FunctionCall, target_lower: &str) -> usize {
    let mut c: usize = fc
        .args
        .iter()
        .map(|a| count_refs_expr(&a.expr, target_lower))
        .sum();
    for ob in &fc.order_by {
        c += count_refs_expr(&ob.expr, target_lower);
    }
    if let Some(ref lim) = fc.limit {
        c += count_refs_expr(lim, target_lower);
    }
    if let Some(ref h) = fc.having {
        c += count_refs_expr(&h.1, target_lower);
    }
    if let Some(ref ov) = fc.over {
        for p in &ov.partition_by {
            c += count_refs_expr(p, target_lower);
        }
        for o in &ov.order_by {
            c += count_refs_expr(&o.expr, target_lower);
        }
    }
    c
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Leaf expressions contain no nested table references"
)]
fn count_refs_expr_compound(expr: &Expr, target_lower: &str) -> usize {
    match expr {
        Expr::ArrayLiteral { elements, .. } => elements
            .iter()
            .map(|e| count_refs_expr(e, target_lower))
            .sum(),
        Expr::StructLiteral { fields, .. } => fields
            .iter()
            .map(|f| count_refs_expr(&f.expr, target_lower))
            .sum(),
        Expr::Subscript {
            expr: inner, index, ..
        } => count_refs_expr(inner, target_lower) + count_refs_expr(index, target_lower),
        Expr::Extract {
            expr: inner,
            time_zone,
            ..
        } => {
            count_refs_expr(inner, target_lower)
                + time_zone
                    .as_deref()
                    .map_or(0, |tz| count_refs_expr(tz, target_lower))
        }
        _ => 0,
    }
}
