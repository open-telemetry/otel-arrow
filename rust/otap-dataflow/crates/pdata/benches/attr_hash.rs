// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Microbenchmarks for `otap::attr_hash`: order-independent 128-bit attribute
//! multiset hashing (`AttrHasher`) and columnar metric stream identity hashing
//! (`MetricIdentityHasher`, `mix_metric_identity`, `mix_series_hash`).
//!
//! Run with:
//! `cargo bench -p otel-arrow-dfe-pdata --bench attr_hash`

use std::hint::black_box;
use std::sync::Arc;
use std::time::Duration;

use arrow::array::{
    ArrayRef, BinaryArray, BooleanArray, DictionaryArray, Float64Array, Int32Array, Int64Array,
    RecordBatch, StringArray, StructArray, UInt8Array, UInt16Array, UInt32Array,
};
use arrow::datatypes::{DataType, Field, Fields, Schema, UInt8Type, UInt16Type, UInt32Type};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::otap::attr_hash::{
    AttrHasher, MetricIdentityHasher, MetricIdentityHashes, mix_metric_identity, mix_series_hash,
};
use otel_arrow_dfe_pdata::otap::{Metrics, OtapBatchStore};
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::otlp::metrics::MetricType;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::consts;

const ATTRS_PER_PARENT: usize = 8;
const PARENT_COUNTS: &[usize] = &[64, 1024];
const NUM_METRICS: usize = 16;
const NUM_RESOURCES: usize = 4;
const NUM_SCOPES: usize = 4;

fn make_batch(columns: Vec<(&str, ArrayRef)>) -> RecordBatch {
    let fields: Vec<Field> = columns
        .iter()
        .map(|(name, arr)| Field::new(*name, arr.data_type().clone(), true))
        .collect();
    let arrays: Vec<ArrayRef> = columns.into_iter().map(|(_, a)| a).collect();
    RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).expect("valid benchmark batch")
}

fn dict_u8_str(keys: Vec<u8>, values: Vec<String>) -> ArrayRef {
    Arc::new(
        DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(keys),
            Arc::new(StringArray::from(values)),
        )
        .expect("u8 str dict"),
    )
}

fn dict_u16_str(keys: Vec<Option<u16>>, values: Vec<String>) -> ArrayRef {
    Arc::new(
        DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(keys),
            Arc::new(StringArray::from(values)),
        )
        .expect("u16 str dict"),
    )
}

fn dict_u16_i64(keys: Vec<Option<u16>>, values: Vec<i64>) -> ArrayRef {
    Arc::new(
        DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(keys),
            Arc::new(Int64Array::from(values)),
        )
        .expect("u16 i64 dict"),
    )
}

fn dict_u16_bin(keys: Vec<Option<u16>>, values: Vec<Vec<u8>>) -> ArrayRef {
    let refs: Vec<&[u8]> = values.iter().map(Vec::as_slice).collect();
    Arc::new(
        DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(keys),
            Arc::new(BinaryArray::from(refs)),
        )
        .expect("u16 bin dict"),
    )
}

