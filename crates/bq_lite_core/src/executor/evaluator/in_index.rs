//! Keys of the `IN` index, and the lookup of values with a collation.

use crate::error::BqResult;
use crate::types::BqValue;

use super::subquery::eval_in_values;
use super::subquery_cache::{InHashKey, InLookupIndex};

/// The indexes hold exact text, so a value with a collation is compared with every candidate.
pub(super) fn probe_collated(
    lhs: &BqValue,
    negated: bool,
    index: &InLookupIndex,
) -> BqResult<BqValue> {
    let (mut candidates, has_null): (Vec<BqValue>, bool) = match index {
        InLookupIndex::Empty => (Vec::new(), false),
        InLookupIndex::Int64 { set, has_null } => {
            (set.iter().copied().map(BqValue::Int64).collect(), *has_null)
        }
        InLookupIndex::String { set, has_null } => (
            set.iter().cloned().map(BqValue::String).collect(),
            *has_null,
        ),
        InLookupIndex::Hashed {
            buckets, has_null, ..
        } => (buckets.values().flatten().cloned().collect(), *has_null),
        InLookupIndex::Linear(values) => return eval_in_values(lhs, negated, values),
    };
    if has_null {
        candidates.push(BqValue::Null);
    }
    eval_in_values(lhs, negated, &candidates)
}

#[expect(
    clippy::cast_precision_loss,
    clippy::wildcard_enum_match_arm,
    reason = "Numeric hash buckets normalize to canonical IEEE-754 bits and verify exact equality on probe"
)]
pub(super) fn value_to_in_key(val: &BqValue) -> Option<InHashKey> {
    match val {
        BqValue::Bool(b) => Some(InHashKey::Bool(*b)),
        BqValue::Int64(n) => Some(InHashKey::Num(canonical_f64_bits(*n as f64))),
        BqValue::Float64(f) => Some(InHashKey::Num(canonical_f64_bits(*f))),
        BqValue::Numeric(n) => Some(InHashKey::Num(canonical_f64_bits(n.to_f64()))),
        BqValue::BigNumeric(n) => Some(InHashKey::Num(canonical_f64_bits(n.to_f64()))),
        BqValue::String(s) => Some(InHashKey::String(s.clone())),
        BqValue::Bytes(b) => Some(InHashKey::Bytes(b.clone())),
        BqValue::Date(d) => d.and_hms_opt(0, 0, 0).map(InHashKey::Datetime),
        BqValue::Datetime(dt) => Some(InHashKey::Datetime(*dt)),
        BqValue::Time(t) => Some(InHashKey::Time(*t)),
        BqValue::Timestamp(ts) => Some(InHashKey::Timestamp(*ts)),
        _ => None,
    }
}

fn canonical_f64_bits(f: f64) -> u64 {
    let bits = f.to_bits();
    if bits == (-0.0_f64).to_bits() {
        0.0_f64.to_bits()
    } else {
        bits
    }
}
