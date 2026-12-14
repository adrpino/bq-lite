use std::sync::Arc;

use crate::ast::{
    Expr, JoinConstraint, JoinKind, ObjectName, ReplaceItem, Select, SelectItem, TableFactor,
    TableWithJoins,
};
use crate::error::{BqError, BqResult};
use crate::executor::context::{ColMeta, EvalRow, ExecContext, RowBinding, RowRef, RowSchema};
use crate::executor::evaluator::eval_expr_ref;
use crate::executor::scalar::is_scalar_registered;
use crate::types::{BqType, BqValue};

use super::exec_util::expect_bool_predicate;
use super::from::{eval_from_clause_with_schema, eval_table_factor};
use super::from_unnest::validate_unique_from_aliases;
use super::joins::combine_rows;
use super::project::{
    build_proj_names, has_untyped_null, merge_inferred_type, value_matches_primitive_type,
};
use super::schema::infer_table_factor_schema;
use super::type_infer::infer_expr_type;

pub(super) struct UnnestTail<'a> {
    pub(super) prefix_from: Vec<TableWithJoins>,
    pub(super) unnest_factor: &'a TableFactor,
    pub(super) is_left_outer: bool,
    pub(super) on_expr: Option<&'a Expr>,
}

pub(super) fn split_trailing_unnest(from: &[TableWithJoins]) -> Option<UnnestTail<'_>> {
    match from {
        [only] if !only.joins.is_empty() => {
            let last_join = only.joins.last()?;
            if !matches!(last_join.relation, TableFactor::Unnest { .. }) {
                return None;
            }
            if !matches!(
                last_join.kind,
                JoinKind::Left | JoinKind::Inner | JoinKind::Cross
            ) {
                return None;
            }
            let on_expr = match &last_join.constraint {
                JoinConstraint::None => None,
                JoinConstraint::On(e) => Some(e.as_ref()),
                JoinConstraint::Using(_) => return None,
            };
            let mut prefix_twj = only.clone();
            prefix_twj.joins.pop();
            Some(UnnestTail {
                prefix_from: vec![prefix_twj],
                unnest_factor: &last_join.relation,
                is_left_outer: last_join.kind == JoinKind::Left,
                on_expr,
            })
        }
        many if many.len() >= 2 => {
            let last = many.last()?;
            if !last.joins.is_empty() || !matches!(last.relation, TableFactor::Unnest { .. }) {
                return None;
            }
            let prefix_from = many.get(..many.len() - 1)?.to_vec();
            Some(UnnestTail {
                prefix_from,
                unnest_factor: &last.relation,
                is_left_outer: false,
                on_expr: None,
            })
        }
        _ => None,
    }
}

/// Fused streaming execution for `SELECT ... FROM lhs [LEFT|INNER|CROSS] JOIN UNNEST(...) [WHERE ...]`
/// that projects each `(lrow, urow)` pair directly via [`RowRef::Joined`] without materializing
/// `N × M` copies of `lrow`, and lazily caches pure left-only `SELECT` expressions once per `lrow`.
pub(super) fn try_stream_unnest_select(
    select: &Select,
    scan_limit: Option<usize>,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<(Vec<EvalRow>, EvalRow)>> {
    if select
        .projection
        .iter()
        .any(|i| matches!(i, SelectItem::Expr { expr, .. } if matches!(expr.as_ref(), Expr::ExprStar(_))))
    {
        return Ok(None);
    }
    let Some(tail) = split_trailing_unnest(&select.from) else {
        return Ok(None);
    };
    validate_unique_from_aliases(&select.from)?;

    let (left_rows, left_schema) = eval_from_clause_with_schema(&tail.prefix_from, ctx)?;
    let right_schema = infer_table_factor_schema(tail.unnest_factor, Some(&left_schema), ctx)?;
    if super::unnest_independence::unnest_tail_prefers_hash_join(&tail, &left_schema, &right_schema)
    {
        return Ok(None);
    }
    let combined_schema_row = combine_rows(&left_schema, &right_schema);

    let proj_names = build_proj_names(select);
    let has_wildcard = select
        .projection
        .iter()
        .any(|i| matches!(i, SelectItem::Wildcard { .. }));
    let cache_eligible_right = right_schema
        .schema
        .cols
        .first()
        .is_some_and(|c| !matches!(c.ty, BqType::Struct(_) | BqType::UntypedNull));
    let left_only: Vec<bool> = select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::Expr { expr, .. } if cache_eligible_right => {
                is_pure_left_only_expr(expr, &left_schema.schema, &right_schema.schema)
            }
            SelectItem::Expr { .. } | SelectItem::Wildcard { .. } => false,
        })
        .collect();

    let mut projector = StreamProjector {
        select,
        proj_names: &proj_names,
        left_only: &left_only,
        left_schema_ref: &left_schema.schema,
        has_wildcard,
        cached_schema: None,
        doc_cache: vec![None; select.projection.len()],
    };
    let out = stream_unnest_rows(&left_rows, &tail, select, scan_limit, &mut projector, ctx)?;
    Ok(Some((out, combined_schema_row)))
}

