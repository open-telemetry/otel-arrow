// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Measures trace ID selection masks, excluding input setup and row filtering.

use std::{hint::black_box, sync::Arc};

use arrow::array::{Array, ArrayRef, DictionaryArray, UInt8Array, UInt16Array, UInt32Array};
use arrow::datatypes::{UInt8Type, UInt16Type};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_dfe_pdata::otap::filter::{
    IdBitmap, build_dict_u32_selection_vec, build_uint32_id_filter,
};
use roaring::RoaringBitmap;

criterion_group!(benches, filter_uint32_ids);
criterion_main!(benches);

fn filter_uint32_ids(c: &mut Criterion) {
    const ROWS: u32 = 2_048;
    let column: ArrayRef = Arc::new(UInt32Array::from_iter_values(0..ROWS));
    let mut native = c.benchmark_group("filter_uint32_ids");
    let _ = native.throughput(Throughput::Elements(u64::from(ROWS)));
    for count in [0, 1, 4, 8, 20, 21, 31, 32, 33, 102, 103] {
        let ids: RoaringBitmap = (0..count).map(|i| i * 13).collect();
        let _ = native.bench_function(format!("{count}_ids"), |b| {
            b.iter(|| {
                build_uint32_id_filter(black_box(&column), black_box(&ids))
                    .expect("native UInt32 IDs are supported")
            });
        });
    }
    native.finish();

    let narrow: ArrayRef = Arc::new(DictionaryArray::<UInt8Type>::new(
        UInt8Array::from_iter_values((0..8_192).map(|row| (row / 4 % 128) as u8)),
        Arc::new(UInt32Array::from_iter_values(0..128)),
    ));
    let wide: ArrayRef = Arc::new(DictionaryArray::<UInt16Type>::new(
        UInt16Array::from_iter_values((0..8_192).map(|row| (row / 4) as u16)),
        Arc::new(UInt32Array::from_iter_values(0..ROWS)),
    ));
    let mut bitmap = IdBitmap::new();
    for id in (0..102).map(|i| i * 13) {
        bitmap.insert(id);
    }
    let mut dict = c.benchmark_group("filter_uint32_dictionary_children");
    for (name, column) in [("u8_keys", narrow), ("u16_keys", wide)] {
        let _ = dict.throughput(Throughput::Elements(column.len() as u64));
        let _ = dict.bench_function(name, |b| {
            b.iter(|| {
                build_dict_u32_selection_vec(black_box(&column), black_box(&bitmap))
                    .expect("UInt8 and UInt16 dictionary keys are supported")
            });
        });
    }
    dict.finish();
}
