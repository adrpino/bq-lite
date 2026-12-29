//! The bytes of a sketch: the protocol buffer `AggregatorStateProto` of `ZetaSketch`.

use std::collections::BTreeMap;

use super::{Registers, Sketch, MAX_SPARSE_PRECISION};

const HLL_PLUS_PLUS: u64 = 112;
const ENCODING_VERSION: u64 = 2;

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let low = u8::try_from(value & 0x7f).unwrap_or(0);
        value >>= 7;
        if value == 0 {
            out.push(low);
            return;
        }
        out.push(low | 0x80);
    }
}

fn put_number(out: &mut Vec<u8>, field: u64, value: u64) {
    put_varint(out, field << 3);
    put_varint(out, value);
}

fn put_bytes(out: &mut Vec<u8>, field: u64, bytes: &[u8]) {
    put_varint(out, field << 3 | 2);
    put_varint(out, u64::try_from(bytes.len()).unwrap_or(0));
    out.extend_from_slice(bytes);
}

fn take_varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0_u64;
    for shift in (0..64).step_by(7) {
        let (first, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(first & 0x7f) << shift;
        if first & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// The fields of a message: numbers, and the bytes of the longer ones.
type Fields<'a> = BTreeMap<u64, (u64, &'a [u8])>;

fn take_fields(mut bytes: &[u8]) -> Option<Fields<'_>> {
    let mut fields = Fields::new();
    while !bytes.is_empty() {
        let tag = take_varint(&mut bytes)?;
        let number = take_varint(&mut bytes)?;
        let content = match tag & 7 {
            0 => &[],
            2 => {
                let (content, rest) = bytes.split_at_checked(usize::try_from(number).ok()?)?;
                bytes = rest;
                content
            }
            _ => return None,
        };
        fields.insert(tag >> 3, (number, content));
    }
    Some(fields)
}

/// Marks sparse values that have a rank. It is above every bit of the other values.
fn rank_flag(precision: u32, sparse_precision: u32) -> u64 {
    1 << sparse_precision.max(precision + 6)
}

/// The sorted sparse values, each as the difference to the one before.
pub(super) fn sparse_bytes(
    precision: u32,
    sparse_precision: u32,
    values: &BTreeMap<u32, u8>,
) -> Vec<u8> {
    let shift = sparse_precision - precision;
    let has_rank = |index: u32| index.trailing_zeros() >= shift;
    let plain = values.keys().filter(|index| !has_rank(**index));
    let ranked = values.iter().filter(|(index, _)| has_rank(**index));
    let flag = rank_flag(precision, sparse_precision);
    let encoded = plain.map(|index| u64::from(*index)).chain(
        ranked.map(|(index, rank)| flag | u64::from(index >> shift) << 6 | u64::from(*rank)),
    );
    let mut out = Vec::new();
    let mut previous = 0;
    for value in encoded {
        put_varint(&mut out, value - previous);
        previous = value;
    }
    out
}

fn sparse_values(
    mut bytes: &[u8],
    precision: u32,
    sparse_precision: u32,
) -> Option<BTreeMap<u32, u8>> {
    let flag = rank_flag(precision, sparse_precision);
    let mut values = BTreeMap::new();
    let mut value = 0_u64;
    while !bytes.is_empty() {
        value = value.checked_add(take_varint(&mut bytes)?)?;
        let (index, rank) = if value & flag == 0 {
            (value, 0)
        } else {
            let index = (value ^ flag) >> 6 << (sparse_precision - precision);
            (index, u8::try_from(value & 63).ok()?)
        };
        if index >> sparse_precision != 0 {
            return None;
        }
        values.insert(u32::try_from(index).ok()?, rank);
    }
    Some(values)
}

impl Sketch {
    pub(in crate::executor) fn to_bytes(&self) -> Vec<u8> {
        let mut state = Vec::new();
        if let Registers::Sparse(values) = &self.registers {
            put_number(&mut state, 2, u64::try_from(values.len()).unwrap_or(0));
        }
        put_number(&mut state, 3, u64::from(self.precision));
        put_number(&mut state, 4, u64::from(self.sparse_precision));
        match &self.registers {
            Registers::Normal(ranks) => put_bytes(&mut state, 5, ranks),
            Registers::Sparse(values) => put_bytes(
                &mut state,
                6,
                &sparse_bytes(self.precision, self.sparse_precision, values),
            ),
        }
        let mut out = Vec::new();
        put_number(&mut out, 1, HLL_PLUS_PLUS);
        put_number(&mut out, 2, self.values);
        put_number(&mut out, 3, ENCODING_VERSION);
        put_number(&mut out, 4, self.value_type);
        put_bytes(&mut out, HLL_PLUS_PLUS, &state);
        out
    }

    /// `None` when `bytes` is not a sketch.
    pub(in crate::executor) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let fields = take_fields(bytes)?;
        let number = |fields: &Fields<'_>, field| fields.get(&field).map(|(number, _)| *number);
        if number(&fields, 1)? != HLL_PLUS_PLUS || number(&fields, 3)? != ENCODING_VERSION {
            return None;
        }
        let state = take_fields(fields.get(&HLL_PLUS_PLUS)?.1)?;
        let precision = u32::try_from(number(&state, 3)?).ok()?;
        let sparse_precision = u32::try_from(number(&state, 4)?).ok()?;
        if !(10..=24).contains(&precision)
            || !(precision..=MAX_SPARSE_PRECISION).contains(&sparse_precision)
        {
            return None;
        }
        let registers = if let Some((size, ranks)) = state.get(&5) {
            let highest = u8::try_from(65 - precision).ok()?;
            if *size != 1 << precision || ranks.iter().any(|rank| *rank > highest) {
                return None;
            }
            Registers::Normal(ranks.to_vec())
        } else {
            let bytes = state.get(&6).map_or(&[][..], |(_, bytes)| bytes);
            Registers::Sparse(sparse_values(bytes, precision, sparse_precision)?)
        };
        Some(Self {
            value_type: number(&fields, 4)?,
            values: number(&fields, 2)?,
            precision,
            sparse_precision,
            registers,
        })
    }
}
