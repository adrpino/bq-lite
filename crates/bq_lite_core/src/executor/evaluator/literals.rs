use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};

use crate::ast::Literal;
use crate::error::{BqError, BqResult};
use crate::executor::scalar::{parse_json_document, WideNumbers};
use crate::types::collation::{compare_ci, equal_ci, like_ci};
use crate::types::{
    check_max_6_frac_digits, parse_naive_datetime, parse_time_str, parse_timestamp_str,
    validate_bq_date, BqBigNumeric, BqNumeric, BqValue,
};

pub(super) fn eval_literal(lit: &Literal) -> BqResult<BqValue> {
    match lit {
        Literal::Null => Ok(BqValue::Null),
        Literal::Bool(b) => Ok(BqValue::Bool(*b)),
        Literal::Int(n) => Ok(BqValue::Int64(*n)),
        Literal::Float(f) => Ok(BqValue::Float64(*f)),
        Literal::LongFloat(s) => s
            .parse()
            .map(BqValue::Float64)
            .map_err(|_| BqError::query(format!("Invalid FLOAT64 literal: {s}"))),
        Literal::Numeric(s) => s.parse::<BqNumeric>().map(BqValue::Numeric),
        Literal::BigNumeric(s) => s
            .parse::<BqBigNumeric>()
            .map(|v| BqValue::BigNumeric(Box::new(v))),
        Literal::String(s) => Ok(BqValue::String(s.clone())),
        Literal::Bytes(b) => Ok(BqValue::Bytes(b.clone())),
        Literal::Date(s) => NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
            .map_err(|_| BqError::query(format!("Invalid DATE literal: '{s}'")))
            .and_then(validate_bq_date)
            .map(BqValue::Date),
        Literal::Datetime(s) => {
            check_max_6_frac_digits(s.trim())?;
            parse_datetime_lit(s).map(BqValue::Datetime)
        }
        Literal::Time(s) => {
            check_max_6_frac_digits(s.trim())?;
            parse_time_str(s)
                .map(BqValue::Time)
                .map_err(|_| BqError::query(format!("Invalid TIME literal: '{s}'")))
        }
        Literal::Timestamp(s) => parse_timestamp_lit(s).map(BqValue::Timestamp),
        Literal::Json(s) => parse_json_document(s, WideNumbers::Round)
            .map(|v| BqValue::Json(std::sync::Arc::new(v)))
            .map_err(|e| BqError::query(format!("Invalid JSON literal: {e}"))),
    }
}

fn parse_datetime_lit(s: &str) -> BqResult<NaiveDateTime> {
    parse_naive_datetime(s).map_err(|_| BqError::query(format!("Invalid DATETIME literal: '{s}'")))
}

fn parse_timestamp_lit(s: &str) -> BqResult<DateTime<Utc>> {
    let trimmed = s.trim();
    check_max_6_frac_digits(trimmed)?;
    parse_timestamp_str(trimmed)
        .map_err(|_| BqError::query(format!("Invalid TIMESTAMP literal: '{s}'")))
}

#[derive(Clone, Copy)]
enum PatTok {
    Any,
    One,
    Lit(char),
}

fn next_pat(p: &str) -> Option<(PatTok, &str)> {
    let mut chars = p.chars();
    let ch = chars.next()?;
    match ch {
        '%' => Some((PatTok::Any, chars.as_str())),
        '_' => Some((PatTok::One, chars.as_str())),
        '\\' => {
            let lit = chars.next().unwrap_or('\\');
            Some((PatTok::Lit(lit), chars.as_str()))
        }
        other => Some((PatTok::Lit(other), chars.as_str())),
    }
}

