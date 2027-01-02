use std::collections::BTreeSet;

use crate::ast::{
    Expr, InTarget, JoinConstraint, PipeOp, Query, Select, SelectItem, SetExpr, TableFactor,
    TableWithJoins,
};
use crate::error::{BqError, BqResult};

use super::correlated_scope::{
    analyze_from_sources, analyze_query_sources, collect_from_aliases, query_outer_filters,
    visible_ctes, CteMap,
};

const UNSUPPORTED_CORRELATED_SUBQUERY_MSG: &str = "Correlated subqueries that reference other tables are not supported unless they can be de-correlated, such as by transforming them into an efficient JOIN.";

pub(super) fn validate_correlated_subqueries(query: &Query) -> BqResult<()> {
    let cte_defs = CteMap::new();
    let outer_aliases = BTreeSet::new();
    validate_query(query, &cte_defs, &outer_aliases)
}

fn validate_query<'a>(
    query: &'a Query,
    parent_ctes: &CteMap<'a>,
    outer_aliases: &BTreeSet<String>,
) -> BqResult<()> {
    let mut ctes = parent_ctes.clone();
    if let Some(ref with) = query.with {
        for cte in &with.ctes {
            validate_query(&cte.query, &ctes, outer_aliases)?;
            ctes.insert(cte.name.value.to_ascii_lowercase(), &cte.query);
        }
    }
    validate_set_expr(&query.body, &ctes, outer_aliases)?;
    for ob in &query.order_by {
        validate_expr(&ob.expr, &ctes, outer_aliases)?;
    }
    if let Some(ref lim) = query.limit {
        validate_expr(lim, &ctes, outer_aliases)?;
    }
    if let Some(ref off) = query.offset {
        validate_expr(off, &ctes, outer_aliases)?;
    }
    for op in &query.pipe_ops {
        validate_pipe_op(op, &ctes, outer_aliases)?;
    }
    Ok(())
}

fn validate_pipe_op<'a>(
    op: &'a PipeOp,
    ctes: &CteMap<'a>,
    outer_aliases: &BTreeSet<String>,
) -> BqResult<()> {
    match op {
        PipeOp::Where(e) => validate_expr(e, ctes, outer_aliases),
        PipeOp::Select { items, .. }
        | PipeOp::Extend { items, .. }
        | PipeOp::Window { items, .. } => {
            for item in items {
                validate_select_item(item, ctes, outer_aliases)?;
            }
            Ok(())
        }
        PipeOp::Set(pairs) => {
            for (_, e) in pairs {
                validate_expr(e, ctes, outer_aliases)?;
            }
            Ok(())
        }
        PipeOp::Join(j) => {
            validate_table_factor(&j.relation, ctes, outer_aliases)?;
            if let JoinConstraint::On(ref e) = j.constraint {
                validate_expr(e, ctes, outer_aliases)?;
            }
            Ok(())
        }
        PipeOp::SetOp { queries, .. } => {
            for q in queries {
                validate_query(q, ctes, outer_aliases)?;
            }
            Ok(())
        }
        PipeOp::With(with_ctes) => {
            let mut local = ctes.clone();
            for c in with_ctes {
                validate_query(&c.query, &local, outer_aliases)?;
                local.insert(c.name.value.to_ascii_lowercase(), &c.query);
            }
            Ok(())
        }
        PipeOp::Drop(_)
        | PipeOp::Rename(_)
        | PipeOp::Aggregate { .. }
        | PipeOp::OrderBy(_)
        | PipeOp::Limit { .. }
        | PipeOp::As(_)
        | PipeOp::Distinct
        | PipeOp::Pivot { .. }
        | PipeOp::Unpivot { .. }
        | PipeOp::TableSample { .. } => Ok(()),
    }
}

fn validate_set_expr<'a>(
    expr: &'a SetExpr,
    ctes: &CteMap<'a>,
    outer_aliases: &BTreeSet<String>,
) -> BqResult<()> {
    match expr {
        SetExpr::Select(sel) => validate_select(sel, ctes, outer_aliases),
        SetExpr::Query(q) => validate_query(q, ctes, outer_aliases),
        SetExpr::SetOperation { left, right, .. } => {
            validate_set_expr(left, ctes, outer_aliases)?;
            validate_set_expr(right, ctes, outer_aliases)
        }
        SetExpr::Values(rows) => {
            for row in rows {
                for e in row {
                    validate_expr(e, ctes, outer_aliases)?;
                }
            }
            Ok(())
        }
    }
}

