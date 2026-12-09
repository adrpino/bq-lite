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

> [!TIP]
> **Verifying the Storage Read API is actually used:** Official BigQuery clients silently fall back to REST paging (`jobs.getQueryResults` / `tabledata.list`) if the gRPC endpoint is unreachable (for example, if Docker only published `-p 9050:9050` without `-p 9060:9060`) or if TLS/auth fails.
> - **Go:** Check `it.IsAccelerated()` on the `RowIterator` after calling `Next` — `true` confirms rows streamed over gRPC.
> - **Python:** Watch for `UserWarning: BigQuery Storage module not found` / fallback warnings when calling `to_dataframe(bqstorage_client=bqstorage)`, or compare against `create_bqstorage_client=False`.
> - Both direct table reads and query result reads (via anonymous destination tables) are supported over the Storage Read API.

## Benchmarks

End-to-end BigQuery REST v2 (`POST /bigquery/v2/projects/{project}/queries`) median (`p50`) latency across 26 workloads (up to 100k rows), measured in identical `--platform linux/amd64` in-memory Docker containers (`bq-lite:0.2.79` vs `vantaboard/bigquery-emulator:latest` vs `goccy/bigquery-emulator:0.8.1`).

**Highlights:** Faster than `vantaboard` on 24/25 completed workloads (`1.1x–221.9x`, plus `vantaboard` timed out on `subquery_exists_50k` and was 1.47 ms ahead on `join_left_agg_50k`) and `9.4x–1,286x` faster than `goccy` across all 25 completed workloads:

| Case | Rows | bq-lite p50 | vantaboard p50 | goccy p50 | vs vantaboard | vs goccy |
|---|---:|---:|---:|---:|---:|---:|
| `select_literal` | 1 | 0.38 ms | 15.34 ms | 10.45 ms | **40.8x faster** | **27.8x faster** |
| `scan_100k` | 1 | 4.82 ms | 38.94 ms | 283.49 ms | **8.1x faster** | **58.8x faster** |
| `like_filter_50k` | 1 | 3.51 ms | 779.59 ms | 385.48 ms | **221.9x faster** | **109.7x faster** |
| `json_extract_25k` | 1 | 8.75 ms | 793.49 ms | 248.46 ms | **90.7x faster** | **28.4x faster** |
| `dml_update_50k` | 0 | 12.65 ms | 946.91 ms | 161.01 ms | **74.9x faster** | **12.7x faster** |
| `order_by_100k` | 1000 | 12.97 ms | 131.78 ms | 150.19 ms | **10.2x faster** | **11.6x faster** |
| `window_running_sum_50k` | 1 | 31.54 ms | 46.02 ms | 418.08 ms | **1.5x faster** | **13.3x faster** |

<details>
<summary>Full 26-workload benchmark table</summary>

| Case | Category | Rows | bq-lite p50 | vantaboard p50 | goccy p50 | vs vantaboard | vs goccy |
|---|---|---:|---:|---:|---:|---:|---:|
| `select_literal` | overhead | 1 | 0.38 ms | 15.34 ms | 10.45 ms | **40.8x faster** | **27.8x faster** |
| `create_view_100k` | ddl | 0 | 0.51 ms | 14.35 ms | 27.16 ms | **28.2x faster** | **53.5x faster** |
| `view_agg_100k` | ddl | 100 | 16.24 ms | 52.89 ms | 392.19 ms | **3.3x faster** | **24.1x faster** |
| `ctas_agg_100k` | ddl | 0 | 16.00 ms | 43.49 ms | 412.03 ms | **2.7x faster** | **25.7x faster** |
| `scan_100k` | scan | 1 | 4.82 ms | 38.94 ms | 283.49 ms | **8.1x faster** | **58.8x faster** |
| `filter_100k` | scan | 10 | 12.80 ms | 39.56 ms | 228.00 ms | **3.1x faster** | **17.8x faster** |
| `case_when_100k` | expr | 5 | 37.33 ms | 39.44 ms | 467.13 ms | **1.1x faster** | **12.5x faster** |
| `string_funcs_50k` | expr | 1 | 30.02 ms | 39.06 ms | 282.39 ms | **1.3x faster** | **9.4x faster** |
| `regex_50k` | expr | 1 | 16.11 ms | 41.55 ms | 328.71 ms | **2.6x faster** | **20.4x faster** |
| `like_filter_50k` | expr | 1 | 3.51 ms | 779.59 ms | 385.48 ms | **221.9x faster** | **109.7x faster** |
| `json_extract_25k` | expr | 1 | 8.75 ms | 793.49 ms | 248.46 ms | **90.7x faster** | **28.4x faster** |
| `date_funcs_50k` | expr | 12 | 10.31 ms | 463.02 ms | 234.61 ms | **44.9x faster** | **22.7x faster** |
| `unnest_array_50k` | array | 1 | 24.38 ms | 151.00 ms | 557.16 ms | **6.2x faster** | **22.9x faster** |
| `agg_group_by_100k` | agg | 100 | 26.38 ms | 47.07 ms | 482.01 ms | **1.8x faster** | **18.3x faster** |
| `multi_agg_100k` | agg | 50 | 44.78 ms | 48.37 ms | 1009.85 ms | **1.1x faster** | **22.5x faster** |
| `distinct_count_100k` | agg | 1 | 16.73 ms | 37.46 ms | 301.03 ms | **2.2x faster** | **18.0x faster** |
| `join_hash_100k` | join | 1 | 26.80 ms | 39.23 ms | ERR | **1.5x faster** | — |
| `join_left_agg_50k` | join | 20 | 43.30 ms | 41.83 ms | 18052.96 ms | 1.0x slower | **417.0x faster** |
| `subquery_in_50k` | subquery | 1 | 5.03 ms | 37.41 ms | 85.80 ms | **7.4x faster** | **17.0x faster** |
| `subquery_exists_50k` | subquery | 1 | 5.28 ms | ERR | 6797.16 ms | — | **1286.3x faster** |
| `cte_pipeline_50k` | cte | 20 | 18.04 ms | 42.30 ms | 280.91 ms | **2.3x faster** | **15.6x faster** |
| `set_except_50k` | set_op | 1 | 10.78 ms | 45.52 ms | 157.62 ms | **4.2x faster** | **14.6x faster** |
| `order_by_100k` | sort | 1000 | 12.97 ms | 131.78 ms | 150.19 ms | **10.2x faster** | **11.6x faster** |
| `window_row_number_50k` | window | 300 | 25.37 ms | 77.28 ms | 315.88 ms | **3.0x faster** | **12.5x faster** |
| `window_running_sum_50k` | window | 1 | 31.54 ms | 46.02 ms | 418.08 ms | **1.5x faster** | **13.3x faster** |
| `dml_update_50k` | dml | 0 | 12.65 ms | 946.91 ms | 161.01 ms | **74.9x faster** | **12.7x faster** |

</details>

Reproduce locally (containers and pulled images are cleaned up automatically on exit):

```bash
./scripts/bench-emulators.sh --platform linux/amd64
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
