// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Microbenchmark for traversing nested CBOR text strings through `OtapAnyValueView`.
//!
//! Run with `cargo bench -p otel-arrow-dfe-pdata --bench cbor_views`.
//! Wraps a 64 KiB non-ASCII UTF-8 string inside `depth` nested single-element CBOR arrays
//! (depths 1 and 64), walks to the leaf via `AnyValueView::as_array`, and checks UTF-8 once
//! at the leaf so repeated UTF-8 revalidation across enclosing arrays shows up immediately.

use std::hint::black_box;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_dfe_pdata::views::otap::common::OtapAnyValueView;
use otel_arrow_dfe_pdata_views::views::common::{AnyValueView, ValueType};

const PAYLOAD_BYTES: usize = 64 * 1024;

fn build_nested_text(depth: usize) -> Vec<u8> {
    let payload = b"\xc3\xa9".repeat(PAYLOAD_BYTES / 2);
    let payload_len = u32::try_from(payload.len()).expect("payload length fits in u32");
    let mut buf = Vec::with_capacity(depth + 5 + payload.len());
    buf.resize(depth, 0x81);
    buf.push(0x7a);
    buf.extend_from_slice(&payload_len.to_be_bytes());
    buf.extend_from_slice(&payload);
    buf
}

fn traverse_nested_text(buf: &[u8]) -> usize {
    let mut current = OtapAnyValueView::Serialized(buf);
    loop {
        match current.value_type() {
            ValueType::Array => {
                current = current
                    .as_array()
                    .expect("array view")
                    .next()
                    .expect("nested element");
            }
            ValueType::String => {
                let bytes = current.as_string().expect("string view");
                return std::str::from_utf8(bytes).expect("valid UTF-8").len();
            }
            other => panic!("unexpected value type: {other:?}"),
        }
    }
}

fn bench_nested_cbor_text(c: &mut Criterion) {
    let mut group = c.benchmark_group("cbor_views/nested_utf8_64kib");
    let _ = group
        .sample_size(100)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3))
        .throughput(Throughput::Bytes(PAYLOAD_BYTES as u64));

    for depth in [1usize, 64] {
        let input = build_nested_text(depth);
        assert_eq!(traverse_nested_text(&input), PAYLOAD_BYTES);
        let _ = group.bench_with_input(BenchmarkId::new("depth", depth), &input, |b, input| {
            b.iter(|| black_box(traverse_nested_text(black_box(input))));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_nested_cbor_text);
criterion_main!(benches);
