use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;

use crate::repl::OutputFormat;

/// Parsed CLI configuration for `bq-lite-server`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Cli {
    pub command: Option<Command>,
    pub host: Option<IpAddr>,
    pub port: Option<u16>,
    pub grpc_port: Option<u16>,
    pub project: Option<String>,
    pub data_dir: Option<PathBuf>,
    pub memory: bool,
    pub seed: Option<PathBuf>,
    pub quiet: bool,
    pub max_jobs: Option<usize>,
    pub max_result_bytes: Option<usize>,
    pub cors_origin: Option<String>,
    pub chunk_cache_mb: Option<usize>,
    pub max_upload_mb: Option<usize>,
    pub features: FeatureFlags,
}

/// Optional engine/server feature toggles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FeatureFlags {
    pub allow_local_files: bool,
    pub with_bqutil: bool,
}

/// Top-level CLI subcommands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Serve,
    Repl,
    Exec {
        sql: Option<String>,
        file: Option<PathBuf>,
        format: OutputFormat,
    },
    Env {
        credentials_json: bool,
    },
}

/// Outcome of pure CLI argument parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseOutcome {
    Run(Box<Cli>),
    Help(String),
    Version(String),
}

/// Error returned when CLI arguments are invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError(String);

impl CliError {
    fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CliError {}

impl Cli {
    /// Parses CLI arguments starting with argv[0] (program name).
    pub fn try_parse_from<I, S>(args: I) -> Result<Self, CliError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        match parse_args(args)? {
            ParseOutcome::Run(cli) => Ok(*cli),
            ParseOutcome::Help(text) | ParseOutcome::Version(text) => Err(CliError::new(text)),
        }
    }
}

const TOP_HELP: &str = "\
Local BigQuery REST v2, gRPC Storage API emulator, one-shot SQL runner & REPL

Usage: bq-lite-server [OPTIONS] [COMMAND]

Commands:
  serve  Start the HTTP REST v2 + gRPC Storage API server (default)
  repl   Launch an interactive GoogleSQL CLI REPL
  exec   Execute a one-shot GoogleSQL query or script and exit
  env    Print zero-credential environment exports (or dummy ADC JSON)

Options:
  -v, --version                  Print version information
  -h, --help                     Print help
      --host <HOST>              Bind host address (env: BQ_LITE_HOST)
      --port <PORT>              HTTP REST v2 port (env: BQ_LITE_PORT, default: 9050)
      --grpc-port <GRPC_PORT>    gRPC Storage API port (env: BQ_LITE_GRPC_PORT, default: 9060)
      --project <PROJECT>        Default GCP project ID (env: BQ_LITE_PROJECT, default: local)
      --data-dir <DATA_DIR>      Directory for redb persistence (env: BQ_LITE_DATA_DIR)
      --memory                   Run completely in memory without disk persistence
      --seed <SEED>              Execute a SQL seed file on server startup
  -q, --quiet                    Suppress startup logs
      --max-jobs <N>             Maximum retained jobs in memory (env: BQ_LITE_MAX_JOBS)
      --max-result-bytes <N>     Maximum cached result bytes (env: BQ_LITE_MAX_RESULT_BYTES)
      --cors-origin <ORIGIN>     Access-Control-Allow-Origin header (env: BQ_LITE_CORS_ORIGIN)
      --chunk-cache-mb <MB>      Decoded chunk LRU cache budget in MiB (default: 64)
      --max-upload-mb <MB>       Maximum media upload body size in MiB (default: 512)
      --allow-local-files        Allow non-gs:// local file URIs
      --with-bqutil              Pre-load curated Apache-2.0 bqutil.fn.* UDFs
";

const EXEC_HELP: &str = "\
Execute a one-shot GoogleSQL query or script and exit

Usage: bq-lite-server exec [OPTIONS] [SQL]

Arguments:
  [SQL]  Inline SQL query or script to execute

Options:
  -f, --file <FILE>      Path to a .sql file to execute
      --format <FORMAT>  Output format: table, json, csv [default: table]
  -h, --help             Print help
";

const ENV_HELP: &str = "\
Print zero-credential environment exports (or dummy ADC JSON)

Usage: bq-lite-server env [OPTIONS]

Options:
      --credentials-json  Print a dummy service_account credentials JSON
  -h, --help              Print help
";

fn version_string() -> String {
    format!("bq-lite-server {}", env!("CARGO_PKG_VERSION"))
}

const fn help_for(cmd: Option<&Command>) -> &'static str {
    match cmd {
        Some(Command::Exec { .. }) => EXEC_HELP,
        Some(Command::Env { .. }) => ENV_HELP,
        Some(Command::Serve | Command::Repl) | None => TOP_HELP,
    }
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    arg.split_once('=')
        .map_or((arg, None), |(k, v)| (k, Some(v)))
}

