use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use bq_lite_server::grpc::serve_grpc_with_listener;
use bq_lite_server::repl::{run_exec, run_repl, OutputFormat};
use bq_lite_server::{build_router, ServerState};
use clap::{Parser, Subcommand};
use mimalloc::MiMalloc;
use tokio::net::TcpListener;
use tracing::info;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[derive(Debug, Parser)]
#[command(
    name = "bq-lite-server",
    version,
    disable_version_flag = true,
    about = "Local BigQuery REST v2, gRPC Storage API emulator, one-shot SQL runner & REPL"
)]
struct Cli {
    /// Print version information
    #[arg(short = 'v', long = "version", action = clap::ArgAction::Version)]
    version: (),

    #[command(subcommand)]
    command: Option<Command>,

    /// Bind host address for HTTP REST and gRPC listeners (env: `BQ_LITE_HOST`)
    #[arg(long, global = true)]
    host: Option<IpAddr>,

    /// Port for the HTTP REST v2 API (env: `BQ_LITE_PORT`, default: 9050)
    #[arg(long, global = true)]
    port: Option<u16>,

    /// Port for the gRPC Storage Read/Write API (env: `BQ_LITE_GRPC_PORT`, default: 9060)
    #[arg(long, global = true)]
    grpc_port: Option<u16>,

    /// Default GCP project ID (env: `BQ_LITE_PROJECT`, default: local)
    #[arg(long, global = true)]
    project: Option<String>,

    /// Directory for redb persistence across restarts (env: `BQ_LITE_DATA_DIR`)
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    /// Run completely in memory without disk persistence
    #[arg(long, global = true)]
    memory: bool,

    /// Execute a SQL seed file on server startup before serving requests
    #[arg(long, global = true)]
    seed: Option<PathBuf>,

    /// Suppress startup logs (useful for CI and agent harnesses)
    #[arg(short = 'q', long, global = true)]
    quiet: bool,

    /// Maximum retained jobs in memory (env: `BQ_LITE_MAX_JOBS`, default: 500)
    #[arg(long, global = true)]
    max_jobs: Option<usize>,

    /// Maximum retained cached query/read result bytes (env: `BQ_LITE_MAX_RESULT_BYTES`, default: 33554432)
    #[arg(long, global = true)]
    max_result_bytes: Option<usize>,

    /// Allow non-gs:// local file URIs in LOAD DATA, external tables, and extract jobs (env: `BQ_LITE_ALLOW_LOCAL_FILES`)
    #[arg(long, global = true)]
    allow_local_files: bool,

    /// Optional Access-Control-Allow-Origin header value for browser clients (env: `BQ_LITE_CORS_ORIGIN`)
    #[arg(long, global = true)]
    cors_origin: Option<String>,

    /// Decoded chunk LRU cache budget in MiB for compressed RAM and redb disk storage (env: `BQ_LITE_CHUNK_CACHE_MB`, default: 64)
    #[arg(long, global = true)]
    chunk_cache_mb: Option<usize>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the HTTP REST v2 + gRPC Storage API server (default)
    Serve,
    /// Launch an interactive `GoogleSQL` CLI REPL
    Repl,
    /// Execute a one-shot `GoogleSQL` query or script and exit
    Exec {
        /// Inline SQL query or script to execute
        sql: Option<String>,
        /// Path to a `.sql` file to execute
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        /// Output format (table, json, csv)
        #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
        format: OutputFormat,
    },
    /// Print zero-credential environment exports (or dummy ADC JSON) for `bq` CLI, `dbt-bigquery`, and SDKs
    Env {
        /// Print a dummy `authorized_user` credentials JSON pointing `token_uri` at this server
        #[arg(long)]
        credentials_json: bool,
    },
}

struct ResolvedConfig {
    host: IpAddr,
    port: u16,
    grpc_port: u16,
    project: String,
    data_dir: Option<PathBuf>,
    max_jobs: Option<usize>,
    max_result_bytes: Option<usize>,
    allow_local_files: bool,
    cors_origin: Option<String>,
    chunk_cache_bytes: usize,
}

