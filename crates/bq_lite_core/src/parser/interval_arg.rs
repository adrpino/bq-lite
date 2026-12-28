//! Functions such as `DATE_ADD` take an interval of one date part and a whole number.

use crate::ast::{DataTypeAst, Expr, FunctionArg, Literal, ObjectName};
use crate::types::coercion::cast_value;
use crate::types::{BqType, BqValue};

use super::cursor::Parser;

/// Position of the interval among the arguments.
fn interval_position(name: &ObjectName) -> Option<usize> {
    let [name] = name.parts.as_slice() else {
        return None;
    };
    match name.value.to_ascii_uppercase().as_str() {
        "DATE_ADD" | "DATE_SUB" | "DATETIME_ADD" | "DATETIME_SUB" | "TIME_ADD" | "TIME_SUB"
        | "TIMESTAMP_ADD" | "TIMESTAMP_SUB" => Some(1),
        "GENERATE_DATE_ARRAY" | "GENERATE_TIMESTAMP_ARRAY" => Some(2),
        _ => None,
    }
}

fn whole_number(text: &str) -> Option<i64> {
    match cast_value(BqValue::String(text.to_owned()), &BqType::Int64) {
        Ok(BqValue::Int64(number)) => Some(number),
        _ => None,
    }
}

/// The text of `CAST('5' AS STRING)`, which counts as a constant.
#[expect(
    clippy::redundant_pub_crate,
    reason = "Used by the executor to place errors"
)]
pub(crate) fn cast_text(expr: &Expr) -> Option<&str> {
    let Expr::Cast {
        expr: inner,
        ty: DataTypeAst::String { .. },
        format: None,
        ..
    } = expr
    else {
        return None;
    };
    if let Expr::Literal(Literal::String(text)) = inner.as_ref() {
        return Some(text);
    }
    cast_text(inner)
}

/// `starts` holds the position of the first token of every argument.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only literals have a value to check here"
)]
pub(super) fn check_interval_arg(
    p: &mut Parser,
    name: &ObjectName,
    args: &mut [FunctionArg],
    starts: &[usize],
) {
    let Some(position) = interval_position(name) else {
        return;
    };
    let (Some(arg), Some(&start)) = (args.get_mut(position), starts.get(position)) else {
        return;
    };
    let mut keyword = start;
    let mut expr = &mut arg.expr;
    while let Expr::Grouped(inner) = expr {
        expr = inner;
        keyword += 1;
    }
    let Expr::Interval {
        value, end_unit, ..
    } = expr
    else {
        p.defer("Expected INTERVAL expression", p.span_at(start));
        return;
    };
    if end_unit.is_some() {
        p.defer(
            "INTERVAL argument only support single date part field.",
            p.span_at(start),
        );
        return;
    }
    let value_span = p.span_at(keyword + 1);
    if let Some(text) = cast_text(value) {
        if let Some(number) = whole_number(text) {
            **value = Expr::Literal(Literal::Int(number));
        } else {
            let message = format!("Could not cast \"{text}\" to type INT64");
            p.defer(message, value_span);
        }
        return;
    }
    match value.as_mut() {
        Expr::Literal(Literal::String(text)) => {
            if let Some(number) = whole_number(text) {
                **value = Expr::Literal(Literal::Int(number));
            } else {
                p.defer(
                    format!("Could not cast literal \"{text}\" to type INT64"),
                    value_span,
                );
            }
        }
        Expr::Literal(
            Literal::Float(_)
            | Literal::LongFloat(_)
            | Literal::Numeric(_)
            | Literal::BigNumeric(_),
        ) => {
            p.defer("Interval value must be coercible to INT64 type", value_span);
        }
        _ => {}
    }
}
