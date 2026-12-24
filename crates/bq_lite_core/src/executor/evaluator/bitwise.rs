//! Bitwise operators over `INT64` and `BYTES`.

use crate::ast::BinaryOp;
use crate::error::{BqError, BqResult};
use crate::types::BqValue;

fn shift_offset(raw: i64) -> BqResult<usize> {
    if raw < 0 {
        return Err(BqError::semantic("Bitwise shift by negative offset."));
    }
    Ok(usize::try_from(raw).unwrap_or(usize::MAX))
}

pub(super) fn eval_bitwise(op: BinaryOp, left: BqValue, right: BqValue) -> BqResult<BqValue> {
    match (left, right) {
        (BqValue::Int64(a), BqValue::Int64(b)) => bitwise_int64(op, a, b).map(BqValue::Int64),
        (BqValue::Bytes(a), BqValue::Int64(b))
            if matches!(op, BinaryOp::ShiftLeft | BinaryOp::ShiftRight) =>
        {
            let offset = shift_offset(b)?;
            Ok(BqValue::Bytes(shift_bytes(
                &a,
                offset,
                op == BinaryOp::ShiftLeft,
            )))
        }
        (BqValue::Bytes(a), BqValue::Bytes(b))
            if matches!(op, BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor) =>
        {
            bitwise_bytes(op, &a, &b).map(BqValue::Bytes)
        }
        (l, r) => Err(BqError::query(format!(
            "No matching signature for bitwise operator with argument types: {}, {}",
            l.infer_type()?,
            r.infer_type()?
        ))),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only bitwise BinaryOp variants reach the bitwise evaluator"
)]
#[expect(
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    reason = "Right shift fills with zeros, so it works on the raw bits"
)]
fn bitwise_int64(op: BinaryOp, a: i64, b: i64) -> BqResult<i64> {
    Ok(match op {
        BinaryOp::BitAnd => a & b,
        BinaryOp::BitOr => a | b,
        BinaryOp::BitXor => a ^ b,
        BinaryOp::ShiftLeft => {
            let offset = u32::try_from(shift_offset(b)?).unwrap_or(64);
            a.checked_shl(offset).unwrap_or(0)
        }
        BinaryOp::ShiftRight => {
            let offset = u32::try_from(shift_offset(b)?).unwrap_or(64);
            (a as u64).checked_shr(offset).unwrap_or(0) as i64
        }
        _ => return Err(BqError::internal("unexpected bitwise op")),
    })
}

fn bitwise_bytes(op: BinaryOp, a: &[u8], b: &[u8]) -> BqResult<Vec<u8>> {
    if a.len() != b.len() {
        return Err(BqError::semantic(format!(
            "Bitwise binary operator for BYTES requires equal length of the inputs. Got {} bytes on the left hand side and {} bytes on the right hand side.",
            a.len(),
            b.len()
        )));
    }
    Ok(a.iter()
        .zip(b)
        .map(|(x, y)| {
            if op == BinaryOp::BitAnd {
                x & y
            } else if op == BinaryOp::BitOr {
                x | y
            } else {
                x ^ y
            }
        })
        .collect())
}

/// Shifts the whole byte string, keeping its length and filling with zeros.
fn shift_bytes(bytes: &[u8], offset: usize, left: bool) -> Vec<u8> {
    let (whole, bits) = (offset / 8, u32::try_from(offset % 8).unwrap_or(0));
    let at = |idx: Option<usize>| -> u16 {
        idx.and_then(|i| bytes.get(i)).copied().map_or(0, u16::from)
    };
    (0..bytes.len())
        .map(|i| {
            let pair = if left {
                let near = i.checked_add(whole);
                (at(near) << 8) | at(near.and_then(|n| n.checked_add(1)))
            } else {
                let near = i.checked_sub(whole);
                (at(near.and_then(|n| n.checked_sub(1))) << 8) | at(near)
            };
            let shifted = if left {
                (pair << bits) >> 8
            } else {
                (pair >> bits) & 0xff
            };
            u8::try_from(shifted).unwrap_or(0)
        })
        .collect()
}
