use std::collections::{BTreeMap, BTreeSet};

use crate::ast::{Expr, InTarget, Query, Select, SelectItem, SetExpr, TableFactor, TableWithJoins};

use super::agg::select_uses_grouping;

pub(super) type CteMap<'a> = BTreeMap<String, &'a Query>;

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct SourceFeatures(u8);

impl SourceFeatures {
    const BASE_TABLE: u8 = 1 << 0;
    /// An array that is not read for each row of a table.
    const ARRAY: u8 = 1 << 1;
    /// A table joined with any array.
    const ARRAY_JOIN: u8 = 1 << 2;
    /// A table joined to an `ARRAY`, as in `UNNEST([1, 2]) x JOIN s`.
    const TABLE_JOINED_TO_ARRAY: u8 = 1 << 3;
    const GROUPED_TABLE_JOINED_TO_ARRAY: u8 = 1 << 4;

    const fn base_table() -> Self {
        Self(Self::BASE_TABLE)
    }

    const fn array() -> Self {
        Self(Self::ARRAY)
    }

    const fn has(self, flag: u8) -> bool {
        (self.0 & flag) != 0
    }

    pub(super) const fn has_array_join(self) -> bool {
        self.has(Self::ARRAY_JOIN)
    }

    pub(super) const fn has_grouped_table_joined_to_array(self) -> bool {
        self.has(Self::GROUPED_TABLE_JOINED_TO_ARRAY)
    }

    const fn merge(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    const fn join_with(self, other: Self) -> Self {
        let joined = (self.has(Self::ARRAY) && other.has(Self::BASE_TABLE))
            || (self.has(Self::BASE_TABLE) && other.has(Self::ARRAY));
        let bits = if joined {
            Self::ARRAY_JOIN | Self::TABLE_JOINED_TO_ARRAY
        } else {
            0
        };
        Self(self.0 | other.0 | bits)
    }

    /// `UNNEST` after a table is read for each of its rows, also when it does not use them.
    const fn unnest_after(self) -> Self {
        if self.has(Self::BASE_TABLE) {
            Self(self.0 | Self::ARRAY_JOIN)
        } else {
            Self(self.0 | Self::ARRAY)
        }
    }

    pub(super) const fn grouped(self) -> Self {
        if self.has(Self::TABLE_JOINED_TO_ARRAY) {
            Self(self.0 | Self::GROUPED_TABLE_JOINED_TO_ARRAY)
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
    analyze_set_expr_sources(&query.body, &visible_ctes(query, parent_ctes), visiting)
}

pub(super) fn visible_ctes<'a>(query: &'a Query, parent_ctes: &CteMap<'a>) -> CteMap<'a> {
    let mut ctes = parent_ctes.clone();
    if let Some(ref with) = query.with {
        for cte in &with.ctes {
            ctes.insert(cte.name.value.to_ascii_lowercase(), &cte.query);
        }
    }
    ctes
}

fn analyze_set_expr_sources<'a>(
    expr: &'a SetExpr,
    ctes: &CteMap<'a>,
    visiting: &mut BTreeSet<String>,
) -> SourceFeatures {
    match expr {
        SetExpr::Select(sel) => {
            let features = analyze_from_sources(&sel.from, ctes, visiting);
            if sel.distinct || select_uses_grouping(sel) {
                features.grouped()
            } else {
                features
            }
        }
        SetExpr::Query(q) => analyze_query_sources(q, ctes, visiting),
        SetExpr::SetOperation { left, right, .. } => {
            let l = analyze_set_expr_sources(left, ctes, visiting);
            let r = analyze_set_expr_sources(right, ctes, visiting);
            l.merge(r)
        }
        SetExpr::Values(_) => SourceFeatures::default(),
    }
}

pub(super) fn analyze_from_sources<'a>(
    from: &'a [TableWithJoins],
    ctes: &CteMap<'a>,
    visiting: &mut BTreeSet<String>,
) -> SourceFeatures {
    let factors = from.iter().flat_map(|twj| {
        std::iter::once(&twj.relation).chain(twj.joins.iter().map(|join| &join.relation))
    });
    factors.fold(SourceFeatures::default(), |before, factor| {
        if matches!(factor, TableFactor::Unnest { .. }) {
            before.unnest_after()
        } else {
            before.join_with(analyze_table_factor(factor, ctes, visiting))
        }
    })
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
        TableFactor::Unnest { .. } => SourceFeatures::array(),
        TableFactor::Pivot { source, .. }
        | TableFactor::Unpivot { source, .. }
        | TableFactor::TableSample { source, .. } => analyze_table_factor(source, ctes, visiting),
        TableFactor::NestedJoin(twj) => {
            analyze_from_sources(std::slice::from_ref(&**twj), ctes, visiting)
        }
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

/// Which conditions of a query use names of the outer query.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct OuterFilters {
    pub rows: bool,
    pub groups: bool,
}

impl OuterFilters {
    const fn and(self, other: Self) -> Self {
        Self {
            rows: self.rows || other.rows,
            groups: self.groups || other.groups,
        }
    }
}

pub(super) fn query_outer_filters<'a>(
    query: &'a Query,
    outer_aliases: &BTreeSet<String>,
    ctes: &CteMap<'a>,
) -> OuterFilters {
    set_expr_outer_filters(&query.body, outer_aliases, &visible_ctes(query, ctes))
}

fn set_expr_outer_filters<'a>(
    expr: &'a SetExpr,
    outer_aliases: &BTreeSet<String>,
    ctes: &CteMap<'a>,
) -> OuterFilters {
    match expr {
        SetExpr::Select(sel) => select_outer_filters(sel, outer_aliases, ctes),
        SetExpr::Query(q) => query_outer_filters(q, outer_aliases, ctes),
        SetExpr::SetOperation { left, right, .. } => {
            let left = set_expr_outer_filters(left, outer_aliases, ctes);
            left.and(set_expr_outer_filters(right, outer_aliases, ctes))
        }
        SetExpr::Values(_) => OuterFilters::default(),
    }
}

fn select_outer_filters<'a>(
    sel: &'a Select,
    outer_aliases: &BTreeSet<String>,
    ctes: &CteMap<'a>,
) -> OuterFilters {
    let mut inner_aliases = BTreeSet::new();
    collect_from_aliases(&sel.from, &mut inner_aliases);
    let inner_cols = collect_known_inner_columns(&sel.from, ctes);
    let uses_outer = |condition: &Option<Expr>| {
        condition.as_ref().is_some_and(|expr| {
            expr_references_outer(expr, outer_aliases, &inner_aliases, inner_cols.as_ref())
        })
    };
    OuterFilters {
        rows: uses_outer(&sel.where_clause),
        groups: uses_outer(&sel.having) || uses_outer(&sel.qualify),
    }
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
