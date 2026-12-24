//! Shared export serialization (CSV, NDJSON, Parquet) and compression (GZIP)
//! used by both REST Extract jobs and `EXPORT DATA` statements.

use std::io::Write as _;

use flate2::write::GzEncoder;
use flate2::Compression;

use crate::catalog::ColumnSchema;
use crate::error::{BqError, BqResult};
use crate::executor::{QueryColumn, QueryResult};
use crate::io::csv_json::export_ndjson;
use crate::io::parquet_codec::export_parquet;
use crate::types::BqValue;

/// Configurable options for CSV exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CsvExportOptions {
    pub print_header: bool,
    pub field_delimiter: u8,
}

impl Default for CsvExportOptions {
    fn default() -> Self {
        Self {
            print_header: true,
            field_delimiter: b',',
        }
    }
}

/// Supported export file formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Json,
    Parquet,
}

impl ExportFormat {
    /// Parses a `BigQuery` export format string (`CSV`, `JSON`, `NEWLINE_DELIMITED_JSON`, `PARQUET`).
    pub fn parse(raw: &str, context_label: &str) -> BqResult<Self> {
        match raw.to_ascii_uppercase().as_str() {
            "CSV" => Ok(Self::Csv),
            "JSON" | "NEWLINE_DELIMITED_JSON" => Ok(Self::Json),
            "PARQUET" => Ok(Self::Parquet),
            other => Err(BqError::unimplemented(format!(
                "{context_label} '{other}' is not implemented"
            ))),
        }
    }
}

/// Supported export compression codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportCompression {
    None,
    Gzip,
}

impl ExportCompression {
    /// Parses a `BigQuery` export compression string (`NONE`, `GZIP`).
    pub fn parse(raw: &str) -> BqResult<Self> {
        match raw.to_ascii_uppercase().as_str() {
            "" | "NONE" => Ok(Self::None),
            "GZIP" => Ok(Self::Gzip),
            other => Err(BqError::invalid_argument(format!(
                "Unsupported export compression '{other}'"
            ))),
        }
    }
}

/// Parses a single-byte ASCII field delimiter for CSV exports.
pub fn parse_field_delimiter(raw: &str) -> BqResult<u8> {
    if raw == "\\t" {
        return Ok(b'\t');
    }
    let bytes = raw.as_bytes();
    if bytes.len() == 1 {
        if let Some(&b) = bytes.first() {
            return Ok(b);
        }
    }
    Err(BqError::invalid_argument(format!(
        "Invalid field delimiter '{raw}': must be a single ASCII character"
    )))
}

/// Exports rows as CSV bytes with configurable header and field delimiter.
pub fn export_csv_with_options(
    columns: &[ColumnSchema],
    rows: &[Vec<BqValue>],
    opts: &CsvExportOptions,
) -> BqResult<Vec<u8>> {
    let mut wtr = csv::WriterBuilder::new()
        .delimiter(opts.field_delimiter)
        .from_writer(Vec::new());
    if opts.print_header {
        let headers: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        wtr.write_record(headers)
            .map_err(|e| BqError::internal(format!("CSV header write failed: {e}")))?;
    }
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .map(|v| {
                if v.is_null() {
                    String::new()
                } else {
                    super::cell_text::export_text(v)
                }
            })
            .collect();
        wtr.write_record(&cells)
            .map_err(|e| BqError::internal(format!("CSV row write failed: {e}")))?;
    }
    wtr.into_inner()
        .map_err(|e| BqError::internal(format!("CSV flush failed: {e}")))
}

/// Serializes rows into the requested format and optional compression codec.
pub fn serialize_export(
    columns: &[ColumnSchema],
    rows: &[Vec<BqValue>],
    format: ExportFormat,
    csv_opts: &CsvExportOptions,
    compression: ExportCompression,
) -> BqResult<Vec<u8>> {
    let raw = match format {
        ExportFormat::Csv => export_csv_with_options(columns, rows, csv_opts)?,
        ExportFormat::Json => export_ndjson(columns, rows)?,
        ExportFormat::Parquet => {
            let qcols: Vec<QueryColumn> = columns
                .iter()
                .map(|c| QueryColumn::new(&c.name, c.ty.clone()))
                .collect();
            export_parquet(&QueryResult::new(qcols, rows.to_vec()))?
        }
    };
    match compression {
        ExportCompression::None => Ok(raw),
        ExportCompression::Gzip => gzip_compress(&raw),
    }
}

fn gzip_compress(data: &[u8]) -> BqResult<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(data)
        .map_err(|e| BqError::internal(format!("GZIP compression failed: {e}")))?;
    encoder
        .finish()
        .map_err(|e| BqError::internal(format!("GZIP finish failed: {e}")))
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use flate2::read::GzDecoder;

    use super::*;
    use crate::types::BqType;

    fn sample_data() -> (Vec<ColumnSchema>, Vec<Vec<BqValue>>) {
        let cols = vec![
            ColumnSchema::new("id", BqType::Int64),
            ColumnSchema::new("label", BqType::String),
        ];
        let rows = vec![
            vec![BqValue::Int64(1), BqValue::String("a".to_owned())],
            vec![BqValue::Int64(2), BqValue::Null],
        ];
        (cols, rows)
    }

    #[test]
    fn csv_honors_print_header_false_and_delimiter() {
        let (cols, rows) = sample_data();
        let opts = CsvExportOptions {
            print_header: false,
            field_delimiter: b'|',
        };
        let bytes = serialize_export(
            &cols,
            &rows,
            ExportFormat::Csv,
            &opts,
            ExportCompression::None,
        )
        .expect("csv");
        let text = String::from_utf8(bytes).expect("utf8");
        assert_eq!(text, "1|a\n2|\n");
    }

    #[test]
    fn gzip_compression_produces_valid_gzip_stream() {
        let (cols, rows) = sample_data();
        let bytes = serialize_export(
            &cols,
            &rows,
            ExportFormat::Csv,
            &CsvExportOptions::default(),
            ExportCompression::Gzip,
        )
        .expect("gzip");
        assert!(bytes.starts_with(&[0x1f, 0x8b]));
        let mut decoder = GzDecoder::new(bytes.as_slice());
        let mut out = String::new();
        decoder.read_to_string(&mut out).expect("gunzip");
        assert_eq!(out, "id,label\n1,a\n2,\n");
    }

    #[test]
    fn avro_returns_unimplemented() {
        let err = ExportFormat::parse("AVRO", "Extract destinationFormat").expect_err("avro");
        assert_eq!(err.api_reason(), "notImplemented");
    }
}
