# GoogleSQL Function Parity Reference

This document is **code-verified** by `crates/bq_lite_core/tests/googlesql_function_parity_doc.rs`.
Every function listed as `implemented` in a table below must exist in the corresponding live engine registry, and every registered engine function must be documented here.

## Scalar Functions

| Function | Status | Notes |
|---|---|---|
| `ABS` | `implemented` | Absolute value |
| `ACOS` | `implemented` | Inverse cosine |
| `ACOSH` | `implemented` | Inverse hyperbolic cosine |
| `ADD_MONTHS` | `implemented` | Adds months to `DATE` or `DATETIME` preserving end-of-month |
| `ARRAY_AVG` | `implemented` | Average of numeric or `INTERVAL` array elements |
| `ARRAY_CONCAT` | `implemented` | Concatenates arrays |
| `ARRAY_DISTINCT` | `implemented` | Deduplicates array elements preserving order |
| `ARRAY_FILTER` | `implemented` | Filters array via lambda predicate |
| `ARRAY_FIND` | `implemented` | Finds first/last matching element or lambda match |
| `ARRAY_FIRST` | `implemented` | First element or error on empty |
| `ARRAY_FIRST_N` | `implemented` | First `N` elements of an array |
| `ARRAY_INCLUDES` | `implemented` | Checks if array contains element or lambda match |
| `ARRAY_INCLUDES_ALL` | `implemented` | Checks if array contains all search elements |
| `ARRAY_INCLUDES_ANY` | `implemented` | Checks if array contains any search element |
| `ARRAY_IS_DISTINCT` | `implemented` | Checks if all array elements are distinct |
| `ARRAY_LAST` | `implemented` | Last element or error on empty |
| `ARRAY_LAST_N` | `implemented` | Last `N` elements of an array |
| `ARRAY_LENGTH` | `implemented` | Length of `ARRAY` |
| `ARRAY_OFFSET` | `implemented` | 0-based offset of first/last matching element or lambda match |
| `ARRAY_REVERSE` | `implemented` | Reverses elements |
| `ARRAY_SLICE` | `implemented` | Slices `[start, end]` inclusive |
| `ARRAY_TO_STRING` | `implemented` | Joins array elements |
| `ARRAY_TRANSFORM` | `implemented` | Maps array elements via lambda |
| `ASCII` | `implemented` | ASCII code of first byte |
| `ASIN` | `implemented` | Inverse sine |
| `ASINH` | `implemented` | Inverse hyperbolic sine |
| `ATAN` | `implemented` | Inverse tangent |
| `ATAN2` | `implemented` | Inverse tangent of a quotient, with quadrant |
| `ATANH` | `implemented` | Inverse hyperbolic tangent |
| `BIT_COUNT` | `implemented` | Number of set bits in `INT64` or `BYTES` |
| `BOOL` | `implemented` | Extracts `BOOL` from `JSON` |
| `BYTE_LENGTH` | `implemented` | UTF-8 byte count |
| `CBRT` | `implemented` | Cube root |
| `CEIL` | `implemented` | Ceiling |
| `CEILING` | `implemented` | Alias for `CEIL` |
| `CHAR_LENGTH` | `implemented` | Character count |
| `CHR` | `implemented` | Converts Unicode code point to `STRING` |
| `COALESCE` | `implemented` | First non-`NULL` argument |
| `CODE_POINTS_TO_BYTES` | `implemented` | Converts `ARRAY<INT64>` byte code points to `BYTES` |
| `CODE_POINTS_TO_STRING` | `implemented` | Converts `ARRAY<INT64>` Unicode code points to `STRING` |
| `CONCAT` | `implemented` | `STRING` or `BYTES` concatenation |
| `CONTAINS_SUBSTR` | `implemented` | Normalized, case-insensitive search in any value; `json_scope` |
| `COS` | `implemented` | Cosine |
| `COSH` | `implemented` | Hyperbolic cosine |
| `COT` | `implemented` | Cotangent (`1 / TAN(x)`) |
| `COTH` | `implemented` | Hyperbolic cotangent (`1 / TANH(x)`) |
| `CSC` | `implemented` | Cosecant (`1 / SIN(x)`) |
| `CSCH` | `implemented` | Hyperbolic cosecant (`1 / SINH(x)`) |
| `CURRENT_DATE` | `implemented` | Current date (optional timezone) |
| `CURRENT_DATETIME` | `implemented` | Current UTC datetime |
| `CURRENT_TIME` | `implemented` | Current UTC time |
| `CURRENT_TIMESTAMP` | `implemented` | Current UTC timestamp |
| `DATE` | `implemented` | `DATE` constructor |
| `DATETIME` | `implemented` | `DATETIME` constructor |
| `DATETIME_ADD` | `implemented` | Adds `INTERVAL` to `DATETIME` |
| `DATETIME_BUCKET` | `implemented` | Buckets `DATETIME` by `INTERVAL` width |
| `DATETIME_DIFF` | `implemented` | Difference between `DATETIME`s |
| `DATETIME_SUB` | `implemented` | Subtracts `INTERVAL` from `DATETIME` |
| `DATETIME_TRUNC` | `implemented` | Truncates `DATETIME` to part |
| `DATE_ADD` | `implemented` | Adds `INTERVAL` to `DATE` |
| `DATE_BUCKET` | `implemented` | Buckets `DATE` by `INTERVAL` width |
| `DATE_DIFF` | `implemented` | Difference between `DATE`s |
| `DATE_FROM_UNIX_DATE` | `implemented` | Epoch days to `DATE` |
| `DATE_SUB` | `implemented` | Subtracts `INTERVAL` from `DATE` |
| `DATE_TRUNC` | `implemented` | Truncates `DATE` to part |
| `DEGREES` | `implemented` | Converts radians to degrees |
| `DIV` | `implemented` | Integer division |
| `EDIT_DISTANCE` | `implemented` | Levenshtein distance; `max_distance` |
| `ENDS_WITH` | `implemented` | Suffix check |
| `ERROR` | `implemented` | Raises semantic error |
| `EXP` | `implemented` | Exponential `e^x` |
| `FARM_FINGERPRINT` | `implemented` | Exact `FarmHash` `Fingerprint64` |
| `FLOAT64` | `implemented` | Extracts `FLOAT64` from `JSON` |
| `FLOOR` | `implemented` | Floor |
| `FORMAT` | `implemented` | Printf-style formatting |
| `FORMAT_DATE` | `implemented` | Formats `DATE` |
| `FORMAT_DATETIME` | `implemented` | Formats `DATETIME` |
| `FORMAT_TIME` | `implemented` | Formats `TIME` |
| `FORMAT_TIMESTAMP` | `implemented` | Formats `TIMESTAMP`, with the flags `-`, `_`, `0`, `^`, `#` and widths |
| `FROM_BASE32` | `implemented` | Decodes base32 to `BYTES` |
| `FROM_BASE64` | `implemented` | Base64 decode to `BYTES` |
| `FROM_HEX` | `implemented` | Hex decode to `BYTES` |
| `GENERATE_ARRAY` | `implemented` | Integer sequence array |
| `GENERATE_DATE_ARRAY` | `implemented` | Date sequence array |
| `GENERATE_TIMESTAMP_ARRAY` | `implemented` | Timestamp sequence array |
| `GENERATE_UUID` | `implemented` | Random UUID v4 |
| `GREATEST` | `implemented` | Maximum of arguments |
| `IEEE_DIVIDE` | `implemented` | IEEE-754 division |
| `IF` | `implemented` | Conditional expression |
| `IFNULL` | `implemented` | Null fallback |
| `INITCAP` | `implemented` | Title case |
| `INSTR` | `implemented` | Substring search |
| `INT64` | `implemented` | Extracts `INT64` from `JSON` |
| `IS_INF` | `implemented` | Check for positive/negative infinity |
| `IS_NAN` | `implemented` | Check for NaN |
| `JSON_ARRAY` | `implemented` | Builds `JSON` array |
| `JSON_ARRAY_APPEND` | `implemented` | Appends values to JSON array at path |
| `JSON_ARRAY_INSERT` | `implemented` | Inserts values into JSON array at path |
| `JSON_EXTRACT` | `implemented` | Legacy JSON extract |
| `JSON_EXTRACT_ARRAY` | `implemented` | Legacy JSON array extract |
| `JSON_EXTRACT_SCALAR` | `implemented` | Legacy JSON scalar extract |
| `JSON_EXTRACT_STRING_ARRAY` | `implemented` | Legacy JSON string array extract |
| `JSON_FLATTEN` | `implemented` | Recursively flattens JSON arrays to `ARRAY<JSON>` |
| `JSON_KEYS` | `implemented` | Top-level keys of JSON object |
| `JSON_OBJECT` | `implemented` | Builds `JSON` object |
| `JSON_QUERY` | `implemented` | JSON fragment query |
| `JSON_QUERY_ARRAY` | `implemented` | JSON array fragment query |
| `JSON_REMOVE` | `implemented` | Removes JSONPath targets |
| `JSON_SET` | `implemented` | Sets JSONPath targets |
| `JSON_STRIP_NULLS` | `implemented` | Removes JSON nulls; `include_arrays`, `remove_empty` |
| `JSON_TYPE` | `implemented` | JSON value type name |
| `JSON_VALUE` | `implemented` | JSON scalar extraction |
| `JSON_VALUE_ARRAY` | `implemented` | JSON scalar array extraction |
| `JUSTIFY_DAYS` | `implemented` | Normalizes 30-day chunks into months |
| `JUSTIFY_HOURS` | `implemented` | Normalizes 24-hour chunks into days |
| `JUSTIFY_INTERVAL` | `implemented` | Normalizes hours, days, and months |
| `LAST_DAY` | `implemented` | Last day of date part (`MONTH`, `YEAR`, `QUARTER`, `WEEK`, `ISOWEEK`, `ISOYEAR`) |
| `LAX_BOOL` | `implemented` | JSON to `BOOL`, `NULL` when not convertible |
| `LAX_FLOAT64` | `implemented` | JSON to `FLOAT64`, `NULL` when not convertible |
| `LAX_INT64` | `implemented` | JSON to `INT64`, `NULL` when not convertible |
| `LAX_STRING` | `implemented` | JSON to `STRING`, `NULL` when not convertible |
| `LCASE` | `implemented` | Alias for `LOWER` |
| `LEAST` | `implemented` | Minimum of arguments |
| `LEFT` | `implemented` | Left prefix characters or bytes |
| `LENGTH` | `implemented` | Character or byte length |
| `LN` | `implemented` | Natural logarithm |
| `LOG` | `implemented` | Logarithm |
| `LOG10` | `implemented` | Base-10 logarithm |
| `LOWER` | `implemented` | Lowercase |
| `LPAD` | `implemented` | Left pad (`STRING` or `BYTES`) |
| `LTRIM` | `implemented` | Left trim (`STRING` or `BYTES`) |
| `MAKE_INTERVAL` | `implemented` | Constructs `INTERVAL` from date/time components |
| `MD5` | `implemented` | MD5 digest (`BYTES`) |
| `MOD` | `implemented` | Integer modulo |
| `MONTHS_BETWEEN` | `implemented` | Fractional months between two `DATE`/`DATETIME` values |
| `NET.HOST` | `implemented` | Extracts host from URL |
| `NET.IPV4_FROM_INT64` | `implemented` | `INT64` to IPv4 `BYTES` |
| `NET.IPV4_TO_INT64` | `implemented` | IPv4 `BYTES` to `INT64` |
| `NET.IP_FROM_STRING` | `implemented` | Parses IPv4/IPv6 string to `BYTES` |
| `NET.IP_TO_STRING` | `implemented` | Formats IP `BYTES` as string |
| `NET.PUBLIC_SUFFIX` | `implemented` | Extracts public suffix (ICANN rules of the Public Suffix List, e.g. `co.uk`) |
| `NET.REG_DOMAIN` | `implemented` | Extracts registrable domain (ICANN rules of the Public Suffix List) |
| `NET.SAFE_IP_FROM_STRING` | `implemented` | Null-safe IP string parser |
| `NEXT_DAY` | `implemented` | Next occurrence of named weekday after `DATE`/`DATETIME` |
| `NORMALIZE` | `implemented` | Unicode `NFC`, `NFD`, `NFKC`, `NFKD` |
| `NORMALIZE_AND_CASEFOLD` | `implemented` | Unicode normalization and case folding |
| `NULLIF` | `implemented` | Returns `NULL` if equal |
| `OCTET_LENGTH` | `implemented` | Byte length of `STRING` or `BYTES` |
| `PARSE_BIGNUMERIC` | `implemented` | Parses formatted string into `BIGNUMERIC` |
| `PARSE_DATE` | `implemented` | Parses `DATE` |
| `PARSE_DATETIME` | `implemented` | Parses `DATETIME` |
| `PARSE_JSON` | `implemented` | Parses JSON string |
| `PARSE_NUMERIC` | `implemented` | Parses formatted string into `NUMERIC` |
| `PARSE_TIME` | `implemented` | Parses `TIME` |
| `PARSE_TIMESTAMP` | `implemented` | Parses `TIMESTAMP` |
| `POW` | `implemented` | Power |
| `POWER` | `implemented` | Alias for `POW` |
| `RADIANS` | `implemented` | Converts degrees to radians |
| `RAND` | `implemented` | Uniform random `[0, 1)` |
| `RANGE` | `implemented` | Constructs `RANGE<T>` |
| `RANGE_BUCKET` | `implemented` | Histogram bucket index |
| `RANGE_CONTAINS` | `implemented` | Checks point or subrange containment |
| `RANGE_END` | `implemented` | Exclusive upper bound of `RANGE` |
| `RANGE_INTERSECT` | `implemented` | Intersection of overlapping `RANGE`s |
| `RANGE_IS_END_UNBOUNDED` | `implemented` | Returns `TRUE` if `RANGE` upper bound is `UNBOUNDED` |
| `RANGE_IS_START_UNBOUNDED` | `implemented` | Returns `TRUE` if `RANGE` lower bound is `UNBOUNDED` |
| `RANGE_OVERLAPS` | `implemented` | Overlap check for `RANGE`s |
| `RANGE_START` | `implemented` | Inclusive lower bound of `RANGE` |
| `REGEXP_CONTAINS` | `implemented` | Regex match test (`STRING` or `BYTES`) |
| `REGEXP_EXTRACT` | `implemented` | Regex group extract (`STRING` or `BYTES`) |
| `REGEXP_EXTRACT_ALL` | `implemented` | All regex matches (`STRING` or `BYTES`) |
| `REGEXP_INSTR` | `implemented` | Regex 1-based position (`STRING` or `BYTES`) |
| `REGEXP_MATCH` | `implemented` | Full-string regex match (`STRING` or `BYTES`) |
| `REGEXP_REPLACE` | `implemented` | Regex replacement (`STRING` or `BYTES`) |
| `REGEXP_SUBSTR` | `implemented` | Alias for `REGEXP_EXTRACT` |
| `REPEAT` | `implemented` | Repeats string |
| `REPLACE` | `implemented` | Substring replacement |
| `REVERSE` | `implemented` | Reverses string |
| `RIGHT` | `implemented` | Right suffix characters |
| `ROUND` | `implemented` | Rounds float |
| `RPAD` | `implemented` | Right pad |
| `RTRIM` | `implemented` | Right trim |
| `SAFE_ADD` | `implemented` | Overflow-safe addition |
| `SAFE_CONVERT_BYTES_TO_STRING` | `implemented` | Converts `BYTES` to `STRING` replacing invalid UTF-8 with `U+FFFD` |
| `SAFE_DIVIDE` | `implemented` | Divide-by-zero-safe division |
| `SAFE_MULTIPLY` | `implemented` | Overflow-safe multiplication |
| `SAFE_NEGATE` | `implemented` | Overflow-safe negation |
| `SAFE_SUBTRACT` | `implemented` | Overflow-safe subtraction |
| `SEARCH` | `implemented` | Tokenized search over `STRING`/`ARRAY`/`STRUCT`/`JSON` |
| `SEC` | `implemented` | Secant (`1 / COS(x)`) |
| `SECH` | `implemented` | Hyperbolic secant (`1 / COSH(x)`) |
| `SESSION_USER` | `implemented` | Current session principal email |
| `SHA1` | `implemented` | SHA-1 digest (`BYTES`) |
| `SHA256` | `implemented` | SHA-256 digest (`BYTES`) |
| `SHA512` | `implemented` | SHA-512 digest (`BYTES`) |
| `SIGN` | `implemented` | Sign (`-1`, `0`, `1`) |
| `SIN` | `implemented` | Sine |
| `SINH` | `implemented` | Hyperbolic sine |
| `SOUNDEX` | `implemented` | American Soundex code |
| `SPLIT` | `implemented` | Splits string into `ARRAY` |
| `SPLIT_SUBSTR` | `implemented` | Substring of delimited segments |
| `SQRT` | `implemented` | Square root |
| `STARTS_WITH` | `implemented` | Prefix check |
| `STRING` | `implemented` | Extracts `STRING` from `JSON` |
| `STRPOS` | `implemented` | 1-based substring position |
| `ST_ASTEXT` | `implemented` | Converts `GEOGRAPHY` to WKT |
| `ST_CONTAINS` | `implemented` | Geography containment check |
| `ST_DISTANCE` | `implemented` | Spherical distance in meters |
| `ST_GEOGFROMTEXT` | `implemented` | Parses WKT into `GEOGRAPHY` |
| `ST_GEOGPOINT` | `implemented` | Constructs `GEOGRAPHY` point |
| `ST_WITHIN` | `implemented` | Geography within check |
| `ST_X` | `implemented` | Longitude coordinate of a `GEOGRAPHY` point |
| `ST_Y` | `implemented` | Latitude coordinate of a `GEOGRAPHY` point |
| `SUBSTR` | `implemented` | Substring |
| `SUBSTRING` | `implemented` | Alias for `SUBSTR` |
| `TAN` | `implemented` | Tangent |
| `TANH` | `implemented` | Hyperbolic tangent |
| `TIME` | `implemented` | `TIME` constructor |
| `TIMESTAMP` | `implemented` | `TIMESTAMP` constructor |
| `TIMESTAMP_ADD` | `implemented` | Adds `INTERVAL` to `TIMESTAMP`; `DATE` and `DATETIME` arguments give a `DATETIME` |
| `TIMESTAMP_BUCKET` | `implemented` | Buckets `TIMESTAMP` by `INTERVAL` width |
| `TIMESTAMP_DIFF` | `implemented` | Difference between `TIMESTAMP`s |
| `TIMESTAMP_MICROS` | `implemented` | Microseconds since epoch |
| `TIMESTAMP_MILLIS` | `implemented` | Milliseconds since epoch |
| `TIMESTAMP_SECONDS` | `implemented` | Seconds since epoch |
| `TIMESTAMP_SUB` | `implemented` | Subtracts `INTERVAL` from `TIMESTAMP` |
| `TIMESTAMP_TRUNC` | `implemented` | Truncates `TIMESTAMP` to part |
| `TIME_ADD` | `implemented` | Adds `INTERVAL` to `TIME` |
| `TIME_DIFF` | `implemented` | Difference between `TIME`s |
| `TIME_SUB` | `implemented` | Subtracts `INTERVAL` from `TIME` |
| `TIME_TRUNC` | `implemented` | Truncates `TIME` to part |
| `TO_BASE32` | `implemented` | Encodes `BYTES` as base32 |
| `TO_BASE64` | `implemented` | Encodes `BYTES` as base64 |
| `TO_CODE_POINTS` | `implemented` | Converts `STRING`/`BYTES` to `ARRAY<INT64>` code points |
| `TO_HEX` | `implemented` | Encodes `BYTES` as hex |
| `TO_JSON` | `implemented` | Converts value to `JSON` |
| `TO_JSON_STRING` | `implemented` | Converts value to JSON string (preserves `STRUCT` field order) |
| `TRANSLATE` | `implemented` | Character translation |
| `TRIM` | `implemented` | Whitespace/char trim |
| `TRUNC` | `implemented` | Truncates float/numeric |
| `TYPEOF` | `implemented` | Type name of an expression |
| `UCASE` | `implemented` | Alias for `UPPER` |
| `UNICODE` | `implemented` | Unicode code point of first character |
| `UNIX_DATE` | `implemented` | Days since 1970-01-01 |
| `UNIX_MICROS` | `implemented` | Epoch microseconds |
| `UNIX_MILLIS` | `implemented` | Epoch milliseconds |
| `UNIX_SECONDS` | `implemented` | Epoch seconds |
| `UPPER` | `implemented` | Uppercase |

