//! `TO_JSON_STRING`: writes a value as JSON text, keeping field order and repeated field names.

use serde_json::Value as JsonValue;

use crate::types::{
    bq_value_to_json, format_float64, json_to_pretty_text, json_to_text, BqStructFieldValue,
    BqValue,
};

use super::json_raw::fits_in_double;

pub(super) fn to_json_text(val: &BqValue, pretty: bool) -> String {
    let mut out = String::new();
    Writer {
        out: &mut out,
        pretty,
    }
    .value(val, 0);
    out
}

struct Writer<'a> {
    out: &'a mut String,
    pretty: bool,
}

impl Writer<'_> {
    fn line(&mut self, depth: usize) {
        if self.pretty {
            self.out.push('\n');
            self.out.extend(std::iter::repeat_n(' ', depth * 2));
        }
    }

    fn value(&mut self, val: &BqValue, depth: usize) {
        match val {
            BqValue::Struct(fields) => self.fields(fields, depth),
            BqValue::Array(items) => {
                self.out.push('[');
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        self.out.push(',');
                    }
                    self.line(depth + 1);
                    self.value(item, depth + 1);
                }
                if !items.is_empty() {
                    self.line(depth);
                }
                self.out.push(']');
            }
            BqValue::Json(j) if self.pretty => {
                let indent = format!("\n{}", " ".repeat(depth * 2));
                self.out
                    .push_str(&json_to_pretty_text(j).replace('\n', &indent));
            }
            BqValue::Json(j) => self.out.push_str(&json_to_text(j)),
            BqValue::Float64(v) if v.is_finite() => self.out.push_str(&format_float64(*v)),
            BqValue::Int64(_) | BqValue::Numeric(_) | BqValue::BigNumeric(_) => {
                let text = val.to_string();
                // Every NUMERIC with a fraction is quoted.
                if !text.contains('.') && fits_in_double(&text) {
                    self.out.push_str(&text);
                } else {
                    self.out.push('"');
                    self.out.push_str(&text);
                    self.out.push('"');
                }
            }
            BqValue::Range(range) => {
                let bound = |name: &str, v: &Option<BqValue>| BqStructFieldValue {
                    name: Some(name.to_owned()),
                    value: v.clone().unwrap_or(BqValue::Null),
                };
                self.fields(
                    &[bound("start", &range.start), bound("end", &range.end)],
                    depth,
                );
            }
            BqValue::Null
            | BqValue::Bool(_)
            | BqValue::Float64(_)
            | BqValue::String(_)
            | BqValue::StringCi(_)
            | BqValue::Bytes(_)
            | BqValue::Date(_)
            | BqValue::Datetime(_)
            | BqValue::Time(_)
            | BqValue::Timestamp(_)
            | BqValue::Interval(_)
            | BqValue::Geography(_) => {
                let json = bq_value_to_json(val, false).unwrap_or(JsonValue::Null);
                self.out.push_str(&json_to_text(&json));
            }
        }
    }

    fn fields(&mut self, fields: &[BqStructFieldValue], depth: usize) {
        self.out.push('{');
        for (idx, field) in fields.iter().enumerate() {
            if idx > 0 {
                self.out.push(',');
            }
            self.line(depth + 1);
            let name = JsonValue::from(field.name.as_deref().unwrap_or(""));
            self.out.push_str(&name.to_string());
            self.out.push_str(if self.pretty { ": " } else { ":" });
            self.value(&field.value, depth + 1);
        }
        if !fields.is_empty() {
            self.line(depth);
        }
        self.out.push('}');
    }
}
