use crate::types::BqValue;

/// Text of a value in exported CSV and JSON files.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only these types are exported differently from CAST(... AS STRING)"
)]
pub(super) fn export_text(val: &BqValue) -> String {
    match val {
        BqValue::Float64(v) if v.is_nan() => "NaN".to_owned(),
        BqValue::Float64(v) if v.is_infinite() => {
            if *v > 0.0 { "Infinity" } else { "-Infinity" }.to_owned()
        }
        BqValue::Float64(v) => v.to_string(),
        BqValue::Datetime(v) => v.format("%Y-%m-%d %H:%M:%S%.f").to_string(),
        BqValue::Time(v) => v.format("%H:%M:%S%.f").to_string(),
        BqValue::Timestamp(v) => v.format("%Y-%m-%d %H:%M:%S%.f UTC").to_string(),
        other => other.to_string(),
    }
}
