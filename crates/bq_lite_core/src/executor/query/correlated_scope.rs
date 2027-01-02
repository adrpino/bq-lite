use std::collections::{BTreeMap, BTreeSet};

use crate::ast::{Expr, InTarget, Query, Select, SelectItem, SetExpr, TableFactor, TableWithJoins};

use super::agg::select_uses_grouping;

pub(super) type CteMap<'a> = BTreeMap<String, &'a Query>;

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct SourceFeatures(u8);

impl SourceFeatures {
    const BASE_TABLE: u8 = 1 << 0;
    const UNNEST: u8 = 1 << 1;
    const UNNEST_TABLE_JOIN: u8 = 1 << 2;
    const AGG_OVER_UNNEST_TABLE_JOIN: u8 = 1 << 3;

    const fn base_table() -> Self {
        Self(Self::BASE_TABLE)
    }

    const fn unnest() -> Self {
        Self(Self::UNNEST)
    }

    const fn has(self, flag: u8) -> bool {
        (self.0 & flag) != 0
    }

    pub(super) const fn has_agg_over_unnest_table_join(self) -> bool {
        self.has(Self::AGG_OVER_UNNEST_TABLE_JOIN)
    }

    const fn merge(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    const fn join_with(self, other: Self) -> Self {
        let joined = (self.has(Self::UNNEST) && other.has(Self::BASE_TABLE))
            || (self.has(Self::BASE_TABLE) && other.has(Self::UNNEST));
        let bits = self.0 | other.0 | if joined { Self::UNNEST_TABLE_JOIN } else { 0 };
        Self(bits)
    }

    const fn with_agg(self) -> Self {
        if self.has(Self::UNNEST_TABLE_JOIN) {
            Self(self.0 | Self::AGG_OVER_UNNEST_TABLE_JOIN)
        } else {
            self
        }
    }
}

pub(super) fn analyze_query_sources<'a>(
    query: &'a Query,
    parent_ctes: &CteMap<'a>,
    visiting: &mut BTreeSet<String>,
) -> SourceFeatures {
    let mut ctes = parent_ctes.clone();
    if let Some(ref with) = query.with {
        for cte in &with.ctes {
            ctes.insert(cte.name.value.to_ascii_lowercase(), &cte.query);
        }
    }
    analyze_set_expr_sources(&query.body, &ctes, visiting)
}

/// The sources of a correlated subquery. Its own groups do not count: the outer names filter the
/// rows before they are grouped. With `HAVING` they can filter the groups too.
pub(super) fn analyze_subquery_sources<'a>(
    query: &'a Query,
    parent_ctes: &CteMap<'a>,
    visiting: &mut BTreeSet<String>,
) -> SourceFeatures {
    if let SetExpr::Select(select) = &query.body {
        if query.with.is_none() && select.having.is_none() {
            return analyze_from_sources(&select.from, parent_ctes, visiting);
        }
    }
    analyze_query_sources(query, parent_ctes, visiting)
}

fn analyze_set_expr_sources<'a>(
    expr: &'a SetExpr,
    ctes: &CteMap<'a>,
    visiting: &mut BTreeSet<String>,
) -> SourceFeatures {
    match expr {
        SetExpr::Select(sel) => analyze_select_sources(sel, ctes, visiting),
        SetExpr::Query(q) => analyze_query_sources(q, ctes, visiting),
        SetExpr::SetOperation { left, right, .. } => {
            let l = analyze_set_expr_sources(left, ctes, visiting);
            let r = analyze_set_expr_sources(right, ctes, visiting);
            l.merge(r)
        }
        SetExpr::Values(_) => SourceFeatures::default(),
    }
}

fn analyze_select_sources<'a>(
    sel: &'a Select,
    ctes: &CteMap<'a>,
    visiting: &mut BTreeSet<String>,
) -> SourceFeatures {
    let features = analyze_from_sources(&sel.from, ctes, visiting);
    if select_uses_grouping(sel) {
        features.with_agg()
    } else {
        features
    }
}

fn analyze_from_sources<'a>(
    from: &'a [TableWithJoins],
    ctes: &CteMap<'a>,
    visiting: &mut BTreeSet<String>,
) -> SourceFeatures {
    from.iter()
        .map(|twj| analyze_table_with_joins(twj, ctes, visiting))
        .reduce(SourceFeatures::join_with)
        .unwrap_or_default()
}

fn analyze_table_with_joins<'a>(
    twj: &'a TableWithJoins,
    ctes: &CteMap<'a>,
    visiting: &mut BTreeSet<String>,
) -> SourceFeatures {
    let mut acc = analyze_table_factor(&twj.relation, ctes, visiting);
    for join in &twj.joins {
        let rhs = analyze_table_factor(&join.relation, ctes, visiting);
        acc = acc.join_with(rhs);
    }
    acc
}

