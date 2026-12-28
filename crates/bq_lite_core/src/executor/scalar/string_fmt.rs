use crate::error::{BqError, BqResult};
use crate::types::{BqType, BqValue};

use super::format_value::format_value_with_spec;

pub(super) const MAX_FORMAT_OUTPUT_LEN: usize = 1_048_576;
const MAX_FORMAT_DYNAMIC_LIMIT: i64 = i32::MAX as i64;
const MIN_FORMAT_DYNAMIC_WIDTH_EXCLUSIVE: i64 = i32::MIN as i64;

pub(super) fn output_too_long<T>() -> BqResult<T> {
    Err(BqError::semantic(format!(
        "Output string too long while evaluating FORMAT; limit {MAX_FORMAT_OUTPUT_LEN}"
    )))
}

pub(super) fn eval_format(args: Vec<BqValue>) -> BqResult<BqValue> {
    eval_format_typed(args, &[])
}

/// `null_types` holds the types of the arguments, which a NULL value does not know itself.
pub(in crate::executor) fn eval_format_typed(
    args: Vec<BqValue>,
    null_types: &[BqType],
) -> BqResult<BqValue> {
    let mut it = args.into_iter();
    let fmt_val = it
        .next()
        .ok_or_else(|| BqError::query("FORMAT requires at least 1 argument"))?;
    if fmt_val.is_null() {
        return Ok(BqValue::Null);
    }
    let BqValue::String(fmt_str) = fmt_val else {
        return Err(BqError::query("FORMAT template must be STRING"));
    };
    let rest: Vec<BqValue> = it.collect();
    let mut out = String::new();
    let mut out_chars = 0_usize;
    let mut chars = fmt_str.chars().peekable();
    let mut arg_idx = 0_usize;
    let mut saw_null = false;
    while let Some(ch) = chars.next() {
        if ch != '%' {
            if out_chars >= MAX_FORMAT_OUTPUT_LEN {
                return output_too_long();
            }
            out.push(ch);
            out_chars += 1;
            continue;
        }
        if chars.peek() == Some(&'%') {
            chars.next();
            if out_chars >= MAX_FORMAT_OUTPUT_LEN {
                return output_too_long();
            }
            out.push('%');
            out_chars += 1;
            continue;
        }
        let Some(spec) = parse_format_spec(&mut chars, &rest, &mut arg_idx)? else {
            // Dynamic width/precision was NULL; still validate remaining value arg count.
            let _val = rest
                .get(arg_idx)
                .ok_or_else(|| BqError::query("Not enough arguments for FORMAT string"))?;
            arg_idx += 1;
            saw_null = true;
            continue;
        };
        let val = rest
            .get(arg_idx)
            .ok_or_else(|| BqError::query("Not enough arguments for FORMAT string"))?;
        arg_idx += 1;
        let remaining = MAX_FORMAT_OUTPUT_LEN.saturating_sub(out_chars);
        let ty = if val.is_null() {
            null_types.get(arg_idx).cloned()
        } else {
            Some(val.infer_type()?)
        };
        if let Some(ty) = ty {
            check_specifier(spec.kind, &ty, arg_idx + 1, &fmt_str)?;
        }
        if let Some((piece, piece_chars)) = format_value_with_spec(val, spec, remaining)? {
            out.push_str(&piece);
            out_chars += piece_chars;
        } else {
            saw_null = true;
        }
    }
    if arg_idx != rest.len() {
        return Err(BqError::semantic(format!(
            "Too many arguments to FORMAT for pattern \"{fmt_str}\"; Expected {}; Got {}",
            arg_idx + 1,
            rest.len() + 1
        )));
    }
    Ok(if saw_null {
        BqValue::Null
    } else {
        BqValue::String(out)
    })
}

/// Rejects unknown specifiers and arguments of the wrong type.
fn check_specifier(kind: char, ty: &BqType, position: usize, fmt: &str) -> BqResult<()> {
    let (expected, matches) = match kind {
        't' | 'T' => return Ok(()),
        's' => ("STRING", matches!(ty, BqType::String)),
        'p' | 'P' => ("JSON", matches!(ty, BqType::Json)),
        'd' | 'i' | 'o' | 'x' | 'X' => ("INT64", matches!(ty, BqType::Int64)),
        'f' | 'F' | 'e' | 'E' | 'g' | 'G' => (
            "FLOAT64",
            matches!(ty, BqType::Float64 | BqType::Numeric | BqType::BigNumeric),
        ),
        other => {
            return Err(BqError::query(format!(
                "Invalid format specifier character \"{other}\" in FORMAT string: \"{fmt}\""
            )))
        }
    };
    if matches {
        return Ok(());
    }
    Err(BqError::query(format!(
        "Invalid type for argument {position} to FORMAT; Expected {expected}; Got {ty}"
    )))
}

const FLAG_ZERO_PAD: u8 = 1 << 0;
const FLAG_LEFT_ALIGN: u8 = 1 << 1;
const FLAG_PLUS_SIGN: u8 = 1 << 2;
const FLAG_ALT_FORM: u8 = 1 << 3;
const FLAG_SPACE: u8 = 1 << 4;
const FLAG_GROUP: u8 = 1 << 5;