fn build_string_attr_batches(num_parents: usize) -> (RecordBatch, RecordBatch) {
    let total_rows = num_parents * ATTRS_PER_PARENT;
    let key_dict: Vec<String> = (0..16).map(|i| format!("attr.key.{i:02}")).collect();
    let val_dict: Vec<String> = (0..32)
        .map(|i| format!("service-region-us-east-val-{i:02}"))
        .collect();

    let mut parent_ids = Vec::with_capacity(total_rows);
    let mut dict_keys = Vec::with_capacity(total_rows);
    let mut plain_keys = Vec::with_capacity(total_rows);
    let mut dict_vals = Vec::with_capacity(total_rows);
    let mut plain_vals = Vec::with_capacity(total_rows);

    for p in 0..num_parents {
        for a in 0..ATTRS_PER_PARENT {
            let k = (p + a) % key_dict.len();
            let v = (p * 7 + a * 3) % val_dict.len();
            parent_ids.push(p as u16);
            dict_keys.push(k as u8);
            plain_keys.push(key_dict[k].as_str());
            dict_vals.push(Some(v as u16));
            plain_vals.push(val_dict[v].as_str());
        }
    }

    let pid_arr: ArrayRef = Arc::new(UInt16Array::from(parent_ids));
    let type_arr: ArrayRef = Arc::new(UInt8Array::from(vec![
        AttributeValueType::Str as u8;
        total_rows
    ]));

    let plain_rb = make_batch(vec![
        (consts::PARENT_ID, Arc::clone(&pid_arr)),
        (
            consts::ATTRIBUTE_KEY,
            Arc::new(StringArray::from(plain_keys)),
        ),
        (consts::ATTRIBUTE_TYPE, Arc::clone(&type_arr)),
        (
            consts::ATTRIBUTE_STR,
            Arc::new(StringArray::from(plain_vals)),
        ),
    ]);
    let dict_rb = make_batch(vec![
        (consts::PARENT_ID, pid_arr),
        (consts::ATTRIBUTE_KEY, dict_u8_str(dict_keys, key_dict)),
        (consts::ATTRIBUTE_TYPE, type_arr),
        (consts::ATTRIBUTE_STR, dict_u16_str(dict_vals, val_dict)),
    ]);
    (dict_rb, plain_rb)
}

fn build_mixed_scalar_attr_batch(num_parents: usize) -> RecordBatch {
    let total_rows = num_parents * ATTRS_PER_PARENT;
    let key_dict: Vec<String> = (0..16).map(|i| format!("mixed.key.{i:02}")).collect();
    let str_dict: Vec<String> = (0..32).map(|i| format!("str-val-{i:02}")).collect();
    let int_dict: Vec<i64> = (0..32).map(|i| 1_000 + i * 17).collect();
    let bin_dict: Vec<Vec<u8>> = (0..16)
        .map(|i| format!("binary-payload-chunk-{i:02}-0123456789abcdef").into_bytes())
        .collect();

    let mut parent_ids = Vec::with_capacity(total_rows);
    let mut keys = Vec::with_capacity(total_rows);
    let mut types = Vec::with_capacity(total_rows);
    let mut str_keys = Vec::with_capacity(total_rows);
    let mut int_keys = Vec::with_capacity(total_rows);
    let mut doubles = Vec::with_capacity(total_rows);
    let mut bools = Vec::with_capacity(total_rows);
    let mut bytes_keys = Vec::with_capacity(total_rows);

    for p in 0..num_parents {
        for a in 0..ATTRS_PER_PARENT {
            parent_ids.push(p as u16);
            keys.push(((p + a) % key_dict.len()) as u8);
            let idx = p * ATTRS_PER_PARENT + a;
            match a % 5 {
                0 => {
                    types.push(AttributeValueType::Str as u8);
                    str_keys.push(Some((idx % str_dict.len()) as u16));
                    int_keys.push(None);
                    doubles.push(None);
                    bools.push(None);
                    bytes_keys.push(None);
                }
                1 => {
                    types.push(AttributeValueType::Int as u8);
                    str_keys.push(None);
                    int_keys.push(Some((idx % int_dict.len()) as u16));
                    doubles.push(None);
                    bools.push(None);
                    bytes_keys.push(None);
                }
                2 => {
                    types.push(AttributeValueType::Double as u8);
                    str_keys.push(None);
                    int_keys.push(None);
                    doubles.push(Some((idx % 64) as f64 * 0.25));
                    bools.push(None);
                    bytes_keys.push(None);
                }
                3 => {
                    types.push(AttributeValueType::Bool as u8);
                    str_keys.push(None);
                    int_keys.push(None);
                    doubles.push(None);
                    bools.push(Some(idx.is_multiple_of(2)));
                    bytes_keys.push(None);
                }
                _ => {
                    types.push(AttributeValueType::Bytes as u8);
                    str_keys.push(None);
                    int_keys.push(None);
                    doubles.push(None);
                    bools.push(None);
                    bytes_keys.push(Some((idx % bin_dict.len()) as u16));
                }
            }
        }
    }

    make_batch(vec![
        (consts::PARENT_ID, Arc::new(UInt16Array::from(parent_ids))),
        (consts::ATTRIBUTE_KEY, dict_u8_str(keys, key_dict)),
        (consts::ATTRIBUTE_TYPE, Arc::new(UInt8Array::from(types))),
        (consts::ATTRIBUTE_STR, dict_u16_str(str_keys, str_dict)),
        (consts::ATTRIBUTE_INT, dict_u16_i64(int_keys, int_dict)),
        (
            consts::ATTRIBUTE_DOUBLE,
            Arc::new(Float64Array::from(doubles)),
        ),
        (consts::ATTRIBUTE_BOOL, Arc::new(BooleanArray::from(bools))),
        (consts::ATTRIBUTE_BYTES, dict_u16_bin(bytes_keys, bin_dict)),
    ])
}

