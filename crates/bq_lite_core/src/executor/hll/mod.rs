//! `HyperLogLog++` sketches with the bytes and the estimates of `BigQuery`.
//!
//! `BigQuery` uses the format of its open source library `ZetaSketch`
//! (<https://github.com/google/zetasketch>).

mod estimate;
mod fingerprint;
#[cfg(test)]
mod tests;
mod wire;

use std::collections::BTreeMap;

use chrono::{Datelike, NaiveTime, Timelike};

use crate::types::BqValue;

const MAX_SPARSE_PRECISION: u32 = 25;
/// Days from 0001-01-01 to 1970-01-01.
const EPOCH_DAYS_FROM_CE: i32 = 719_163;
pub(in crate::executor) const DEFAULT_PRECISION: u32 = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Registers {
    /// Few values: positions at the sparse precision. A position that is a multiple of the normal
    /// one also has the rank of its values, the others have 0.
    Sparse(BTreeMap<u32, u8>),
    /// The highest rank at each position.
    Normal(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::executor) struct Sketch {
    value_type: u64,
    /// Values added, also repeated ones.
    values: u64,
    precision: u32,
    sparse_precision: u32,
    registers: Registers,
}

/// The type number in the sketch and the hash. `None` for types without sketches.
#[expect(clippy::wildcard_enum_match_arm, reason = "Other types have no sketch")]
pub(in crate::executor) fn typed_hash(value: &BqValue) -> Option<(u64, u64)> {
    Some(match value {
        BqValue::Int64(number) => (8, fingerprint::fingerprint(&number.to_le_bytes())),
        BqValue::String(text) | BqValue::StringCi(text) => {
            (11, fingerprint::fingerprint(text.as_bytes()))
        }
        BqValue::Bytes(bytes) => (11, fingerprint::fingerprint(bytes)),
        BqValue::Numeric(number) => (
            188_553_293,
            fingerprint::fingerprint(&number.raw_scaled().to_le_bytes()),
        ),
        BqValue::BigNumeric(number) => {
            let mut bytes = number.raw_scaled().to_signed_bytes_le();
            let negative = bytes.last().is_some_and(|byte| byte & 0x80 != 0);
            bytes.resize(32, if negative { 0xff } else { 0 });
            (188_553_294, fingerprint::fingerprint(&bytes))
        }
        _ => return None,
    })
}

/// Hour, minute, second and microsecond, each in its own bits.
fn packed_time(time: NaiveTime) -> i64 {
    let seconds = time.hour() << 12 | time.minute() << 6 | time.second();
    i64::from(seconds) << 20 | i64::from(time.nanosecond() / 1000)
}

/// The hash for `APPROX_COUNT_DISTINCT`, which takes more types than the sketches. `None` for types
/// that it counts exactly.
#[expect(clippy::wildcard_enum_match_arm, reason = "Other types have no hash")]
pub(in crate::executor) fn count_hash(value: &BqValue) -> Option<u64> {
    let number = |number: i64| Some(fingerprint::fingerprint(&number.to_le_bytes()));
    match value {
        BqValue::Float64(float) => {
            // Zeros are equal with any sign, and so are all NaN.
            let float = if float.is_nan() {
                f64::NAN
            } else {
                float + 0.0
            };
            Some(fingerprint::fingerprint(&float.to_le_bytes()))
        }
        BqValue::Date(date) => {
            let days = date.num_days_from_ce() - EPOCH_DAYS_FROM_CE;
            Some(fingerprint::fingerprint(&days.to_le_bytes()))
        }
        BqValue::Timestamp(time) => number(time.timestamp_micros()),
        BqValue::Datetime(datetime) => {
            let month = i64::from(datetime.year()) << 4 | i64::from(datetime.month());
            let day = month << 5 | i64::from(datetime.day());
            number(day << 37 | packed_time(datetime.time()))
        }
        BqValue::Time(time) => number(packed_time(*time)),
        other => typed_hash(other).map(|(_, hash)| hash),
    }
}

/// 1 + the number of zeros at the start of the `bits` lowest bits of `value`.
fn rank(value: u64, bits: u32) -> u8 {
    let shifted = value << (64 - bits);
    u8::try_from(shifted.leading_zeros().min(bits) + 1).unwrap_or(u8::MAX)
}

fn high_bits(hash: u64, precision: u32) -> u32 {
    u32::try_from(hash >> (64 - precision)).unwrap_or(u32::MAX)
}

/// Position and rank with fewer bits for the position.
fn reduce(index: u32, rank_after: u8, from: u32, to: u32) -> (u32, u8) {
    let bits = from - to;
    if bits == 0 {
        return (index, rank_after);
    }
    let dropped = index & ((1 << bits) - 1);
    let reduced = if dropped == 0 {
        rank_after.saturating_add(u8::try_from(bits).unwrap_or(u8::MAX))
    } else {
        rank(u64::from(dropped), bits)
    };
    (index >> bits, reduced)
}

fn raise(ranks: &mut [u8], index: u32, rank: u8) {
    let slot = usize::try_from(index)
        .ok()
        .and_then(|index| ranks.get_mut(index));
    if let Some(slot) = slot {
        *slot = (*slot).max(rank);
    }
}

fn add_sparse(values: &mut BTreeMap<u32, u8>, shift: u32, index: u32, rank: u8) {
    let kept = if index.trailing_zeros() >= shift {
        rank
    } else {
        0
    };
    let slot = values.entry(index).or_default();
    *slot = (*slot).max(kept);
}

impl Sketch {
    const fn empty(value_type: u64, precision: u32) -> Self {
        let sparse_precision = precision + 5;
        Self {
            value_type,
            values: 0,
            precision,
            sparse_precision: if sparse_precision > MAX_SPARSE_PRECISION {
                MAX_SPARSE_PRECISION
            } else {
                sparse_precision
            },
            registers: Registers::Sparse(BTreeMap::new()),
        }
    }

    pub(in crate::executor) fn of_hashes(value_type: u64, precision: u32, hashes: &[u64]) -> Self {
        let mut sketch = Self::empty(value_type, precision);
        for hash in hashes {
            sketch.add_hash(*hash);
        }
        sketch.settle();
        sketch
    }

    fn add_hash(&mut self, hash: u64) {
        self.values += 1;
        match &mut self.registers {
            Registers::Normal(ranks) => raise(
                ranks,
                high_bits(hash, self.precision),
                rank(hash, 64 - self.precision),
            ),
            Registers::Sparse(values) => {
                add_sparse(
                    values,
                    self.sparse_precision - self.precision,
                    high_bits(hash, self.sparse_precision),
                    rank(hash, 64 - self.sparse_precision),
                );
                // Each value takes at least one byte.
                if values.len() >= self.sparse_limit() {
                    self.settle();
                }
            }
        }
    }

    /// Sparse values take less than 3/4 of the bytes of the normal ones.
    const fn sparse_limit(&self) -> usize {
        (1 << self.precision) / 4 * 3
    }

    fn settle(&mut self) {
        let Registers::Sparse(values) = &self.registers else {
            return;
        };
        let bytes = wire::sparse_bytes(self.precision, self.sparse_precision, values);
        if bytes.len() >= self.sparse_limit() {
            self.registers = Registers::Normal(self.normal(self.precision));
        }
    }

    /// The highest rank at each position, with `precision` bits for the position.
    fn normal(&self, precision: u32) -> Vec<u8> {
        let mut out = vec![0; 1 << precision];
        match &self.registers {
            Registers::Sparse(values) => {
                for (index, rank) in values {
                    let (index, rank) = reduce(*index, *rank, self.sparse_precision, precision);
                    raise(&mut out, index, rank);
                }
            }
            Registers::Normal(ranks) => {
                for (index, rank) in (0..).zip(ranks).filter(|(_, rank)| **rank != 0) {
                    let (index, rank) = reduce(index, *rank, self.precision, precision);
                    raise(&mut out, index, rank);
                }
            }
        }
        out
    }

    /// `false` when the sketches hold values of different types.
    pub(in crate::executor) fn merge(&mut self, other: &Self) -> bool {
        if self.value_type != other.value_type {
            return false;
        }
        let precision = self.precision.min(other.precision);
        let sparse_precision = self.sparse_precision.min(other.sparse_precision);
        let registers = if let (Registers::Sparse(a), Registers::Sparse(b)) =
            (&self.registers, &other.registers)
        {
            let mut values = BTreeMap::new();
            for (from, part) in [(self.sparse_precision, a), (other.sparse_precision, b)] {
                for (index, rank) in part {
                    let (index, rank) = reduce(*index, *rank, from, sparse_precision);
                    add_sparse(&mut values, sparse_precision - precision, index, rank);
                }
            }
            Registers::Sparse(values)
        } else {
            let mut ranks = self.normal(precision);
            for (slot, rank) in ranks.iter_mut().zip(other.normal(precision)) {
                *slot = (*slot).max(rank);
            }
            Registers::Normal(ranks)
        };
        self.values = self.values.saturating_add(other.values);
        self.precision = precision;
        self.sparse_precision = sparse_precision;
        self.registers = registers;
        self.settle();
        true
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "An estimate is never larger than the range of INT64"
    )]
    pub(in crate::executor) fn estimate(&self) -> i64 {
        let estimate = match &self.registers {
            Registers::Sparse(values) => {
                estimate::linear_counting(self.sparse_precision, values.len())
            }
            Registers::Normal(ranks) => estimate::from_registers(self.precision, ranks),
        };
        estimate.round() as i64
    }
}