fn resolve_config(cli: &Cli) -> ResolvedConfig {
    let host = cli
        .host
        .or_else(|| {
            std::env::var("BQ_LITE_HOST")
                .ok()
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or_else(|| IpAddr::from([127, 0, 0, 1]));
    let port = cli
        .port
        .or_else(|| {
            std::env::var("BQ_LITE_PORT")
                .ok()
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or(9050);
    let grpc_port = cli
        .grpc_port
        .or_else(|| {
            std::env::var("BQ_LITE_GRPC_PORT")
                .ok()
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or(9060);
    let project = cli
        .project
        .clone()
        .or_else(|| std::env::var("BQ_LITE_PROJECT").ok())
        .unwrap_or_else(|| "local".to_owned());
    let data_dir = if cli.memory {
        None
    } else {
        cli.data_dir
            .clone()
            .or_else(|| std::env::var("BQ_LITE_DATA_DIR").ok().map(PathBuf::from))
    };
    let max_jobs = cli.max_jobs.or_else(|| {
        std::env::var("BQ_LITE_MAX_JOBS")
            .ok()
            .and_then(|s| s.parse().ok())
    });
    let max_result_bytes = cli.max_result_bytes.or_else(|| {
        std::env::var("BQ_LITE_MAX_RESULT_BYTES")
            .ok()
            .and_then(|s| s.parse().ok())
    });
    let allow_local_files = cli.allow_local_files
        || std::env::var("BQ_LITE_ALLOW_LOCAL_FILES")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let cors_origin = cli
        .cors_origin
        .clone()
        .or_else(|| std::env::var("BQ_LITE_CORS_ORIGIN").ok())
        .filter(|s| !s.trim().is_empty());
    let chunk_cache_mb = cli
        .chunk_cache_mb
        .or_else(|| {
            std::env::var("BQ_LITE_CHUNK_CACHE_MB")
                .ok()
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or(64);
    let chunk_cache_bytes = chunk_cache_mb.saturating_mul(1024 * 1024);
    ResolvedConfig {
        host,
        port,
        grpc_port,
        project,
        data_dir,
        max_jobs,
        max_result_bytes,
        allow_local_files,
        cors_origin,
        chunk_cache_bytes,
    }
}

fn local_connect_host(host: IpAddr) -> String {
    match host {
        IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_owned(),
        IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_owned(),
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    }
}

fn write_local_auth_env(
    cfg: &ResolvedConfig,
    credentials_json: bool,
    out: &mut impl std::io::Write,
) -> std::io::Result<()> {
    let host = local_connect_host(cfg.host);
    let authority = format!("{host}:{}", cfg.port);
    if credentials_json {
        let doc = serde_json::json!({
            "type": "authorized_user",
            "client_id": "bq-lite-local-client",
            "client_secret": "bq-lite-local-secret",
            "refresh_token": "bq-lite-local-refresh-token",
            "token_uri": format!("http://{authority}/token"),
            "quota_project_id": cfg.project,
        });
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&doc).unwrap_or_default()
        )
    } else {
        writeln!(out, "export GCE_METADATA_HOST=\"{authority}\"")?;
        writeln!(out, "export BIGQUERY_API_ENDPOINT=\"http://{authority}\"")?;
        writeln!(
            out,
            "export CLOUDSDK_API_ENDPOINT_OVERRIDES_BIGQUERY=\"http://{authority}/\""
        )?;
        writeln!(out, "export GOOGLE_CLOUD_PROJECT=\"{}\"", cfg.project)
    }
}

fn print_local_auth_env(cfg: &ResolvedConfig, credentials_json: bool) {
    let mut out = std::io::stdout();
    let _ = write_local_auth_env(cfg, credentials_json, &mut out);
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let cfg = resolve_config(&cli);
    let dir_opt = cfg.data_dir.as_deref();

    match cli.command {
        Some(Command::Repl) => return run_repl(&cfg.project, dir_opt),
        Some(Command::Exec { sql, file, format }) => {
            let query = match (sql, file) {
                (Some(s), _) => s,
                (None, Some(path)) => std::fs::read_to_string(path)?,
                (None, None) => {
                    return Err("Provide either an inline SQL string or --file <path>".into())
                }
            };
            let mut out = std::io::stdout();
            return run_exec(&cfg.project, dir_opt, &query, format, &mut out);
        }
        Some(Command::Env { credentials_json }) => {
            print_local_auth_env(&cfg, credentials_json);
            return Ok(());
        }
        Some(Command::Serve) | None => {}
    }

    if !cli.quiet {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .init();
    }

    let mut state = match dir_opt {
        Some(dir) => ServerState::with_data_dir_and_cache(
            &cfg.project,
            dir.to_path_buf(),
            cfg.chunk_cache_bytes,
        )?,
        None => ServerState::with_memory_cache(&cfg.project, cfg.chunk_cache_bytes),
    };
    if let Some(max_jobs) = cfg.max_jobs {
        state = state.with_max_retained_jobs(max_jobs);
    }
    if let Some(max_bytes) = cfg.max_result_bytes {
        state = state.with_max_retained_result_bytes(max_bytes);
    }
    state = state
        .with_allow_local_file_uris(cfg.allow_local_files)
        .with_cors_origin(cfg.cors_origin);
    if let Some(ref seed_path) = cli.seed {
        let seed_sql = std::fs::read_to_string(seed_path)?;
        state.engine.write().exec_script(&seed_sql)?;
        state.persist_if_enabled();
    }

    let http_listener = TcpListener::bind(SocketAddr::new(cfg.host, cfg.port)).await?;
    let grpc_listener = TcpListener::bind(SocketAddr::new(cfg.host, cfg.grpc_port)).await?;
    info!(
        host = %cfg.host,
        port = cfg.port,
        grpc_port = cfg.grpc_port,
        project = %cfg.project,
        data_dir = ?dir_opt,
        memory = cli.memory,
        "bq-lite-server listening (HTTP REST + gRPC Storage API)"
    );

    let app = build_router(state.clone());
    let http_fut = async move {
        axum::serve(http_listener, app)
            .await
            .map_err(|e| format!("HTTP server error: {e}"))
    };
    let grpc_fut = async move {
        serve_grpc_with_listener(grpc_listener, state)
            .await
            .map_err(|e| format!("gRPC server error: {e}"))
    };
    tokio::try_join!(http_fut, grpc_fut)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_subcommand_exports_and_normalizes_unspecified_host() {
        let cli = Cli::try_parse_from([
            "bq-lite-server",
            "--host",
            "0.0.0.0",
            "--port",
            "9123",
            "--project",
            "demo-proj",
            "env",
        ])
        .unwrap();
        let cfg = resolve_config(&cli);
        let mut buf = Vec::new();
        write_local_auth_env(&cfg, false, &mut buf).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("export GCE_METADATA_HOST=\"127.0.0.1:9123\""));
        assert!(out.contains("export BIGQUERY_API_ENDPOINT=\"http://127.0.0.1:9123\""));
        assert!(out.contains(
            "export CLOUDSDK_API_ENDPOINT_OVERRIDES_BIGQUERY=\"http://127.0.0.1:9123/\""
        ));
        assert!(out.contains("export GOOGLE_CLOUD_PROJECT=\"demo-proj\""));
    }

    #[test]
    fn env_subcommand_credentials_json_points_token_uri_to_server() {
        let cli = Cli::try_parse_from([
            "bq-lite-server",
            "--host",
            "127.0.0.1",
            "--port",
            "9050",
            "--project",
            "local-dev",
            "env",
            "--credentials-json",
        ])
        .unwrap();
        let cfg = resolve_config(&cli);
        let mut buf = Vec::new();
        write_local_auth_env(&cfg, true, &mut buf).unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(doc["type"], "authorized_user");
        assert_eq!(doc["token_uri"], "http://127.0.0.1:9050/token");
        assert_eq!(doc["quota_project_id"], "local-dev");
    }
}