/// Build a ~120-byte nested CBOR map `{"k0": "v0-...", ..., "nested": [i, i+1, i+2]}`
/// with 6 entries so CBOR traversal cost is clearly visible.
fn make_cbor_map_payload(seed: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(140);
    // Definite-length map of 6 entries.
    out.push(0xa6);
    for entry in 0..5u8 {
        let key = format!("field_{entry}");
        let val = format!("value-{seed:02}-{entry}-abcdef0123");
        // Text string key and value (major 3, short length <= 23).
        assert!(key.len() <= 23 && val.len() <= 23);
        out.push(0x60 | (key.len() as u8));
        out.extend_from_slice(key.as_bytes());
        out.push(0x60 | (val.len() as u8));
        out.extend_from_slice(val.as_bytes());
    }
    // Nested 3-element array entry: "arr": [seed, seed+1, seed+2].
    out.push(0x63);
    out.extend_from_slice(b"arr");
    out.push(0x83);
    for offset in 0..3u8 {
        out.push(0x18);
        out.push(seed.wrapping_add(offset));
    }
    out
}

fn build_cbor_attr_batches(num_parents: usize) -> (RecordBatch, RecordBatch) {
    let total_rows = num_parents * ATTRS_PER_PARENT;
    let key_dict: Vec<String> = (0..ATTRS_PER_PARENT)
        .map(|i| format!("cbor.attr.{i}"))
        .collect();
    let cbor_dict: Vec<Vec<u8>> = (0..8u8).map(make_cbor_map_payload).collect();

    let mut parent_ids = Vec::with_capacity(total_rows);
    let mut dict_keys = Vec::with_capacity(total_rows);
    let mut cbor_keys = Vec::with_capacity(total_rows);
    let mut plain_sers: Vec<&[u8]> = Vec::with_capacity(total_rows);

    for p in 0..num_parents {
        for a in 0..ATTRS_PER_PARENT {
            let cbor_idx = (p + a) % cbor_dict.len();
            parent_ids.push(p as u16);
            dict_keys.push(a as u8);
            cbor_keys.push(Some(cbor_idx as u16));
            plain_sers.push(cbor_dict[cbor_idx].as_slice());
        }
    }

    let pid_arr: ArrayRef = Arc::new(UInt16Array::from(parent_ids));
    let key_arr = dict_u8_str(dict_keys, key_dict);
    let type_arr: ArrayRef = Arc::new(UInt8Array::from(vec![
        AttributeValueType::Map as u8;
        total_rows
    ]));

    let plain_rb = make_batch(vec![
        (consts::PARENT_ID, Arc::clone(&pid_arr)),
        (consts::ATTRIBUTE_KEY, Arc::clone(&key_arr)),
        (consts::ATTRIBUTE_TYPE, Arc::clone(&type_arr)),
        (
            consts::ATTRIBUTE_SER,
            Arc::new(BinaryArray::from(plain_sers)),
        ),
    ]);
    let dict_rb = make_batch(vec![
        (consts::PARENT_ID, pid_arr),
        (consts::ATTRIBUTE_KEY, key_arr),
        (consts::ATTRIBUTE_TYPE, type_arr),
        (consts::ATTRIBUTE_SER, dict_u16_bin(cbor_keys, cbor_dict)),
    ]);
    (dict_rb, plain_rb)
}