#[derive(Clone, Copy)]
pub(super) struct FormatSpec {
    flags: u8,
    pub(super) width: Option<usize>,
    pub(super) precision: Option<usize>,
    pub(super) kind: char,
}

impl FormatSpec {
    pub(super) const fn zero_pad(self) -> bool {
        (self.flags & FLAG_ZERO_PAD) != 0
    }
    pub(super) const fn left_align(self) -> bool {
        (self.flags & FLAG_LEFT_ALIGN) != 0
    }
    pub(super) const fn plus_sign(self) -> bool {
        (self.flags & FLAG_PLUS_SIGN) != 0
    }
    pub(super) const fn alt_form(self) -> bool {
        (self.flags & FLAG_ALT_FORM) != 0
    }
    pub(super) const fn space_sign(self) -> bool {
        (self.flags & FLAG_SPACE) != 0
    }
    pub(super) const fn grouped(self) -> bool {
        (self.flags & FLAG_GROUP) != 0
    }
}

fn consume_dynamic_i64(args: &[BqValue], arg_idx: &mut usize) -> BqResult<Option<i64>> {
    let val = args
        .get(*arg_idx)
        .ok_or_else(|| BqError::query("Not enough arguments for FORMAT string"))?;
    *arg_idx += 1;
    if val.is_null() {
        return Ok(None);
    }
    if let BqValue::Int64(n) = val {
        return Ok(Some(*n));
    }
    Err(BqError::query(format!(
        "FORMAT dynamic width/precision expects INT64, got {}",
        val.infer_type()?
    )))
}

fn parse_format_spec(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    args: &[BqValue],
    arg_idx: &mut usize,
) -> BqResult<Option<FormatSpec>> {
    let mut flags = 0_u8;
    let mut null_dyn = false;
    while let Some(&c) = chars.peek() {
        match c {
            '0' => flags |= FLAG_ZERO_PAD,
            '-' => flags |= FLAG_LEFT_ALIGN,
            '+' => flags |= FLAG_PLUS_SIGN,
            '#' => flags |= FLAG_ALT_FORM,
            ' ' => flags |= FLAG_SPACE,
            '\'' => flags |= FLAG_GROUP,
            _ => break,
        }
        chars.next();
    }
    let width = if chars.peek() == Some(&'*') {
        chars.next();
        match consume_dynamic_i64(args, arg_idx)? {
            Some(n) if n <= MIN_FORMAT_DYNAMIC_WIDTH_EXCLUSIVE || n > MAX_FORMAT_DYNAMIC_LIMIT => {
                return Err(BqError::semantic(
                    "Width in the format string should be within the range (-2147483648, 2147483647] while evaluating FORMAT",
                ));
            }
            Some(n) if n < 0 => {
                flags |= FLAG_LEFT_ALIGN;
                Some(usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX))
            }
            Some(n) => Some(usize::try_from(n).unwrap_or(0)),
            None => {
                null_dyn = true;
                None
            }
        }
    } else {
        parse_literal_width(chars)?
    };
    let precision = if chars.peek() == Some(&'.') {
        chars.next();
        if chars.peek() == Some(&'*') {
            chars.next();
            match consume_dynamic_i64(args, arg_idx)? {
                Some(n) if n > MAX_FORMAT_DYNAMIC_LIMIT => {
                    return Err(BqError::semantic(format!(
                        "Precision in the format string is too large while evaluating FORMAT; limit: {MAX_FORMAT_DYNAMIC_LIMIT}"
                    )));
                }
                Some(n) if n >= 0 => Some(usize::try_from(n).unwrap_or(0)),
                Some(_) => None,
                None => {
                    null_dyn = true;
                    None
                }
            }
        } else {
            Some(parse_literal_precision(chars)?)
        }
    } else {
        None
    };
    let kind = chars
        .next()
        .ok_or_else(|| BqError::semantic("Trailing '%' in FORMAT string"))?;
    if null_dyn {
        return Ok(None);
    }
    Ok(Some(FormatSpec {
        flags,
        width,
        precision,
        kind,
    }))
}

fn collect_ascii_digits(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut s = String::new();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() {
            s.push(c);
            chars.next();
        } else {
            break;
        }
    }
    s
}

fn parse_literal_width(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> BqResult<Option<usize>> {
    let s = collect_ascii_digits(chars);
    if s.is_empty() {
        return Ok(None);
    }
    match s.parse::<usize>() {
        Ok(w) if w <= MAX_FORMAT_OUTPUT_LEN => Ok(Some(w)),
        _ => Err(BqError::semantic(format!(
            "Width {s} exceeds the maximum supported output width of FORMAT. Limit: {MAX_FORMAT_OUTPUT_LEN}"
        ))),
    }
}

fn parse_literal_precision(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> BqResult<usize> {
    let s = collect_ascii_digits(chars);
    if s.is_empty() {
        return Ok(0);
    }
    match s.parse::<i64>() {
        Ok(p) if p <= MAX_FORMAT_DYNAMIC_LIMIT => Ok(usize::try_from(p).unwrap_or(0)),
        _ => Err(BqError::semantic(format!(
            "Precision in the format string is too large while evaluating FORMAT; limit: {MAX_FORMAT_DYNAMIC_LIMIT}"
        ))),
    }
}
