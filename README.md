# bq-lite

A pure-Rust, embedded **GoogleSQL (BigQuery) engine** and **BigQuery REST API v2 + gRPC Storage Read/Write server** for fast local development, CI, dbt pipelines, and AI coding agents.

Zero SQLite, zero ZetaSQL/Bazel, zero Docker dependency (`bq-lite-core` is 100% pure Rust; `bq-lite-server` uses `mimalloc` as its global allocator for low-RSS multi-threaded workloads).

## Highlights

- **Pure-Rust GoogleSQL Engine (`bq-lite-core`):** Hand-rolled lexer, recursive-descent parser, CoW `Engine::fork_isolated()` snapshots, 190+ scalar functions (incl. exact `FARM_FINGERPRINT`, JSON with first-key-wins, raw `BYTES` regex, `FORMAT` dynamic width/precision, timezones + `SET @@time_zone`, `RANGE`, `NET.*`, `ST_*` geography, `SEARCH`), 25 aggregates (incl. `CORR`/`COVAR_POP`/`COVAR_SAMP`, `APPROX_*`), 11 window functions, `QUALIFY`, `PIVOT`/`UNPIVOT`, pipe syntax (`|>`), `MERGE`, `ANY TYPE` / `DEFAULT` UDFs, nested `TABLE tvf()` TVFs, scripting (`DECLARE`/`IF`/`LOOP`/`BEGIN..EXCEPTION`/`EXECUTE IMMEDIATE`), Row Access Policies, column masking, and live `INFORMATION_SCHEMA` (incl. `JOBS`, `VIEWS`, `PARTITIONS`, `ROW_ACCESS_POLICIES`). **3,260/3,343 (97.5%)** on Google's official GoogleSQL Bucket A compliance suite.
- **BigQuery REST v2 + gRPC Storage API (`bq-lite-server`):** Axum HTTP REST v2 (`/bigquery/v2/...`, lock-free CoW parallel read execution across CPU cores, multipart & resumable CSV/NDJSON/Parquet uploads, `insertAll` dedup, `dryRun`, typed query parameters, `STORAGE_EMULATOR_HOST` `gs://` bridge) plus `tonic` gRPC `BigQueryRead` (`ARROW` IPC + `AVRO`, multi-stream & `SplitReadStream`, `row_restriction`) and `BigQueryWrite` (`_default`, `COMMITTED`, `PENDING`, `BUFFERED`, `proto_rows`, `arrow_rows`).
- **Sandboxed JavaScript UDFs (`js-udf`, enabled by default in `bq-lite-server`):** Pure-Rust `boa_engine` runtime supporting `CREATE FUNCTION ... LANGUAGE js` with ES features (`RegExp`, `Date`, `JSON`, loops, arrow functions, `Uint8Array`), loop/recursion limits, and BigQuery type mapping (`STRUCT`, `ARRAY`, `TIMESTAMP`, `BYTES`, `NUMERIC`).
- **Incremental `redb` Persistence:** Optional (`default = ["persistence"]`) multi-key durable storage across server restarts.

## Workspace Crates

| Crate | Path | Purpose |
|---|---|---|
| `bq-lite-core` | `crates/bq_lite_core` | Embedded GoogleSQL engine, CoW catalog/storage, Arrow/Parquet/CSV/NDJSON I/O, optional `redb` persistence & `boa_engine` JS UDFs |
| `bq-lite-server` | `crates/bq_lite_server` | Standalone BigQuery REST v2 + gRPC Storage API emulator, interactive `repl`, and one-shot `exec` CLI |
| `bq-lite-test-support` | `crates/bq_lite_test_support` | Shared test assertion helpers |

## Installation & Build

```bash
# Default build (REST v2 + gRPC Storage + redb persistence + sandboxed JS UDFs)
cargo build --release -p bq-lite-server

# Smaller binary without JavaScript UDF runtime
cargo build --release -p bq-lite-server --no-default-features
```

## Embedded Rust Usage (`bq-lite-core`)

```rust
use bq_lite_core::Engine;

let mut engine = Engine::new();
engine.exec_script("
  CREATE SCHEMA analytics;
  CREATE TABLE analytics.orders (id INT64, amount NUMERIC);
  INSERT INTO analytics.orders VALUES (1, NUMERIC '19.99');
")?;

let res = engine.query("SELECT id, amount FROM analytics.orders;")?;
assert_eq!(res.rows.len(), 1);

// O(1) copy-on-write fork for parallel isolated tests:
let test_fork = engine.fork_isolated();
```