fn build_metrics_records(num_dps: usize) -> (OtapArrowRecords, Vec<u16>, Vec<u32>, BooleanArray) {
    let mut metrics = Metrics::new();

    // Resource attributes (4 resources x 8 attributes).
    let (res_attrs, _) = build_string_attr_batches(NUM_RESOURCES);
    metrics
        .set(ArrowPayloadType::ResourceAttrs, res_attrs)
        .expect("valid resource attrs");

    // Scope attributes (4 scopes x 8 attributes).
    let (scope_attrs, _) = build_string_attr_batches(NUM_SCOPES);
    metrics
        .set(ArrowPayloadType::ScopeAttrs, scope_attrs)
        .expect("valid scope attrs");

    // UnivariateMetrics (16 metrics across 4 resources and 4 scopes).
    let metric_ids: Vec<u16> = (0..NUM_METRICS as u16).collect();
    let metric_types: Vec<u8> = (0..NUM_METRICS)
        .map(|i| {
            if i.is_multiple_of(2) {
                MetricType::Sum as u8
            } else {
                MetricType::Gauge as u8
            }
        })
        .collect();
    let metric_names: Vec<String> = (0..NUM_METRICS)
        .map(|i| format!("http.metric.{i}"))
        .collect();
    let metric_name_keys: Vec<u8> = (0..NUM_METRICS as u8).collect();
    let unit_vals = vec!["1".to_string(), "ms".to_string(), "By".to_string()];
    let unit_keys: Vec<u8> = (0..NUM_METRICS)
        .map(|i| (i % unit_vals.len()) as u8)
        .collect();
    let temporality_arr: ArrayRef = Arc::new(
        DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(vec![0u8; NUM_METRICS]),
            Arc::new(Int32Array::from(vec![2i32])),
        )
        .expect("temporality dict"),
    );
    let is_monotonic: ArrayRef = Arc::new(BooleanArray::from(
        (0..NUM_METRICS)
            .map(|i| i.is_multiple_of(2))
            .collect::<Vec<_>>(),
    ));

    let res_id_col: ArrayRef = Arc::new(UInt16Array::from(
        (0..NUM_METRICS)
            .map(|i| (i % NUM_RESOURCES) as u16)
            .collect::<Vec<_>>(),
    ));
    let resource_struct: ArrayRef = Arc::new(
        StructArray::try_new(
            Fields::from(vec![Field::new(consts::ID, DataType::UInt16, true)]),
            vec![res_id_col],
            None,
        )
        .expect("resource struct"),
    );

    let scope_id_col: ArrayRef = Arc::new(UInt16Array::from(
        (0..NUM_METRICS)
            .map(|i| (i % NUM_SCOPES) as u16)
            .collect::<Vec<_>>(),
    ));
    let scope_names = dict_u8_str(
        (0..NUM_METRICS).map(|i| (i % NUM_SCOPES) as u8).collect(),
        (0..NUM_SCOPES).map(|i| format!("otel.scope.{i}")).collect(),
    );
    let scope_versions = dict_u8_str(vec![0u8; NUM_METRICS], vec!["1.0.0".to_string()]);
    let scope_struct: ArrayRef = Arc::new(
        StructArray::try_new(
            Fields::from(vec![
                Field::new(consts::ID, DataType::UInt16, true),
                Field::new(consts::NAME, scope_names.data_type().clone(), true),
                Field::new(consts::VERSION, scope_versions.data_type().clone(), true),
            ]),
            vec![scope_id_col, scope_names, scope_versions],
            None,
        )
        .expect("scope struct"),
    );

    let metrics_rb = make_batch(vec![
        (consts::ID, Arc::new(UInt16Array::from(metric_ids))),
        (
            consts::METRIC_TYPE,
            Arc::new(UInt8Array::from(metric_types)),
        ),
        (consts::NAME, dict_u8_str(metric_name_keys, metric_names)),
        (consts::UNIT, dict_u8_str(unit_keys, unit_vals)),
        (consts::AGGREGATION_TEMPORALITY, temporality_arr),
        (consts::IS_MONOTONIC, is_monotonic),
        (consts::RESOURCE, resource_struct),
        (consts::SCOPE, scope_struct),
    ]);
    metrics
        .set(ArrowPayloadType::UnivariateMetrics, metrics_rb)
        .expect("valid metrics batch");

    // NumberDataPoints and NumberDpAttrs (num_dps x 8 dictionary-encoded string attributes).
    let dp_parent_ids: Vec<u16> = (0..num_dps).map(|i| (i % NUM_METRICS) as u16).collect();
    let dp_ids: Vec<u32> = (0..num_dps as u32).collect();
    let dp_rb = make_batch(vec![
        (
            consts::PARENT_ID,
            Arc::new(UInt16Array::from(dp_parent_ids.clone())),
        ),
        (consts::ID, Arc::new(UInt32Array::from(dp_ids.clone()))),
    ]);
    metrics
        .set(ArrowPayloadType::NumberDataPoints, dp_rb)
        .expect("valid number dps");

    let total_dp_attr_rows = num_dps * ATTRS_PER_PARENT;
    let key_dict: Vec<String> = (0..16).map(|i| format!("dp.label.{i:02}")).collect();
    let val_dict: Vec<String> = (0..64).map(|i| format!("pod-instance-{i:03}")).collect();
    let mut attr_pids = Vec::with_capacity(total_dp_attr_rows);
    let mut attr_keys = Vec::with_capacity(total_dp_attr_rows);
    let mut attr_vals = Vec::with_capacity(total_dp_attr_rows);
    for dp in 0..num_dps {
        for a in 0..ATTRS_PER_PARENT {
            attr_pids.push(dp as u32);
            attr_keys.push(((dp + a) % key_dict.len()) as u8);
            attr_vals.push(Some(((dp * 5 + a * 11) % val_dict.len()) as u16));
        }
    }
    let dp_attrs_rb = make_batch(vec![
        (consts::PARENT_ID, Arc::new(UInt32Array::from(attr_pids))),
        (consts::ATTRIBUTE_KEY, dict_u8_str(attr_keys, key_dict)),
        (
            consts::ATTRIBUTE_TYPE,
            Arc::new(UInt8Array::from(vec![
                AttributeValueType::Str as u8;
                total_dp_attr_rows
            ])),
        ),
        (consts::ATTRIBUTE_STR, dict_u16_str(attr_vals, val_dict)),
    ]);
    metrics
        .set(ArrowPayloadType::NumberDpAttrs, dp_attrs_rb)
        .expect("valid number dp attrs");

    let mask = BooleanArray::from(
        (0..NUM_METRICS)
            .map(|i| i.is_multiple_of(4))
            .collect::<Vec<_>>(),
    );
    (metrics.into(), dp_parent_ids, dp_ids, mask)
}

