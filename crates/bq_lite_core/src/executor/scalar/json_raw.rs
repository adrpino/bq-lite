//! Reads JSON text without building a document.
//!
//! JSON functions over `STRING` input keep numbers, key order and duplicate keys as written, and
//! read only as far as they need: a value found before a syntax error is still returned.

use std::borrow::Cow;

use serde_json::{Map, Number, Value as JsonValue};

use crate::error::{BqError, BqResult};

use super::json_path::PathSeg;

const MAX_DEPTH: usize = 500;
/// Largest magnitude below which every integer is exact in a double.
const MAX_EXACT_INT: u64 = 1 << 53;

struct Scanner<'a> {
    text: &'a str,
    pos: usize,
    depth: usize,
}

impl<'a> Scanner<'a> {
    const fn new(text: &'a str) -> Self {
        Self {
            text,
            pos: 0,
            depth: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.pos).copied()
    }

    fn next_token(&mut self) -> Option<u8> {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
        self.peek()
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        (self.next_token()? == byte).then(|| self.pos += 1)
    }

    fn digits(&mut self) -> Option<()> {
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        (self.pos > start).then_some(())
    }

    /// Reads one number and stops at the first character that cannot continue it.
    fn number(&mut self) -> Option<&'a str> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        if self.peek() == Some(b'0') {
            self.pos += 1;
        } else {
            self.digits()?;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            self.digits()?;
        }
        self.text.get(start..self.pos)
    }

    fn hex4(&mut self) -> Option<u32> {
        let hex = self.text.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        u32::from_str_radix(hex, 16).ok()
    }

    fn escape(&mut self) -> Option<char> {
        let b = self.peek()?;
        self.pos += 1;
        Some(match b {
            b'n' => '\n',
            b't' => '\t',
            b'r' => '\r',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'"' | b'\'' | b'\\' | b'/' => char::from(b),
            b'u' => {
                let unit = self.hex4()?;
                if (0xD800..0xDC00).contains(&unit) {
                    if self.text.get(self.pos..self.pos + 2)? != "\\u" {
                        return None;
                    }
                    self.pos += 2;
                    let low = self.hex4()?.checked_sub(0xDC00)?;
                    return char::from_u32(0x10000 + ((unit - 0xD800) << 10) + low);
                }
                return char::from_u32(unit);
            }
            _ => return None,
        })
    }

    /// Reads a string in double or single quotes.
    fn string(&mut self) -> Option<Cow<'a, str>> {
        let quote = self.next_token().filter(|b| matches!(b, b'"' | b'\''))?;
        self.pos += 1;
        let start = self.pos;
        while self.peek()? != quote {
            if self.peek() == Some(b'\\') {
                let head = self.text.get(start..self.pos)?.to_owned();
                return self.escaped_string(quote, head).map(Cow::Owned);
            }
            self.pos += 1;
        }
        let raw = self.text.get(start..self.pos)?;
        self.pos += 1;
        Some(Cow::Borrowed(raw))
    }

    fn escaped_string(&mut self, quote: u8, mut out: String) -> Option<String> {
        loop {
            let ch = self.text.get(self.pos..)?.chars().next()?;
            self.pos += ch.len_utf8();
            if ch == char::from(quote) {
                return Some(out);
            }
            out.push(if ch == '\\' { self.escape()? } else { ch });
        }
    }

    fn keyword(&mut self) -> Option<&'static str> {
        let rest = self.text.get(self.pos..)?;
        let word = ["true", "false", "null"]
            .into_iter()
            .find(|word| rest.starts_with(word))?;
        self.pos += word.len();
        Some(word)
    }

    /// Moves to the value of the next member and returns its key, or `Member::End` after `}`.
    fn next_member(&mut self, first: bool) -> Option<Member<'a>> {
        if !first && self.next_token()? != b'}' {
            self.eat(b',')?;
        }
        if self.eat(b'}').is_some() {
            return Some(Member::End);
        }
        let key = self.string()?;
        self.eat(b':')?;
        Some(Member::Key(key))
    }

    /// Moves to the next element. Two commas in a row stand for a `null` between them.
    fn next_element(&mut self, first: bool) -> Option<Element> {
        if !first && self.next_token()? != b']' {
            self.eat(b',')?;
        }
        if self.eat(b']').is_some() {
            return Some(Element::End);
        }
        Some(if self.next_token()? == b',' {
            Element::Missing
        } else {
            Element::Present
        })
    }

    /// Reads one value. With `keep` false it only moves past it.
    fn value(&mut self, keep: bool) -> Option<RawJson<'a>> {
        match self.next_token()? {
            open @ (b'{' | b'[') => {
                self.pos += 1;
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    return None;
                }
                let out = if open == b'{' {
                    self.object(keep)
                } else {
                    self.array(keep)
                };
                self.depth -= 1;
                out
            }
            b'"' | b'\'' => self.string().map(RawJson::String),
            b'-' | b'0'..=b'9' => self.number().map(RawJson::Number),
            _ => self.keyword().map(RawJson::Keyword),
        }
    }

    fn object(&mut self, keep: bool) -> Option<RawJson<'a>> {
        let mut members = Vec::new();
        let mut first = true;
        while let Member::Key(key) = self.next_member(first)? {
            let value = self.value(keep)?;
            if keep {
                members.push((key, value));
            }
            first = false;
        }
        Some(RawJson::Object(members))
    }

    fn array(&mut self, keep: bool) -> Option<RawJson<'a>> {
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let item = match self.next_element(first)? {
                Element::End => return Some(RawJson::Array(items)),
                Element::Missing => RawJson::Keyword("null"),
                Element::Present => self.value(keep)?,
            };
            if keep {
                items.push(item);
            }
            first = false;
        }
    }

    /// Moves to the value at `path`. The first of several equal keys wins.
    fn seek(&mut self, path: &[PathSeg]) -> Option<()> {
        for segment in path {
            match segment {
                PathSeg::Key(wanted) => {
                    self.eat(b'{')?;
                    let mut first = true;
                    loop {
                        match self.next_member(first)? {
                            Member::End => return None,
                            Member::Key(key) if key == wanted.as_str() => break,
                            Member::Key(_) => self.value(false)?,
                        };
                        first = false;
                    }
                }
                PathSeg::Idx(wanted) => {
                    self.eat(b'[')?;
                    for idx in 0..=*wanted {
                        match self.next_element(idx == 0)? {
                            Element::End => return None,
                            Element::Missing if idx == *wanted => return None,
                            Element::Missing => {}
                            Element::Present if idx == *wanted => {}
                            Element::Present => {
                                self.value(false)?;
                            }
                        }
                    }
                }
            }
        }
        Some(())
    }
}