fn validate_select<'a>(
    sel: &'a Select,
    ctes: &CteMap<'a>,
    outer_aliases: &BTreeSet<String>,
) -> BqResult<()> {
    for twj in &sel.from {
        validate_table_with_joins(twj, ctes, outer_aliases)?;
    }

    let mut scope_aliases = outer_aliases.clone();
    collect_from_aliases(&sel.from, &mut scope_aliases);

    for item in &sel.projection {
        validate_select_item(item, ctes, &scope_aliases)?;
    }
    if let Some(ref w) = sel.where_clause {
        validate_expr(w, ctes, &scope_aliases)?;
    }
    if let Some(ref h) = sel.having {
        validate_expr(h, ctes, &scope_aliases)?;
    }
    if let Some(ref q) = sel.qualify {
        validate_expr(q, ctes, &scope_aliases)?;
    }
    Ok(())
}

fn validate_table_with_joins<'a>(
    twj: &'a TableWithJoins,
    ctes: &CteMap<'a>,
    outer_aliases: &BTreeSet<String>,
) -> BqResult<()> {
    validate_table_factor(&twj.relation, ctes, outer_aliases)?;
    for join in &twj.joins {
        validate_table_factor(&join.relation, ctes, outer_aliases)?;
        if let JoinConstraint::On(ref on_expr) = join.constraint {
            validate_expr(on_expr, ctes, outer_aliases)?;
        }
    }
    Ok(())
}

fn validate_table_factor<'a>(
    tf: &'a TableFactor,
    ctes: &CteMap<'a>,
    outer_aliases: &BTreeSet<String>,
) -> BqResult<()> {
    match tf {
        TableFactor::Derived { query, .. } => validate_query(query, ctes, outer_aliases),
        TableFactor::Unnest { expr, .. } => validate_expr(expr, ctes, outer_aliases),
        TableFactor::Pivot { source, .. }
        | TableFactor::Unpivot { source, .. }
        | TableFactor::TableSample { source, .. } => {
            validate_table_factor(source, ctes, outer_aliases)
        }
        TableFactor::NestedJoin(twj) => validate_table_with_joins(twj, ctes, outer_aliases),
        TableFactor::Table { .. } | TableFactor::TableFunction { .. } => Ok(()),
    }
}

fn validate_select_item<'a>(
    item: &'a SelectItem,
    ctes: &CteMap<'a>,
    outer_aliases: &BTreeSet<String>,
) -> BqResult<()> {
    match item {
        SelectItem::Expr { expr, .. } => validate_expr(expr, ctes, outer_aliases),
        SelectItem::Wildcard { replace, .. } => {
            for r in replace {
                validate_expr(&r.expr, ctes, outer_aliases)?;
            }
            Ok(())
        }
    }
}

fn validate_pair<'a>(
    a: &'a Expr,
    b: &'a Expr,
    ctes: &CteMap<'a>,
    outer: &BTreeSet<String>,
) -> BqResult<()> {
    validate_expr(a, ctes, outer)?;
    validate_expr(b, ctes, outer)
}

