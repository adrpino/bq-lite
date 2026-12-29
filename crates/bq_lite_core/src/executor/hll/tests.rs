//! `bigquery_parity` compares sketches and estimates with the ones of `BigQuery`.

use super::{typed_hash, Sketch};
use crate::types::BqValue;

fn integers(precision: u32, last: i64) -> Sketch {
    let hashes: Vec<u64> = (1..=last)
        .filter_map(|n| typed_hash(&BqValue::Int64(n)))
        .map(|(_, hash)| hash)
        .collect();
    Sketch::of_hashes(8, precision, &hashes)
}

#[test]
fn bytes_are_read_back() {
    for (precision, last) in [(10, 0), (10, 5), (10, 3000), (15, 200), (24, 50)] {
        let sketch = integers(precision, last);
        assert_eq!(Sketch::from_bytes(&sketch.to_bytes()), Some(sketch));
    }
}

#[test]
fn other_bytes_are_not_sketches() {
    let bytes = integers(10, 3000).to_bytes();
    assert_eq!(Sketch::from_bytes(b"abc"), None);
    assert_eq!(Sketch::from_bytes(b""), None);
    for end in 0..bytes.len() {
        assert_eq!(Sketch::from_bytes(&bytes[..end]), None, "{end}");
    }
}

#[test]
fn merging_is_the_same_as_adding_all_values() {
    for (first, second) in [(12, 12), (12, 10), (10, 12), (24, 10)] {
        for last in [3, 400, 9000] {
            let mut merged = integers(first, last);
            assert!(merged.merge(&integers(second, last * 2)));
            let expected = integers(first.min(second), last * 2);
            assert_eq!(
                merged.registers, expected.registers,
                "{first} {second} {last}"
            );
            assert_eq!(merged.estimate(), expected.estimate());
        }
    }
}