fn analyze_table_factor<'a>(
    tf: &'a TableFactor,
    ctes: &CteMap<'a>,
    visiting: &mut BTreeSet<String>,
) -> SourceFeatures {
    match tf {
        TableFactor::Table { name, .. } => {
            if name.parts.len() == 1 {
                if let Some(first) = name.parts.first() {
                    let key = first.value.to_ascii_lowercase();
                    if let Some(cte_q) = ctes.get(&key) {
                        if visiting.insert(key.clone()) {
                            let f = analyze_query_sources(cte_q, ctes, visiting);
                            visiting.remove(&key);
                            return f;
                        }
                        return SourceFeatures::default();
                    }
                }
            }
            SourceFeatures::base_table()
        }
        TableFactor::Derived { query, .. } => analyze_query_sources(query, ctes, visiting),
        TableFactor::Unnest { .. } => SourceFeatures::unnest(),
        TableFactor::Pivot { source, .. }
        | TableFactor::Unpivot { source, .. }
        | TableFactor::TableSample { source, .. } => analyze_table_factor(source, ctes, visiting),
        TableFactor::NestedJoin(twj) => analyze_table_with_joins(twj, ctes, visiting),
        TableFactor::TableFunction { .. } => SourceFeatures::base_table(),
    }
}

pub(super) fn collect_from_aliases(from: &[TableWithJoins], out: &mut BTreeSet<String>) {
    for twj in from {
        collect_twj_aliases(twj, out);
    }
}

fn collect_twj_aliases(twj: &TableWithJoins, out: &mut BTreeSet<String>) {
    collect_factor_alias(&twj.relation, out);
    for j in &twj.joins {
        collect_factor_alias(&j.relation, out);
    }
}

fn collect_factor_alias(tf: &TableFactor, out: &mut BTreeSet<String>) {
    match tf {
        TableFactor::Table { name, alias, .. } => {
            if let Some(a) = alias {
                out.insert(a.value.to_ascii_lowercase());
            } else if let Some(last) = name.parts.last() {
                out.insert(last.value.to_ascii_lowercase());
            }
        }
        TableFactor::Derived { alias, .. }
        | TableFactor::TableFunction { alias, .. }
        | TableFactor::Pivot { alias, .. }
        | TableFactor::Unpivot { alias, .. } => {
            if let Some(a) = alias {
                out.insert(a.value.to_ascii_lowercase());
            }
        }
        TableFactor::Unnest {
            alias, with_offset, ..
        } => {
            if let Some(a) = alias {
                out.insert(a.value.to_ascii_lowercase());
            }
            if let Some(Some(off)) = with_offset {
                out.insert(off.value.to_ascii_lowercase());
            }
        }
        TableFactor::TableSample { source, .. } => collect_factor_alias(source, out),
        TableFactor::NestedJoin(twj) => collect_twj_aliases(twj, out),
    }
}

pub(super) fn query_references_outer<'a>(
    query: &'a Query,
    outer_aliases: &BTreeSet<String>,
    ctes: &CteMap<'a>,
) -> bool {
    let mut local_ctes = ctes.clone();
    if let Some(ref with) = query.with {
        for cte in &with.ctes {
            local_ctes.insert(cte.name.value.to_ascii_lowercase(), &cte.query);
        }
    }
    set_expr_references_outer(&query.body, outer_aliases, &local_ctes)
}

fn set_expr_references_outer<'a>(
    expr: &'a SetExpr,
    outer_aliases: &BTreeSet<String>,
    ctes: &CteMap<'a>,
) -> bool {
    match expr {
        SetExpr::Select(sel) => select_references_outer(sel, outer_aliases, ctes),
        SetExpr::Query(q) => query_references_outer(q, outer_aliases, ctes),
        SetExpr::SetOperation { left, right, .. } => {
            set_expr_references_outer(left, outer_aliases, ctes)
                || set_expr_references_outer(right, outer_aliases, ctes)
        }
        SetExpr::Values(rows) => rows.iter().any(|r| {
            r.iter()
                .any(|e| expr_references_outer(e, outer_aliases, &BTreeSet::new(), None))
        }),
    }
}

fn select_references_outer<'a>(
    sel: &'a Select,
    outer_aliases: &BTreeSet<String>,
    ctes: &CteMap<'a>,
) -> bool {
    let mut inner_aliases = BTreeSet::new();
    collect_from_aliases(&sel.from, &mut inner_aliases);
    let inner_cols = collect_known_inner_columns(&sel.from, ctes);
    let cols = inner_cols.as_ref();

    let proj_ref = sel.projection.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => {
            expr_references_outer(expr, outer_aliases, &inner_aliases, cols)
        }
        SelectItem::Wildcard { replace, .. } => replace
            .iter()
            .any(|r| expr_references_outer(&r.expr, outer_aliases, &inner_aliases, cols)),
    });
    proj_ref
        || sel
            .where_clause
            .as_ref()
            .is_some_and(|w| expr_references_outer(w, outer_aliases, &inner_aliases, cols))
        || sel
            .having
            .as_ref()
            .is_some_and(|h| expr_references_outer(h, outer_aliases, &inner_aliases, cols))
        || sel
            .qualify
            .as_ref()
            .is_some_and(|q| expr_references_outer(q, outer_aliases, &inner_aliases, cols))
}

