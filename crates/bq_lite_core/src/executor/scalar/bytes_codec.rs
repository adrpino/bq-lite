//! `TO_BASE64`, `FROM_BASE64`, `TO_HEX` and `FROM_HEX`.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;

use crate::error::{BqError, BqResult};
use crate::types::BqValue;

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "TO_BASE64 expects BYTES or NULL"
)]
pub(super) fn eval_to_base64(args: Vec<BqValue>) -> BqResult<BqValue> {
    let [arg]: [BqValue; 1] = args
        .try_into()
        .map_err(|_| BqError::query("TO_BASE64 expects 1 argument"))?;
    match arg {
        BqValue::Null => Ok(BqValue::Null),
        BqValue::Bytes(b) => Ok(BqValue::String(BASE64.encode(b))),
        other => Err(BqError::query(format!(
            "TO_BASE64 expects BYTES, got {}",
            other.infer_type()?
        ))),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "FROM_BASE64 expects STRING or NULL"
)]
pub(super) fn eval_from_base64(args: Vec<BqValue>) -> BqResult<BqValue> {
    let [arg]: [BqValue; 1] = args
        .try_into()
        .map_err(|_| BqError::query("FROM_BASE64 expects 1 argument"))?;
    match arg {
        BqValue::Null => Ok(BqValue::Null),
        BqValue::String(s) => BASE64
            .decode(s.as_bytes())
            .map(BqValue::Bytes)
            .map_err(|e| BqError::semantic(format!("Invalid base64 string: {e}"))),
        other => Err(BqError::query(format!(
            "FROM_BASE64 expects STRING, got {}",
            other.infer_type()?
        ))),
    }
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let hi = usize::from(b >> 4);
        let lo = usize::from(b & 0x0f);
        if let (Some(&c1), Some(&c2)) = (HEX.get(hi), HEX.get(lo)) {
            out.push(char::from(c1));
            out.push(char::from(c2));
        }
    }
    out
}

fn decode_hex_str(s: &str) -> Result<Vec<u8>, &'static str> {
    let bytes = s.as_bytes();
    if bytes.len() % 2 != 0 {
        return Err("odd number of digits");
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let (Some(&hi_b), Some(&lo_b)) = (pair.first(), pair.get(1)) else {
            return Err("invalid hex length");
        };
        let hi = hex_nibble(hi_b).ok_or("invalid hex character")?;
        let lo = hex_nibble(lo_b).ok_or("invalid hex character")?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "TO_HEX expects BYTES or NULL"
)]
pub(super) fn eval_to_hex(args: Vec<BqValue>) -> BqResult<BqValue> {
    let [arg]: [BqValue; 1] = args
        .try_into()
        .map_err(|_| BqError::query("TO_HEX expects 1 argument"))?;
    match arg {
        BqValue::Null => Ok(BqValue::Null),
        BqValue::Bytes(b) => Ok(BqValue::String(encode_hex_lower(&b))),
        other => Err(BqError::query(format!(
            "TO_HEX expects BYTES, got {}",
            other.infer_type()?
        ))),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "FROM_HEX expects STRING or NULL"
)]
pub(super) fn eval_from_hex(args: Vec<BqValue>) -> BqResult<BqValue> {
    let [arg]: [BqValue; 1] = args
        .try_into()
        .map_err(|_| BqError::query("FROM_HEX expects 1 argument"))?;
    match arg {
        BqValue::Null => Ok(BqValue::Null),
        BqValue::String(s) => decode_hex_str(s.trim())
            .map(BqValue::Bytes)
            .map_err(|e| BqError::semantic(format!("Invalid hex string: {e}"))),
        other => Err(BqError::query(format!(
            "FROM_HEX expects STRING, got {}",
            other.infer_type()?
        ))),
    }
}

pub(in crate::executor) fn encode_base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::new();
    for chunk in bytes.chunks(5) {
        let mut buf = [0_u8; 5];
        for (i, &b) in chunk.iter().enumerate() {
            if let Some(slot) = buf.get_mut(i) {
                *slot = b;
            }
        }
        let n = (u64::from(buf[0]) << 32)
            | (u64::from(buf[1]) << 24)
            | (u64::from(buf[2]) << 16)
            | (u64::from(buf[3]) << 8)
            | u64::from(buf[4]);
        let chars_count = match chunk.len() {
            1 => 2,
            2 => 4,
            3 => 5,
            4 => 7,
            _ => 8,
        };
        for i in 0..8 {
            if i < chars_count {
                let idx = usize::try_from((n >> (35 - i * 5)) & 0x1F).unwrap_or(0);
                out.push(char::from(ALPHABET.get(idx).copied().unwrap_or(b'A')));
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub(in crate::executor) fn decode_base32(s: &str) -> BqResult<Vec<u8>> {
    if s.len() % 8 != 0 {
        return Err(BqError::semantic("Invalid BASE32 input"));
    }
    let mut out = Vec::new();
    for chunk in s.as_bytes().chunks_exact(8) {
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        let data_len = 8 - pad;
        let mut acc = 0_u64;
        for &b in chunk.iter().take(data_len) {
            let val = match b.to_ascii_uppercase() {
                b'A'..=b'Z' => u64::from(b.to_ascii_uppercase() - b'A'),
                b'2'..=b'7' => u64::from(b - b'2' + 26),
                _ => return Err(BqError::semantic("Invalid BASE32 character")),
            };
            acc = (acc << 5) | val;
        }
        acc <<= pad * 5;
        let out_bytes = match pad {
            0 => 5,
            1 => 4,
            3 => 3,
            4 => 2,
            6 => 1,
            _ => return Err(BqError::semantic("Invalid BASE32 padding")),
        };
        for i in 0..out_bytes {
            out.push(u8::try_from((acc >> (32 - i * 8)) & 0xFF).unwrap_or(0));
        }
    }
    Ok(out)
}