/// Next step inside an object.
enum Member<'a> {
    End,
    Key(Cow<'a, str>),
}

enum Element {
    Present,
    Missing,
    End,
}

/// A JSON value as written in its source text.
pub(super) enum RawJson<'a> {
    Keyword(&'a str),
    Number(&'a str),
    String(Cow<'a, str>),
    Array(Vec<Self>),
    Object(Vec<(Cow<'a, str>, Self)>),
}

fn push_quoted(out: &mut String, text: &str) {
    out.push_str(&JsonValue::from(text).to_string());
}

impl RawJson<'_> {
    pub(super) fn is_null(&self) -> bool {
        matches!(self, Self::Keyword("null"))
    }

    /// Text of a scalar; `None` for `null`, arrays and objects.
    pub(super) fn into_scalar(self) -> Option<String> {
        match self {
            Self::Keyword("null") | Self::Array(_) | Self::Object(_) => None,
            Self::Keyword(word) => Some(word.to_owned()),
            Self::Number(raw) => Some(raw.to_owned()),
            Self::String(text) => Some(text.into_owned()),
        }
    }

    pub(super) fn to_text(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            Self::Keyword(text) | Self::Number(text) => out.push_str(text),
            Self::String(text) => push_quoted(out, text),
            Self::Array(items) => {
                out.push('[');
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Self::Object(members) => {
                out.push('{');
                for (idx, (key, item)) in members.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    push_quoted(out, key);
                    out.push(':');
                    item.write(out);
                }
                out.push('}');
            }
        }
    }

    fn into_value(self, numbers: WideNumbers) -> Result<JsonValue, String> {
        Ok(match self {
            Self::Keyword("null") => JsonValue::Null,
            Self::Keyword(word) => JsonValue::Bool(word == "true"),
            Self::Number(raw) => JsonValue::Number(parse_number(raw, numbers)?),
            Self::String(text) => JsonValue::String(text.into_owned()),
            Self::Array(items) => JsonValue::Array(
                items
                    .into_iter()
                    .map(|item| item.into_value(numbers))
                    .collect::<Result<_, _>>()?,
            ),
            Self::Object(members) => {
                let mut map = Map::new();
                for (key, item) in members {
                    let item = item.into_value(numbers)?;
                    map.entry(key.into_owned()).or_insert(item);
                }
                JsonValue::Object(map)
            }
        })
    }
}

/// Reads the value at `path`, or `None` when it is missing or cannot be read.
pub(super) fn find_json<'a>(text: &'a str, path: &[PathSeg]) -> Option<RawJson<'a>> {
    let mut scanner = Scanner::new(text);
    scanner.seek(path)?;
    scanner.value(true)
}

/// What to do with a number that a JSON value cannot hold exactly.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::executor) enum WideNumbers {
    Exact,
    Round,
}

fn parse_number(raw: &str, numbers: WideNumbers) -> Result<Number, String> {
    if let Ok(n) = raw.parse::<i64>() {
        return Ok(n.into());
    }
    if let Ok(n) = raw.parse::<u64>() {
        return Ok(n.into());
    }
    let value: f64 = raw.parse().unwrap_or(f64::INFINITY);
    let number =
        Number::from_f64(value).ok_or_else(|| format!("number overflow parsing '{raw}'"))?;
    if numbers == WideNumbers::Exact && decimal_parts(raw) != decimal_parts(&format!("{value:e}")) {
        return Err(format!(
            "Input number: {raw} cannot round-trip through string representation"
        ));
    }
    Ok(number)
}

