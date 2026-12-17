use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::Utc;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

/// Log level filter threshold (ordered from least verbose to most verbose).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LevelThreshold {
    Off,
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LevelThreshold {
    fn parse(raw: &str) -> Option<Self> {
        if raw.eq_ignore_ascii_case("off") {
            Some(Self::Off)
        } else if raw.eq_ignore_ascii_case("error") {
            Some(Self::Error)
        } else if raw.eq_ignore_ascii_case("warn") {
            Some(Self::Warn)
        } else if raw.eq_ignore_ascii_case("info") {
            Some(Self::Info)
        } else if raw.eq_ignore_ascii_case("debug") {
            Some(Self::Debug)
        } else if raw.eq_ignore_ascii_case("trace") {
            Some(Self::Trace)
        } else {
            None
        }
    }

    const fn from_level(level: Level) -> Self {
        match level {
            Level::ERROR => Self::Error,
            Level::WARN => Self::Warn,
            Level::INFO => Self::Info,
            Level::DEBUG => Self::Debug,
            Level::TRACE => Self::Trace,
        }
    }

    const fn allows(self, level: Level) -> bool {
        (Self::from_level(level) as u8) <= (self as u8) && !matches!(self, Self::Off)
    }
}

/// Pure `RUST_LOG`-compatible target/level filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFilter {
    default_level: LevelThreshold,
    targets: Vec<(String, LevelThreshold)>,
}

impl LogFilter {
    /// Parses a `RUST_LOG`-style specification (e.g. `"warn,bq_lite_server=info,hyper=off"`).
    ///
    /// Matches `tracing_subscriber::EnvFilter::from_default_env()` default behavior:
    /// when empty or unset, defaults to `ERROR`.
    #[must_use]
    pub fn parse(spec: &str) -> Self {
        let mut default_level = LevelThreshold::Error;
        let mut targets = Vec::new();

        for part in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some((target, level_str)) = part.split_once('=') {
                let target = target.trim();
                if let Some(level) = LevelThreshold::parse(level_str.trim()) {
                    if target.is_empty() {
                        default_level = level;
                    } else {
                        targets.push((target.to_owned(), level));
                    }
                }
            } else if let Some(level) = LevelThreshold::parse(part) {
                default_level = level;
            }
        }

        Self {
            default_level,
            targets,
        }
    }

    /// Returns whether an event for `target` at `level` should be emitted.
    #[must_use]
    pub fn allows(&self, target: &str, level: Level) -> bool {
        let mut matched: Option<(usize, LevelThreshold)> = None;
        for (prefix, threshold) in &self.targets {
            if target_matches(target, prefix) {
                let len = prefix.len();
                if matched.is_none_or(|(best, _)| len >= best) {
                    matched = Some((len, *threshold));
                }
            }
        }
        let threshold = matched.map_or(self.default_level, |(_, t)| t);
        threshold.allows(level)
    }
}

fn target_matches(target: &str, prefix: &str) -> bool {
    if target == prefix {
        return true;
    }
    target
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with("::"))
}

/// Formats a single log line as a pure string (no I/O).
#[must_use]
pub fn format_event(
    timestamp: &str,
    level: Level,
    target: &str,
    message: &str,
    fields: &[(String, String)],
) -> String {
    let mut line = format!("{timestamp} {:>5} {target}:", level.as_str());
    if !message.is_empty() {
        line.push(' ');
        line.push_str(message);
    }
    for (k, v) in fields {
        line.push(' ');
        line.push_str(k);
        line.push('=');
        line.push_str(v);
    }
    line
}

#[derive(Default)]
struct FieldCollector {
    message: String,
    fields: Vec<(String, String)>,
}

impl Visit for FieldCollector {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let formatted = format!("{value:?}");
        if field.name() == "message" {
            self.message = formatted;
        } else {
            self.fields.push((field.name().to_owned(), formatted));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            value.clone_into(&mut self.message);
        } else {
            self.fields
                .push((field.name().to_owned(), value.to_owned()));
        }
    }
}

struct StderrSubscriber {
    filter: LogFilter,
    next_id: AtomicU64,
}

impl Subscriber for StderrSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.filter.allows(metadata.target(), *metadata.level())
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let meta = event.metadata();
        if !self.filter.allows(meta.target(), *meta.level()) {
            return;
        }
        let mut collector = FieldCollector::default();
        event.record(&mut collector);
        let ts = Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
        let line = format_event(
            &ts,
            *meta.level(),
            meta.target(),
            &collector.message,
            &collector.fields,
        );
        let _ = writeln!(std::io::stderr(), "{line}");
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

/// Installs the global stderr `tracing` subscriber configured from `RUST_LOG`.
pub fn init_logging() {
    let spec = std::env::var("RUST_LOG").unwrap_or_default();
    let subscriber = StderrSubscriber {
        filter: LogFilter::parse(&spec),
        next_id: AtomicU64::new(1),
    };
    let _ = tracing::subscriber::set_global_default(subscriber);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_spec_defaults_to_error_only() {
        let f = LogFilter::parse("");
        assert!(f.allows("bq_lite_server", Level::ERROR));
        assert!(!f.allows("bq_lite_server", Level::WARN));
        assert!(!f.allows("bq_lite_server", Level::INFO));
    }

    #[test]
    fn parses_global_and_target_directives_with_specificity() {
        let f = LogFilter::parse("warn,bq_lite_server=info,bq_lite_server::state=debug,hyper=off");
        assert!(f.allows("other_crate", Level::WARN));
        assert!(!f.allows("other_crate", Level::INFO));

        assert!(f.allows("bq_lite_server", Level::INFO));
        assert!(!f.allows("bq_lite_server", Level::DEBUG));

        assert!(f.allows("bq_lite_server::state", Level::DEBUG));
        assert!(f.allows("bq_lite_server::state::jobs", Level::DEBUG));
        assert!(!f.allows("bq_lite_server::state", Level::TRACE));

        // Target prefix must match module boundary, not arbitrary substring.
        assert!(!f.allows("bq_lite_server_other", Level::INFO));

        assert!(!f.allows("hyper", Level::ERROR));
        assert!(!f.allows("hyper::proto", Level::ERROR));
    }

    #[test]
    fn ignores_invalid_directives_and_handles_case() {
        let f = LogFilter::parse("INFO, bogus=notalevel, =DEBUG");
        assert!(f.allows("any", Level::DEBUG));
        assert!(!f.allows("any", Level::TRACE));
    }

    #[test]
    fn formats_event_line_deterministically() {
        let line = format_event(
            "2026-01-01T00:00:00.000000Z",
            Level::INFO,
            "bq_lite_server",
            "listening",
            &[("port".to_owned(), "9050".to_owned())],
        );
        assert_eq!(
            line,
            "2026-01-01T00:00:00.000000Z  INFO bq_lite_server: listening port=9050"
        );
    }
}