fn next_value(
    flag: &str,
    inline: Option<&str>,
    iter: &mut std::vec::IntoIter<String>,
) -> Result<String, CliError> {
    if let Some(val) = inline {
        return Ok(val.to_owned());
    }
    iter.next()
        .ok_or_else(|| CliError::new(format!("missing value for option '{flag}'")))
}

fn parse_typed<T: std::str::FromStr>(flag: &str, raw: &str) -> Result<T, CliError>
where
    T::Err: fmt::Display,
{
    raw.parse::<T>()
        .map_err(|err| CliError::new(format!("invalid value '{raw}' for '{flag}': {err}")))
}

fn reject_inline(flag: &str, inline: Option<&str>) -> Result<(), CliError> {
    if inline.is_some() {
        return Err(CliError::new(format!(
            "flag '{flag}' does not accept a value"
        )));
    }
    Ok(())
}

fn apply_global_flag(
    cli: &mut Cli,
    flag: &str,
    inline: Option<&str>,
    iter: &mut std::vec::IntoIter<String>,
) -> Result<bool, CliError> {
    match flag {
        "--host" => cli.host = Some(parse_typed(flag, &next_value(flag, inline, iter)?)?),
        "--port" => cli.port = Some(parse_typed(flag, &next_value(flag, inline, iter)?)?),
        "--grpc-port" => cli.grpc_port = Some(parse_typed(flag, &next_value(flag, inline, iter)?)?),
        "--project" => cli.project = Some(next_value(flag, inline, iter)?),
        "--data-dir" => cli.data_dir = Some(PathBuf::from(next_value(flag, inline, iter)?)),
        "--seed" => cli.seed = Some(PathBuf::from(next_value(flag, inline, iter)?)),
        "--max-jobs" => cli.max_jobs = Some(parse_typed(flag, &next_value(flag, inline, iter)?)?),
        "--max-result-bytes" => {
            cli.max_result_bytes = Some(parse_typed(flag, &next_value(flag, inline, iter)?)?);
        }
        "--cors-origin" => cli.cors_origin = Some(next_value(flag, inline, iter)?),
        "--chunk-cache-mb" => {
            cli.chunk_cache_mb = Some(parse_typed(flag, &next_value(flag, inline, iter)?)?);
        }
        "--max-upload-mb" => {
            cli.max_upload_mb = Some(parse_typed(flag, &next_value(flag, inline, iter)?)?);
        }
        "--memory" => {
            reject_inline(flag, inline)?;
            cli.memory = true;
        }
        "-q" | "--quiet" => {
            reject_inline(flag, inline)?;
            cli.quiet = true;
        }
        "--allow-local-files" => {
            reject_inline(flag, inline)?;
            cli.features.allow_local_files = true;
        }
        "--with-bqutil" => {
            reject_inline(flag, inline)?;
            cli.features.with_bqutil = true;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn apply_subcommand_flag(
    cmd: Option<&mut Command>,
    flag: &str,
    inline: Option<&str>,
    iter: &mut std::vec::IntoIter<String>,
) -> Result<bool, CliError> {
    match (cmd, flag) {
        (Some(Command::Exec { file, .. }), "-f" | "--file") => {
            *file = Some(PathBuf::from(next_value(flag, inline, iter)?));
            Ok(true)
        }
        (Some(Command::Exec { format, .. }), "--format") => {
            let raw = next_value(flag, inline, iter)?;
            *format = parse_typed(flag, &raw)?;
            Ok(true)
        }
        (Some(Command::Env { credentials_json }), "--credentials-json") => {
            reject_inline(flag, inline)?;
            *credentials_json = true;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn apply_positional(cli: &mut Cli, token: String) -> Result<(), CliError> {
    match &mut cli.command {
        None => {
            cli.command = Some(match token.as_str() {
                "serve" => Command::Serve,
                "repl" => Command::Repl,
                "exec" => Command::Exec {
                    sql: None,
                    file: None,
                    format: OutputFormat::Table,
                },
                "env" => Command::Env {
                    credentials_json: false,
                },
                _ => return Err(CliError::new(format!("unknown subcommand '{token}'"))),
            });
            Ok(())
        }
        Some(Command::Exec { sql, .. }) if sql.is_none() => {
            *sql = Some(token);
            Ok(())
        }
        Some(_) => Err(CliError::new(format!("unexpected argument '{token}'"))),
    }
}

/// Pure parser for `bq-lite-server` command-line arguments (expects `argv[0]` first).
pub fn parse_args<I, S>(args: I) -> Result<ParseOutcome, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut iter = args
        .into_iter()
        .skip(1)
        .map(Into::into)
        .collect::<Vec<_>>()
        .into_iter();
    let mut cli = Cli::default();
    let mut after_double_dash = false;

    while let Some(arg) = iter.next() {
        if after_double_dash {
            apply_positional(&mut cli, arg)?;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if arg == "-h" || arg == "--help" {
            return Ok(ParseOutcome::Help(
                help_for(cli.command.as_ref()).to_owned(),
            ));
        }
        if arg == "-v" || arg == "--version" {
            return Ok(ParseOutcome::Version(version_string()));
        }
        if arg.starts_with('-') && arg != "-" {
            let (flag, inline) = split_flag(&arg);
            if apply_global_flag(&mut cli, flag, inline, &mut iter)? {
                continue;
            }
            if apply_subcommand_flag(cli.command.as_mut(), flag, inline, &mut iter)? {
                continue;
            }
            return Err(CliError::new(format!("unknown option '{flag}'")));
        }
        apply_positional(&mut cli, arg)?;
    }

    Ok(ParseOutcome::Run(Box::new(cli)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_with_no_args() {
        let cli = Cli::try_parse_from(["bq-lite-server"]).unwrap();
        assert_eq!(cli, Cli::default());
    }

    #[test]
    fn parses_help_and_version_outcomes() {
        assert!(matches!(
            parse_args(["bq-lite-server", "--version"]).unwrap(),
            ParseOutcome::Version(v) if v.starts_with("bq-lite-server ")
        ));
        assert!(matches!(
            parse_args(["bq-lite-server", "-v"]).unwrap(),
            ParseOutcome::Version(v) if v.starts_with("bq-lite-server ")
        ));
        assert!(matches!(
            parse_args(["bq-lite-server", "-h"]).unwrap(),
            ParseOutcome::Help(h) if h.contains("Commands:")
        ));
        assert!(matches!(
            parse_args(["bq-lite-server", "exec", "--help"]).unwrap(),
            ParseOutcome::Help(h) if h.contains("--format")
        ));
    }

    #[test]
    fn parses_global_flags_before_and_after_subcommand() {
        let cli = Cli::try_parse_from([
            "bq-lite-server",
            "--host=0.0.0.0",
            "--port",
            "9123",
            "--grpc-port=9124",
            "--project",
            "my-proj",
            "serve",
            "--data-dir",
            "/tmp/bq",
            "--memory",
            "--seed=/tmp/seed.sql",
            "-q",
            "--max-jobs=100",
            "--max-result-bytes",
            "1024",
            "--cors-origin=*",
            "--chunk-cache-mb=128",
            "--max-upload-mb",
            "256",
            "--allow-local-files",
            "--with-bqutil",
        ])
        .unwrap();
        assert_eq!(cli.command, Some(Command::Serve));
        assert_eq!(cli.host, Some(IpAddr::from([0, 0, 0, 0])));
        assert_eq!(cli.port, Some(9123));
        assert_eq!(cli.grpc_port, Some(9124));
        assert_eq!(cli.project.as_deref(), Some("my-proj"));
        assert_eq!(cli.data_dir, Some(PathBuf::from("/tmp/bq")));
        assert!(cli.memory);
        assert_eq!(cli.seed, Some(PathBuf::from("/tmp/seed.sql")));
        assert!(cli.quiet);
        assert_eq!(cli.max_jobs, Some(100));
        assert_eq!(cli.max_result_bytes, Some(1024));
        assert_eq!(cli.cors_origin.as_deref(), Some("*"));
        assert_eq!(cli.chunk_cache_mb, Some(128));
        assert_eq!(cli.max_upload_mb, Some(256));
        assert!(cli.features.allow_local_files);
        assert!(cli.features.with_bqutil);
    }

    #[test]
    fn parses_exec_subcommand_variants() {
        let cli = Cli::try_parse_from([
            "bq-lite-server",
            "exec",
            "--format=json",
            "-f",
            "query.sql",
            "SELECT 1",
        ])
        .unwrap();
        assert_eq!(
            cli.command,
            Some(Command::Exec {
                sql: Some("SELECT 1".to_owned()),
                file: Some(PathBuf::from("query.sql")),
                format: OutputFormat::Json,
            })
        );

        let cli_dash = Cli::try_parse_from(["bq-lite-server", "exec", "--", "-1"]).unwrap();
        assert_eq!(
            cli_dash.command,
            Some(Command::Exec {
                sql: Some("-1".to_owned()),
                file: None,
                format: OutputFormat::Table,
            })
        );
    }

    #[test]
    fn rejects_invalid_flags_values_and_subcommands() {
        assert!(parse_args(["bq-lite-server", "--bogus"]).is_err());
        assert!(parse_args(["bq-lite-server", "--port", "not-a-port"]).is_err());
        assert!(parse_args(["bq-lite-server", "--port"]).is_err());
        assert!(parse_args(["bq-lite-server", "--memory=true"]).is_err());
        assert!(parse_args(["bq-lite-server", "unknown-cmd"]).is_err());
        assert!(parse_args(["bq-lite-server", "exec", "--format", "xml"]).is_err());
        assert!(parse_args(["bq-lite-server", "serve", "--credentials-json"]).is_err());
        assert!(parse_args(["bq-lite-server", "exec", "SELECT 1", "extra"]).is_err());
    }
}
