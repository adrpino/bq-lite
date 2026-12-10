use regex::bytes::Regex as BytesRegex;
use regex::Regex;

use crate::error::{BqError, BqResult};

pub(super) const MAX_PAD_OUTPUT_BYTES: usize = 1_048_576;
pub(super) const MAX_REPLACE_OUTPUT_BYTES: usize = 160 * 1024 * 1024;
pub(super) const MAX_REGEXP_REPLACE_OUTPUT_BYTES: usize = 160 * 1024 * 1024;

fn pad_limit_err<T>() -> BqResult<T> {
    Err(BqError::semantic(
        "Output of LPAD/RPAD exceeds max allowed output size of 1MB",
    ))
}

fn replace_limit_err<T>() -> BqResult<T> {
    Err(BqError::semantic(
        "Resources exceeded during query execution: REPLACE output size exceeds maximum allowed length",
    ))
}

fn regexp_replace_limit_err<T>() -> BqResult<T> {
    Err(BqError::semantic(
        "REGEXP_REPLACE: exceeded maximum output length",
    ))
}

fn count_dollars(bytes: &[u8]) -> usize {
    let mut n = 0_usize;
    for &b in bytes {
        if b == b'$' {
            n += 1;
        }
    }
    n
}

pub(super) fn pad_string_bounded(
    s: &str,
    target_len: usize,
    pad_str: &str,
    left: bool,
) -> BqResult<String> {
    if target_len > MAX_PAD_OUTPUT_BYTES {
        return pad_limit_err();
    }
    let cur_len = s.chars().count();
    if cur_len >= target_len {
        let byte_end = s
            .char_indices()
            .nth(target_len)
            .map_or(s.len(), |(idx, _)| idx);
        if byte_end > MAX_PAD_OUTPUT_BYTES {
            return pad_limit_err();
        }
        return Ok(s.get(..byte_end).unwrap_or("").to_owned());
    }
    let needed = target_len - cur_len;
    let pad_chars = pad_str.chars().count();
    let full = needed / pad_chars;
    let rem = needed % pad_chars;
    let rem_bytes: usize = pad_str.chars().take(rem).map(char::len_utf8).sum();
    let pad_bytes = full.saturating_mul(pad_str.len()).saturating_add(rem_bytes);
    let total_bytes = s.len().saturating_add(pad_bytes);
    if total_bytes > MAX_PAD_OUTPUT_BYTES {
        return pad_limit_err();
    }
    let mut out = String::with_capacity(total_bytes);
    if !left {
        out.push_str(s);
    }
    for _ in 0..full {
        out.push_str(pad_str);
    }
    for ch in pad_str.chars().take(rem) {
        out.push(ch);
    }
    if left {
        out.push_str(s);
    }
    Ok(out)
}

pub(super) fn pad_bytes_bounded(
    bytes: &[u8],
    target_len: usize,
    pad: &[u8],
    left: bool,
) -> BqResult<Vec<u8>> {
    if target_len > MAX_PAD_OUTPUT_BYTES {
        return pad_limit_err();
    }
    if bytes.len() >= target_len {
        return Ok(bytes.get(..target_len).unwrap_or(&[]).to_vec());
    }
    let needed = target_len - bytes.len();
    let full = needed / pad.len();
    let rem = needed % pad.len();
    let mut out = Vec::with_capacity(target_len);
    if !left {
        out.extend_from_slice(bytes);
    }
    for _ in 0..full {
        out.extend_from_slice(pad);
    }
    if let Some(tail) = pad.get(..rem) {
        out.extend_from_slice(tail);
    }
    if left {
        out.extend_from_slice(bytes);
    }
    Ok(out)
}