/// Significant digits and exponent of the last one, so equal decimals compare equal.
fn decimal_parts(raw: &str) -> (String, i64) {
    let lower = raw.to_ascii_lowercase();
    let (mantissa, exp) = lower.split_once('e').unwrap_or((lower.as_str(), "0"));
    let mantissa = mantissa.trim_start_matches('-');
    let decimals = mantissa.split_once('.').map_or(0, |(_, frac)| frac.len());
    let digits = mantissa.replace('.', "");
    let digits = digits.trim_start_matches('0');
    let kept = digits.trim_end_matches('0');
    if kept.is_empty() {
        return (String::new(), 0);
    }
    let len = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    let exp = exp.parse::<i64>().unwrap_or(0);
    (
        kept.to_owned(),
        exp - len(decimals) + len(digits.len() - kept.len()),
    )
}

/// Integers up to 2^53, and fractions that a double prints back unchanged.
pub(super) fn fits_in_double(text: &str) -> bool {
    if !text.contains('.') {
        return text
            .trim_start_matches('-')
            .parse::<u64>()
            .is_ok_and(|n| n <= MAX_EXACT_INT);
    }
    text.parse::<f64>()
        .is_ok_and(|v| decimal_parts(text) == decimal_parts(&format!("{v:e}")))
}

/// Parses a whole document into a `JSON` value. The first of several equal keys wins.
pub(in crate::executor) fn parse_json_document(
    text: &str,
    numbers: WideNumbers,
) -> Result<JsonValue, String> {
    serde_json::from_str::<serde::de::IgnoredAny>(text).map_err(|e| e.to_string())?;
    Scanner::new(text)
        .value(true)
        .ok_or_else(|| format!("nesting is deeper than {MAX_DEPTH} levels"))?
        .into_value(numbers)
}

/// `JSON` input is already parsed; `STRING` input must be a valid document.
pub(super) fn parse_json_input(text: &str) -> BqResult<JsonValue> {
    parse_json_document(text, WideNumbers::Round)
        .map_err(|e| BqError::semantic(format!("Invalid JSON: {e}")))
}

#[cfg(test)]
mod tests {
    use super::super::json_path::parse_json_path_uncached;
    use super::*;

    fn scalar(doc: &str, path: &str) -> Option<String> {
        let path = parse_json_path_uncached(path, false).unwrap();
        find_json(doc, &path)?.into_scalar()
    }

    /// Values recorded from `BigQuery`.
    #[test]
    fn invalid_json_is_read_up_to_the_error() {
        for (doc, path, want) in [
            (r#"{"a":1"#, "$.a", Some("1")),
            (r#"{"a":1} x"#, "$.a", Some("1")),
            (r#"{"b":nope,"a":1}"#, "$.a", None),
            (r#"{"a":1,"b":nope}"#, "$.a", Some("1")),
            ("{'a':1}", "$.a", Some("1")),
            (r#"{"a":"x"#, "$.a", None),
            (r#"{"a":tru"#, "$.a", None),
            (r#"{"a":01}"#, "$.a", Some("0")),
            (r#"{"a":+1}"#, "$.a", None),
            (r#"{"a":.5}"#, "$.a", None),
            (r#"{"a":1.}"#, "$.a", None),
            (r#"{"a":1e}"#, "$.a", None),
            (r#"{"a" 1}"#, "$.a", None),
            (concat!("{", "a:1}"), "$.a", None),
            (r#"{"b":1,,"a":1}"#, "$.a", None),
            ("[1,2,]", "$[1]", Some("2")),
            ("[1 2]", "$[0]", Some("1")),
            (r#"{"a":12abc}"#, "$.a", Some("12")),
            (r#"{"a":1e400}"#, "$.a", Some("1e400")),
            (r#"{"a":2,"a":3}"#, "$.a", Some("2")),
            ("", "$", None),
        ] {
            assert_eq!(scalar(doc, path).as_deref(), want, "{doc}");
        }
        assert_eq!(find_json("[1,,2]", &[]).unwrap().to_text(), "[1,null,2]");
        assert_eq!(
            find_json(r#"{"b": 1.50, "a": "\u00e9\/"}"#, &[])
                .unwrap()
                .to_text(),
            r#"{"b":1.50,"a":"é/"}"#
        );
    }

    #[test]
    fn numbers_that_do_not_round_trip_are_rejected() {
        for raw in ["0.1", "1.10", "1.5e3", "5e-324", "0.3333333333333333"] {
            assert!(
                parse_json_document(raw, WideNumbers::Exact).is_ok(),
                "{raw}"
            );
        }
        for raw in ["0.10000000000000001", "18446744073709551616", "1e400"] {
            assert!(
                parse_json_document(raw, WideNumbers::Exact).is_err(),
                "{raw}"
            );
        }
    }
}