fn validate_expr<'a>(
    expr: &'a Expr,
    ctes: &CteMap<'a>,
    outer_aliases: &BTreeSet<String>,
) -> BqResult<()> {
    match expr {
        Expr::Exists(subq) | Expr::Subquery(subq) | Expr::ArraySubquery(subq) => {
            check_subquery_decorrelation(subq, ctes, outer_aliases)?;
            validate_query(subq, ctes, outer_aliases)
        }
        Expr::In { expr, target, .. } | Expr::LikeQuantified { expr, target, .. } => {
            validate_expr(expr, ctes, outer_aliases)?;
            validate_in_target(target, ctes, outer_aliases)
        }
        Expr::Binary { left, right, .. } => validate_pair(left, right, ctes, outer_aliases),
        Expr::Like { expr, pattern, .. } => validate_pair(expr, pattern, ctes, outer_aliases),
        Expr::Subscript { expr, index, .. } => validate_pair(expr, index, ctes, outer_aliases),
        Expr::RangeLiteral { start, end, .. } => validate_pair(start, end, ctes, outer_aliases),
        Expr::Unary { expr, .. }
        | Expr::Is { expr, .. }
        | Expr::Grouped(expr)
        | Expr::ExprStar(expr)
        | Expr::FieldAccess { expr, .. }
        | Expr::Extract { expr, .. }
        | Expr::Interval { value: expr, .. }
        | Expr::Lambda { body: expr, .. } => validate_expr(expr, ctes, outer_aliases),
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_pair(expr, low, ctes, outer_aliases)?;
            validate_expr(high, ctes, outer_aliases)
        }
        Expr::Cast { expr, format, .. } => {
            validate_expr(expr, ctes, outer_aliases)?;
            format
                .as_deref()
                .map_or(Ok(()), |f| validate_expr(f, ctes, outer_aliases))
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => validate_case_expr(
            operand.as_deref(),
            whens,
            else_result.as_deref(),
            ctes,
            outer_aliases,
        ),
        Expr::Function(fc) => fc
            .args
            .iter()
            .try_for_each(|a| validate_expr(&a.expr, ctes, outer_aliases)),
        Expr::ArrayLiteral { elements, .. } => elements
            .iter()
            .try_for_each(|el| validate_expr(el, ctes, outer_aliases)),
        Expr::StructLiteral { fields, .. } => fields
            .iter()
            .try_for_each(|f| validate_expr(&f.expr, ctes, outer_aliases)),
        Expr::WithExpr { bindings, body } => {
            bindings
                .iter()
                .try_for_each(|(_, e)| validate_expr(e, ctes, outer_aliases))?;
            validate_expr(body, ctes, outer_aliases)
        }
        Expr::Literal(_)
        | Expr::Ident(_)
        | Expr::CompoundIdent(_)
        | Expr::Parameter(_)
        | Expr::PositionalParam(_)
        | Expr::SystemVar(_)
        | Expr::Star
        | Expr::QualifiedStar(_) => Ok(()),
    }
}

fn validate_in_target<'a>(
    target: &'a InTarget,
    ctes: &CteMap<'a>,
    outer_aliases: &BTreeSet<String>,
) -> BqResult<()> {
    match target {
        InTarget::List(items) => {
            for it in items {
                validate_expr(it, ctes, outer_aliases)?;
            }
            Ok(())
        }
        InTarget::Subquery(subq) => {
            check_subquery_decorrelation(subq, ctes, outer_aliases)?;
            validate_query(subq, ctes, outer_aliases)
        }
        InTarget::Unnest(e) => validate_expr(e, ctes, outer_aliases),
    }
}

fn validate_case_expr<'a>(
    operand: Option<&'a Expr>,
    whens: &'a [crate::ast::WhenBranch],
    else_result: Option<&'a Expr>,
    ctes: &CteMap<'a>,
    outer_aliases: &BTreeSet<String>,
) -> BqResult<()> {
    if let Some(op) = operand {
        validate_expr(op, ctes, outer_aliases)?;
    }
    for w in whens {
        validate_expr(&w.condition, ctes, outer_aliases)?;
        validate_expr(&w.result, ctes, outer_aliases)?;
    }
    if let Some(el) = else_result {
        validate_expr(el, ctes, outer_aliases)?;
    }
    Ok(())
}

/// `BigQuery` cannot filter the groups of a table that is joined to an array by the outer row. The
/// groups of the subquery itself are made after the filter in `WHERE`.
fn check_subquery_decorrelation<'a>(
    subq: &'a Query,
    ctes: &CteMap<'a>,
    outer_aliases: &BTreeSet<String>,
) -> BqResult<()> {
    if outer_aliases.is_empty() {
        return Ok(());
    }
    let filters = query_outer_filters(subq, outer_aliases, ctes);
    let is_refused = match &subq.body {
        SetExpr::Select(select) => {
            let sources = analyze_from_sources(
                &select.from,
                &visible_ctes(subq, ctes),
                &mut BTreeSet::new(),
            );
            let filters_groups =
                filters.groups && sources.grouped().has_grouped_table_joined_to_array();
            // Joined to another table, `BigQuery` runs it in most cases.
            let is_joined =
                select.from.len() > 1 || select.from.iter().any(|table| !table.joins.is_empty());
            let filters_rows = filters.rows
                && ((!is_joined && sources.has_grouped_table_joined_to_array())
                    || (select.having.is_some() && sources.has_array_join()));
            filters_groups || filters_rows
        }
        SetExpr::Query(_) | SetExpr::SetOperation { .. } | SetExpr::Values(_) => {
            (filters.rows || filters.groups)
                && analyze_query_sources(subq, ctes, &mut BTreeSet::new())
                    .has_grouped_table_joined_to_array()
        }
    };
    if is_refused {
        return Err(BqError::query(UNSUPPORTED_CORRELATED_SUBQUERY_MSG));
    }
    Ok(())
}