pub(super) fn replace_string_bounded(s: &str, from: &str, to: &str) -> BqResult<String> {
    if from.is_empty() || s.is_empty() {
        return Ok(s.to_owned());
    }
    if to.len() <= from.len() {
        return Ok(s.replace(from, to));
    }
    let delta = to.len() - from.len();
    let mut out_len = s.len();
    for _ in s.match_indices(from) {
        out_len = out_len.saturating_add(delta);
        if out_len > MAX_REPLACE_OUTPUT_BYTES {
            return replace_limit_err();
        }
    }
    let mut out = String::with_capacity(out_len);
    let mut last = 0_usize;
    for (idx, _) in s.match_indices(from) {
        if let Some(piece) = s.get(last..idx) {
            out.push_str(piece);
        }
        out.push_str(to);
        last = idx + from.len();
    }
    if let Some(tail) = s.get(last..) {
        out.push_str(tail);
    }
    Ok(out)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub(super) fn replace_bytes_bounded(src: &[u8], from: &[u8], to: &[u8]) -> BqResult<Vec<u8>> {
    if from.is_empty() || src.is_empty() {
        return Ok(src.to_vec());
    }
    let cap = if to.len() > from.len() {
        let delta = to.len() - from.len();
        let mut out_len = src.len();
        let mut pos = 0_usize;
        while let Some(rest) = src.get(pos..) {
            let Some(rel) = find_subslice(rest, from) else {
                break;
            };
            out_len = out_len.saturating_add(delta);
            if out_len > MAX_REPLACE_OUTPUT_BYTES {
                return replace_limit_err();
            }
            pos += rel + from.len();
        }
        out_len
    } else {
        src.len()
    };
    let mut out = Vec::with_capacity(cap);
    let mut pos = 0_usize;
    while let Some(rest) = src.get(pos..) {
        if let Some(rel) = find_subslice(rest, from) {
            if let Some(prefix) = rest.get(..rel) {
                out.extend_from_slice(prefix);
            }
            out.extend_from_slice(to);
            pos += rel + from.len();
        } else {
            out.extend_from_slice(rest);
            break;
        }
    }
    Ok(out)
}

pub(super) fn regexp_replace_str_bounded(re: &Regex, s: &str, rep: &str) -> BqResult<String> {
    if !rep.contains('$') {
        let mut out_len = 0_usize;
        let mut last = 0_usize;
        for m in re.find_iter(s) {
            out_len = out_len
                .saturating_add(m.start().saturating_sub(last))
                .saturating_add(rep.len());
            if out_len > MAX_REGEXP_REPLACE_OUTPUT_BYTES {
                return regexp_replace_limit_err();
            }
            last = m.end();
        }
        out_len = out_len.saturating_add(s.len().saturating_sub(last));
        if out_len > MAX_REGEXP_REPLACE_OUTPUT_BYTES {
            return regexp_replace_limit_err();
        }
        let mut out = String::with_capacity(out_len);
        let mut copy_from = 0_usize;
        for m in re.find_iter(s) {
            if let Some(prefix) = s.get(copy_from..m.start()) {
                out.push_str(prefix);
            }
            out.push_str(rep);
            copy_from = m.end();
        }
        if let Some(tail) = s.get(copy_from..) {
            out.push_str(tail);
        }
        return Ok(out);
    }
    regexp_replace_str_captures(re, s, rep)
}

fn regexp_replace_str_captures(re: &Regex, s: &str, rep: &str) -> BqResult<String> {
    let dollar_count = count_dollars(rep.as_bytes());
    let mut out = String::new();
    let mut scratch = String::new();
    let mut last = 0_usize;
    for caps in re.captures_iter(s) {
        let Some(m) = caps.get(0) else {
            continue;
        };
        let unmatched = s.get(last..m.start()).unwrap_or("");
        if out.len().saturating_add(unmatched.len()) > MAX_REGEXP_REPLACE_OUTPUT_BYTES {
            return regexp_replace_limit_err();
        }
        out.push_str(unmatched);
        let remaining = MAX_REGEXP_REPLACE_OUTPUT_BYTES.saturating_sub(out.len());
        let upper = rep
            .len()
            .saturating_add(dollar_count.saturating_mul(m.len()));
        if upper > remaining {
            return regexp_replace_limit_err();
        }
        scratch.clear();
        caps.expand(rep, &mut scratch);
        if out.len().saturating_add(scratch.len()) > MAX_REGEXP_REPLACE_OUTPUT_BYTES {
            return regexp_replace_limit_err();
        }
        out.push_str(&scratch);
        last = m.end();
    }
    let tail = s.get(last..).unwrap_or("");
    if out.len().saturating_add(tail.len()) > MAX_REGEXP_REPLACE_OUTPUT_BYTES {
        return regexp_replace_limit_err();
    }
    out.push_str(tail);
    Ok(out)
}

pub(super) fn regexp_replace_bytes_bounded(
    re: &BytesRegex,
    b: &[u8],
    rep: &[u8],
) -> BqResult<Vec<u8>> {
    if !rep.contains(&b'$') {
        let mut out_len = 0_usize;
        let mut last = 0_usize;
        for m in re.find_iter(b) {
            out_len = out_len
                .saturating_add(m.start().saturating_sub(last))
                .saturating_add(rep.len());
            if out_len > MAX_REGEXP_REPLACE_OUTPUT_BYTES {
                return regexp_replace_limit_err();
            }
            last = m.end();
        }
        out_len = out_len.saturating_add(b.len().saturating_sub(last));
        if out_len > MAX_REGEXP_REPLACE_OUTPUT_BYTES {
            return regexp_replace_limit_err();
        }
        let mut out = Vec::with_capacity(out_len);
        let mut copy_from = 0_usize;
        for m in re.find_iter(b) {
            if let Some(prefix) = b.get(copy_from..m.start()) {
                out.extend_from_slice(prefix);
            }
            out.extend_from_slice(rep);
            copy_from = m.end();
        }
        if let Some(tail) = b.get(copy_from..) {
            out.extend_from_slice(tail);
        }
        return Ok(out);
    }
    regexp_replace_bytes_captures(re, b, rep)
}

fn regexp_replace_bytes_captures(re: &BytesRegex, b: &[u8], rep: &[u8]) -> BqResult<Vec<u8>> {
    let dollar_count = count_dollars(rep);
    let mut out = Vec::new();
    let mut scratch = Vec::new();
    let mut last = 0_usize;
    for caps in re.captures_iter(b) {
        let Some(m) = caps.get(0) else {
            continue;
        };
        let unmatched = b.get(last..m.start()).unwrap_or(&[]);
        if out.len().saturating_add(unmatched.len()) > MAX_REGEXP_REPLACE_OUTPUT_BYTES {
            return regexp_replace_limit_err();
        }
        out.extend_from_slice(unmatched);
        let remaining = MAX_REGEXP_REPLACE_OUTPUT_BYTES.saturating_sub(out.len());
        let upper = rep
            .len()
            .saturating_add(dollar_count.saturating_mul(m.len()));
        if upper > remaining {
            return regexp_replace_limit_err();
        }
        scratch.clear();
        caps.expand(rep, &mut scratch);
        if out.len().saturating_add(scratch.len()) > MAX_REGEXP_REPLACE_OUTPUT_BYTES {
            return regexp_replace_limit_err();
        }
        out.extend_from_slice(&scratch);
        last = m.end();
    }
    let tail = b.get(last..).unwrap_or(&[]);
    if out.len().saturating_add(tail.len()) > MAX_REGEXP_REPLACE_OUTPUT_BYTES {
        return regexp_replace_limit_err();
    }
    out.extend_from_slice(tail);
    Ok(out)
}
