//! `REGEXP_REPLACE` replacement templates: `\0`-`\9` are groups, `\\` is a backslash, and
//! everything else (including `$`) is literal.

use regex::bytes::Regex as BytesRegex;
use regex::Regex;

use crate::error::{BqError, BqResult};

use super::string_bounds::MAX_REGEXP_REPLACE_OUTPUT_BYTES;

enum Part {
    Literal(Vec<u8>),
    Group(usize),
}

fn invalid<T>(detail: &str) -> BqResult<T> {
    Err(BqError::semantic(format!(
        "Invalid REGEXP_REPLACE pattern: {detail}"
    )))
}

fn parse_template(template: &[u8], group_count: usize) -> BqResult<Vec<Part>> {
    let mut parts = Vec::new();
    let mut literal = Vec::new();
    let mut max_group = 0_usize;
    let mut bytes = template.iter().copied();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            literal.push(b);
            continue;
        }
        match bytes.next() {
            Some(b'\\') => literal.push(b'\\'),
            Some(d) if d.is_ascii_digit() => {
                if !literal.is_empty() {
                    parts.push(Part::Literal(std::mem::take(&mut literal)));
                }
                let group = usize::from(d - b'0');
                max_group = max_group.max(group);
                parts.push(Part::Group(group));
            }
            Some(_) => {
                return invalid("Rewrite schema error: '\\' must be followed by a digit or '\\'.")
            }
            None => return invalid("Rewrite schema error: '\\' not allowed at end."),
        }
    }
    if !literal.is_empty() {
        parts.push(Part::Literal(literal));
    }
    if max_group > group_count {
        return invalid(&format!(
            "Rewrite schema requests {max_group} matches, but the regexp only has {group_count} parenthesized subexpressions."
        ));
    }
    Ok(parts)
}

fn push_bounded(out: &mut Vec<u8>, piece: &[u8]) -> BqResult<()> {
    if out.len().saturating_add(piece.len()) > MAX_REGEXP_REPLACE_OUTPUT_BYTES {
        return Err(BqError::semantic(
            "REGEXP_REPLACE: exceeded maximum output length",
        ));
    }
    out.extend_from_slice(piece);
    Ok(())
}

/// Copies `src`, replacing every match. `next_match` yields the match range and its groups.
fn rewrite<'s, G: Fn(usize) -> &'s [u8]>(
    src: &'s [u8],
    parts: &[Part],
    matches: impl Iterator<Item = (usize, usize, G)>,
) -> BqResult<Vec<u8>> {
    let mut out = Vec::with_capacity(src.len());
    let mut last = 0_usize;
    for (start, end, group) in matches {
        push_bounded(&mut out, src.get(last..start).unwrap_or(&[]))?;
        for part in parts {
            match part {
                Part::Literal(text) => push_bounded(&mut out, text)?,
                Part::Group(idx) => push_bounded(&mut out, group(*idx))?,
            }
        }
        last = end;
    }
    push_bounded(&mut out, src.get(last..).unwrap_or(&[]))?;
    Ok(out)
}

pub(super) fn regexp_replace_str(re: &Regex, s: &str, template: &str) -> BqResult<String> {
    let parts = parse_template(template.as_bytes(), re.captures_len() - 1)?;
    let out = rewrite(
        s.as_bytes(),
        &parts,
        re.captures_iter(s).filter_map(|caps| {
            let whole = caps.get(0)?;
            Some((whole.start(), whole.end(), move |idx: usize| {
                caps.get(idx).map_or(&[][..], |m| m.as_str().as_bytes())
            }))
        }),
    )?;
    String::from_utf8(out).map_err(|_| BqError::internal("REGEXP_REPLACE produced invalid UTF-8"))
}

pub(super) fn regexp_replace_bytes(
    re: &BytesRegex,
    b: &[u8],
    template: &[u8],
) -> BqResult<Vec<u8>> {
    let parts = parse_template(template, re.captures_len() - 1)?;
    rewrite(
        b,
        &parts,
        re.captures_iter(b).filter_map(|caps| {
            let whole = caps.get(0)?;
            Some((whole.start(), whole.end(), move |idx: usize| {
                caps.get(idx).map_or(&[][..], |m| m.as_bytes())
            }))
        }),
    )
}