fn bench_populate_attrs(c: &mut Criterion) {
    let mut group = c.benchmark_group("attr_hash/populate_attrs");
    let _ = group
        .sample_size(100)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));

    for &num_parents in PARENT_COUNTS {
        let total_rows = (num_parents * ATTRS_PER_PARENT) as u64;
        let _ = group.throughput(Throughput::Elements(total_rows));

        let (dict_str_rb, plain_str_rb) = build_string_attr_batches(num_parents);
        let mixed_rb = build_mixed_scalar_attr_batch(num_parents);
        let (cbor_dict_rb, cbor_plain_rb) = build_cbor_attr_batches(num_parents);

        // Verify encoding equivalence once outside Criterion timing.
        let mut check_a = AttrHasher::default();
        let mut check_b = AttrHasher::default();
        check_a
            .populate::<UInt16Type>(Some(&dict_str_rb))
            .expect("dict str");
        check_b
            .populate::<UInt16Type>(Some(&plain_str_rb))
            .expect("plain str");
        for p in 0..num_parents as u32 {
            assert_eq!(check_a.get(p), check_b.get(p));
        }
        check_a
            .populate::<UInt16Type>(Some(&cbor_dict_rb))
            .expect("dict cbor");
        check_b
            .populate::<UInt16Type>(Some(&cbor_plain_rb))
            .expect("plain cbor");
        for p in 0..num_parents as u32 {
            assert_eq!(check_a.get(p), check_b.get(p));
        }

        let cases = [
            ("dict_strings", &dict_str_rb),
            ("plain_strings", &plain_str_rb),
            ("mixed_scalars", &mixed_rb),
            ("cbor_dict_shared", &cbor_dict_rb),
            ("cbor_plain", &cbor_plain_rb),
        ];

        for (label, rb) in cases {
            let mut hasher = AttrHasher::default();
            let _ = group.bench_with_input(BenchmarkId::new(label, total_rows), rb, |b, rb| {
                b.iter(|| {
                    hasher
                        .populate::<UInt16Type>(Some(black_box(rb)))
                        .expect("populate succeeds");
                    black_box(hasher.get(0))
                });
            });
        }
    }

    group.finish();
}

