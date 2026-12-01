# Phase D Plan: Bounded-Memory & Spillable Blocking Operators

Building on the `ChunkStore` + `TableChunkWriter` + `scan_chunks` foundation shipped in `v0.2.44` (Phases A, B, and C), Phase D bounds working memory for blocking SQL operators and intermediate CTEs so even single large `QUALIFY`, `GROUP BY`, `ORDER BY`, `JOIN`, and `WITH` queries stay inside tight container memory limits while keeping small/medium queries 100% in RAM at zero extra latency.

---

## Core Design Principles

1. **Zero overhead below threshold:** Small and medium queries (under ~16–32 MiB working set) execute directly in RAM with no compression or disk I/O overhead.
2. **Reuse `ChunkStore` for temp runs:** Temporary spill runs flow through the exact same `ChunkStore` backend (`RedbSpillStore` when `--data-dir` is enabled, `MemoryCompressedStore` in pure in-memory mode).
3. **Automatic cleanup on drop (`TempChunkArena`):** Every temporary chunk allocated during a query is owned by a query-scoped arena and deleted automatically when the query finishes, errors, or is cancelled—never polluting permanent table snapshots or `redb` disk space.
4. **Exact BigQuery / GoogleSQL parity:** Every streaming or spillable fast-path must match the general in-memory path identically on `NULL`, `NaN`, tie-breaking, error propagation, and type coercion.

---

## Phase D1 — High-ROI Streaming & Spillable CTEs (Immediate Next Milestone)

Covers ~80% of real-world dbt / ETL OOM scenarios with minimal complexity:

### 1. `TempChunkArena` (`storage/temp_arena.rs`)
- Wraps `Arc<dyn ChunkStore>` and records every `ChunkId` written to it during a query.
- Exposes `write_chunks(...)` / `begin_writer()` returning a `TempRun { handles: Vec<ChunkHandle>, total_rows: usize }`, plus `scan(&TempRun) -> TableChunkIter`.
- Implements `Drop` to delete all recorded temp `ChunkId`s from the underlying `ChunkStore` (via a new `remove_chunks(&[ChunkId])` method on `ChunkStore`, avoiding a full live-set GC scan).
- Never interferes with `StorageEngine::gc_orphaned_chunks` (temp chunks live in a distinct ID range or table/prefix, or `retain_chunks` only touches permanent chunks while `remove_chunks` removes temp chunks explicitly).

### 2. Spillable CTEs (`executor/query/cte.rs`, `executor/context.rs`)
- Today `ExecContext.ctes` stores `HashMap<String, Arc<QueryResult>>` (all CTE rows uncompressed in RAM).
- Add a `CteData` enum:
  - `InMemory(Arc<QueryResult>)` for small CTEs (< 8 MiB estimated bytes).
  - `Chunked { columns: Vec<QueryColumn>, snapshot: TableSnapshot, store: Arc<dyn ChunkStore> }` backed by `TempChunkArena` for large CTEs!
- Stream CTE bodies directly into `TableChunkWriter` when eligible (`try_stream_query_rows`), and stream CTE reads chunk-by-chunk inside `stream_sink.rs` (`FROM cte LEFT JOIN UNNEST(...)` + `UNION ALL`!).
- **Impact:** Directly fixes the #34 production pattern (`WITH dedup AS (...)` read by multiple `LEFT JOIN UNNEST` branches + `UNION ALL`) so peak RAM stays flat across the entire query.

### 3. Streaming `QUALIFY ROW_NUMBER() OVER (PARTITION BY ... ORDER BY ...) = 1` Dedupe (`executor/query/window_dedup.rs`)
- Detects the common BigQuery/dbt deduplication pattern:
  - Single-table (or CTE) scan + `QUALIFY ROW_NUMBER() OVER (PARTITION BY keys ORDER BY sort_exprs) = 1` (and no other window functions / grouping).
