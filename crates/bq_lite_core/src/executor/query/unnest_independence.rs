use crate::ast::{Expr, ObjectName, TableFactor};
use crate::executor::context::{EvalRow, RowSchema};

use super::joins_hash::on_has_equi_join;
use super::unnest_stream::UnnestTail;

/// Returns `true` when `expr` (the argument of a RHS `UNNEST(expr)`) is pure
/// and does not reference any column or qualifier from `left_schema`.
///
/// Such an `UNNEST` produces the exact same rows for every row of the left side
/// (e.g. an outer-correlated array `s.items`, a literal array, or `GENERATE_ARRAY(...)`)
/// and can therefore be evaluated once and joined via hash join instead of a
/// per-left-row correlated nested loop.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Conservatively treats subqueries and complex expression forms as potentially correlated"
)]
pub(super) fn unnest_is_independent_of_left(expr: &Expr, left_schema: &RowSchema) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::PositionalParam(_) | Expr::SystemVar(_) => {
            true
        }
        Expr::Ident(id) => matches!(left_schema.lookup_ident_slot(&id.value), Ok(None)),
        Expr::CompoundIdent(parts) => compound_ident_independent(parts, left_schema),
        Expr::Grouped(e)
        | Expr::Unary { expr: e, .. }
        | Expr::FieldAccess { expr: e, .. }
        | Expr::Extract { expr: e, .. }
        | Expr::Cast {
            expr: e,
            format: None,
            time_zone: None,
            ..
        } => unnest_is_independent_of_left(e, left_schema),
        Expr::Binary { left, right, .. }
        | Expr::Subscript {
            expr: left,
            index: right,
            ..
        } => {
            unnest_is_independent_of_left(left, left_schema)
                && unnest_is_independent_of_left(right, left_schema)
        }
        Expr::ArrayLiteral { elements, .. } => elements
            .iter()
            .all(|e| unnest_is_independent_of_left(e, left_schema)),
        Expr::StructLiteral { fields, .. } => fields
            .iter()
            .all(|f| unnest_is_independent_of_left(&f.expr, left_schema)),
        Expr::Function(fc) => {
            fc.over.is_none()
                && !is_impure_unnest_fn(&fc.name)
                && fc
                    .args
                    .iter()
                    .all(|a| unnest_is_independent_of_left(&a.expr, left_schema))
        }
        _ => false,
    }
}

/// Returns `true` when a trailing `JOIN UNNEST(...) ON <on_expr>` should bypass
/// the streaming nested-loop unnest path and instead run through the general
/// `eval_from_clause_with_schema` -> `try_hash_join` path.
pub(super) fn unnest_tail_prefers_hash_join(
    tail: &UnnestTail<'_>,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
) -> bool {
    let (TableFactor::Unnest { expr, .. }, Some(on)) = (tail.unnest_factor, tail.on_expr) else {
        return false;
    };
    unnest_is_independent_of_left(expr, &left_schema.schema)
        && on_has_equi_join(on, left_schema, right_schema)
}

fn compound_ident_independent(parts: &[crate::ast::Ident], left_schema: &RowSchema) -> bool {
    let Some(first) = parts.first() else {
        return false;
    };
    if !matches!(left_schema.lookup_ident_slot(&first.value), Ok(None)) {
        return false;
    }
    if let Some(second) = parts.get(1) {
        if left_schema
            .lookup_qualified_slot(&first.value, &second.value)
            .is_some()
        {
            return false;
        }
    }
    !left_schema.cols.iter().any(|c| {
        c.qualifier
            .as_deref()
            .is_some_and(|q| q.eq_ignore_ascii_case(&first.value))
    })
}

fn is_impure_unnest_fn(name: &ObjectName) -> bool {
    let last = name.parts.last().map_or("", |p| p.value.as_str());
    last.eq_ignore_ascii_case("RAND") || last.eq_ignore_ascii_case("GENERATE_UUID")
}