fn bench_metric_identity_and_series(c: &mut Criterion) {
    let mut group = c.benchmark_group("attr_hash/metric_identity_and_series");
    let _ = group
        .sample_size(100)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));

    for &num_dps in PARENT_COUNTS {
        let _ = group.throughput(Throughput::Elements(num_dps as u64));
        let (records, dp_parent_ids, dp_ids, mask) = build_metrics_records(num_dps);

        let mut metric_hasher = MetricIdentityHasher::default();
        let mut dp_attr_hasher = AttrHasher::default();

        // Sanity-check full population outside timing.
        metric_hasher
            .populate(&records, None)
            .expect("metric populate");
        assert!(!metric_hasher.is_empty());

        let _ =
            group.bench_with_input(BenchmarkId::new("full", num_dps), &records, |b, records| {
                b.iter(|| {
                    metric_hasher
                        .populate(black_box(records), None)
                        .expect("metric populate");
                    dp_attr_hasher
                        .populate::<UInt32Type>(records.get(ArrowPayloadType::NumberDpAttrs))
                        .expect("dp attr populate");
                    let mut acc = 0u64;
                    for (&m_id, &dp_id) in dp_parent_ids.iter().zip(&dp_ids) {
                        if let Some(m_hash) = metric_hasher.get(m_id) {
                            let (lo, hi) = mix_series_hash(m_hash, dp_attr_hasher.get(dp_id));
                            acc ^= lo ^ hi;
                        }
                    }
                    black_box(acc)
                });
            });

        let _ = group.bench_with_input(
            BenchmarkId::new("masked_25pct", num_dps),
            &records,
            |b, records| {
                b.iter(|| {
                    metric_hasher
                        .populate(black_box(records), Some(black_box(&mask)))
                        .expect("masked populate");
                    dp_attr_hasher
                        .populate::<UInt32Type>(records.get(ArrowPayloadType::NumberDpAttrs))
                        .expect("dp attr populate");
                    let mut acc = 0u64;
                    for (&m_id, &dp_id) in dp_parent_ids.iter().zip(&dp_ids) {
                        if let Some(m_hash) = metric_hasher.get(m_id) {
                            let (lo, hi) = mix_series_hash(m_hash, dp_attr_hasher.get(dp_id));
                            acc ^= lo ^ hi;
                        }
                    }
                    black_box(acc)
                });
            },
        );
    }

    group.finish();
}

fn bench_mix_helpers(c: &mut Criterion) {
    let mut group = c.benchmark_group("attr_hash/mix_helpers");
    let _ = group
        .sample_size(100)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2))
        .throughput(Throughput::Elements(1));

    let fields = MetricIdentityHashes::from_strs(
        [0x1111_2222_3333_4444, 0x5555_6666_7777_8888],
        "otel.scope",
        "1.0.0",
        [0x9999_aaaa_bbbb_cccc, 0xdddd_eeee_ffff_0001],
        "http.server.request.duration",
        "s",
        MetricType::Sum as u8,
        2,
        true,
    );
    let metric_hash = mix_metric_identity(&fields);
    let dp_hash = [0x1234_5678_9abc_def0, 0x0fed_cba9_8765_4321];

    let _ = group.bench_function("mix_metric_identity", |b| {
        b.iter(|| black_box(mix_metric_identity(black_box(&fields))));
    });
    let _ = group.bench_function("mix_series_hash", |b| {
        b.iter(|| black_box(mix_series_hash(black_box(metric_hash), black_box(dp_hash))));
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_populate_attrs,
    bench_metric_identity_and_series,
    bench_mix_helpers
);
criterion_main!(benches);