fn stream_unnest_rows(
    left_rows: &[EvalRow],
    tail: &UnnestTail<'_>,
    select: &Select,
    scan_limit: Option<usize>,
    projector: &mut StreamProjector<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    let mut out = Vec::with_capacity(scan_limit.unwrap_or(left_rows.len()).min(65_536));
    let mut cached_null: Option<(Arc<RowSchema>, EvalRow)> = None;
    let pre_eval_right = if let TableFactor::Unnest { expr, .. } = tail.unnest_factor {
        if super::unnest_independence::unnest_is_independent_of_left(
            expr,
            projector.left_schema_ref,
        ) {
            Some(eval_table_factor(tail.unnest_factor, None, ctx)?)
        } else {
            None
        }
    } else {
        None
    };

    'outer: for lrow in left_rows {
        ctx.check_cancelled()?;
        projector.doc_cache.fill(None);
        let owned_unnested;
        let unnested: &[EvalRow] = if let Some(rows) = &pre_eval_right {
            rows.as_slice()
        } else {
            owned_unnested = eval_table_factor(tail.unnest_factor, Some(lrow), ctx)?;
            owned_unnested.as_slice()
        };
        let mut matched_any = false;
        for urow in unnested {
            let joined = RowRef::Joined {
                left: lrow,
                right: urow,
            };
            if let Some(on_e) = tail.on_expr {
                if !expect_bool_predicate(&eval_expr_ref(on_e, joined, ctx)?, "JOIN ON")? {
                    continue;
                }
            }
            matched_any = true;
            if let Some(ref pred) = select.where_clause {
                if !expect_bool_predicate(&eval_expr_ref(pred, joined, ctx)?, "WHERE")? {
                    continue;
                }
            }
            let projected = projector.project_pair(lrow, urow, ctx)?;
            let ncols = projected.col_len();
            out.push(projected);
            if out.len() % 1_024 == 0 {
                ctx.check_materialized_rows(out.len(), ncols, "UNNEST join materialization")?;
            }
            if scan_limit.is_some_and(|cap| out.len() >= cap) {
                break 'outer;
            }
        }
        if !matched_any && tail.is_left_outer {
            let null_unnest = resolve_null_unnest(&mut cached_null, tail.unnest_factor, lrow, ctx)?;
            let joined = RowRef::Joined {
                left: lrow,
                right: null_unnest,
            };
            if let Some(ref pred) = select.where_clause {
                if !expect_bool_predicate(&eval_expr_ref(pred, joined, ctx)?, "WHERE")? {
                    continue;
                }
            }
            let projected = projector.project_pair(lrow, null_unnest, ctx)?;
            let ncols = projected.col_len();
            out.push(projected);
            if out.len() % 1_024 == 0 {
                ctx.check_materialized_rows(out.len(), ncols, "UNNEST join materialization")?;
            }
            if scan_limit.is_some_and(|cap| out.len() >= cap) {
                break 'outer;
            }
        }
    }
    Ok(out)
}

pub(super) fn resolve_null_unnest<'a>(
    cache: &'a mut Option<(Arc<RowSchema>, EvalRow)>,
    factor: &TableFactor,
    lrow: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<&'a EvalRow> {
    let reuse = cache
        .as_ref()
        .is_some_and(|(ls, _)| Arc::ptr_eq(ls, &lrow.schema));
    if !reuse {
        let nr = infer_table_factor_schema(factor, Some(lrow), ctx)?;
        *cache = Some((Arc::clone(&lrow.schema), nr));
    }
    cache
        .as_ref()
        .map(|(_, nr)| nr)
        .ok_or_else(|| BqError::internal("Cached null UNNEST row missing"))
}

