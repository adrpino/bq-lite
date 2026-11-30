#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

CACHE_DIR="${BQ_LITE_SDK_CACHE:-/tmp/bq-lite-sdk-cache}"
mkdir -p "$CACHE_DIR"

echo "==> Building bq-lite-server"
cargo build -p bq-lite-server

PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
GRPC_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
LOG_FILE="$CACHE_DIR/server.log"

# Bind 0.0.0.0 so ephemeral Docker SDK runners (e.g. Go) can reach the host server cleanly.
"$ROOT_DIR/target/debug/bq-lite-server" --host 0.0.0.0 --port "$PORT" --grpc-port "$GRPC_PORT" --project test-proj --memory >"$LOG_FILE" 2>&1 &
SERVER_PID=$!

cleanup() {
    if kill -0 "$SERVER_PID" >/dev/null 2>&1; then
        kill "$SERVER_PID" >/dev/null 2>&1 || true
        wait "$SERVER_PID" >/dev/null 2>&1 || true
    fi
}
trap cleanup EXIT

for _ in $(seq 1 50); do
    if curl -fsS "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1; then
        break
    fi
    sleep 0.1
done
curl -fsS "http://127.0.0.1:$PORT/healthz" >/dev/null

echo "==> 1. Python google-cloud-bigquery SDK Full-Type & Wire Matrix"
if command -v python3 >/dev/null 2>&1; then
    PY_VENV="$CACHE_DIR/py_venv"
    if [ ! -x "$PY_VENV/bin/python" ]; then
        python3 -m venv "$PY_VENV"
        "$PY_VENV/bin/pip" install --quiet --upgrade pip
    fi
    if ! "$PY_VENV/bin/python" -c "import google.cloud.bigquery, google.cloud.bigquery_storage, pyarrow, fastavro" >/dev/null 2>&1; then
        "$PY_VENV/bin/pip" install --quiet google-cloud-bigquery google-cloud-bigquery-storage pyarrow fastavro
    fi
    BQ_ENDPOINT="http://127.0.0.1:$PORT" BQ_GRPC_ENDPOINT="127.0.0.1:$GRPC_PORT" "$PY_VENV/bin/python" - <<'PY'
import datetime
import io
import json
import math
import os
import struct
import urllib.request
from decimal import Decimal

import fastavro
import grpc
import pyarrow as pa
import pyarrow.parquet as pq
from google.auth.credentials import AnonymousCredentials
from google.cloud import bigquery, bigquery_storage
from google.cloud.bigquery.schema import FieldElementType
from google.cloud.bigquery_storage_v1 import BigQueryWriteClient, types as bq_storage_types
from google.cloud.bigquery_storage_v1.services.big_query_read import transports as bqread_transports
from google.cloud.bigquery_storage_v1.services.big_query_write import transports as bqwrite_transports
from google.protobuf import descriptor_pb2

client = bigquery.Client(
    project="test-proj",
    credentials=AnonymousCredentials(),
    client_options={"api_endpoint": os.environ["BQ_ENDPOINT"]},
)

ds_ref = bigquery.DatasetReference("test-proj", "sdk_py")
client.create_dataset(bigquery.Dataset(ds_ref), exists_ok=True)
client.create_dataset(bigquery.Dataset(ds_ref), exists_ok=True)

# 1a. Full-type schema covering every BigQuery type + dual 2-field structs + NULL row + NaN/Inf
full_schema = [
    bigquery.SchemaField("id", "INT64", mode="REQUIRED"),
    bigquery.SchemaField("b", "BOOL"),
    bigquery.SchemaField("f", "FLOAT64"),
    bigquery.SchemaField("num", "NUMERIC"),
    bigquery.SchemaField("bnum", "BIGNUMERIC"),
    bigquery.SchemaField("s", "STRING"),
    bigquery.SchemaField("raw", "BYTES"),
    bigquery.SchemaField("d", "DATE"),
    bigquery.SchemaField("dt", "DATETIME"),
    bigquery.SchemaField("tm", "TIME"),
    bigquery.SchemaField("ts", "TIMESTAMP"),
    bigquery.SchemaField("js", "JSON"),
    bigquery.SchemaField("geo", "GEOGRAPHY"),
    bigquery.SchemaField("r_date", "RANGE", range_element_type=FieldElementType("DATE")),
    bigquery.SchemaField("r_dt", "RANGE", range_element_type=FieldElementType("DATETIME")),
    bigquery.SchemaField("r_ts", "RANGE", range_element_type=FieldElementType("TIMESTAMP")),
    bigquery.SchemaField("items", "RECORD", mode="REPEATED", fields=[
        bigquery.SchemaField("k", "STRING"),
        bigquery.SchemaField("v", "INT64"),
    ]),
    bigquery.SchemaField("meta", "RECORD", fields=[
        bigquery.SchemaField("flag", "BOOL"),
        bigquery.SchemaField("score", "FLOAT64"),
    ]),
]
all_tbl = client.create_table(bigquery.Table(ds_ref.table("all_types"), schema=full_schema))

errs = client.insert_rows_json(all_tbl, [
    {
        "id": 1,
        "b": True,
        "f": 3.25,
        "num": "12345.6789",
        "bnum": "12345678901234567890.123456789012345678",
        "s": "hello",
        "raw": "aGk=",
        "d": "2024-05-19",
        "dt": "2024-05-19T12:30:45.123456",
        "tm": "12:30:45.123456",
        "ts": "2024-05-19T12:30:45.123456Z",
        "js": '{"a": 1, "nested": [true, "x"]}',
        "geo": "POINT(1 2)",
        "r_date": {"start": "2024-01-01", "end": "2024-06-01"},
        "r_dt": {"start": "2024-01-01T00:00:00.000000", "end": None},
        "r_ts": {"start": "2024-01-01T00:00:00Z", "end": "2024-01-02T00:00:00.500000Z"},
        "items": [{"k": "x", "v": 10}, {"k": "y", "v": 20}],
        "meta": {"flag": True, "score": 9.5},
    },
    {
        "id": 2,
        "b": None,
        "f": "NaN",
        "num": None,
        "bnum": None,
        "s": None,
        "raw": None,
        "d": None,
        "dt": None,
        "tm": None,
        "ts": None,
        "js": None,
        "geo": None,
        "r_date": None,
        "r_dt": None,
        "r_ts": None,
        "items": [],
        "meta": None,
    },
    {
        "id": 3,
        "f": "Infinity",
    },
    {
        "id": 4,
        "f": "-Infinity",
    },
])
assert errs == [], f"insert_rows_json errors: {errs}"