## Aggregate Functions

| Function | Status | Notes |
|---|---|---|
| `ANY_VALUE` | `implemented` | Supports `HAVING MAX` / `HAVING MIN` |
| `APPROX_COUNT_DISTINCT` | `implemented` | Estimate of BigQuery; exact for types without sketches, such as `BOOL` |
| `APPROX_QUANTILES` | `implemented` | Approximate quantile array (`NULL` on empty input) |
| `APPROX_TOP_COUNT` | `implemented` | Most frequent values with their count; ties: highest value first without `GROUP BY`, first seen with it |
| `APPROX_TOP_SUM` | `implemented` | Values with the largest sum of weights |
| `ARRAY_AGG` | `implemented` | Supports `DISTINCT`, `IGNORE NULLS`, `ORDER BY`, `LIMIT` |
| `ARRAY_CONCAT_AGG` | `implemented` | Concatenates arrays across group (`ORDER BY`, `LIMIT`) |
| `AVG` | `implemented` | Numeric and `INTERVAL` average |
| `BIT_AND` | `implemented` | Bitwise AND aggregate (`INT64` and `BYTES`) |
| `BIT_OR` | `implemented` | Bitwise OR aggregate (`INT64` and `BYTES`) |
| `BIT_XOR` | `implemented` | Bitwise XOR aggregate (`INT64` and `BYTES`) |
| `CORR` | `implemented` | Pearson correlation coefficient |
| `COUNT` | `implemented` | Supports `*` and `DISTINCT` |
| `COUNTIF` | `implemented` | Conditional count |
| `COVAR_POP` | `implemented` | Population covariance |
| `COVAR_SAMP` | `implemented` | Sample covariance |
| `HLL_COUNT.EXTRACT` | `implemented` | Scalar: estimate of one sketch |
| `HLL_COUNT.INIT` | `implemented` | Sketch with the bytes of BigQuery (`ZetaSketch`) |
| `HLL_COUNT.MERGE` | `implemented` | Estimate of merged sketches |
| `HLL_COUNT.MERGE_PARTIAL` | `implemented` | Merges sketches into one |
| `LOGICAL_AND` | `implemented` | Boolean AND aggregate |
| `LOGICAL_OR` | `implemented` | Boolean OR aggregate |
| `MAX` | `implemented` | Maximum non-`NULL` value |
| `MAX_BY` | `implemented` | Value at the maximum of another expression |
| `MIN` | `implemented` | Minimum non-`NULL` value |
| `MIN_BY` | `implemented` | Value at the minimum of another expression |
| `STDDEV` | `implemented` | Sample standard deviation |
| `STDDEV_POP` | `implemented` | Population standard deviation |
| `STDDEV_SAMP` | `implemented` | Sample standard deviation |
| `STRING_AGG` | `implemented` | Supports `DISTINCT` and `ORDER BY` |
| `SUM` | `implemented` | Numeric sum with supertype promotion; `INT64`/`FLOAT64` overflow of finite inputs errors on aggregate, streaming, `GROUP BY` and window paths, infinite inputs propagate |
| `VARIANCE` | `implemented` | Sample variance |
| `VAR_POP` | `implemented` | Population variance |
| `VAR_SAMP` | `implemented` | Sample variance |

## Window Functions

| Function | Status | Notes |
|---|---|---|
| `CUME_DIST` | `implemented` | Cumulative distribution |
| `DENSE_RANK` | `implemented` | Dense ranking without gaps |
| `FIRST_VALUE` | `implemented` | Supports `IGNORE/RESPECT NULLS` and frames |
| `LAG` | `implemented` | Supports offset, default, and `IGNORE NULLS` |
| `LAST_VALUE` | `implemented` | Supports `IGNORE/RESPECT NULLS` and frames |
| `LEAD` | `implemented` | Supports offset, default, and `IGNORE NULLS` |
| `NTH_VALUE` | `implemented` | Supports `IGNORE/RESPECT NULLS` and frames |
| `NTILE` | `implemented` | Bucket partitioning |
| `PERCENTILE_CONT` | `implemented` | Interpolated percentile over a partition |
| `PERCENTILE_DISC` | `implemented` | Discrete percentile over a partition |
| `PERCENT_RANK` | `implemented` | Relative peer rank |
| `RANK` | `implemented` | Ranking with gaps |
| `ROW_NUMBER` | `implemented` | Sequential 1-based row number |

## Table-Valued Functions (TVFs)

| Function | Status | Notes |
|---|---|---|