fn collect_known_inner_columns<'a>(
    from: &'a [TableWithJoins],
    ctes: &CteMap<'a>,
) -> Option<BTreeSet<String>> {
    if from.is_empty() {
        return None;
    }
    let mut cols = BTreeSet::new();
    for twj in from {
        collect_factor_known_cols(&twj.relation, ctes, &mut cols)?;
        for j in &twj.joins {
            collect_factor_known_cols(&j.relation, ctes, &mut cols)?;
        }
    }
    Some(cols)
}

fn collect_factor_known_cols<'a>(
    tf: &'a TableFactor,
    ctes: &CteMap<'a>,
    out: &mut BTreeSet<String>,
) -> Option<()> {
    match tf {
        TableFactor::Table { name, .. } if name.parts.len() == 1 => {
            let key = name.parts.first()?.value.to_ascii_lowercase();
            collect_query_known_cols(ctes.get(&key)?, out)
        }
        TableFactor::Derived { query, .. } => collect_query_known_cols(query, out),
        TableFactor::Table { .. }
        | TableFactor::Unnest { .. }
        | TableFactor::TableFunction { .. }
        | TableFactor::Pivot { .. }
        | TableFactor::Unpivot { .. }
        | TableFactor::TableSample { .. }
        | TableFactor::NestedJoin(_) => None,
    }
}

fn collect_query_known_cols(query: &Query, out: &mut BTreeSet<String>) -> Option<()> {
    let SetExpr::Select(sel) = &query.body else {
        return None;
    };
    for item in &sel.projection {
        match item {
            SelectItem::Wildcard { .. } => return None,
            SelectItem::Expr { expr, alias } => {
                if let Some(a) = alias {
                    out.insert(a.value.to_ascii_lowercase());
                } else if let Expr::Ident(id) = expr.as_ref() {
                    out.insert(id.value.to_ascii_lowercase());
                } else if let Expr::CompoundIdent(parts) = expr.as_ref() {
                    if let Some(last) = parts.last() {
                        out.insert(last.value.to_ascii_lowercase());
                    }
                } else {
                    return None;
                }
            }
        }
    }
    Some(())
}

fn expr_references_outer(
    expr: &Expr,
    outer: &BTreeSet<String>,
    inner: &BTreeSet<String>,
    inner_cols: Option<&BTreeSet<String>>,
) -> bool {
    let check = |e: &Expr| expr_references_outer(e, outer, inner, inner_cols);
    match expr {
        Expr::CompoundIdent(parts) => parts.first().is_some_and(|first| {
            let root = first.value.to_ascii_lowercase();
            outer.contains(&root) && !inner.contains(&root)
        }),
        Expr::Ident(id) => {
            let name = id.value.to_ascii_lowercase();
            !inner.contains(&name) && inner_cols.is_some_and(|cols| !cols.contains(&name))
        }
        Expr::Binary { left, right, .. } => check(left) || check(right),
        Expr::Unary { expr, .. }
        | Expr::Is { expr, .. }
        | Expr::Grouped(expr)
        | Expr::ExprStar(expr)
        | Expr::FieldAccess { expr, .. }
        | Expr::Extract { expr, .. }
        | Expr::Interval { value: expr, .. }
        | Expr::Cast { expr, .. } => check(expr),
        Expr::Between {
            expr, low, high, ..
        } => check(expr) || check(low) || check(high),
        Expr::Like { expr, pattern, .. } => check(expr) || check(pattern),
        Expr::In { expr, target, .. } | Expr::LikeQuantified { expr, target, .. } => {
            check(expr)
                || match target {
                    InTarget::List(items) => items.iter().any(check),
                    InTarget::Unnest(e) => check(e),
                    InTarget::Subquery(_) => false,
                }
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand.as_ref().is_some_and(|op| check(op))
                || whens
                    .iter()
                    .any(|w| check(&w.condition) || check(&w.result))
                || else_result.as_ref().is_some_and(|el| check(el))
        }
        Expr::Function(fc) => fc.args.iter().any(|arg| check(&arg.expr)),
        Expr::ArrayLiteral { elements, .. } => elements.iter().any(check),
        Expr::StructLiteral { fields, .. } => fields.iter().any(|f| check(&f.expr)),
        Expr::Subscript { expr, index, .. } => check(expr) || check(index),
        Expr::RangeLiteral { start, end, .. } => check(start) || check(end),
        Expr::WithExpr { bindings, body } => bindings.iter().any(|(_, e)| check(e)) || check(body),
        Expr::Lambda { body, .. } => check(body),
        Expr::Literal(_)
        | Expr::Parameter(_)
        | Expr::PositionalParam(_)
        | Expr::SystemVar(_)
        | Expr::Star
        | Expr::QualifiedStar(_)
        | Expr::Exists(_)
        | Expr::Subquery(_)
        | Expr::ArraySubquery(_) => false,
    }
}