# 1b. Query round-trip across all types (Python SDK sends formatOptions.useInt64Timestamp=True)
rows = list(client.query("SELECT * FROM sdk_py.all_types ORDER BY id").result())
assert len(rows) == 4
r1, r2, r3, r4 = rows
assert r1["id"] == 1
assert r1["b"] is True
assert r1["f"] == 3.25
assert r1["num"] == Decimal("12345.6789")
assert r1["bnum"] == Decimal("12345678901234567890.123456789012345678")
assert r1["s"] == "hello"
assert r1["raw"] == b"hi"
assert r1["d"] == datetime.date(2024, 5, 19)
assert r1["dt"] == datetime.datetime(2024, 5, 19, 12, 30, 45, 123456)
assert r1["tm"] == datetime.time(12, 30, 45, 123456)
assert r1["ts"] == datetime.datetime(2024, 5, 19, 12, 30, 45, 123456, tzinfo=datetime.timezone.utc)
assert r1["js"] == {"a": 1, "nested": [True, "x"]}
assert r1["geo"] == "POINT(1 2)"
assert r1["r_date"] == {"start": datetime.date(2024, 1, 1), "end": datetime.date(2024, 6, 1)}
assert r1["r_dt"] == {"start": datetime.datetime(2024, 1, 1, 0, 0, 0), "end": None}
assert r1["r_ts"] == {
    "start": datetime.datetime(2024, 1, 1, 0, 0, 0, tzinfo=datetime.timezone.utc),
    "end": datetime.datetime(2024, 1, 2, 0, 0, 0, 500000, tzinfo=datetime.timezone.utc),
}
assert r1["items"] == [{"k": "x", "v": 10}, {"k": "y", "v": 20}]
assert r1["meta"] == {"flag": True, "score": 9.5}
assert math.isnan(r2["f"])
assert r2["b"] is None and r2["ts"] is None and r2["r_date"] is None and r2["items"] == []
assert math.isinf(r3["f"]) and r3["f"] > 0
assert math.isinf(r4["f"]) and r4["f"] < 0

# Verify tabledata.list pagination + TIMESTAMP decoding
listed = list(client.list_rows(all_tbl, page_size=2))
assert len(listed) == 4, len(listed)
assert listed[0]["ts"] == r1["ts"], (listed[0]["ts"], r1["ts"])

# Verify raw REST formatOptions.useInt64Timestamp=false vs true
for use_i64, expected_ts in [(False, "1716121845.123456"), (True, "1716121845123456")]:
    req = urllib.request.Request(
        f"{os.environ['BQ_ENDPOINT']}/bigquery/v2/projects/test-proj/queries",
        data=json.dumps({
            "query": "SELECT ts FROM sdk_py.all_types WHERE id = 1",
            "useLegacySql": False,
            "formatOptions": {"useInt64Timestamp": use_i64},
        }).encode(),
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req) as resp:
        payload = json.loads(resp.read().decode())
    assert payload["rows"][0]["f"][0]["v"] == expected_ts, (use_i64, payload)

# 1c. Parameterized queries across all types (scalar, array, struct, range, NULL)
q_cfg = bigquery.QueryJobConfig(
    query_parameters=[
        bigquery.ScalarQueryParameter("p_int", "INT64", 42),
        bigquery.ScalarQueryParameter("p_flt", "FLOAT64", 1.25),
        bigquery.ScalarQueryParameter("p_bool", "BOOL", True),
        bigquery.ScalarQueryParameter("p_str", "STRING", "ok"),
        bigquery.ScalarQueryParameter("p_bytes", "BYTES", b"\x00\xff"),
        bigquery.ScalarQueryParameter("p_num", "NUMERIC", Decimal("1.50")),
        bigquery.ScalarQueryParameter("p_bnum", "BIGNUMERIC", Decimal("99999999999999999999.5")),
        bigquery.ScalarQueryParameter("p_date", "DATE", datetime.date(2024, 5, 19)),
        bigquery.ScalarQueryParameter("p_dt", "DATETIME", datetime.datetime(2024, 5, 19, 12, 30, 45)),
        bigquery.ScalarQueryParameter("p_time", "TIME", datetime.time(8, 15, 30, 500000)),
        bigquery.ScalarQueryParameter("p_ts", "TIMESTAMP", datetime.datetime(2024, 5, 19, 12, 30, 45, 123456, tzinfo=datetime.timezone.utc)),
        bigquery.ScalarQueryParameter("p_json", "JSON", {"k": 7}),
        bigquery.ScalarQueryParameter("p_geo", "GEOGRAPHY", "POINT(3 4)"),
        bigquery.ScalarQueryParameter("p_null", "STRING", None),
        bigquery.ArrayQueryParameter("p_arr", "INT64", [1, 2, 3]),
        bigquery.StructQueryParameter("p_struct",
            bigquery.ScalarQueryParameter("a", "INT64", 7),
            bigquery.ScalarQueryParameter("b", "STRING", "seven"),
        ),
        bigquery.RangeQueryParameter("DATE", start=datetime.date(2024, 1, 1), end=datetime.date(2024, 12, 31), name="p_rdate"),
        bigquery.RangeQueryParameter("TIMESTAMP", start=datetime.datetime(2024, 1, 1, tzinfo=datetime.timezone.utc), end=None, name="p_rts"),
    ]
)
pres = list(client.query(
    """
    SELECT
      @p_int AS i, @p_flt AS f, @p_bool AS b, @p_str AS s, @p_bytes AS raw,
      @p_num AS num, @p_bnum AS bnum, @p_date AS d, @p_dt AS dt, @p_time AS tm,
      @p_ts AS ts, @p_json AS js, @p_geo AS geo, @p_null AS n,
      ARRAY_LENGTH(@p_arr) AS alen, @p_struct.b AS sb,
      RANGE_START(@p_rdate) AS rs, RANGE_END(@p_rts) AS re
    """,
    job_config=q_cfg,
).result())[0]
assert pres["i"] == 42 and pres["f"] == 1.25 and pres["b"] is True and pres["s"] == "ok"
assert pres["raw"] == b"\x00\xff" and pres["num"] == Decimal("1.50")
assert pres["bnum"] == Decimal("99999999999999999999.5")
assert pres["d"] == datetime.date(2024, 5, 19)
assert pres["dt"] == datetime.datetime(2024, 5, 19, 12, 30, 45)
assert pres["tm"] == datetime.time(8, 15, 30, 500000)
assert pres["ts"] == datetime.datetime(2024, 5, 19, 12, 30, 45, 123456, tzinfo=datetime.timezone.utc)
assert pres["js"] == {"k": 7} and pres["geo"] == "POINT(3 4)" and pres["n"] is None
assert pres["alen"] == 3 and pres["sb"] == "seven"
assert pres["rs"] == datetime.date(2024, 1, 1) and pres["re"] is None