fn try_fast_like(text: &str, pattern: &str) -> Option<bool> {
    if pattern.contains(['_', '\\']) {
        return None;
    }
    if !pattern.contains('%') {
        return Some(text == pattern);
    }
    let trimmed = pattern.trim_matches('%');
    if trimmed.is_empty() {
        return Some(true);
    }
    if trimmed.contains('%') {
        return None;
    }
    match (pattern.starts_with('%'), pattern.ends_with('%')) {
        (true, true) => Some(text.contains(trimmed)),
        (true, false) => Some(text.ends_with(trimmed)),
        (false, true) => Some(text.starts_with(trimmed)),
        (false, false) => None,
    }
}

fn backtrack_star<'p, 't>(star: &mut Option<(&'p str, &'t str)>) -> Option<(&'p str, &'t str)> {
    let (sp, st) = (*star)?;
    let mut stc = st.chars();
    stc.next()?;
    let next_st = stc.as_str();
    *star = Some((sp, next_st));
    Some((sp, next_st))
}

fn eval_like_general(mut t: &str, mut p: &str) -> bool {
    let mut star: Option<(&str, &str)> = None;
    loop {
        match next_pat(p) {
            Some((PatTok::Any, mut p_rest)) => {
                while let Some((PatTok::Any, next_p)) = next_pat(p_rest) {
                    p_rest = next_p;
                }
                if p_rest.is_empty() {
                    return true;
                }
                p = p_rest;
                star = Some((p, t));
            }
            Some((PatTok::One, p_rest)) => {
                let mut tc = t.chars();
                if tc.next().is_none() {
                    return false;
                }
                t = tc.as_str();
                p = p_rest;
            }
            Some((PatTok::Lit(pc), p_rest)) => {
                let mut tc = t.chars();
                if tc.next() == Some(pc) {
                    t = tc.as_str();
                    p = p_rest;
                } else if let Some((sp, next_st)) = backtrack_star(&mut star) {
                    p = sp;
                    t = next_st;
                } else {
                    return false;
                }
            }
            None => {
                if t.is_empty() {
                    return true;
                }
                if let Some((sp, next_st)) = backtrack_star(&mut star) {
                    p = sp;
                    t = next_st;
                } else {
                    return false;
                }
            }
        }
    }
}

/// Evaluates `LIKE` with `%`, `_`, and `\` backslash escape support in O(1) memory.
/// `LIKE` of two values that are not NULL. `None` when one is not a `STRING`.
pub(in crate::executor) fn like_values(text: &BqValue, pattern: &BqValue) -> Option<bool> {
    let has_collation =
        matches!(text, BqValue::StringCi(_)) || matches!(pattern, BqValue::StringCi(_));
    let (text, pattern) = (text.as_text()?, pattern.as_text()?);
    Some(if has_collation {
        like_ci(text, pattern)
    } else {
        eval_like(text, pattern)
    })
}