## CLI Reference (`bq-lite-server`)

### Global Flags & Environment Variables

| Flag | Env Var | Default | Description |
|---|---|---|---|
| `--host <IP>` | `BQ_LITE_HOST` | `127.0.0.1` | Bind host for HTTP REST and gRPC listeners |
| `--port <PORT>` | `BQ_LITE_PORT` | `9050` | Port for the HTTP REST v2 API |
| `--grpc-port <PORT>` | `BQ_LITE_GRPC_PORT` | `9060` | Port for the gRPC Storage Read/Write API |
| `--project <PROJECT>` | `BQ_LITE_PROJECT` | `local` | Default GCP project ID |
| `--data-dir <PATH>` | `BQ_LITE_DATA_DIR` | *(none)* | `redb` database path/directory for durable state across restarts |
| `--memory` | — | `false` | Force ephemeral in-memory mode (ignores `--data-dir` / `BQ_LITE_DATA_DIR`) |
| `--seed <SQL_FILE>` | — | — | Execute a `.sql` script on startup before listening |
| `-q, --quiet` | — | `false` | Suppress startup tracing logs (useful in CI/agent scripts) |
| `--max-jobs <N>` | `BQ_LITE_MAX_JOBS` | `500` | Maximum retained jobs in memory |
| `--max-result-bytes <BYTES>` | `BQ_LITE_MAX_RESULT_BYTES` | `33554432` | Maximum cached query/read-session result bytes in memory (32 MiB) |
| `--allow-local-files` | `BQ_LITE_ALLOW_LOCAL_FILES` | `false` | Allow `file://` and bare local paths in load/export/external-table URIs |
| `--cors-origin <ORIGIN>` | `BQ_LITE_CORS_ORIGIN` | *(none)* | Optional `Access-Control-Allow-Origin` header value (CORS disabled when unset) |
| `-v, --version` | — | — | Print version and exit |

### Subcommands

```bash
# 1. Start HTTP REST v2 + gRPC Storage server (ephemeral in-memory)
bq-lite-server --memory --port 9050 --grpc-port 9060

# 2. Start durable server seeded with schema/fixtures
bq-lite-server --data-dir ./bq_state.redb --seed ./init.sql

# 3. Interactive GoogleSQL REPL (.tables, .schema <table>, .help, .quit)
bq-lite-server --memory repl

# 4. One-shot SQL execution (ideal for CI & AI agents; supports table|json|csv)
bq-lite-server --memory exec "SELECT 1 + 1 AS sum" --format json
bq-lite-server --data-dir ./bq_state.redb exec --file ./query.sql --format csv
```

## Connecting Official SDKs, `dbt-bigquery` & `bq` CLI

### Python (`google-cloud-bigquery` + `google-cloud-bigquery-storage`)

```python
import grpc
from google.auth.credentials import AnonymousCredentials
from google.cloud import bigquery, bigquery_storage
from google.cloud.bigquery_storage_v1.services.big_query_read import transports

client = bigquery.Client(
    project="local",
    credentials=AnonymousCredentials(),
    client_options={"api_endpoint": "http://127.0.0.1:9050"},
)

channel = grpc.insecure_channel("127.0.0.1:9060")
bqstorage = bigquery_storage.BigQueryReadClient(
    transport=transports.BigQueryReadGrpcTransport(channel=channel)
)
df = client.query("SELECT 1 AS x").to_dataframe(bqstorage_client=bqstorage)
```

### Node.js (`@google-cloud/bigquery`)

```js
const { BigQuery } = require("@google-cloud/bigquery");
const bq = new BigQuery({ projectId: "local", apiEndpoint: "http://127.0.0.1:9050" });
```

### Go (`cloud.google.com/go/bigquery`)

```go
client, err := bigquery.NewClient(ctx, "local",
    option.WithEndpoint("http://127.0.0.1:9050/bigquery/v2/"),
    option.WithoutAuthentication(),
)
```

### Rust (`gcp-bigquery-client`)

```rust
let client = ClientBuilder::new()
    .with_v2_base_url("http://127.0.0.1:9050/bigquery/v2".to_owned())
    .build_from_authenticator(Arc::new(LocalAuth))
    .await?;
```

### `dbt-bigquery` (`profiles.yml`)

```yaml
my_profile:
  target: dev
  outputs:
    dev:
      type: bigquery
      method: oauth-secrets
      token: "local-token"
      project: local
      dataset: analytics
      threads: 4
      api_endpoint: "http://127.0.0.1:9050"
```