# 1d. Dry-run schema check including RANGE rangeElementType and nested STRUCT
dry_job = client.query(
    "SELECT id, r_date, r_ts, items, meta FROM sdk_py.all_types",
    job_config=bigquery.QueryJobConfig(dry_run=True, use_query_cache=False),
)
assert [f.name for f in dry_job.schema] == ["id", "r_date", "r_ts", "items", "meta"]
assert dry_job.schema[1].field_type == "RANGE"
assert dry_job.schema[1].range_element_type.element_type == "DATE"
assert dry_job.schema[2].range_element_type.element_type == "TIMESTAMP"

# 1e. Multi-statement DDL + MERGE script
client.query("""
    CREATE TABLE sdk_py.merge_tgt (id INT64, label STRING, val NUMERIC);
    INSERT INTO sdk_py.merge_tgt VALUES (1, 'old', NUMERIC '10.00'), (2, 'keep', NUMERIC '20.00');
    MERGE sdk_py.merge_tgt T
    USING (SELECT 1 AS id, 'updated' AS label, NUMERIC '15.25' AS val UNION ALL SELECT 3, 'new', NUMERIC '30.50') S
    ON T.id = S.id
    WHEN MATCHED THEN UPDATE SET label = S.label, val = S.val
    WHEN NOT MATCHED THEN INSERT (id, label, val) VALUES (S.id, S.label, S.val);
""").result()
mrows = list(client.query("SELECT id, label, val FROM sdk_py.merge_tgt ORDER BY id").result())
assert [(r["id"], r["label"], r["val"]) for r in mrows] == [
    (1, "updated", Decimal("15.25")),
    (2, "keep", Decimal("20.00")),
    (3, "new", Decimal("30.50")),
]

# 1f. CSV, NDJSON, Parquet loads + copy
csv_tbl = ds_ref.table("csv_items")
client.load_table_from_file(
    io.BytesIO(b"id,name\n10,ada\n20,grace\n"),
    csv_tbl,
    job_config=bigquery.LoadJobConfig(
        source_format=bigquery.SourceFormat.CSV,
        skip_leading_rows=1,
        schema=[bigquery.SchemaField("id", "INT64"), bigquery.SchemaField("name", "STRING")],
    ),
).result()
assert client.get_table(csv_tbl).num_rows == 2

ndjson_tbl = ds_ref.table("json_events")
client.load_table_from_file(
    io.BytesIO(b'{"id":1,"ev":[{"k":"click"}]}\n'),
    ndjson_tbl,
    job_config=bigquery.LoadJobConfig(
        source_format=bigquery.SourceFormat.NEWLINE_DELIMITED_JSON,
        schema=[
            bigquery.SchemaField("id", "INT64"),
            bigquery.SchemaField("ev", "RECORD", mode="REPEATED", fields=[bigquery.SchemaField("k", "STRING")]),
        ],
    ),
).result()
assert client.get_table(ndjson_tbl).num_rows == 1

copy_job = client.copy_table(csv_tbl, ds_ref.table("csv_copy"))
copy_job.result()
assert client.get_table(ds_ref.table("csv_copy")).num_rows == 2

pq_buf = io.BytesIO()
pq.write_table(pa.table({"id": pa.array([10, 20], type=pa.int64()), "val": pa.array([1.5, 2.5], type=pa.float64())}), pq_buf)
pq_buf.seek(0)
client.load_table_from_file(
    pq_buf,
    ds_ref.table("pq_items"),
    job_config=bigquery.LoadJobConfig(source_format=bigquery.SourceFormat.PARQUET),
).result()
assert client.get_table(ds_ref.table("pq_items")).num_rows == 2

# 1g. gRPC BigQueryReadClient: Arrow IPC stream over all_types (every BigQuery type!)
grpc_channel = grpc.insecure_channel(os.environ["BQ_GRPC_ENDPOINT"])
read_transport = bqread_transports.BigQueryReadGrpcTransport(channel=grpc_channel)
bqstorage_client = bigquery_storage.BigQueryReadClient(transport=read_transport)

arrow_sess = bqstorage_client.create_read_session(
    parent="projects/test-proj",
    read_session=bigquery_storage.types.ReadSession(
        table="projects/test-proj/datasets/sdk_py/tables/all_types",
        data_format=bigquery_storage.types.DataFormat.ARROW,
    ),
    max_stream_count=1,
)
arrow_tbl = bqstorage_client.read_rows(arrow_sess.streams[0].name).to_arrow(arrow_sess)
assert arrow_tbl.num_rows == 4
adict = arrow_tbl.to_pylist()
assert adict[0]["num"] == Decimal("12345.678900000")
assert adict[0]["bnum"] == Decimal("12345678901234567890.12345678901234567800000000000000000000")
assert adict[0]["raw"] == b"hi"
assert adict[0]["d"] == datetime.date(2024, 5, 19)
assert adict[0]["tm"] == datetime.time(12, 30, 45, 123456)
assert adict[0]["ts"] == datetime.datetime(2024, 5, 19, 12, 30, 45, 123456, tzinfo=datetime.timezone.utc)
assert adict[0]["r_date"] == {"start": datetime.date(2024, 1, 1), "end": datetime.date(2024, 6, 1)}
assert adict[0]["r_dt"] == {"start": datetime.datetime(2024, 1, 1, 0, 0, 0), "end": None}
assert adict[0]["items"] == [{"k": "x", "v": 10}, {"k": "y", "v": 20}]
assert adict[0]["meta"] == {"flag": True, "score": 9.5}
assert adict[1]["num"] is None and adict[1]["r_date"] is None