- Streams input chunks one at a time, maintaining a `HashMap<PartitionKeyHash, WinningRow>` keeping **only the single winning row per partition key** (comparing `ORDER BY` keys incrementally on collision instead of storing all duplicate rows!).
- Streams surviving winners directly into `TableChunkWriter` for CTAS / `INSERT ... SELECT` / CTE materialization.
- **Impact:** Drops peak RAM from O(all rows × duplicates) to O(distinct keys) and avoids full partition sorting.

### 4. Streaming `GROUP BY` & `SELECT DISTINCT` over Chunked Scans (`executor/query/agg_stream.rs`)
- Streams concrete table / chunked CTE scans one 4,096-row chunk at a time straight into aggregate accumulators (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `ANY_VALUE`, `LOGICAL_AND`, `LOGICAL_OR`, `BIT_AND/OR/XOR`) without materializing all input `EvalRow`s in RAM first.
- Same single-pass chunked streaming for `SELECT DISTINCT` without `ORDER BY`.
- **Impact:** Low-cardinality `GROUP BY` over 1M+ rows runs in O(groups) RAM (~10–20 MiB) instead of O(input rows).

### 5. Streaming Bounded Top-K for `ORDER BY ... LIMIT K` (`executor/query/sort_stream.rs`)
- When a query has `ORDER BY ... LIMIT K [OFFSET O]` (with `K + O <= 100_000`) over a chunked scan or `UNNEST`, streams chunks into a bounded max-heap of size `K + O` instead of loading all input rows into RAM before sorting.
- **Impact:** `SELECT ... FROM big_table ORDER BY ts DESC LIMIT 100` runs in O(K) RAM (~1–5 MiB) and skips full-table materialization.

---

## Phase D2 — Full Out-of-Core Spill for High-Cardinality Blocking Operators

Needed when a *single* blocking operator's state itself exceeds the per-query memory budget (default configurable `--spill-threshold-mb`, e.g. 64 MiB):

### 1. External K-Way Merge Sort (`ORDER BY` without small `LIMIT`)
- Accumulates projected rows + sort keys up to the spill threshold (~16–32 MiB), sorts in RAM, flushes each sorted run to `TempChunkArena`, then merges `R` runs via a `BinaryHeap` reading one chunk per run at a time.
- Streams sorted output directly into `TableChunkWriter` for CTAS / `INSERT ... SELECT`.

### 2. Hash-Partitioned Spill for High-Cardinality `GROUP BY` / `SELECT DISTINCT` / General `WINDOW`
- When aggregate group count or window partition buffer exceeds the spill threshold:
  - Hash-partitions incoming rows on `GROUP BY` / `PARTITION BY` keys into `P` (e.g. 16–32) temporary `TableChunkWriter` buckets in `TempChunkArena`.
  - Processes one bucket at a time in RAM (recursively sub-partitioning with a salted hash if a single skewed bucket still exceeds budget), emitting finished groups/partitions straight to output and dropping the bucket before moving to the next.

### 3. Grace Hash Join (`joins_hash.rs`)
- When the right-hand build table exceeds the spill threshold:
  - Streams right-hand chunks into `P` hash-partitioned temp buckets on the equi-join key.
  - Streams left-hand chunks into `P` matching temp buckets on the equi-join key.
  - Runs the existing in-memory hash join one `(left_bucket_i, right_bucket_i)` pair at a time (honoring `INNER`, `LEFT`, `RIGHT`, `FULL`, `USING`, and residual `ON` predicates), streaming joined rows directly to downstream projection / `TableChunkWriter`.

---

## Verification & Quality Plan

Every Phase D1 and D2 operator ships with:
1. **Parity tests:** Exact row-by-row and schema equality against the general in-memory path (including `NULL`s, `NaN`, empty tables, ties, `OFFSET`, `SAFE.`, and error rollback).
2. **Spill & cleanup tests:** Tight spill thresholds (e.g. 64–256 KiB) proving multi-bucket / multi-run spill triggers cleanly and `TempChunkArena` leaves **0** temp chunks behind on both success and query error.
3. **Memory regression benchmarks:** Tracking-allocator measurements confirming bounded peak heap on 3×–10× dataset scaling.
