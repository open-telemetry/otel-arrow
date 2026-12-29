// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Measures parent-ID filter construction, excluding input setup and row filtering.

use std::hint::black_box;
use std::sync::Arc;

use arrow::array::{ArrayRef, DictionaryArray, UInt16Array, UInt32Array};
use arrow::datatypes::UInt16Type;
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_dfe_pdata::otap::filter::build_uint32_id_filter;
use roaring::RoaringBitmap;

criterion_group!(benches, filter_uint32_ids);
criterion_main!(benches);

fn filter_uint32_ids(c: &mut Criterion) {
    const ROWS: u16 = 8_000;
    let keys = UInt16Array::from_iter_values(0..ROWS);
    let values = Arc::new(UInt32Array::from_iter_values(
        (0..u32::from(ROWS)).map(|id| id * 3),
    ));
    let column: ArrayRef = Arc::new(DictionaryArray::<UInt16Type>::new(keys, values));
    let mut group = c.benchmark_group("filter_uint32_ids");
    let _ = group.throughput(Throughput::Elements(u64::from(ROWS)));

    for (name, ids) in [
        ("below_cutoff", (0..399).map(|id| id * 3).collect()),
        ("above_cutoff", (0..401).map(|id| id * 3).collect()),
        ("empty", RoaringBitmap::new()),
        ("single_id", RoaringBitmap::from_iter([12_000])),
        ("disjoint_nonempty", (0..399).map(|id| id * 6 + 1).collect()),
    ] {
        let _ = group.bench_function(name, |b| {
            b.iter(|| {
                build_uint32_id_filter(black_box(&column), black_box(&ids))
                    .expect("UInt32 dictionary parent IDs are supported")
            });
        });
    }
    group.finish();
}