### `bq` CLI

```bash
bq --api http://127.0.0.1:9050 --project_id=local --use_gce_service_account=false query --use_legacy_sql=false "SELECT 1"
```

## Benchmarks

End-to-end BigQuery REST v2 (`POST /bigquery/v2/projects/{project}/queries`) median (`p50`) latency across 19 workloads (up to 100k rows), measured with all three emulators running in identical `--platform linux/amd64` in-memory Docker containers (`bq-lite:0.2.32` vs `vantaboard/bigquery-emulator:latest` vs `goccy/bigquery-emulator:0.8.1`):

| Case | Category | Rows | bq-lite p50 | vantaboard p50 | goccy p50 | vs vantaboard | vs goccy |
|---|---|---:|---:|---:|---:|---:|---:|
| `select_literal` | overhead | 1 | 0.33 ms | 12.73 ms | 9.31 ms | **38.7x faster** | **28.3x faster** |
| `create_view_100k` | ddl | 0 | 0.39 ms | 11.67 ms | 22.87 ms | **29.9x faster** | **58.6x faster** |
| `view_agg_100k` | ddl | 100 | 18.12 ms | 43.23 ms | 419.43 ms | **2.4x faster** | **23.1x faster** |
| `ctas_agg_100k` | ddl | 0 | 17.70 ms | 39.06 ms | 435.37 ms | **2.2x faster** | **24.6x faster** |
| `scan_100k` | scan | 1 | 7.20 ms | 32.75 ms | 255.15 ms | **4.6x faster** | **35.5x faster** |
| `filter_100k` | scan | 10 | 5.46 ms | 34.23 ms | 265.89 ms | **6.3x faster** | **48.7x faster** |
| `case_when_100k` | expr | 5 | 27.37 ms | 34.69 ms | 520.55 ms | **1.3x faster** | **19.0x faster** |
| `string_funcs_50k` | expr | 1 | 30.83 ms | 35.41 ms | 302.47 ms | **1.1x faster** | **9.8x faster** |
| `regex_50k` | expr | 1 | 16.14 ms | 37.72 ms | 293.39 ms | **2.3x faster** | **18.2x faster** |
| `json_extract_25k` | expr | 1 | 13.19 ms | 779.52 ms | 216.83 ms | **59.1x faster** | **16.4x faster** |
| `date_funcs_50k` | expr | 12 | 8.39 ms | 440.37 ms | 205.53 ms | **52.5x faster** | **24.5x faster** |
| `unnest_array_50k` | array | 1 | 44.43 ms | 145.94 ms | 505.50 ms | **3.3x faster** | **11.4x faster** |
| `agg_group_by_100k` | agg | 100 | 19.51 ms | 43.54 ms | 444.63 ms | **2.2x faster** | **22.8x faster** |
| `multi_agg_100k` | agg | 50 | 33.55 ms | 44.21 ms | 933.50 ms | **1.3x faster** | **27.8x faster** |
| `distinct_count_100k` | agg | 1 | 13.72 ms | 33.48 ms | 327.97 ms | **2.4x faster** | **23.9x faster** |
| `join_hash_100k` | join | 1 | 30.45 ms | 36.10 ms | ERR | **1.2x faster** | — |
| `subquery_in_50k` | subquery | 1 | 4.57 ms | 33.75 ms | 74.98 ms | **7.4x faster** | **16.4x faster** |
| `order_by_100k` | sort | 1000 | 23.90 ms | 93.41 ms | 96.03 ms | **3.9x faster** | **4.0x faster** |
| `window_row_number_50k` | window | 300 | 24.02 ms | 57.40 ms | 255.59 ms | **2.4x faster** | **10.6x faster** |

Reproduce locally (containers and pulled images are cleaned up automatically on exit):

```bash
./scripts/bench-emulators.sh --platform linux/amd64
```

## Verification & Quality Gates

```bash
# Formatting, file-size/layering DAG checks, Clippy (-D warnings), cargo-deny, full unit/integration/proptest/SLT suites
./scripts/quality-gate.sh

# Official GoogleSQL Bucket A compliance harness (3,260/3,343 passing)
./scripts/test-googlesql-compliance.sh

# Compatibility & feature-matrix verification
./scripts/test-compat.sh

# Live official SDKs & dbt-bigquery E2E suite
./scripts/test-sdks.sh
```

## License

Licensed under the [MIT License](LICENSE).