# 1h. gRPC BigQueryReadClient: Avro stream over all_types (unique record names + logical types!)
avro_sess = bqstorage_client.create_read_session(
    parent="projects/test-proj",
    read_session=bigquery_storage.types.ReadSession(
        table="projects/test-proj/datasets/sdk_py/tables/all_types",
        data_format=bigquery_storage.types.DataFormat.AVRO,
    ),
    max_stream_count=1,
)
avro_schema = fastavro.parse_schema(json.loads(avro_sess.avro_schema.schema))
avro_rows = []
for page in bqstorage_client.read_rows(avro_sess.streams[0].name):
    buf = io.BytesIO(page.avro_rows.serialized_binary_rows)
    while buf.tell() < len(page.avro_rows.serialized_binary_rows):
        avro_rows.append(fastavro.schemaless_reader(buf, avro_schema))
assert len(avro_rows) == 4
assert avro_rows[0]["num"] == Decimal("12345.678900000")
assert avro_rows[0]["bnum"] == Decimal("12345678901234567890.12345678901234567800000000000000000000")
assert avro_rows[0]["d"] == datetime.date(2024, 5, 19)
assert avro_rows[0]["tm"] == datetime.time(12, 30, 45, 123456)
assert avro_rows[0]["ts"] == datetime.datetime(2024, 5, 19, 12, 30, 45, 123456, tzinfo=datetime.timezone.utc)
assert avro_rows[0]["r_date"] == {"start": datetime.date(2024, 1, 1), "end": datetime.date(2024, 6, 1)}
assert avro_rows[0]["items"] == [{"k": "x", "v": 10}, {"k": "y", "v": 20}]
assert avro_rows[0]["meta"] == {"flag": True, "score": 9.5}
assert avro_rows[1]["num"] is None and avro_rows[1]["r_date"] is None

# Auto-handoff query -> BigQueryReadClient via destinationTable
q_arrow = client.query("SELECT id, val FROM sdk_py.pq_items ORDER BY id").to_arrow(bqstorage_client=bqstorage_client)
assert q_arrow.num_rows == 2

# 1i. gRPC BigQueryWriteClient (_default stream + rich proto_rows)
write_transport = bqwrite_transports.BigQueryWriteGrpcTransport(channel=grpc_channel)
write_client = BigQueryWriteClient(transport=write_transport)

proto_schema = [
    bigquery.SchemaField("id", "INT64", mode="REQUIRED"),
    bigquery.SchemaField("b", "BOOL"),
    bigquery.SchemaField("d", "DATE"),
    bigquery.SchemaField("ts", "TIMESTAMP"),
    bigquery.SchemaField("tm", "TIME"),
    bigquery.SchemaField("num", "NUMERIC"),
    bigquery.SchemaField("js", "JSON"),
    bigquery.SchemaField("geo", "GEOGRAPHY"),
    bigquery.SchemaField("r_date", "RANGE", range_element_type=FieldElementType("DATE")),
]
client.create_table(bigquery.Table(ds_ref.table("proto_rich"), schema=proto_schema))

def enc_varint(v: int) -> bytes:
    out = bytearray()
    if v < 0:
        v += 1 << 64
    while True:
        b = v & 0x7F
        v >>= 7
        if v:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)

def enc_len(field_num: int, payload: bytes) -> bytes:
    return enc_varint((field_num << 3) | 2) + enc_varint(len(payload)) + payload

def enc_i64(field_num: int, v: int) -> bytes:
    return enc_varint((field_num << 3) | 0) + enc_varint(v)

desc = descriptor_pb2.DescriptorProto(
    name="ProtoRichRow",
    field=[
        descriptor_pb2.FieldDescriptorProto(name="id", number=1, label=1, type=3),
        descriptor_pb2.FieldDescriptorProto(name="b", number=2, label=1, type=8),
        descriptor_pb2.FieldDescriptorProto(name="d", number=3, label=1, type=5),
        descriptor_pb2.FieldDescriptorProto(name="ts", number=4, label=1, type=3),
        descriptor_pb2.FieldDescriptorProto(name="tm", number=5, label=1, type=3),
        descriptor_pb2.FieldDescriptorProto(name="num", number=6, label=1, type=9),
        descriptor_pb2.FieldDescriptorProto(name="js", number=7, label=1, type=9),
        descriptor_pb2.FieldDescriptorProto(name="geo", number=8, label=1, type=9),
        descriptor_pb2.FieldDescriptorProto(name="r_date", number=9, label=1, type=9),
    ],
)
days_2024_05_19 = (datetime.date(2024, 5, 19) - datetime.date(1970, 1, 1)).days
ts_micros = int(datetime.datetime(2024, 5, 19, 12, 30, 45, 123456, tzinfo=datetime.timezone.utc).timestamp() * 1_000_000)
time_micros = ((8 * 3600) + (15 * 60) + 30) * 1_000_000 + 250_000
row_wire = (
    enc_i64(1, 77)
    + enc_i64(2, 1)
    + enc_i64(3, days_2024_05_19)
    + enc_i64(4, ts_micros)
    + enc_i64(5, time_micros)
    + enc_len(6, b"42.75")
    + enc_len(7, b'{"src":"proto"}')
    + enc_len(8, b"POINT(9 8)")
    + enc_len(9, b"[2024-01-01, 2024-02-01)")
)
append_req = bq_storage_types.AppendRowsRequest(
    write_stream="projects/test-proj/datasets/sdk_py/tables/proto_rich/streams/_default",
    proto_rows=bq_storage_types.AppendRowsRequest.ProtoData(
        writer_schema=bq_storage_types.ProtoSchema(proto_descriptor=desc),
        rows=bq_storage_types.ProtoRows(serialized_rows=[row_wire]),
    ),
)
list(write_client.append_rows(iter([append_req])))
pr = list(client.query("SELECT * FROM sdk_py.proto_rich").result())[0]
assert pr["id"] == 77 and pr["b"] is True and pr["d"] == datetime.date(2024, 5, 19)
assert pr["tm"] == datetime.time(8, 15, 30, 250000)
assert pr["num"] == Decimal("42.75")
assert pr["js"] == {"src": "proto"}
assert pr["geo"] == "POINT(9 8)"
assert pr["r_date"] == {"start": datetime.date(2024, 1, 1), "end": datetime.date(2024, 2, 1)}

