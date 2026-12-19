# Log Analytics columnar processor (PoC)

`processor:log_analytics_columnar` turns OpenTelemetry **logs** into flat,
Zstd-compressed Parquet. Each accepted log becomes one row. The processor
combines rows from multiple input messages and forwards each finished Parquet
file as one output message. This is a **proof of concept** for Log Analytics:
it encodes logs but does not send HTTP requests.

## What goes into a row?

| Source | Parquet columns |
| --- | --- |
| Log event timestamp | `TimeGenerated`, in UTC microseconds |
| Log record fields | `Body`, `SeverityText`, and `SeverityNumber` when populated |
| Log, scope, and resource attributes | One column per key; for example, `service.name` becomes `service_name` |

If the same attribute key appears at several levels, the log value wins over
the scope value, which wins over the resource value. Attributes cannot
overwrite the built-in log fields.

The processor learns columns as it sees values. A missing value is null.
Strings, integers, doubles, and booleans are supported; nested and byte values
are not. If a column already holds integers and a later log supplies a string
for it, the processor skips that row rather than changing the column type.

Column-name validation is basic. Dots become underscores; if two distinct
keys such as `service.name` and `service_name` would become the same column,
the processor rejects the input rather than silently merging the values.
Full Log Analytics name validation is not implemented.

### String statistics

The PoC writes string values in full but omits their optional Parquet
statistics, including min/max and null count. This avoids publishing
truncated bounds for long log bodies. It also means readers cannot skip a
row group based on those string bounds. Timestamp, numeric, and boolean
columns keep their statistics.

**Open question:** Would exact min/max help readers filter on columns such
as `service_name`?

## When does it finish a file?

An **input message** is what the generator sends. A **row group** is what
Parquet compresses at a time. An **output file** can contain several row
groups. The PoC uses two simple rules in the [demo configuration][demo]:

1. **Size:** Compress a row group after 2,048 rows or about 1 MiB of projected
   rows in memory, whichever comes first. Before keeping that group, measure
   the **finished** file size with it, including page indexes and footer.
   If it would take a nonempty file over **768 KiB**
   (`target_file_bytes: 786432`), emit the previous file and put the group
   in the next one. An exact fit is emitted as is. Both are size flushes
   (`flush_reason=encoded_bytes`); no rows are discarded to hit the target.
2. **Time:** Finish a nonempty file **30 seconds after its first row**
   (`max_batch_age: 30s`), even if it has not reached the size target. New
   input does not restart the timer. `flush_reason=deadline` identifies a
   time-triggered file.

The size check reserializes the metadata, not the previously accepted groups.
A new column, resource pressure, or shutdown can also close a file early.

### Why more than one row group?

The PoC uses multiple row groups per file to simplify batching. The writer
can compress one group, release its uncompressed rows, and decide whether
it fits in the current file without guessing how well later rows will compress.

**Open question:** What would change with one row group per file? Compare
peak memory, encoding time, and the number and size of output files on the
same workload before choosing between the two layouts.

### What if one group is too large?

- **Over 768 KiB on its own, but at most 1 MiB:** emit the group as its own
  file. The target is a preference; 1 MiB is the hard limit.
- **Over 1 MiB on its own:** split the group at a row boundary and re-encode
  each half. Repeat until each file fits (`flush_reason=hard_limit`). No
  file larger than 1 MiB is saved or forwarded.
- **One log still exceeds 1 MiB:** report a permanent failure for its input;
  that log cannot fit without changing its contents. Other inputs do not
  fail just because they shared its group.

An input that spans files is acknowledged only after downstream acknowledges
all of its files.

## What goes downstream?

Each output carries the Parquet bytes and a new `payload-trace-id` in its
pipeline metadata. The ID identifies the **whole output payload**, not a
source log's trace. A downstream HTTP exporter could copy this value into a
`payload-trace-id` request header. The processor itself does not send it over
HTTP.

Local capture is **only a PoC inspection aid**. With `capture_dir` set, the
processor saves a copy of the exact outgoing bytes as
`<payload-trace-id>.parquet` and prints the path and ID to the console before
forwarding the payload. Omit `capture_dir` for the intended production path:
forward to the next component without writing a local copy.

## Run the demo locally

The [demo YAML][demo] connects `receiver:traffic_generator` to this processor
and then to `exporter:noop`, which acknowledges the output without uploading
it. The generator sends **125,000 synthetic logs in 125 `OtapPdata` messages
of 1,000 logs each**, with no rate limit. About 100,000 of these logs fill
one file to the size target, leaving a much smaller file for the timer.
No endpoint or credentials are needed.

1. From the repository root, start the dataflow engine:

   ```sh
   cd rust/otap-dataflow
   cargo run --features log-analytics-columnar -- --config configs/trafficgen-log-analytics-columnar.yaml
   ```

2. Watch for `log_analytics_columnar.capture.saved`. Each event gives the
   absolute `file.path` under `target/columnar-demo/`, the `payload-trace-id`,
   `rows`, `file_bytes`, `input_batches`, and `flush_reason`. Look for
   `encoded_bytes` while logs arrive and `deadline` for any remaining rows.
   Leave the app running for the final file's 30-second deadline. The
   generator stops at 125,000 logs; the engine stays up until you press
   **Ctrl+C**.
3. Open a `file.path` from **this run** in a Parquet viewer, such as VS Code
   with the Parquet Viewer extension. Look for `TimeGenerated`, `Body`,
   `SeverityText`, `SeverityNumber`, and `service_name` in the same row.

### What should you see?

One demo run printed these two capture events (selected console fields):

| Time (UTC) | `flush_reason` | `input_batches` | `rows` | `file_bytes` |
| --- | --- | ---: | ---: | ---: |
| 06:59:25.059 | `encoded_bytes` | 109 | 108,836 | 782,303 |
| 06:59:54.934 | `deadline` | 17 | 16,164 | 119,994 |

The first file closed **4,129 bytes below** the 768 KiB target because the
next group would not fit. That group went into the second file. With only
about **117 KiB** accumulated, the second file closed on its 30-second
deadline. Exact sizes and row counts can vary.

The first file ended partway through input message 109, so both files counted
that message: **109 + 17 - 1 = 125 distinct inputs**. The rows themselves
were not counted twice: **108,836 + 16,164 = 125,000 logs**.

[demo]: ../../../../../configs/trafficgen-log-analytics-columnar.yaml
