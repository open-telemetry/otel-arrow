---
title: Smaller compressed logs, same OTLP fields
date: 2026-12-07
description: What happened when the OTAP-to-OTLP log encoder put two timestamps next to each other.
---

A compressor sees a stream of bytes, not a log record. Two encoders can
produce the same OTLP fields and values, yet give a compressor different
patterns to work with.

## What changed

The Rust OTAP-to-OTLP encoder used to write the event timestamp near the
start of a log record and the observed timestamp near the end. An
[encoder change] moved the two timestamps together and wrote attribute
values before their keys, following the order used by the Go encoder.
The field numbers and values did not change.

## What the comparison measured

The author compared the compressed sizes in memory before and after the
change. Negative percentages mean fewer bytes than the forward-order baseline.

| Compressor | Forward-order baseline | Change with reordered fields |
| --- | ---: | ---: |
| Zstandard, level 3 | 191,809 bytes | -20.5% |
| gzip, level 6 | 228,959 bytes | -10.4% |

These are results for the logs in that comparison, not a prediction for every
workload or a measurement of end-to-end throughput. The
[benchmark results and discussion][encoder change] report that putting the
timestamps together accounted for most of the difference. Reordering every
field saved a little more space on that input but made encoding slower.

For a different log source, hold the records, batch boundaries, and compression
level constant. Compare both compressed size and encoding time before deciding
which order to use.

[encoder change]: https://github.com/open-telemetry/otel-arrow/pull/4730
