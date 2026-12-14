#!/usr/bin/env bash
# Reproducibly vendor a curated allow-list of Apache-2.0 community UDFs from
# GoogleCloudPlatform/bigquery-utils into crates/bq_lite_core/assets/bqutil/.
#
# Only pure-SQL UDFs and self-contained (zero external `library=`) JS UDFs are
# included. UDFs requiring GCS `OPTIONS (library=[...])` are intentionally
# excluded until remote/vendored JS library loading is implemented.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="${REPO_ROOT}/crates/bq_lite_core/assets/bqutil"

UPSTREAM_REPO="GoogleCloudPlatform/bigquery-utils"
BQUTIL_COMMIT="d5bde4fb0d2dbfa0477f1f2a6d87edda65bb7907"
RAW_BASE="https://raw.githubusercontent.com/${UPSTREAM_REPO}/${BQUTIL_COMMIT}"

# Pure-SQL UDFs (ordered so referenced helpers like week_of_month come first).
# Excluded from this batch:
#   - pi, degrees, radians: require ACOS() (not yet implemented in bq-lite)
#   - from_hex: passes FLOAT64 bounds to GENERATE_ARRAY()
#   - cw_array_median: requires PERCENTILE_CONT() window function (use median)
SQL_UDFS=(
  url_parse
  url_trim_query
  json_typeof
  percentage_change
  percentage_difference
  y4md_to_date
  week_of_month
  day_occurrence_of_month
  find_in_set
  get_value
  median
  from_binary
  to_binary
  to_hex
  translate
  zeronorm
  meters_to_miles
  miles_to_meters
  knots_to_mph
  mph_to_knots
  cw_array_compact
  cw_array_distinct
  cw_array_max
  cw_array_min
  cw_array_overlap
  cw_find_in_list
  cw_initcap
  cw_lower_case_ascii_only
  cw_split_part_delimstr_idx
)

# Self-contained JS UDFs (zero external `OPTIONS (library=...)` dependencies).
# Excluded from this batch:
#   - jaccard: returns `.toFixed(2)` string for RETURNS FLOAT64
JS_UDFS=(
  json_extract_keys
  json_extract_values
  url_decode
  url_encode
  url_param
  url_keys
  cw_editdistance
  cw_url_decode
  cw_url_encode
  cw_substring_index
)

rm -rf "${OUT_DIR}/sql" "${OUT_DIR}/js"
mkdir -p "${OUT_DIR}/sql" "${OUT_DIR}/js"

fetch_and_transform() {
  local kind="$1"
  local name="$2"
  local url="${RAW_BASE}/udfs/community/${name}.sqlx"
  local dest="${OUT_DIR}/${kind}/${name}.sql"

  local raw
  raw="$(curl -fsSL "${url}")"

  # Reject any UDF that declares an external JS library dependency.
  if printf '%s\n' "${raw}" | grep -qiE 'library[[:space:]]*='; then
    echo "ERROR: ${name}.sqlx references an external library=" >&2
    exit 1
  fi

  # Mechanically expand Dataform .sqlx template syntax into standalone GoogleSQL:
  # 1. Drop leading `config { ... }` line.
  # 2. Replace `${self()}` with `` `bqutil.fn.<name>` ``.
  # 3. Replace `${ref("other")}` with `` `bqutil.fn.other` ``.
  # 4. Ensure a trailing semicolon.
  python3 -c '
import re, sys
name, dest = sys.argv[1], sys.argv[2]
text = sys.stdin.read()
text = re.sub(r"^\s*config\s*\{[^}]*\}\s*\n?", "", text, count=1)
text = text.replace("${self()}", f"`bqutil.fn.{name}`")
text = re.sub(r"\$\{ref\(\"([^\"]+)\"\)\}", r"`bqutil.fn.\1`", text)
text = text.rstrip()
if not text.endswith(";"):
    text += ";"
text += "\n"
with open(dest, "w", encoding="utf-8") as f:
    f.write(text)
' "${name}" "${dest}" <<<"${raw}"
}

echo "Syncing ${#SQL_UDFS[@]} SQL UDFs and ${#JS_UDFS[@]} JS UDFs from ${UPSTREAM_REPO}@${BQUTIL_COMMIT}..."

for name in "${SQL_UDFS[@]}"; do
  fetch_and_transform "sql" "${name}"
done

for name in "${JS_UDFS[@]}"; do
  fetch_and_transform "js" "${name}"
done

curl -fsSL "${RAW_BASE}/LICENSE" -o "${OUT_DIR}/LICENSE"

cat > "${OUT_DIR}/NOTICE" <<EOF
bq-lite pre-bundled bqutil.fn community UDFs

This directory contains a curated subset of community User-Defined Functions
vendored from GoogleCloudPlatform/bigquery-utils:

  Repository: https://github.com/${UPSTREAM_REPO}
  Commit:     ${BQUTIL_COMMIT}
  License:    Apache License, Version 2.0 (see LICENSE in this directory)

Modifications from upstream .sqlx sources:
  - Stripped Dataform \`config { ... }\` preamble.
  - Mechanically expanded \`\${self()}\` to \`bqutil.fn.<name>\` and
    \`\${ref("<fn>")}\` to \`bqutil.fn.<fn>\`.
  - Ensured each statement ends with a trailing semicolon.

Regenerate with: ./scripts/sync-bqutil.sh
EOF

echo "Done. Vendored into ${OUT_DIR}."
