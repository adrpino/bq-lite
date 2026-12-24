//! Text of `FLOAT64`, `DATETIME` and `TIME` cells in REST responses.

use chrono::{NaiveDateTime, NaiveTime, Timelike};

/// Plain decimals between 1e-3 and 1e7, otherwise a mantissa and `E` exponent: `1.0E15`.
pub(super) fn float64_text(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_owned();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    let magnitude = f.abs();
    if f.to_bits() << 1 == 0 || (1e-3..1e7).contains(&magnitude) {
        return format!("{f:?}");
    }
    let shortest = format!("{f:e}");
    let (mantissa, exponent) = shortest.split_once('e').unwrap_or((&shortest, "0"));
    if mantissa.contains('.') {
        return format!("{mantissa}E{exponent}");
    }
    // One digit is written as two, and those two are the closest ones: 4.9E-324, not 5.0E-324.
    let two_digits = format!("{f:.1e}");
    two_digits.replacen('e', "E", 1)
}

/// A fraction has six digits and is left out when it is zero.
pub(super) fn datetime_text(dt: &NaiveDateTime) -> String {
    format!("{}T{}", dt.format("%Y-%m-%d"), time_text(dt.time()))
}

pub(super) fn time_text(t: NaiveTime) -> String {
    if t.nanosecond() / 1_000 == 0 {
        t.format("%H:%M:%S").to_string()
    } else {
        t.format("%H:%M:%S%.6f").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::float64_text;

    #[test]
    fn float_text_matches_recorded_bigquery_cells() {
        for (value, text) in [
            (1.0, "1.0"),
            (-0.0, "-0.0"),
            (0.001, "0.001"),
            (1e-4, "1.0E-4"),
            (1e7, "1.0E7"),
            (12_345_678.0, "1.2345678E7"),
            (123_456.789, "123456.789"),
            (1e22, "1.0E22"),
            (1e23, "1.0E23"),
            (2e-323, "2.0E-323"),
            (5e-324, "4.9E-324"),
            (9.223_372_036_854_776e18, "9.223372036854776E18"),
        ] {
            assert_eq!(float64_text(value), text);
        }
    }
}
