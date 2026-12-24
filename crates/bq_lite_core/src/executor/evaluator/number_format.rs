//! `CAST(<number> AS STRING FORMAT '...')`.

use crate::error::{BqError, BqResult};
use crate::executor::scalar::{exponent_digits, exponent_suffix, fixed_digits, round_decimal};
use crate::types::BqValue;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SignStyle {
    Default,
    Leading,
    Trailing,
    TrailingMinus,
    AngleBrackets,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Point {
    Dot,
    /// `V`: scales the value and prints no point.
    Hidden,
}

struct NumberFormat {
    whole: Vec<char>,
    frac: Vec<char>,
    point: Option<Point>,
    sign: Option<SignStyle>,
    currency: &'static str,
    exponent: bool,
    hex: Option<char>,
    fill: bool,
    blank_zero: bool,
}

fn format_error<T>(detail: &str) -> BqResult<T> {
    Err(BqError::semantic(format!(
        "Error in format string: {detail}"
    )))
}

const ELEMENTS: [&str; 17] = [
    "EEEE", "MI", "PR", "FM", "$", "L", "C", "S", "B", ".", "D", "V", ",", "G", "9", "0", "X",
];

impl NumberFormat {
    fn parse(fmt: &str) -> BqResult<Self> {
        let upper = fmt.to_ascii_uppercase();
        if upper.starts_with("TM") {
            return Err(BqError::semantic(
                "Text minimal output is not supported yet",
            ));
        }
        let mut out = Self {
            whole: Vec::new(),
            frac: Vec::new(),
            point: None,
            sign: None,
            currency: "",
            exponent: false,
            hex: None,
            fill: true,
            blank_zero: false,
        };
        let mut pos = 0_usize;
        while let Some(rest) = upper.get(pos..).filter(|r| !r.is_empty()) {
            let Some(element) = ELEMENTS.iter().find(|e| rest.starts_with(**e)) else {
                let found = fmt.get(pos..).and_then(|r| r.chars().next()).unwrap_or(' ');
                return format_error(&format!("Invalid format element '{found}'"));
            };
            let written = fmt.get(pos..).and_then(|r| r.chars().next()).unwrap_or(' ');
            out.push_element(element, written)?;
            pos += element.len();
        }
        if out.whole.iter().chain(&out.frac).all(|c| *c == ',') {
            return format_error("Format string must contain at least one of 'X', '0' or '9'");
        }
        Ok(out)
    }

    fn push_element(&mut self, element: &str, written: char) -> BqResult<()> {
        match element {
            "EEEE" => self.exponent = true,
            "FM" => self.fill = false,
            "B" => self.blank_zero = true,
            "$" | "L" => self.currency = "$",
            "C" => self.currency = "USD",
            "MI" => self.set_sign(SignStyle::TrailingMinus)?,
            "PR" => self.set_sign(SignStyle::AngleBrackets)?,
            "S" => self.set_sign(if self.has_digits() {
                SignStyle::Trailing
            } else {
                SignStyle::Leading
            })?,
            "." | "D" | "V" => {
                if self.point.is_some() {
                    return format_error("There can be at most one of '.', 'D', or 'V'");
                }
                self.point = Some(if element == "V" {
                    Point::Hidden
                } else {
                    Point::Dot
                });
            }
            "," | "G" => {
                if self.point.is_some() {
                    return format_error("',' or 'G' cannot appear after '.', 'D' or 'V'");
                }
                if self.whole.is_empty() {
                    return format_error(&format!("Unexpected '{written}'"));
                }
                self.whole.push(',');
            }
            digit => {
                if digit == "X" && self.hex.is_none() {
                    self.hex = Some(written);
                }
                let kind = if digit == "0" { '0' } else { '9' };
                if self.point.is_some() {
                    self.frac.push(kind);
                } else {
                    self.whole.push(kind);
                }
            }
        }
        Ok(())
    }

    fn has_digits(&self) -> bool {
        !self.whole.is_empty() || !self.frac.is_empty()
    }

    fn set_sign(&mut self, sign: SignStyle) -> BqResult<()> {
        if self.sign.is_some() {
            return format_error("There can be at most one of 'S', 'MI', or 'PR'");
        }
        self.sign = Some(sign);
        Ok(())
    }

    fn whole_places(&self) -> usize {
        self.whole.iter().filter(|c| **c != ',').count()
    }

    /// Prints `digits` into the whole-part elements, without leading blanks.
    fn whole_text(&self, digits: &str) -> String {
        let places = self.whole_places();
        if digits.len() > places {
            return self
                .whole
                .iter()
                .map(|c| if *c == ',' { ',' } else { '#' })
                .collect();
        }
        let padded = format!("{digits:0>places$}");
        let mut source = padded.chars();
        let significant = places - digits.len();
        let mut shown = String::new();
        let mut place = 0_usize;
        for element in &self.whole {
            if *element == ',' {
                if !shown.is_empty() {
                    shown.push(',');
                }
                continue;
            }
            let digit = source.next().unwrap_or('0');
            if !shown.is_empty() || *element == '0' || place >= significant {
                shown.push(digit);
            }
            place += 1;
        }
        shown
    }

    /// Adds sign, currency and padding around the printed number.
    fn decorate(&self, body: &str, blanks: usize, negative: bool) -> String {
        let currency = self.currency;
        let (before, after) = match (self.sign.unwrap_or(SignStyle::Default), negative) {
            (SignStyle::Default | SignStyle::Leading, true) => ("-", ""),
            (SignStyle::Default, false) if self.fill => (" ", ""),
            (SignStyle::Leading, false) => ("+", ""),
            (SignStyle::Trailing, false) => ("", "+"),
            (SignStyle::Trailing | SignStyle::TrailingMinus, true) => ("", "-"),
            (SignStyle::TrailingMinus, false) if self.fill => ("", " "),
            (SignStyle::AngleBrackets, true) => ("<", ">"),
            (SignStyle::AngleBrackets, false) if self.fill => (" ", " "),
            (SignStyle::Default | SignStyle::TrailingMinus | SignStyle::AngleBrackets, false) => {
                ("", "")
            }
        };
        let pad = " ".repeat(if self.fill { blanks } else { 0 });
        format!("{pad}{before}{currency}{body}{after}")
    }
}

/// Absolute value of a number, able to print itself with any number of decimals.
enum Magnitude {
    Float(f64),
    Decimal(String),
}

impl Magnitude {
    fn fixed(&self, decimals: usize) -> String {
        match self {
            Self::Float(v) => fixed_digits(*v, decimals),
            Self::Decimal(text) => round_decimal(text, decimals),
        }
    }

    fn as_f64(&self) -> f64 {
        match self {
            Self::Float(v) => *v,
            Self::Decimal(text) => text.parse().unwrap_or(0.0),
        }
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only numeric values accept a number FORMAT"
)]
pub(super) fn format_number(val: &BqValue, fmt: &str) -> BqResult<BqValue> {
    let (negative, magnitude) = match val {
        BqValue::Float64(f) => (f.is_sign_negative(), Magnitude::Float(f.abs())),
        BqValue::Int64(_) | BqValue::Numeric(_) | BqValue::BigNumeric(_) => {
            let text = val.to_string();
            let digits = text.trim_start_matches('-').to_owned();
            (text.starts_with('-'), Magnitude::Decimal(digits))
        }
        other => {
            return Err(BqError::query(format!(
                "FORMAT is not allowed for cast from {} to STRING",
                other.infer_type()?
            )))
        }
    };
    let format = NumberFormat::parse(fmt)?;
    if !magnitude.as_f64().is_finite() {
        return Ok(BqValue::String(non_finite_text(
            &format,
            negative,
            magnitude.as_f64().is_nan(),
        )));
    }
    Ok(BqValue::String(finite_text(&format, negative, &magnitude)))
}

fn non_finite_text(format: &NumberFormat, negative: bool, is_nan: bool) -> String {
    let word = if is_nan { "NAN" } else { "INF" };
    let blanks = format.whole.len().saturating_sub(word.len());
    let tail = " ".repeat(format.frac.len() + usize::from(format.point == Some(Point::Dot)));
    let text = format.decorate(word, blanks, negative && !is_nan);
    if format.fill {
        format!("{text}{tail}")
    } else {
        text
    }
}

fn finite_text(format: &NumberFormat, negative: bool, magnitude: &Magnitude) -> String {
    if let Some(case) = format.hex {
        let digits: u128 = magnitude.fixed(0).parse().unwrap_or(u128::MAX);
        let hex = if case.is_ascii_uppercase() {
            format!("{digits:X}")
        } else {
            format!("{digits:x}")
        };
        let shown = format.whole_text(&hex);
        let blanks = format.whole.len().saturating_sub(shown.len());
        return format.decorate(&shown, blanks, negative);
    }
    if format.exponent {
        let (mantissa, exp) = exponent_digits(magnitude.as_f64(), format.frac.len());
        let body = format!("{mantissa}E{}", exponent_suffix(exp));
        return format.decorate(&body, 0, negative);
    }
    let decimals = format.frac.len();
    let text = magnitude.fixed(decimals);
    let (mut whole, frac) = match text.split_once('.') {
        Some((w, f)) => (w.to_owned(), f.to_owned()),
        None => (text.clone(), String::new()),
    };
    if format.point == Some(Point::Hidden) {
        whole.push_str(&frac);
    }
    let whole = whole.trim_start_matches('0');
    let is_zero = whole.is_empty() && frac.chars().all(|c| c == '0');
    let hidden = format.point == Some(Point::Hidden);
    let widened;
    let layout = if hidden {
        widened = NumberFormat {
            whole: format.whole.iter().chain(&format.frac).copied().collect(),
            frac: Vec::new(),
            ..*format
        };
        &widened
    } else {
        format
    };
    let mut body = layout.whole_text(whole);
    let overflow = body.contains('#') || whole.len() > layout.whole_places();
    if body.is_empty() && layout.frac.is_empty() && !layout.whole.is_empty() {
        body.push('0');
    }
    let blanks = layout.whole.len().saturating_sub(body.len());
    if format.point == Some(Point::Dot) {
        body.push('.');
        if overflow {
            body.extend(std::iter::repeat_n('#', decimals));
        } else if format.fill {
            body.push_str(&frac);
        } else {
            body.push_str(frac.trim_end_matches('0'));
        }
    }
    let out = format.decorate(&body, blanks, negative);
    if format.blank_zero && is_zero {
        return " ".repeat(out.chars().count());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cast(v: &BqValue, fmt: &str) -> String {
        format_number(v, fmt).unwrap().to_string()
    }

    /// Values recorded from `BigQuery`.
    #[test]
    fn number_formats_match_bigquery() {
        for (v, fmt, want) in [
            (1234.5, "9,999.99", " 1,234.50"),
            (12.3, "9,999.99", "    12.30"),
            (12_345.6, "9,999.99", " #,###.##"),
            (12.3, "0000.00", " 0012.30"),
            (0.5, "9.99", "  .50"),
            (0.0, "9.99", "  .00"),
            (-0.5, "9.9", " -.5"),
            (-1234.5, "$9,999.99", "-$1,234.50"),
            (12.3, ".99", " .##"),
            (0.3, ".99", " .30"),
            (12.3, "99.", " 12."),
            (12.5, "999D9", "  12.5"),
            (1234.5, "9.9EEEE", " 1.2E+03"),
            (12.345, "99V99", " 1235"),
            (1.5, "fm9.99", "1.5"),
            (-12.5, "FM$999.00", "-$12.5"),
            (f64::NAN, "999", " NAN"),
            (f64::INFINITY, "999", " INF"),
            (f64::NEG_INFINITY, "9999.9", " -INF  "),
            (1.5, "L9.9", " $1.5"),
        ] {
            assert_eq!(cast(&BqValue::Float64(v), fmt), want, "{v} {fmt}");
        }
        for (v, fmt, want) in [
            (5, "999", "   5"),
            (5, "000", " 005"),
            (-5, "000", "-005"),
            (0, "999", "   0"),
            (12, "$999", "  $12"),
            (12, "9$9", " $12"),
            (-12, "S999", " -12"),
            (12, "999S", " 12+"),
            (12, "999MI", " 12 "),
            (-12, "999MI", " 12-"),
            (-12, "999PR", " <12>"),
            (12, "999PR", "  12 "),
            (12, "L99PR", " $12 "),
            (12, "C99S", "USD12+"),
            (12, "C999", "  USD12"),
            (99_999, "999", " ###"),
            (-99_999, "999", "-###"),
            (255, "XXX", "  FF"),
            (-255, "XXXX", "  -FF"),
            (4095, "XX", " ##"),
            (10, "0XXX", " 000A"),
            (12, "0,000", " 0,012"),
            (12, "9,999", "    12"),
            (12, "FM999", "12"),
            (12, "FM999.99", "12."),
            (0, "B999", "    "),
            (12, "B999", "  12"),
        ] {
            assert_eq!(cast(&BqValue::Int64(v), fmt), want, "{v} {fmt}");
        }
    }
}
