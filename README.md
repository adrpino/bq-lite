# bq-lite

[![CI](https://github.com/adrpino/bq-lite/actions/workflows/ci.yml/badge.svg)](https://github.com/adrpino/bq-lite/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/adrpino/bq-lite)](https://github.com/adrpino/bq-lite/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A pure-Rust, embedded **GoogleSQL (BigQuery) engine** and **BigQuery REST API v2 + gRPC Storage Read/Write server** for fast local development, CI, dbt pipelines, and AI coding agents.

Zero SQLite, zero ZetaSQL/Bazel, zero Docker dependency (`bq-lite-core` is 100% pure Rust; `bq-lite-server` uses `mimalloc` for low-RSS multi-threaded workloads).

## Quick Start

### Docker

Publish **both** port `9050` (REST API v2) and port `9060` (gRPC Storage Read/Write API):

```bash
docker run --rm -p 9050:9050 -p 9060:9060 \
  ghcr.io/adrpino/bq-lite:latest --project=local
```

With Docker Compose (containers on the same network can reach `bq-lite:9050` and `bq-lite:9060` directly):

```yaml
services:
  bq-lite:
    image: ghcr.io/adrpino/bq-lite:latest
    command: ["--project=local", "--quiet"]
    ports:
      - "9050:9050" # BigQuery REST API v2
      - "9060:9060" # BigQuery Storage Read/Write API (gRPC)
    # Optional: bridge gs:// loads, extracts, and EXPORT DATA to a GCS emulator
    # environment:
    #   STORAGE_EMULATOR_HOST: http://fake-gcs:4443
```

### Build from Source

```bash
# Default build (REST v2 + gRPC Storage + redb persistence + sandboxed JS UDFs)
cargo build --release -p bq-lite-server

# Smaller binary without JavaScript UDF runtime
cargo build --release -p bq-lite-server --no-default-features
```

## Highlights

- **Pure-Rust GoogleSQL Engine (`bq-lite-core`):** Hand-rolled lexer/parser, O(1) CoW `Engine::fork_isolated()` snapshots, 190+ scalar functions, 25 aggregates, 11 window functions, `QUALIFY`, `PIVOT`/`UNPIVOT`, pipe syntax (`|>`), `MERGE`, UDFs/TVFs, procedural scripting, Row Access Policies, and live `INFORMATION_SCHEMA`. **3,260/3,343 (97.5%)** on Google's official GoogleSQL Bucket A compliance suite.
- **BigQuery REST v2 + gRPC Storage API (`bq-lite-server`):** Lock-free CoW parallel query execution, multipart & resumable CSV/NDJSON/Parquet loads, `insertAll` dedup, `dryRun`, typed parameters, `STORAGE_EMULATOR_HOST` `gs://` bridge (loads, extracts, `EXPORT DATA`), plus `tonic` gRPC `BigQueryRead` (`ARROW` IPC + `AVRO`, `SplitReadStream`, `row_restriction`) and `BigQueryWrite` (`_default`, `COMMITTED`, `PENDING`, `BUFFERED`).
- **Sandboxed JavaScript UDFs:** Pure-Rust `boa_engine` runtime (`CREATE FUNCTION ... LANGUAGE js`, enabled by default) with loop/recursion limits and BigQuery type mapping.
- **Incremental `redb` Persistence:** Optional (`default = ["persistence"]`) durable storage across restarts.
- **Documentation:** See [`docs/compatibility-matrix.md`](docs/compatibility-matrix.md), [`docs/googlesql-function-parity.md`](docs/googlesql-function-parity.md), and [`docs/error-parity.md`](docs/error-parity.md) for detailed coverage.

## Connecting Official SDKs, `dbt-bigquery` & `bq` CLI

The server listens on `127.0.0.1:9050` for **REST v2** and `127.0.0.1:9060` for the **gRPC Storage Read/Write API**. Official clients require configuring the Storage Read endpoint separately with an insecure (plaintext) gRPC channel.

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

### Go (`cloud.google.com/go/bigquery`)

```go
import (
	"cloud.google.com/go/bigquery"
	"google.golang.org/api/option"
	"google.golang.org/grpc"
	"google.golang.org/grpc/credentials/insecure"
)

client, err := bigquery.NewClient(ctx, "local",
	option.WithEndpoint("http://127.0.0.1:9050/bigquery/v2/"),
	option.WithoutAuthentication(),
)
// Enable Storage Read API (gRPC) on its separate endpoint:
err = client.EnableStorageReadClient(ctx,
	option.WithEndpoint("127.0.0.1:9060"),
	option.WithoutAuthentication(),
	option.WithGRPCDialOption(grpc.WithTransportCredentials(insecure.NewCredentials())),
)

it := client.Dataset("ds").Table("t").Read(ctx)
// Iterate rows; it.IsAccelerated() == true confirms the Storage Read API was used.
```

### Node.js (`@google-cloud/bigquery` + `@google-cloud/bigquery-storage`)

```js
const { BigQuery } = require("@google-cloud/bigquery");
const { BigQueryReadClient } = require("@google-cloud/bigquery-storage");
const grpc = require("@grpc/grpc-js");

// REST API v2
const bq = new BigQuery({
  projectId: "local",
  apiEndpoint: "http://127.0.0.1:9050",
});

// Storage Read API (gRPC)
const readClient = new BigQueryReadClient({
  servicePath: "127.0.0.1",
  port: 9060,
  sslCreds: grpc.credentials.createInsecure(),
});
```

### Java (`google-cloud-bigquery` + `google-cloud-bigquerystorage`)

```java
import com.google.api.gax.core.NoCredentialsProvider;
import com.google.api.gax.grpc.InstantiatingGrpcChannelProvider;
import com.google.cloud.bigquery.BigQuery;
import com.google.cloud.bigquery.BigQueryOptions;
import com.google.cloud.bigquery.storage.v1.BigQueryReadClient;
import com.google.cloud.bigquery.storage.v1.BigQueryReadSettings;
import io.grpc.ManagedChannelBuilder;

// REST API v2
BigQuery bigquery = BigQueryOptions.newBuilder()
    .setProjectId("local")
    .setHost("http://127.0.0.1:9050")
    .setCredentials(NoCredentialsProvider.create().getCredentials())
    .build()
    .getService();

// Storage Read API (gRPC)
BigQueryReadSettings readSettings = BigQueryReadSettings.newBuilder()
    .setEndpoint("127.0.0.1:9060")
    .setCredentialsProvider(NoCredentialsProvider.create())
    .setTransportChannelProvider(
        InstantiatingGrpcChannelProvider.newBuilder()
            .setChannelConfigurator(ManagedChannelBuilder::usePlaintext)
            .build())
    .build();
BigQueryReadClient readClient = BigQueryReadClient.create(readSettings);
```

### Rust (`gcp-bigquery-client`)

```rust
let client = ClientBuilder::new()
    .with_v2_base_url("http://127.0.0.1:9050/bigquery/v2".to_owned())
    .build_from_authenticator(Arc::new(LocalAuth))
    .await?;
```

### Zero-Credential Local Auth (Application Default Credentials)

The snippets above pass anonymous credentials in code. Alternatively, keep the same client code as production and let the SDK find credentials on its own (Application Default Credentials). `bq-lite-server` serves a mock GCE Metadata Server (`/computeMetadata/v1/...`) and OAuth2 token endpoint (`/token`, `/oauth2/v4/token`); the token is never checked.

```bash
eval "$(bq-lite-server env)"
```

This exports:

| Variable | Read by |
|---|---|
| `GCE_METADATA_HOST`, `GCE_METADATA_IP` | `google-auth` (Python, dbt) and the Go metadata client: tokens come from bq-lite |
| `BIGQUERY_EMULATOR_HOST` | Python `google-cloud-bigquery`: requests go to bq-lite |
| `CLOUDSDK_API_ENDPOINT_OVERRIDES_BIGQUERY`, `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`, `CLOUDSDK_CORE_PROJECT` | `bq` CLI |
| `GOOGLE_CLOUD_PROJECT` | SDKs (default project) |
| `BIGQUERY_API_ENDPOINT` | nothing; use it in your own code |

What each client still needs:

| Client | In code |
|---|---|
| Python `google-cloud-bigquery` | nothing: `bigquery.Client()` |
| Go `cloud.google.com/go/bigquery` | the endpoint: `option.WithEndpoint(os.Getenv("BIGQUERY_API_ENDPOINT"))` |
| `bq` CLI | nothing |
| `dbt-bigquery` | `api_endpoint` in `profiles.yml` (below) |

```python
from google.cloud import bigquery

client = bigquery.Client()  # credentials from the metadata server, endpoint from BIGQUERY_EMULATOR_HOST
rows = client.query("SELECT 1 AS x").result()
```

```go
client, err := bigquery.NewClient(ctx, os.Getenv("GOOGLE_CLOUD_PROJECT"),
	option.WithEndpoint(os.Getenv("BIGQUERY_API_ENDPOINT")),
)
```

> [!IMPORTANT]
> **Machines with a gcloud login.** The SDKs look for credentials in this order: `GOOGLE_APPLICATION_CREDENTIALS`, the gcloud ADC file (`gcloud auth application-default login`), then the metadata server. On a laptop with an ADC file the metadata server is never asked, and your real Google credentials are used. Point `GOOGLE_APPLICATION_CREDENTIALS` at a dummy service account whose `token_uri` is bq-lite:
>
> ```bash
> bq-lite-server env --credentials-json > /tmp/bq-lite-adc.json
> export GOOGLE_APPLICATION_CREDENTIALS=/tmp/bq-lite-adc.json
> ```
>
> The file holds a throwaway private key shipped with bq-lite. Never use it against Google.

Requests still need the endpoint to reach bq-lite: an SDK without it sends the dummy token to `bigquery.googleapis.com` and gets `401 Invalid Credentials`. bq-lite accepts any token, so missing IAM roles are not caught locally.

Tested with `google-cloud-bigquery` 3.47.2 / `google-auth` 2.63.5, `cloud.google.com/go/bigquery` with `cloud.google.com/go/auth` 0.24.5, BigQuery CLI 2.1.42 and `dbt-bigquery` 1.12.5, with and without a gcloud ADC file. `./scripts/test-dbt.sh` runs the dbt suite through both paths.

### `dbt-bigquery` (`profiles.yml`)

With `eval "$(bq-lite-server env)"` (recommended — standard `method: oauth`, zero secrets):

```yaml
my_profile:
  target: dev
  outputs:
    dev:
      type: bigquery
      method: oauth
      project: local
      dataset: analytics
      threads: 4
      api_endpoint: "http://127.0.0.1:9050"
```

Or without `GCE_METADATA_HOST`, using `oauth-secrets`:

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
eval "$(bq-lite-server env)"
bq query --use_legacy_sql=false "SELECT 1"
```

`env` writes a dummy access token to `$TMPDIR/bq-lite-token` and exports `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`, so `bq` runs without `gcloud auth login`; bq-lite serves the API discovery document at `/$discovery/rest`. Tested with BigQuery CLI 2.1.42: `query`, `mk`, `ls`, `head`, `rm`.

> [!TIP]
> **Verifying the Storage Read API is actually used:** Official BigQuery clients silently fall back to REST paging (`jobs.getQueryResults` / `tabledata.list`) if the gRPC endpoint is unreachable (for example, if Docker only published `-p 9050:9050` without `-p 9060:9060`) or if TLS/auth fails.
> - **Go:** Check `it.IsAccelerated()` on the `RowIterator` after calling `Next` — `true` confirms rows streamed over gRPC.
> - **Python:** Watch for `UserWarning: BigQuery Storage module not found` / fallback warnings when calling `to_dataframe(bqstorage_client=bqstorage)`, or compare against `create_bqstorage_client=False`.
> - Both direct table reads and query result reads (via anonymous destination tables) are supported over the Storage Read API.

## Benchmarks

End-to-end BigQuery REST v2 (`POST /bigquery/v2/projects/{project}/queries`) median (`p50`) latency across 26 workloads (up to 100k rows), measured in identical `--platform linux/amd64` in-memory Docker containers (`bq-lite:0.2.81` vs `vantaboard/bigquery-emulator:latest` vs `goccy/bigquery-emulator:0.8.1`).

**Highlights:** Faster than `vantaboard` on all 25 completed workloads (`1.0x–209.7x`, plus `vantaboard` errored on `subquery_exists_50k`) and `9.8x–1,539.6x` faster than `goccy` across all 25 completed workloads (`goccy` errored on `join_hash_100k`):

| Case | Rows | bq-lite p50 | vantaboard p50 | goccy p50 | vs vantaboard | vs goccy |
|---|---:|---:|---:|---:|---:|---:|
| `select_literal` | 1 | 0.43 ms | 15.12 ms | 10.24 ms | **35.2x faster** | **23.8x faster** |
| `scan_100k` | 1 | 4.49 ms | 36.09 ms | 209.92 ms | **8.0x faster** | **46.8x faster** |
| `like_filter_50k` | 1 | 3.70 ms | 775.73 ms | 309.39 ms | **209.7x faster** | **83.7x faster** |
| `json_extract_25k` | 1 | 8.73 ms | 798.18 ms | 201.86 ms | **91.5x faster** | **23.1x faster** |
| `dml_update_50k` | 0 | 12.60 ms | 941.66 ms | 153.63 ms | **74.7x faster** | **12.2x faster** |
| `order_by_100k` | 1000 | 12.88 ms | 115.33 ms | 133.74 ms | **9.0x faster** | **10.4x faster** |
| `join_left_agg_50k` | 20 | 23.83 ms | 41.23 ms | 17992.19 ms | **1.7x faster** | **755.1x faster** |

<details>
<summary>Full 26-workload benchmark table</summary>

| Case | Category | Rows | bq-lite p50 | vantaboard p50 | goccy p50 | vs vantaboard | vs goccy |
|---|---|---:|---:|---:|---:|---:|---:|
| `select_literal` | overhead | 1 | 0.43 ms | 15.12 ms | 10.24 ms | **35.2x faster** | **23.8x faster** |
| `create_view_100k` | ddl | 0 | 0.57 ms | 13.38 ms | 24.55 ms | **23.4x faster** | **42.9x faster** |
| `view_agg_100k` | ddl | 100 | 15.98 ms | 47.74 ms | 371.17 ms | **3.0x faster** | **23.2x faster** |
| `ctas_agg_100k` | ddl | 0 | 15.84 ms | 42.39 ms | 386.36 ms | **2.7x faster** | **24.4x faster** |
| `scan_100k` | scan | 1 | 4.49 ms | 36.09 ms | 209.92 ms | **8.0x faster** | **46.8x faster** |
| `filter_100k` | scan | 10 | 8.51 ms | 39.13 ms | 214.17 ms | **4.6x faster** | **25.2x faster** |
| `case_when_100k` | expr | 5 | 38.19 ms | 39.36 ms | 437.59 ms | **1.0x faster** | **11.5x faster** |
| `string_funcs_50k` | expr | 1 | 27.64 ms | 39.28 ms | 271.71 ms | **1.4x faster** | **9.8x faster** |
| `regex_50k` | expr | 1 | 15.47 ms | 41.08 ms | 269.71 ms | **2.7x faster** | **17.4x faster** |
| `like_filter_50k` | expr | 1 | 3.70 ms | 775.73 ms | 309.39 ms | **209.7x faster** | **83.7x faster** |
| `json_extract_25k` | expr | 1 | 8.73 ms | 798.18 ms | 201.86 ms | **91.5x faster** | **23.1x faster** |
| `date_funcs_50k` | expr | 12 | 7.72 ms | 463.51 ms | 191.16 ms | **60.0x faster** | **24.8x faster** |
| `unnest_array_50k` | array | 1 | 24.92 ms | 154.21 ms | 453.81 ms | **6.2x faster** | **18.2x faster** |
| `agg_group_by_100k` | agg | 100 | 15.93 ms | 47.62 ms | 395.62 ms | **3.0x faster** | **24.8x faster** |
| `multi_agg_100k` | agg | 50 | 31.17 ms | 47.17 ms | 782.87 ms | **1.5x faster** | **25.1x faster** |
| `distinct_count_100k` | agg | 1 | 16.88 ms | 36.50 ms | 286.54 ms | **2.2x faster** | **17.0x faster** |
| `join_hash_100k` | join | 1 | 24.20 ms | 38.40 ms | ERR | **1.6x faster** | — |
| `join_left_agg_50k` | join | 20 | 23.83 ms | 41.23 ms | 17992.19 ms | **1.7x faster** | **755.1x faster** |
| `subquery_in_50k` | subquery | 1 | 5.34 ms | 37.64 ms | 87.26 ms | **7.0x faster** | **16.3x faster** |
| `subquery_exists_50k` | subquery | 1 | 4.46 ms | ERR | 6866.72 ms | — | **1539.6x faster** |
| `cte_pipeline_50k` | cte | 20 | 17.94 ms | 45.49 ms | 275.23 ms | **2.5x faster** | **15.3x faster** |
| `set_except_50k` | set_op | 1 | 10.74 ms | 41.97 ms | 131.57 ms | **3.9x faster** | **12.3x faster** |
| `order_by_100k` | sort | 1000 | 12.88 ms | 115.33 ms | 133.74 ms | **9.0x faster** | **10.4x faster** |
| `window_row_number_50k` | window | 300 | 24.74 ms | 72.21 ms | 301.92 ms | **2.9x faster** | **12.2x faster** |
| `window_running_sum_50k` | window | 1 | 33.58 ms | 51.76 ms | 381.96 ms | **1.5x faster** | **11.4x faster** |
| `dml_update_50k` | dml | 0 | 12.60 ms | 941.66 ms | 153.63 ms | **74.7x faster** | **12.2x faster** |

</details>

Reproduce locally (containers and pulled images are cleaned up automatically on exit):

```bash
./scripts/bench-emulators.sh --platform linux/amd64
```

Every pull request runs the engine benchmarks (`crates/bq_lite_core/benches/engine_bench.rs`) on its own code and on `main`, and fails when one is more than 20% slower. Run the same comparison locally with:

```bash
./scripts/bench-compare.sh main                    # all benchmarks
./scripts/bench-compare.sh main expr_ case_        # only these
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
| `--project <PROJECT>` | `BQ_LITE_PROJECT` | `local` | Default GCP project ID. A query resolves names without a project (`dataset.table`, `@@project_id`) against the project it is sent to (`/projects/<project>/queries`, `/jobs`), as in BigQuery |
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

# 5. Print zero-credential shell exports (metadata server, endpoints, bq token) or a dummy service account JSON
eval "$(bq-lite-server env)"
bq-lite-server env --credentials-json > /tmp/bq-lite-adc.json
```

## Workspace Crates

| Crate | Path | Purpose |
|---|---|---|
| `bq-lite-core` | `crates/bq_lite_core` | Embedded GoogleSQL engine, CoW catalog/storage, Arrow/Parquet/CSV/NDJSON I/O, optional `redb` persistence & `boa_engine` JS UDFs |
| `bq-lite-server` | `crates/bq_lite_server` | Standalone BigQuery REST v2 + gRPC Storage API emulator, interactive `repl`, and one-shot `exec` CLI |
| `bq-lite-test-support` | `crates/bq_lite_test_support` | Shared test assertion helpers |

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