client.delete_table(ds_ref.table("csv_copy"))
client.delete_dataset(ds_ref, delete_contents=True)
print("Python google-cloud-bigquery SDK Full-Type & Wire Matrix PASSED")
PY
else
    echo "python3 not installed, skipping Python SDK"
fi

echo "==> 2. Node @google-cloud/bigquery SDK Full-Type & Wire Matrix"
if command -v node >/dev/null 2>&1 && command -v npm >/dev/null 2>&1; then
    NODE_DIR="$CACHE_DIR/node_sdk"
    if [ ! -d "$NODE_DIR/node_modules/@google-cloud/bigquery" ]; then
        mkdir -p "$NODE_DIR"
        npm --prefix "$NODE_DIR" install --silent --no-save @google-cloud/bigquery
    fi
    NODE_PATH="$NODE_DIR/node_modules" BQ_ENDPOINT="http://127.0.0.1:$PORT" node - <<'JS'
const assert = require('assert');
const { BigQuery } = require('@google-cloud/bigquery');

async function main() {
  const bq = new BigQuery({
    projectId: 'test-proj',
    apiEndpoint: process.env.BQ_ENDPOINT,
  });
  const [ds] = await bq.createDataset('sdk_node');
  const [exists] = await ds.exists();
  assert.strictEqual(exists, true);

  const [tbl] = await ds.createTable('all_types', {
    schema: [
      { name: 'id', type: 'INT64', mode: 'REQUIRED' },
      { name: 'b', type: 'BOOL' },
      { name: 'f', type: 'FLOAT64' },
      { name: 'num', type: 'NUMERIC' },
      { name: 'bnum', type: 'BIGNUMERIC' },
      { name: 's', type: 'STRING' },
      { name: 'raw', type: 'BYTES' },
      { name: 'd', type: 'DATE' },
      { name: 'dt', type: 'DATETIME' },
      { name: 'tm', type: 'TIME' },
      { name: 'ts', type: 'TIMESTAMP' },
      { name: 'js', type: 'JSON' },
      { name: 'geo', type: 'GEOGRAPHY' },
      { name: 'r_date', type: 'RANGE', rangeElementType: { type: 'DATE' } },
      { name: 'r_ts', type: 'RANGE', rangeElementType: { type: 'TIMESTAMP' } },
      {
        name: 'items',
        type: 'RECORD',
        mode: 'REPEATED',
        fields: [
          { name: 'k', type: 'STRING' },
          { name: 'v', type: 'INT64' },
        ],
      },
    ],
  });

  await tbl.insert([
    {
      id: 1,
      b: true,
      f: 2.5,
      num: '19.99',
      bnum: '12345678901234567890.5',
      s: 'alpha',
      raw: Buffer.from('hi').toString('base64'),
      d: '2024-05-19',
      dt: '2024-05-19T12:30:45.123456',
      tm: '12:30:45.123456',
      ts: '2024-05-19T12:30:45.123456Z',
      js: '{"a":1}',
      geo: 'POINT(1 2)',
      r_date: '[2024-01-01, 2024-06-01)',
      r_ts: '[2024-01-01T00:00:00Z, UNBOUNDED)',
      items: [{ k: 'x', v: 7 }],
    },
    {
      id: 2,
      b: null,
      f: 'NaN',
      num: null,
      bnum: null,
      s: null,
      raw: null,
      d: null,
      dt: null,
      tm: null,
      ts: null,
      js: null,
      geo: null,
      r_date: null,
      r_ts: null,
      items: [],
    },
    { id: 3, f: 'Infinity' },
  ]);

  // Query with both useInt64Timestamp=true and false
  for (const useInt64Timestamp of [true, false]) {
    const [rows] = await bq.query({
      query: 'SELECT * FROM sdk_node.all_types ORDER BY id',
      formatOptions: { useInt64Timestamp },
    });
    assert.strictEqual(rows.length, 3);
    const [r1, r2, r3] = rows;
    assert.strictEqual(Number(r1.id), 1);
    assert.strictEqual(r1.b, true);
    assert.strictEqual(r1.f, 2.5);
    assert.strictEqual(r1.num.toString(), '19.99');
    assert.strictEqual(r1.bnum.toString(), '12345678901234567890.5');
    assert.strictEqual(r1.s, 'alpha');
    assert.strictEqual(Buffer.from(r1.raw).toString(), 'hi');
    assert.strictEqual(r1.d.value, '2024-05-19');
    assert.strictEqual(r1.dt.value, '2024-05-19T12:30:45.123456');
    assert.strictEqual(r1.tm.value, '12:30:45.123456');
    assert.strictEqual(new Date(r1.ts.value).toISOString().slice(0, 19), '2024-05-19T12:30:45');
    assert.deepStrictEqual(JSON.parse(r1.js), { a: 1 });
    assert.strictEqual(r1.geo.value, 'POINT(1 2)');
    assert.strictEqual(r1.r_date.start.value, '2024-01-01');
    assert.strictEqual(r1.r_date.end.value, '2024-06-01');
    assert.strictEqual(r1.r_ts.end, null);
    assert.deepStrictEqual(r1.items, [{ k: 'x', v: 7 }]);
    assert.ok(Number.isNaN(r2.f));
    assert.strictEqual(r2.ts, null);
    assert.strictEqual(r3.f, Infinity);
  }

  // Parameterized query + dryRun + MERGE script
  const [prows] = await bq.query({
    query: 'SELECT @n AS n, @d AS d, @ts AS ts, @arr AS arr',
    params: {
      n: 99,
      d: BigQuery.date('2024-05-19'),
      ts: BigQuery.timestamp('2024-05-19T12:30:45.000Z'),
      arr: [1, 2],
    },
  });
  assert.strictEqual(Number(prows[0].n), 99);
  assert.strictEqual(prows[0].d.value, '2024-05-19');
  assert.deepStrictEqual(prows[0].arr, [1, 2]);

  const [dryJob] = await bq.createQueryJob({
    query: 'SELECT id, r_date, ts FROM sdk_node.all_types',
    dryRun: true,
  });
  assert.deepStrictEqual(
    dryJob.metadata.statistics.query.schema.fields.map((f) => f.name),
    ['id', 'r_date', 'ts']
  );

  await bq.query(`
    CREATE TABLE sdk_node.m_tgt (id INT64, v STRING);
    INSERT INTO sdk_node.m_tgt VALUES (1, 'a');
    MERGE sdk_node.m_tgt T USING (SELECT 1 AS id, 'b' AS v) S ON T.id = S.id
    WHEN MATCHED THEN UPDATE SET v = S.v;
  `);
  const [mrows] = await bq.query('SELECT v FROM sdk_node.m_tgt WHERE id = 1');
  assert.strictEqual(mrows[0].v, 'b');

  await ds.delete({ force: true });
  console.log('Node @google-cloud/bigquery SDK Full-Type & Wire Matrix PASSED');
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
JS
else
    echo "node/npm not installed, skipping Node SDK"
fi

echo "==> 3. Go cloud.google.com/go/bigquery SDK Full-Type & Wire Matrix"
if command -v go >/dev/null 2>&1 || docker info >/dev/null 2>&1; then
    GO_DIR="$CACHE_DIR/go_sdk"
    mkdir -p "$GO_DIR"
    cat >"$GO_DIR/go.mod" <<'GOMOD'
module bqlitesdktest

go 1.22

require (
	cloud.google.com/go v0.117.0
	cloud.google.com/go/bigquery v1.64.0
	google.golang.org/api v0.214.0
	google.golang.org/grpc v1.69.2
)
GOMOD
    cat >"$GO_DIR/main.go" <<'GOCODE'
package main

import (
	"context"
	"fmt"
	"math"
	"math/big"
	"os"
	"time"

	"cloud.google.com/go/bigquery"
	"cloud.google.com/go/civil"
	"google.golang.org/api/iterator"
	"google.golang.org/api/option"
)

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func main() {
	ctx := context.Background()
	client, err := bigquery.NewClient(ctx, "test-proj",
		option.WithEndpoint(os.Getenv("BQ_ENDPOINT")+"/bigquery/v2/"),
		option.WithoutAuthentication(),
	)
	must(err)
	defer client.Close()

	ds := client.Dataset("sdk_go")
	must(ds.Create(ctx, &bigquery.DatasetMetadata{Location: "US"}))
	defer func() { _ = ds.DeleteWithContents(ctx) }()

	schema := bigquery.Schema{
		{Name: "id", Type: bigquery.IntegerFieldType, Required: true},
		{Name: "b", Type: bigquery.BooleanFieldType},
		{Name: "f", Type: bigquery.FloatFieldType},
		{Name: "num", Type: bigquery.NumericFieldType},
		{Name: "bnum", Type: bigquery.BigNumericFieldType},
		{Name: "s", Type: bigquery.StringFieldType},
		{Name: "raw", Type: bigquery.BytesFieldType},
		{Name: "d", Type: bigquery.DateFieldType},
		{Name: "dt", Type: bigquery.DateTimeFieldType},
		{Name: "tm", Type: bigquery.TimeFieldType},
		{Name: "ts", Type: bigquery.TimestampFieldType},
		{Name: "js", Type: bigquery.JSONFieldType},
		{Name: "geo", Type: bigquery.GeographyFieldType},
		{Name: "r_date", Type: bigquery.RangeFieldType, RangeElementType: &bigquery.RangeElementType{Type: bigquery.DateFieldType}},
		{Name: "r_ts", Type: bigquery.RangeFieldType, RangeElementType: &bigquery.RangeElementType{Type: bigquery.TimestampFieldType}},
		{
			Name:     "items",
			Type:     bigquery.RecordFieldType,
			Repeated: true,
			Schema: bigquery.Schema{
				{Name: "k", Type: bigquery.StringFieldType},
				{Name: "v", Type: bigquery.IntegerFieldType},
			},
		},
	}
	tbl := ds.Table("all_types")
	must(tbl.Create(ctx, &bigquery.TableMetadata{Schema: schema}))

	must(tbl.Inserter().Put(ctx, []*bigquery.ValuesSaver{
		{
			Schema: schema,
			Row: []bigquery.Value{
				int64(1),
				true,
				float64(3.25),
				big.NewRat(12345, 100),
				big.NewRat(987654321, 1000),
				"hello-go",
				[]byte("hi"),
				civil.Date{Year: 2024, Month: 5, Day: 19},
				civil.DateTime{Date: civil.Date{Year: 2024, Month: 5, Day: 19}, Time: civil.Time{Hour: 12, Minute: 30, Second: 45, Nanosecond: 123456000}},
				civil.Time{Hour: 8, Minute: 15, Second: 30, Nanosecond: 500000000},
				time.Date(2024, 5, 19, 12, 30, 45, 123456000, time.UTC),
				`{"lang":"go"}`,
				"POINT(1 2)",
				&bigquery.RangeValue{
					Start: civil.Date{Year: 2024, Month: 1, Day: 1},
					End:   civil.Date{Year: 2024, Month: 6, Day: 1},
				},
				&bigquery.RangeValue{
					Start: time.Date(2024, 1, 1, 0, 0, 0, 0, time.UTC),
					End:   nil,
				},
				[]bigquery.Value{
					[]bigquery.Value{"k1", int64(10)},
				},
			},
		},
		{
			Schema: schema,
			Row: []bigquery.Value{
				int64(2), nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, nil, []bigquery.Value{},
			},
		},
	}))

	// Insert NaN / +Infinity via SQL and verify Go client decodes them from wire JSON
	insJob, err := client.Query("INSERT INTO sdk_go.all_types (id, f) VALUES (3, CAST('NaN' AS FLOAT64)), (4, CAST('Infinity' AS FLOAT64))").Run(ctx)
	must(err)
	insStatus, err := insJob.Wait(ctx)
	must(err)
	must(insStatus.Err())

	it, err := client.Query("SELECT * FROM sdk_go.all_types ORDER BY id").Read(ctx)
	must(err)
	var rows [][]bigquery.Value
	for {
		var row []bigquery.Value
		err := it.Next(&row)
		if err == iterator.Done {
			break
		}
		must(err)
		rows = append(rows, row)
	}
	if len(rows) != 4 {
		panic(fmt.Sprintf("expected 4 rows, got %d", len(rows)))
	}
	if rows[0][0].(int64) != 1 || rows[0][1].(bool) != true || rows[0][5].(string) != "hello-go" {
		panic(fmt.Sprintf("unexpected scalar row: %#v", rows[0]))
	}
	if string(rows[0][6].([]byte)) != "hi" {
		panic(fmt.Sprintf("unexpected bytes: %#v", rows[0][6]))
	}
	if !rows[0][10].(time.Time).Equal(time.Date(2024, 5, 19, 12, 30, 45, 123456000, time.UTC)) {
		panic(fmt.Sprintf("unexpected timestamp: %#v", rows[0][10]))
	}
	rDate := rows[0][13].(*bigquery.RangeValue)
	if rDate.Start != (civil.Date{Year: 2024, Month: 1, Day: 1}) {
		panic(fmt.Sprintf("unexpected range date: %#v", rDate))
	}
	if rows[1][2] != nil || rows[1][10] != nil {
		panic(fmt.Sprintf("unexpected row 2: %#v", rows[1]))
	}
	if !math.IsNaN(rows[2][2].(float64)) || !math.IsInf(rows[3][2].(float64), 1) {
		panic(fmt.Sprintf("unexpected NaN/Inf rows: %#v / %#v", rows[2][2], rows[3][2]))
	}

	// Parameterized query + DryRun + MERGE script
	pq := client.Query("SELECT @p_int, @p_ts, @p_num, @p_arr")
	pq.Parameters = []bigquery.QueryParameter{
		{Name: "p_int", Value: int64(42)},
		{Name: "p_ts", Value: time.Date(2024, 5, 19, 12, 30, 45, 0, time.UTC)},
		{Name: "p_num", Value: big.NewRat(15, 2)},
		{Name: "p_arr", Value: []int64{1, 2}},
	}
	pit, err := pq.Read(ctx)
	must(err)
	var prow []bigquery.Value
	must(pit.Next(&prow))
	if prow[0].(int64) != 42 {
		panic(fmt.Sprintf("unexpected param row: %#v", prow))
	}

	dq := client.Query("SELECT id, r_date, ts FROM sdk_go.all_types")
	dq.DryRun = true
	djob, err := dq.Run(ctx)
	must(err)
	qstats := djob.LastStatus().Statistics.Details.(*bigquery.QueryStatistics)
	if len(qstats.Schema) != 3 || qstats.Schema[1].Type != bigquery.RangeFieldType {
		panic(fmt.Sprintf("unexpected dry run schema: %#v", qstats.Schema))
	}

	mq := client.Query(`
		CREATE TABLE sdk_go.m_tgt (id INT64, v STRING);
		INSERT INTO sdk_go.m_tgt VALUES (1, 'old');
		MERGE sdk_go.m_tgt T USING (SELECT 1 AS id, 'new' AS v) S ON T.id = S.id
		WHEN MATCHED THEN UPDATE SET v = S.v;
	`)
	mjob, err := mq.Run(ctx)
	must(err)
	mstatus, err := mjob.Wait(ctx)
	must(err)
	must(mstatus.Err())

	fmt.Println("Go cloud.google.com/go/bigquery SDK Full-Type & Wire Matrix PASSED")
}
GOCODE
    if command -v go >/dev/null 2>&1; then
        (cd "$GO_DIR" && go mod tidy -e >/dev/null 2>&1 || true)
        (cd "$GO_DIR" && BQ_ENDPOINT="http://127.0.0.1:$PORT" go run .)
    else
        echo "   (running Go SDK inside ephemeral golang:1.23 Docker container)"
        DOCKER_HOST_ADDR="host.docker.internal"
        DOCKER_NET_ARGS=()
        if [ "$(uname -s)" = "Linux" ]; then
            DOCKER_HOST_ADDR="127.0.0.1"
            DOCKER_NET_ARGS=(--network host)
        fi
        mkdir -p "$CACHE_DIR/go_mod_cache"
        REAL_GO_DIR="$(cd "$GO_DIR" && pwd -P)"
        REAL_GO_MOD_CACHE="$(cd "$CACHE_DIR/go_mod_cache" && pwd -P)"
        docker run --rm \
            ${DOCKER_NET_ARGS[@]+"${DOCKER_NET_ARGS[@]}"} \
            -v "$REAL_GO_DIR:/work" \
            -v "$REAL_GO_MOD_CACHE:/go/pkg/mod" \
            -w /work \
            -e "BQ_ENDPOINT=http://$DOCKER_HOST_ADDR:$PORT" \
            golang:1.23 \
            sh -c 'go mod tidy && go run .'
    fi
else
    echo "neither go nor docker available, skipping Go SDK"
fi

echo "==> 4. Rust gcp-bigquery-client SDK Full-Type & Wire Matrix"
if command -v cargo >/dev/null 2>&1; then
    RUST_SDK_DIR="$CACHE_DIR/rust_sdk"
    mkdir -p "$RUST_SDK_DIR/src"
    cat >"$RUST_SDK_DIR/Cargo.toml" <<'RCARGO'
[package]
name = "bq-lite-rust-sdk-smoke"
version = "0.1.0"
edition = "2021"

[dependencies]
async-trait = "0.1"
gcp-bigquery-client = "0.28"
serde_json = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
RCARGO
    cat >"$RUST_SDK_DIR/src/main.rs" <<'RMAIN'
use std::sync::Arc;
use gcp_bigquery_client::auth::Authenticator;
use gcp_bigquery_client::client_builder::ClientBuilder;
use gcp_bigquery_client::error::BQError;
use gcp_bigquery_client::model::dataset::Dataset;
use gcp_bigquery_client::model::query_parameter::QueryParameter;
use gcp_bigquery_client::model::query_parameter_type::QueryParameterType;
use gcp_bigquery_client::model::query_parameter_value::QueryParameterValue;
use gcp_bigquery_client::model::query_request::QueryRequest;
use gcp_bigquery_client::model::query_response::ResultSet;

#[derive(Clone)]
struct LocalAuth;

#[async_trait::async_trait]
impl Authenticator for LocalAuth {
    async fn access_token(&self) -> Result<String, BQError> {
        Ok("local-token".to_owned())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = std::env::var("BQ_ENDPOINT")?;
    let client = ClientBuilder::new()
        .with_v2_base_url(format!("{endpoint}/bigquery/v2"))
        .build_from_authenticator(Arc::new(LocalAuth))
        .await?;

    client
        .dataset()
        .create(Dataset::new("test-proj", "sdk_rust"))
        .await?;

    // Full-type SELECT covering all BigQuery types + NaN/Inf + NULL + RANGE + STRUCT/ARRAY
    let resp = client
        .job()
        .query(
            "test-proj",
            QueryRequest::new(
                "SELECT \
                    123 AS i, \
                    3.25 AS f, \
                    TRUE AS b, \
                    'ok' AS s, \
                    b'hi' AS raw, \
                    NUMERIC '19.99' AS num, \
                    BIGNUMERIC '12345678901234567890.5' AS bnum, \
                    DATE '2024-05-19' AS d, \
                    DATETIME '2024-05-19 12:30:45.123456' AS dt, \
                    TIME '08:15:30.500000' AS tm, \
                    TIMESTAMP '2024-05-19 12:30:45.123456+00' AS ts, \
                    JSON '{\"k\": 1}' AS js, \
                    ST_GEOGFROMTEXT('POINT(1 2)') AS geo, \
                    INTERVAL 1 DAY AS iv, \
                    CAST('NaN' AS FLOAT64) AS f_nan, \
                    CAST(NULL AS STRING) AS n_str",
            ),
        )
        .await?;
    let mut rs = ResultSet::new_from_query_response(resp);
    assert!(rs.next_row());
    assert_eq!(rs.get_i64_by_name("i")?, Some(123));
    assert_eq!(rs.get_f64_by_name("f")?, Some(3.25));
    assert_eq!(rs.get_bool_by_name("b")?, Some(true));
    assert_eq!(rs.get_string_by_name("s")?.as_deref(), Some("ok"));
    assert_eq!(rs.get_string_by_name("raw")?.as_deref(), Some("aGk="));
    assert_eq!(rs.get_string_by_name("num")?.as_deref(), Some("19.99"));
    assert_eq!(
        rs.get_string_by_name("bnum")?.as_deref(),
        Some("12345678901234567890.5")
    );
    assert_eq!(rs.get_string_by_name("d")?.as_deref(), Some("2024-05-19"));
    assert_eq!(
        rs.get_string_by_name("dt")?.as_deref(),
        Some("2024-05-19T12:30:45.123456")
    );
    assert_eq!(
        rs.get_string_by_name("tm")?.as_deref(),
        Some("08:15:30.500000")
    );
    assert_eq!(
        rs.get_string_by_name("ts")?.as_deref(),
        Some("1716121845.123456")
    );
    assert_eq!(rs.get_string_by_name("geo")?.as_deref(), Some("POINT(1 2)"));
    assert_eq!(rs.get_string_by_name("iv")?.as_deref(), Some("0-0 1 0:0:0"));
    assert_eq!(rs.get_string_by_name("f_nan")?.as_deref(), Some("NaN"));
    assert_eq!(rs.get_string_by_name("n_str")?, None);

    // Parameterized query
    let mut preq = QueryRequest::new("SELECT @n + 1 AS out_n, @s AS out_s");
    preq.parameter_mode = Some("NAMED".to_owned());
    preq.query_parameters = Some(vec![
        QueryParameter {
            name: Some("n".to_owned()),
            parameter_type: Some(QueryParameterType {
                r#type: "INT64".to_owned(),
                array_type: None,
                struct_types: None,
            }),
            parameter_value: Some(QueryParameterValue {
                value: Some("41".to_owned()),
                array_values: None,
                struct_values: None,
            }),
        },
        QueryParameter {
            name: Some("s".to_owned()),
            parameter_type: Some(QueryParameterType {
                r#type: "STRING".to_owned(),
                array_type: None,
                struct_types: None,
            }),
            parameter_value: Some(QueryParameterValue {
                value: Some("rust-param".to_owned()),
                array_values: None,
                struct_values: None,
            }),
        },
    ]);
    let presp = client.job().query("test-proj", preq).await?;
    let mut prs = ResultSet::new_from_query_response(presp);
    assert!(prs.next_row());
    assert_eq!(prs.get_i64_by_name("out_n")?, Some(42));
    assert_eq!(prs.get_string_by_name("out_s")?.as_deref(), Some("rust-param"));

    // Dry-run schema check
    let mut dreq = QueryRequest::new("SELECT 1 AS a, DATE '2024-01-01' AS d");
    dreq.dry_run = Some(true);
    let dresp = client.job().query("test-proj", dreq).await?;
    let fields = dresp.schema.and_then(|s| s.fields).unwrap_or_default();
    assert_eq!(fields.len(), 2);

    // MERGE + DDL script
    client
        .job()
        .query(
            "test-proj",
            QueryRequest::new(
                "CREATE TABLE sdk_rust.m_tgt (id INT64, v STRING); \
                 INSERT INTO sdk_rust.m_tgt VALUES (1, 'old'); \
                 MERGE sdk_rust.m_tgt T USING (SELECT 1 AS id, 'new' AS v) S ON T.id = S.id \
                 WHEN MATCHED THEN UPDATE SET v = S.v;",
            ),
        )
        .await?;
    let mresp = client
        .job()
        .query("test-proj", QueryRequest::new("SELECT v FROM sdk_rust.m_tgt WHERE id = 1"))
        .await?;
    let mut mrs = ResultSet::new_from_query_response(mresp);
    assert!(mrs.next_row());
    assert_eq!(mrs.get_string_by_name("v")?.as_deref(), Some("new"));

    client
        .dataset()
        .delete("test-proj", "sdk_rust", true)
        .await?;
    println!("Rust gcp-bigquery-client SDK Full-Type & Wire Matrix PASSED");
    Ok(())
}
RMAIN
    BQ_ENDPOINT="http://127.0.0.1:$PORT" cargo run --quiet --manifest-path "$RUST_SDK_DIR/Cargo.toml"
else
    echo "cargo not installed, skipping Rust SDK"
fi

echo "==> 5. dbt-bigquery advanced E2E suite"
if command -v python3 >/dev/null 2>&1; then
    BQ_LITE_ENDPOINT="http://127.0.0.1:$PORT" "$ROOT_DIR/scripts/test-dbt.sh"
fi

echo "==> SDK E2E suite PASSED"