pub(super) struct StreamProjector<'a> {
    pub(super) select: &'a Select,
    pub(super) proj_names: &'a [Option<Arc<str>>],
    pub(super) left_only: &'a [bool],
    pub(super) left_schema_ref: &'a Arc<RowSchema>,
    pub(super) has_wildcard: bool,
    pub(super) cached_schema: Option<Arc<RowSchema>>,
    pub(super) doc_cache: Vec<Option<BqValue>>,
}

impl StreamProjector<'_> {
    fn eval_item_expr(
        &mut self,
        idx: usize,
        expr: &Expr,
        lrow: &EvalRow,
        urow: &EvalRow,
        ctx: &ExecContext<'_>,
    ) -> BqResult<BqValue> {
        let can_cache = self.left_only.get(idx).copied().unwrap_or(false)
            && Arc::ptr_eq(&lrow.schema, self.left_schema_ref);
        if can_cache {
            if let Some(Some(cached)) = self.doc_cache.get(idx) {
                return Ok(cached.clone());
            }
            let val = eval_expr_ref(expr, RowRef::Single(lrow), ctx)?;
            if let Some(slot) = self.doc_cache.get_mut(idx) {
                *slot = Some(val.clone());
            }
            return Ok(val);
        }
        eval_expr_ref(
            expr,
            RowRef::Joined {
                left: lrow,
                right: urow,
            },
            ctx,
        )
    }

    pub(super) fn project_pair(
        &mut self,
        lrow: &EvalRow,
        urow: &EvalRow,
        ctx: &ExecContext<'_>,
    ) -> BqResult<EvalRow> {
        if !self.has_wildcard {
            return self.project_simple_pair(lrow, urow, ctx);
        }
        self.project_wildcard_pair(lrow, urow, ctx)
    }

    fn project_simple_pair(
        &mut self,
        lrow: &EvalRow,
        urow: &EvalRow,
        ctx: &ExecContext<'_>,
    ) -> BqResult<EvalRow> {
        let ncols = self.select.projection.len();
        let mut vals = Vec::with_capacity(ncols);
        for (idx, item) in self.select.projection.iter().enumerate() {
            if let SelectItem::Expr { expr, .. } = item {
                vals.push(self.eval_item_expr(idx, expr, lrow, urow, ctx)?);
            }
        }
        if let Some(ref schema) = self.cached_schema {
            if schema
                .cols
                .iter()
                .zip(&vals)
                .all(|(meta, val)| value_matches_primitive_type(val, &meta.ty))
            {
                return Ok(EvalRow::from_schema(Arc::clone(schema), vals));
            }
        }
        let joined_owned = combine_rows(lrow, urow);
        let mut metas = Vec::with_capacity(ncols);
        for ((item, pre_name), val) in self
            .select
            .projection
            .iter()
            .zip(self.proj_names)
            .zip(&vals)
        {
            if let SelectItem::Expr { expr, .. } = item {
                let raw_ty = val.infer_type()?;
                let ty = if has_untyped_null(&raw_ty) {
                    merge_inferred_type(raw_ty, infer_expr_type(expr, &joined_owned, ctx))
                } else {
                    raw_ty
                };
                let name = pre_name.clone().unwrap_or_else(|| Arc::from("f0_"));
                metas.push(ColMeta {
                    qualifier: None,
                    name,
                    ty,
                    is_range_var: false,
                });
            }
        }
        let schema = RowSchema::from_cols(metas);
        if self.cached_schema.is_none() {
            self.cached_schema = Some(Arc::clone(&schema));
        }
        Ok(EvalRow::from_schema(schema, vals))
    }

    fn project_wildcard_pair(
        &mut self,
        lrow: &EvalRow,
        urow: &EvalRow,
        ctx: &ExecContext<'_>,
    ) -> BqResult<EvalRow> {
        let cap = self.select.projection.len() + lrow.col_len() + urow.col_len();
        let mut cols = Vec::with_capacity(cap);
        let joined = RowRef::Joined {
            left: lrow,
            right: urow,
        };
        for (idx, (item, pre_name)) in self
            .select
            .projection
            .iter()
            .zip(self.proj_names)
            .enumerate()
        {
            match item {
                SelectItem::Expr { expr, .. } => {
                    let val = self.eval_item_expr(idx, expr, lrow, urow, ctx)?;
                    let raw_ty = val.infer_type()?;
                    let ty = if has_untyped_null(&raw_ty) {
                        let owned = combine_rows(lrow, urow);
                        merge_inferred_type(raw_ty, infer_expr_type(expr, &owned, ctx))
                    } else {
                        raw_ty
                    };
                    let name = pre_name.clone().unwrap_or_else(|| Arc::from("f0_"));
                    cols.push(RowBinding {
                        qualifier: None,
                        name,
                        ty,
                        value: val,
                    });
                }
                SelectItem::Wildcard {
                    qualifier,
                    except,
                    replace,
                } => {
                    expand_wildcard_joined(
                        lrow,
                        urow,
                        joined,
                        qualifier.as_ref(),
                        except,
                        replace,
                        ctx,
                        &mut cols,
                    )?;
                }
            }
        }
        let matches_cached =
            self.cached_schema.as_ref().is_some_and(|cs| {
                cs.cols.len() == cols.len()
                    && cs.cols.iter().zip(&cols).all(|(m, b)| {
                        m.name == b.name && m.ty == b.ty && m.qualifier == b.qualifier
                    })
            });
        if matches_cached {
            if let Some(ref cs) = self.cached_schema {
                let vals = cols.into_iter().map(|b| b.value).collect();
                return Ok(EvalRow::from_schema(Arc::clone(cs), vals));
            }
        }
        let eval_row = EvalRow::new(cols);
        if self.cached_schema.is_none() {
            self.cached_schema = Some(Arc::clone(&eval_row.schema));
        }
        Ok(eval_row)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Wildcard expansion over a joined pair carries both rows, qualifier, exclusions, replacements, and output"
)]
fn expand_wildcard_joined(
    lrow: &EvalRow,
    urow: &EvalRow,
    joined: RowRef<'_>,
    qualifier: Option<&ObjectName>,
    except: &[crate::ast::Ident],
    replace: &[ReplaceItem],
    ctx: &ExecContext<'_>,
    out: &mut Vec<RowBinding>,
) -> BqResult<()> {
    let qual_str = qualifier.and_then(|q| q.normalized_parts().last().cloned());
    let mut matched_any = false;
    if let Some(ref qs) = qual_str {
        for col in lrow.iter_pseudo().chain(urow.iter_pseudo()) {
            if col.name.starts_with("_PARTITION") {
                continue;
            }
            if col.qualifier.is_some_and(|cq| cq.eq_ignore_ascii_case(qs)) {
                matched_any = true;
                push_joined_binding(
                    col.name, col.ty, col.value, joined, except, replace, ctx, out,
                )?;
            }
        }
        if matched_any {
            return Ok(());
        }
    }
    for col in lrow.iter_cols().chain(urow.iter_cols()) {
        if col.name.starts_with("__win_") {
            continue;
        }
        if let Some(ref qs) = qual_str {
            if !col.qualifier.is_some_and(|cq| cq.eq_ignore_ascii_case(qs)) {
                continue;
            }
        }
        matched_any = true;
        push_joined_binding(
            col.name, col.ty, col.value, joined, except, replace, ctx, out,
        )?;
    }
    if !matched_any {
        if qualifier.is_some() {
            // Struct-valued qualifier (e.g. `SELECT my_struct.*`): fall back via owned joined row.
            let owned = combine_rows(lrow, urow);
            let tmp_sel = Select {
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
            let proj = super::project::project_eval_rows(&tmp_sel, &[owned], ctx)?;
            if let Some(first) = proj.into_iter().next() {
                out.extend(first.to_bindings());
            }
        } else {
            return Err(BqError::query("SELECT * would expand to zero columns"));
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Helper mirrors push_expanded_binding over RowRef::Joined"
)]
fn push_joined_binding(
    name: &str,
    ty: &BqType,
    val: &BqValue,
    joined: RowRef<'_>,
    except: &[crate::ast::Ident],
    replace: &[ReplaceItem],
    ctx: &ExecContext<'_>,
    out: &mut Vec<RowBinding>,
) -> BqResult<()> {
    if except.iter().any(|e| e.value.eq_ignore_ascii_case(name)) {
        return Ok(());
    }
    if let Some(rep) = replace
        .iter()
        .find(|r| r.alias.value.eq_ignore_ascii_case(name))
    {
        let rval = eval_expr_ref(&rep.expr, joined, ctx)?;
        let rty = rval.infer_type()?;
        out.push(RowBinding {
            qualifier: None,
            name: Arc::from(name),
            ty: rty,
            value: rval,
        });
    } else {
        out.push(RowBinding {
            qualifier: None,
            name: Arc::from(name),
            ty: ty.clone(),
            value: val.clone(),
        });
    }
    Ok(())
}

fn right_schema_mentions(right: &RowSchema, ident: &str) -> bool {
    right.cols.iter().chain(&right.pseudo_cols).any(|c| {
        c.name.eq_ignore_ascii_case(ident)
            || c.qualifier
                .as_deref()
                .is_some_and(|q| q.eq_ignore_ascii_case(ident))
    })
}

fn is_pure_builtin_scalar(name: &ObjectName) -> bool {
    let [single] = name.parts.as_slice() else {
        return false;
    };
    let upper = single.value.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "RAND"
            | "GENERATE_UUID"
            | "CURRENT_DATE"
            | "CURRENT_DATETIME"
            | "CURRENT_TIME"
            | "CURRENT_TIMESTAMP"
            | "SESSION_USER"
            | "ERROR"
    ) {
        return false;
    }
    matches!(
        upper.as_str(),
        "IF" | "COALESCE" | "IFNULL" | "NULLIF" | "RANGE"
    ) || is_scalar_registered(&upper)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Conservatively cache only provably pure, left-only scalar expressions"
)]
pub(super) fn is_pure_left_only_expr(expr: &Expr, left: &RowSchema, right: &RowSchema) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::PositionalParam(_) => true,
        Expr::Ident(id) => {
            !right_schema_mentions(right, &id.value)
                && matches!(left.lookup_ident_slot(&id.value), Ok(Some(_)))
        }
        Expr::CompoundIdent(parts) => parts.first().is_some_and(|first| {
            !right_schema_mentions(right, &first.value)
                && (left.cols.iter().chain(&left.pseudo_cols).any(|c| {
                    c.qualifier
                        .as_deref()
                        .is_some_and(|q| q.eq_ignore_ascii_case(&first.value))
                }) || matches!(left.lookup_ident_slot(&first.value), Ok(Some(_))))
        }),
        Expr::Grouped(inner)
        | Expr::Unary { expr: inner, .. }
        | Expr::Is { expr: inner, .. }
        | Expr::FieldAccess { expr: inner, .. } => is_pure_left_only_expr(inner, left, right),
        Expr::Binary {
            left: l, right: r, ..
        } => is_pure_left_only_expr(l, left, right) && is_pure_left_only_expr(r, left, right),
        Expr::Cast {
            expr: inner,
            format,
            time_zone,
            ..
        } => {
            is_pure_left_only_expr(inner, left, right)
                && format
                    .as_deref()
                    .is_none_or(|f| is_pure_left_only_expr(f, left, right))
                && time_zone
                    .as_deref()
                    .is_none_or(|tz| is_pure_left_only_expr(tz, left, right))
        }
        Expr::Function(fc) => {
            fc.over.is_none()
                && !fc.distinct
                && fc.having.is_none()
                && fc.order_by.is_empty()
                && fc.limit.is_none()
                && is_pure_builtin_scalar(&fc.name)
                && fc
                    .args
                    .iter()
                    .all(|a| a.name.is_none() && is_pure_left_only_expr(&a.expr, left, right))
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand
                .as_deref()
                .is_none_or(|o| is_pure_left_only_expr(o, left, right))
                && whens.iter().all(|wb| {
                    is_pure_left_only_expr(&wb.condition, left, right)
                        && is_pure_left_only_expr(&wb.result, left, right)
                })
                && else_result
                    .as_deref()
                    .is_none_or(|e| is_pure_left_only_expr(e, left, right))
        }
        _ => false,
    }
}