pub(super) fn eval_like(text: &str, pattern: &str) -> bool {
    if let Some(res) = try_fast_like(text, pattern) {
        return res;
    }
    eval_like_general(text, pattern)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only direct Ident and 2-part CompoundIdent column refs can be borrowed zero-copy"
)]
pub(super) fn try_borrow_column<'r>(
    expr: &crate::ast::Expr,
    row: crate::executor::context::RowRef<'r>,
) -> Option<BqResult<&'r BqValue>> {
    match expr {
        crate::ast::Expr::Ident(id) => match row.resolve_ident(&id.value) {
            Ok(Some(b)) => {
                let owns_col = b.is_range_var
                    || b.qualifier
                        .is_some_and(|q| q.eq_ignore_ascii_case(&id.value));
                if !owns_col && row.resolve_range_var_struct(&id.value).is_some() {
                    return None;
                }
                Some(Ok(b.value))
            }
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        },
        crate::ast::Expr::CompoundIdent(parts) if parts.len() == 2 => {
            let (Some(q), Some(c)) = (parts.first(), parts.get(1)) else {
                return None;
            };
            Some(Ok(row.resolve_qualified(&q.value, &c.value)?.value))
        }
        _ => None,
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "LIKE requires Null or String operands; all other types are rejected"
)]
pub(super) fn try_eval_like_borrowed(
    expr: &crate::ast::Expr,
    negated: bool,
    pattern: &crate::ast::Expr,
    row: crate::executor::context::RowRef<'_>,
) -> Option<BqResult<BqValue>> {
    let crate::ast::Expr::Literal(Literal::String(pat)) = pattern else {
        return None;
    };
    let val = match try_borrow_column(expr, row)? {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    match val {
        BqValue::Null => Some(Ok(BqValue::Null)),
        BqValue::String(s) => {
            let matched = eval_like(s, pat);
            Some(Ok(BqValue::Bool(if negated { !matched } else { matched })))
        }
        BqValue::StringCi(s) => Some(Ok(BqValue::Bool(like_ci(s, pat) != negated))),
        _ => Some(Err(BqError::query("LIKE requires STRING operands"))),
    }
}

pub(super) fn compare_ranges(
    rx: &crate::types::BqRange,
    ry: &crate::types::BqRange,
) -> BqResult<Option<std::cmp::Ordering>> {
    let start_ord = match (&rx.start, &ry.start) {
        (None, None) => Some(std::cmp::Ordering::Equal),
        (None, Some(_)) => Some(std::cmp::Ordering::Less),
        (Some(_), None) => Some(std::cmp::Ordering::Greater),
        (Some(sx), Some(sy)) => super::ops::compare_values(sx, sy)?,
    };
    if start_ord != Some(std::cmp::Ordering::Equal) {
        return Ok(start_ord);
    }
    match (&rx.end, &ry.end) {
        (None, None) => Ok(Some(std::cmp::Ordering::Equal)),
        (None, Some(_)) => Ok(Some(std::cmp::Ordering::Greater)),
        (Some(_), None) => Ok(Some(std::cmp::Ordering::Less)),
        (Some(ex), Some(ey)) => super::ops::compare_values(ex, ey),
    }
}

pub(super) fn compare_arrays(
    ax: &[BqValue],
    ay: &[BqValue],
) -> BqResult<Option<std::cmp::Ordering>> {
    for (x, y) in ax.iter().zip(ay.iter()) {
        if x.is_null() || y.is_null() {
            if x.is_null() && y.is_null() {
                continue;
            }
            return Ok(None);
        }
        match super::ops::compare_values(x, y)? {
            Some(std::cmp::Ordering::Equal) => {}
            other => return Ok(other),
        }
    }
    Ok(Some(ax.len().cmp(&ay.len())))
}

pub(super) fn eval_range_literal(
    elem_type: &crate::ast::DataTypeAst,
    start: &crate::ast::Expr,
    end: &crate::ast::Expr,
    row: &crate::executor::context::EvalRow,
    ctx: &crate::executor::context::ExecContext<'_>,
) -> BqResult<BqValue> {
    let bq_ty = elem_type.to_bq_type()?;
    let rt = match bq_ty {
        crate::types::BqType::Date => crate::types::RangeElementType::Date,
        crate::types::BqType::Datetime => crate::types::RangeElementType::Datetime,
        crate::types::BqType::Timestamp => crate::types::RangeElementType::Timestamp,
        crate::types::BqType::Range(inner) => inner,
        crate::types::BqType::UntypedNull
        | crate::types::BqType::Bool
        | crate::types::BqType::Int64
        | crate::types::BqType::Float64
        | crate::types::BqType::Numeric
        | crate::types::BqType::BigNumeric
        | crate::types::BqType::String
        | crate::types::BqType::StringCi
        | crate::types::BqType::Bytes
        | crate::types::BqType::Time
        | crate::types::BqType::Interval
        | crate::types::BqType::Json
        | crate::types::BqType::Geography
        | crate::types::BqType::Array(_)
        | crate::types::BqType::Struct(_) => {
            return Err(BqError::query(
                "RANGE literal requires DATE/DATETIME/TIMESTAMP element type",
            ))
        }
    };
    let s_raw = super::eval_expr(start, row, ctx)?;
    let e_raw = super::eval_expr(end, row, ctx)?;
    let target = rt.to_bq_type();
    let s_opt = if s_raw.is_null() {
        None
    } else {
        Some(crate::types::coercion::cast_value(s_raw, &target)?)
    };
    let e_opt = if e_raw.is_null() {
        None
    } else {
        Some(crate::types::coercion::cast_value(e_raw, &target)?)
    };
    if let (Some(sv), Some(ev)) = (&s_opt, &e_opt) {
        if matches!(
            super::ops::compare_values(sv, ev)?,
            Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
        ) {
            return Err(BqError::semantic(
                "RANGE start must be strictly less than end",
            ));
        }
    }
    Ok(BqValue::Range(Box::new(crate::types::BqRange::new(
        rt, s_opt, e_opt,
    )?)))
}

/// Applies parameterized type rounding (e.g. `NUMERIC(P, S)`) and validates type constraints.
pub(in crate::executor) fn apply_type_params(
    val: BqValue,
    ast_ty: &crate::ast::DataTypeAst,
) -> BqResult<BqValue> {
    use crate::ast::DataTypeAst;
    let rounded = match (val, ast_ty) {
        (
            BqValue::Numeric(n),
            DataTypeAst::Numeric {
                precision: Some(_),
                scale,
            },
        ) => {
            let s = i32::try_from(scale.unwrap_or(0)).unwrap_or(0);
            BqValue::Numeric(n.round_or_trunc(s, false, false)?)
        }
        (
            BqValue::BigNumeric(bn),
            DataTypeAst::BigNumeric {
                precision: Some(_),
                scale,
            },
        ) => {
            let s = i32::try_from(scale.unwrap_or(0)).unwrap_or(0);
            BqValue::BigNumeric(Box::new(bn.round_or_trunc(s, false, false)?))
        }
        (BqValue::Array(items), DataTypeAst::Array(elem)) => BqValue::Array(
            items
                .into_iter()
                .map(|item| apply_type_params(item, elem))
                .collect::<BqResult<_>>()?,
        ),
        (BqValue::Struct(mut fields), DataTypeAst::Struct(types)) => {
            for (field, ty) in fields.iter_mut().zip(types) {
                let value = std::mem::replace(&mut field.value, BqValue::Null);
                field.value = apply_type_params(value, &ty.ty)?;
            }
            BqValue::Struct(fields)
        }
        (other, _) => other,
    };
    validate_type_params(&rounded, ast_ty)?;
    Ok(rounded)
}

pub(super) fn validate_type_params(
    val: &BqValue,
    ast_ty: &crate::ast::DataTypeAst,
) -> BqResult<()> {
    use crate::ast::DataTypeAst;
    if val.is_null() {
        return Ok(());
    }
    match (val, ast_ty) {
        (
            BqValue::String(s) | BqValue::StringCi(s),
            DataTypeAst::String {
                max_len: Some(max), ..
            },
        ) => {
            let len = u64::try_from(s.chars().count()).unwrap_or(u64::MAX);
            if len > *max {
                return Err(BqError::semantic(format!(
                    "STRING({max}) has maximum length {max} but got a value with length {len}"
                )));
            }
        }
        (BqValue::Bytes(b), DataTypeAst::Bytes { max_len: Some(max) }) => {
            let len = u64::try_from(b.len()).unwrap_or(u64::MAX);
            if len > *max {
                return Err(BqError::semantic(format!(
                    "BYTES({max}) has maximum length {max} but got a value with length {len}"
                )));
            }
        }
        (
            BqValue::Numeric(n),
            DataTypeAst::Numeric {
                precision: Some(p),
                scale,
            },
        ) => check_decimal_precision(&n.to_string(), *p, *scale, "NUMERIC")?,
        (
            BqValue::BigNumeric(bn),
            DataTypeAst::BigNumeric {
                precision: Some(p),
                scale,
            },
        ) => check_decimal_precision(&bn.to_string(), *p, *scale, "BIGNUMERIC")?,
        (BqValue::Array(items), DataTypeAst::Array(elem_ty)) => {
            for item in items {
                validate_type_params(item, elem_ty)?;
            }
        }
        (BqValue::Struct(fields), DataTypeAst::Struct(field_tys)) => {
            for (fv, ft) in fields.iter().zip(field_tys.iter()) {
                validate_type_params(&fv.value, &ft.ty)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn check_decimal_precision(
    raw: &str,
    precision: u32,
    scale: Option<u32>,
    name: &str,
) -> BqResult<()> {
    let int_part = raw
        .trim_start_matches('-')
        .split('.')
        .next()
        .unwrap_or("0")
        .trim_start_matches('0');
    let digits = scale.unwrap_or(0);
    let max_int_digits = usize::try_from(precision.saturating_sub(digits)).unwrap_or(0);
    if int_part.len() <= max_int_digits {
        return Ok(());
    }
    let nines = |count: usize| "9".repeat(count);
    let whole = match max_int_digits {
        0 => "0".to_owned(),
        count => nines(count),
    };
    let max = match usize::try_from(digits).unwrap_or(0) {
        0 => whole,
        count => format!("{whole}.{}", nines(count)),
    };
    let params = scale.map_or_else(|| precision.to_string(), |s| format!("{precision}, {s}"));
    Err(BqError::semantic(format!(
        "{name}({params}) has precision {precision} and scale {digits} but got a value that is \
         not in range of [-{max}, {max}]"
    )))
}

/// Zero-allocation equality fast-path for matching non-composite `BqValue` variants.
#[expect(
    clippy::float_cmp,
    reason = "SQL Float64 equality uses IEEE-754 semantics"
)]
pub(super) fn try_fast_sql_equal(a: &BqValue, b: &BqValue) -> Option<bool> {
    match (a, b) {
        (BqValue::Bool(x), BqValue::Bool(y)) => Some(x == y),
        (BqValue::Int64(x), BqValue::Int64(y)) => Some(x == y),
        (BqValue::Float64(x), BqValue::Float64(y)) => Some(x == y),
        (BqValue::Numeric(x), BqValue::Numeric(y)) => Some(x == y),
        (BqValue::BigNumeric(x), BqValue::BigNumeric(y)) => Some(x == y),
        (BqValue::String(x), BqValue::String(y))
        | (BqValue::Geography(x), BqValue::Geography(y)) => Some(x == y),
        (BqValue::StringCi(x), BqValue::String(y) | BqValue::StringCi(y))
        | (BqValue::String(x), BqValue::StringCi(y)) => Some(equal_ci(x, y)),
        (BqValue::Bytes(x), BqValue::Bytes(y)) => Some(x == y),
        (BqValue::Date(x), BqValue::Date(y)) => Some(x == y),
        (BqValue::Datetime(x), BqValue::Datetime(y)) => Some(x == y),
        (BqValue::Time(x), BqValue::Time(y)) => Some(x == y),
        (BqValue::Timestamp(x), BqValue::Timestamp(y)) => Some(x == y),
        (BqValue::Interval(x), BqValue::Interval(y)) => {
            Some(x.comparison_nanos() == y.comparison_nanos())
        }
        (BqValue::Range(x), BqValue::Range(y)) if x.elem_type == y.elem_type => Some(x == y),
        (BqValue::Json(x), BqValue::Json(y)) => Some(x == y),
        _ => None,
    }
}

pub(super) enum FastCompare {
    Handled(Option<std::cmp::Ordering>),
    Fallback,
}

/// Zero-allocation ordering fast-path for matching orderable `BqValue` variants.
pub(super) fn try_fast_compare(a: &BqValue, b: &BqValue) -> BqResult<FastCompare> {
    let ord = match (a, b) {
        (BqValue::Bool(x), BqValue::Bool(y)) => x.partial_cmp(y),
        (BqValue::Int64(x), BqValue::Int64(y)) => x.partial_cmp(y),
        (BqValue::Float64(x), BqValue::Float64(y)) => x.partial_cmp(y),
        (BqValue::Numeric(x), BqValue::Numeric(y)) => x.partial_cmp(y),
        (BqValue::BigNumeric(x), BqValue::BigNumeric(y)) => x.partial_cmp(y),
        (BqValue::String(x), BqValue::String(y)) => x.partial_cmp(y),
        (BqValue::StringCi(x), BqValue::String(y) | BqValue::StringCi(y))
        | (BqValue::String(x), BqValue::StringCi(y)) => Some(compare_ci(x, y)),
        (BqValue::Bytes(x), BqValue::Bytes(y)) => x.partial_cmp(y),
        (BqValue::Date(x), BqValue::Date(y)) => x.partial_cmp(y),
        (BqValue::Datetime(x), BqValue::Datetime(y)) => x.partial_cmp(y),
        (BqValue::Time(x), BqValue::Time(y)) => x.partial_cmp(y),
        (BqValue::Timestamp(x), BqValue::Timestamp(y)) => x.partial_cmp(y),
        (BqValue::Interval(x), BqValue::Interval(y)) => {
            Some(x.comparison_nanos().cmp(&y.comparison_nanos()))
        }
        (BqValue::Range(rx), BqValue::Range(ry)) if rx.elem_type == ry.elem_type => {
            compare_ranges(rx, ry)?
        }
        _ => return Ok(FastCompare::Fallback),
    };
    Ok(FastCompare::Handled(ord))
}

#[cfg(test)]
mod tests {
    use super::eval_like;

    fn reference_dp_like(text: &str, pattern: &str) -> bool {
        let mut toks = Vec::new();
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => toks.push((2_u8, chars.next().unwrap_or('\\'))),
                '%' => toks.push((0, '%')),
                '_' => toks.push((1, '_')),
                other => toks.push((2, other)),
            }
        }
        let mut dp = vec![false; toks.len() + 1];
        dp[0] = true;
        for j in 1..=toks.len() {
            if toks[j - 1].0 == 0 {
                dp[j] = dp[j - 1];
            }
        }
        for tc in text.chars() {
            let mut next = vec![false; toks.len() + 1];
            for j in 1..=toks.len() {
                next[j] = match toks[j - 1] {
                    (0, _) => next[j - 1] || dp[j],
                    (1, _) => dp[j - 1],
                    (_, pc) => dp[j - 1] && tc == pc,
                };
            }
            dp = next;
        }
        dp[toks.len()]
    }

    #[test]
    fn eval_like_matches_reference_dp_across_edge_cases() {
        let texts = [
            "",
            "a",
            "aa",
            "ab",
            "aba",
            "abc",
            "a_b%c\\d",
            "héllo🎉world",
            "aaaaab",
        ];
        let patterns = [
            "",
            "%",
            "%%",
            "_",
            "__",
            "%_",
            "_%",
            "a",
            "a%",
            "%a",
            "%a%",
            "%%a%%",
            "a%b",
            "a%b%c",
            "%_c",
            "%_b",
            "a\\_b\\%c\\\\d",
            "a\\",
            "h_llo%world",
            "h_llo🎉%",
            "%a%a%a%b",
            "%a%a%a%c",
            "a%_%b",
        ];
        for t in texts {
            for p in patterns {
                assert_eq!(
                    eval_like(t, p),
                    reference_dp_like(t, p),
                    "mismatch for text={t:?} pattern={p:?}"
                );
            }
        }
    }
}
