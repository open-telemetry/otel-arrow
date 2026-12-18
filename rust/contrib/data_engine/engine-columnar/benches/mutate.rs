// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

// Compile the library here to reach private kernels without widening its API.
#[allow(dead_code, unused_imports)]
mod benchmark_engine {
    include!("../src/lib.rs");
}

use benchmark_engine::*;

use std::{cell::RefCell, hint::black_box};

use arrow::{array::*, datatypes::UInt32Type};
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_contrib_data_engine_expressions::*;
use roaring::RoaringBitmap;

mod common;

const LONG_KEY: &str = "target_attribute_with_a_long_name";

fn map_value(id: usize, target: i64, alternate: i64) -> ValueOrRef<'static> {
    let mut map = OwnedMapValue::with_capacity(64);
    let values = map.get_values_mut();
    values.insert(
        "id".into(),
        ValueOrRef::Integer(i64::try_from(id).expect("fixture id fits i64")),
    );
    values.insert(LONG_KEY.into(), ValueOrRef::Integer(target));
    values.insert("alt".into(), ValueOrRef::Integer(alternate));
    for field in 0..61 {
        values.insert(
            format!("padding_{field:02}").into(),
            ValueOrRef::Integer(field),
        );
    }
    ValueOrRef::Map(MapValueOrRef::Owned(map.into()))
}

fn assert_output<'a>(
    actual: Dictionary<'a>,
    source: &Dictionary<'a>,
    expected: impl Fn(usize) -> ValueOrRef<'a>,
) {
    assert_eq!(actual.len(), source.len());
    assert_eq!(actual.keys().data_type(), source.keys().data_type());
    for row in 0..source.len() {
        assert_eq!(actual.get_value(row), Ok(expected(row)), "row {row}");
    }
}

fn bench_replacements(c: &mut Criterion) {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let receiver = receiver.bind(&expression);
    let mut group = c.benchmark_group("mutate/replace");
    for rows in [common::SLICE_ROWS, common::ROWS] {
        let source = common::indexed(rows, common::integers(16), 16, 0);
        let scalar = Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(7));
        let repeated = common::indexed(
            rows,
            Int64Array::from((100_i64..116).collect::<Vec<_>>()).into(),
            16,
            0,
        );
        let sparse = (0..rows)
            .step_by(64)
            .map(|row| u32::try_from(row).expect("fixture row fits u32"))
            .collect::<RoaringBitmap>();
        let empty = RoaringBitmap::new();
        group.throughput(Throughput::Elements(rows as u64));
        for (name, replacement, filter) in [
            ("scalar_full", &scalar, None),
            ("dictionary_full", &repeated, None),
            ("dictionary_sparse", &repeated, Some(&sparse)),
            ("dictionary_empty", &repeated, Some(&empty)),
        ] {
            assert_output(
                source.clone().with_values(&receiver, filter, replacement),
                &source,
                |row| {
                    if filter.is_none_or(|filter| {
                        filter.contains(u32::try_from(row).expect("fixture row fits u32"))
                    }) {
                        replacement.get_value(row).expect("valid replacement")
                    } else {
                        source.get_value(row).expect("valid source")
                    }
                },
            );
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(BenchmarkId::new(name, rows), |b| {
                b.iter(|| {
                    black_box(black_box(source.clone()).with_values(
                        &receiver,
                        black_box(filter),
                        black_box(replacement),
                    ));
                    diagnostics.borrow_mut().clear();
                });
            });
        }
    }
    group.finish();
}

fn bench_replacement_cardinality(c: &mut Criterion) {
    let rows = common::ROWS;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let receiver = receiver.bind(&expression);
    let source = common::indexed(rows, common::integers(16), 16, 0);
    let sparse = (0..rows)
        .step_by(64)
        .map(|row| u32::try_from(row).expect("fixture row fits u32"))
        .collect::<RoaringBitmap>();
    let mut group = c.benchmark_group("mutate/replacement_cardinality");
    for cardinality in [64, 1_024, rows] {
        let replacement = common::indexed(
            rows,
            Int64Array::from(
                (0..cardinality)
                    .map(|index| 100 + i64::try_from(index).expect("fixture index fits i64"))
                    .collect::<Vec<_>>(),
            )
            .into(),
            cardinality,
            0,
        );
        for (name, filter) in [("full", None), ("sparse", Some(&sparse))] {
            assert_output(
                source.clone().with_values(&receiver, filter, &replacement),
                &source,
                |row| {
                    if filter.is_none_or(|filter| {
                        filter.contains(u32::try_from(row).expect("fixture row fits u32"))
                    }) {
                        ValueOrRef::Integer(
                            100 + i64::try_from(row % cardinality).expect("fixture index fits i64"),
                        )
                    } else {
                        source.get_value(row).expect("valid source")
                    }
                },
            );
            common::assert_diagnostics(&diagnostics, &[]);
            group.throughput(Throughput::Elements(
                filter.map_or(rows as u64, RoaringBitmap::len),
            ));
            group.bench_function(BenchmarkId::new(cardinality.to_string(), name), |b| {
                b.iter(|| {
                    black_box(black_box(source.clone()).with_values(
                        &receiver,
                        black_box(filter),
                        black_box(&replacement),
                    ));
                    diagnostics.borrow_mut().clear();
                });
            });
        }
    }
    group.finish();
}

fn bench_full_replacements(c: &mut Criterion) {
    let rows = 4_096;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let receiver = receiver.bind(&expression);
    let full_filter = RoaringBitmap::from_iter((0..rows as u32).chain([u32::MAX]));
    let mut group = c.benchmark_group("mutate/full_replace");
    group.throughput(Throughput::Elements(rows as u64));
    for (kind, cardinality) in [("integer", 16), ("guid", rows), ("map", 256)] {
        let make_values = |offset| {
            (offset..offset + cardinality)
                .map(|id| match kind {
                    "integer" => ValueOrRef::Integer(id as i64),
                    "guid" => ValueOrRef::String(StringValueOrRef::new_owned(format!(
                        "{id:08x}-0000-0000-0000-{id:012x}"
                    ))),
                    "map" => map_value(id, 0, 0),
                    _ => unreachable!(),
                })
                .collect::<ValueOrRefSet<'_>>()
        };
        let source = common::indexed(rows, make_values(0).into(), cardinality, 0);
        let fresh = common::indexed(rows, make_values(cardinality).into(), cardinality, 0);
        let DictionaryValueArray::Set(source_values) = source.values() else {
            panic!("full-replacement fixture must use interned values");
        };
        let raw_guids = (kind == "guid").then(|| {
            [&source, &fresh].map(|input| {
                Dictionary::new_unique_values(
                    DictionaryKeyType::Int32,
                    (0..rows)
                        .map(|row| input.get_value(row).expect("valid GUID"))
                        .collect::<Vec<_>>()
                        .into(),
                )
            })
        });
        let mut replacements = vec![("existing", &source), ("fresh", &fresh)];
        if let Some([existing, fresh]) = &raw_guids {
            replacements.extend([("vec_existing", existing), ("vec_fresh", fresh)]);
        }
        for (replacement_name, replacement) in replacements {
            for (selection, filter) in [("", None), ("_filtered", Some(&full_filter))] {
                assert_output(
                    source.clone().with_values(&receiver, filter, replacement),
                    &source,
                    |row| replacement.get_value(row).expect("valid replacement"),
                );
                common::assert_diagnostics(&diagnostics, &[]);
                for shared in [false, true] {
                    let ownership = if shared { "shared" } else { "owned" };
                    group.bench_function(
                        BenchmarkId::new(
                            format!("{kind}_{ownership}"),
                            format!("{replacement_name}{selection}"),
                        ),
                        |b| {
                            b.iter_batched(
                                || {
                                    if shared {
                                        source.clone()
                                    } else {
                                        Dictionary::new(
                                            source.keys().clone(),
                                            source_values.as_ref().clone().into(),
                                        )
                                        .expect("valid uniquely owned fixture")
                                    }
                                },
                                |input| {
                                    black_box(input.with_values(
                                        &receiver,
                                        black_box(filter),
                                        black_box(replacement),
                                    ))
                                },
                                BatchSize::SmallInput,
                            );
                        },
                    );
                }
            }
        }
    }
    group.finish();
}

fn bench_retained_mutation_values(c: &mut Criterion) {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let path = [ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref(LONG_KEY),
    }];
    let mut group = c.benchmark_group("mutate/retention");
    let rows = 4_096;
    let cardinality = 256;
    let source = common::indexed(
        rows,
        (0..cardinality)
            .map(|id| map_value(id, 0, 0))
            .collect::<ValueOrRefSet<'_>>()
            .into(),
        cardinality,
        0,
    );
    let full_filter = RoaringBitmap::from_iter((0..rows as u32).chain([u32::MAX]));
    for (name, target) in [("change", 7), ("same", 0)] {
        let replacement =
            Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(target));
        for (selection, filter) in [("full", None), ("filtered_full", Some(&full_filter))] {
            assert_output(
                source
                    .clone()
                    .with_values_and_path(&receiver, filter, &path, &replacement),
                &source,
                |row| map_value(row % cardinality, target, 0),
            );
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(BenchmarkId::new(selection, name), |b| {
                b.iter(|| {
                    black_box(source.clone().with_values_and_path(
                        &receiver,
                        black_box(filter),
                        black_box(&path),
                        black_box(&replacement),
                    ))
                });
            });
        }
    }
    let rows = 64;
    let cardinality = 16;
    let source = common::indexed(
        rows,
        (0..cardinality)
            .map(|id| map_value(id, 0, 0))
            .collect::<ValueOrRefSet<'_>>()
            .into(),
        cardinality,
        0,
    );
    let filter = RoaringBitmap::from_iter([0]);
    for nested in [false, true] {
        let replacements = (1..=rows * 4)
            .map(|generation| {
                Dictionary::new_scalar(
                    DictionaryKeyType::Int32,
                    rows,
                    if nested {
                        ValueOrRef::Integer(generation as i64)
                    } else {
                        map_value(0, generation as i64, 0)
                    },
                )
            })
            .collect::<Vec<_>>();
        let update = || {
            replacements
                .iter()
                .fold(source.clone(), |input, replacement| {
                    if nested {
                        input.with_values_and_path(&receiver, Some(&filter), &path, replacement)
                    } else {
                        input.with_values(&receiver.bind(&expression), Some(&filter), replacement)
                    }
                })
        };
        assert_output(update(), &source, |row| {
            map_value(
                row % cardinality,
                if row == 0 { (rows * 4) as i64 } else { 0 },
                0,
            )
        });
        common::assert_diagnostics(&diagnostics, &[]);
        group.bench_function(
            BenchmarkId::new("sparse_sequence", if nested { "path" } else { "replace" }),
            |b| b.iter(|| black_box(update())),
        );
    }
    group.finish();
}

fn bench_constant_roots(c: &mut Criterion) {
    let rows = common::ROWS;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let replacement =
        Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(7));
    let mut group = c.benchmark_group("mutate/constant_root");
    group.throughput(Throughput::Elements(rows as u64));
    for kind in ["map", "array", "nested"] {
        let make_value = |id, target| {
            let id_value = ValueOrRef::Integer(i64::try_from(id).expect("fixture id fits i64"));
            match kind {
                "map" => map_value(id, target, 0),
                "array" => ValueOrRef::Array([id_value, ValueOrRef::Integer(target)].into()),
                "nested" => ValueOrRef::Map(
                    [
                        ("id".into(), id_value),
                        (
                            LONG_KEY.into(),
                            ValueOrRef::Array([ValueOrRef::Integer(target)].into()),
                        ),
                    ]
                    .into(),
                ),
                _ => unreachable!("known fixture kind"),
            }
        };
        let mut path = vec![ColumnarEngineSelectionPath::Dictionary {
            expression: &expression,
            value: Dictionary::new_scalar(
                DictionaryKeyType::Int32,
                rows,
                if kind == "array" {
                    ValueOrRef::Integer(1)
                } else {
                    ValueOrRef::String(StringValueOrRef::new_ref(LONG_KEY))
                },
            ),
        }];
        if kind == "nested" {
            path.push(ColumnarEngineSelectionPath::Dictionary {
                expression: &expression,
                value: Dictionary::new_scalar(
                    DictionaryKeyType::Int32,
                    rows,
                    ValueOrRef::Integer(0),
                ),
            });
        }
        for (storage, source) in [
            (
                "scalar",
                Dictionary::new_scalar(DictionaryKeyType::Int32, rows, make_value(0, 0)),
            ),
            (
                "indexed",
                common::indexed(
                    rows,
                    (0..16)
                        .map(|id| make_value(id, 0))
                        .collect::<Vec<_>>()
                        .into(),
                    16,
                    0,
                ),
            ),
        ] {
            assert_output(
                source
                    .clone()
                    .with_values_and_path(&receiver, None, &path, &replacement),
                &source,
                |row| make_value(if storage == "scalar" { 0 } else { row % 16 }, 7),
            );
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(BenchmarkId::new(kind, storage), |b| {
                b.iter(|| {
                    black_box(black_box(source.clone()).with_values_and_path(
                        &receiver,
                        None,
                        black_box(&path),
                        black_box(&replacement),
                    ));
                    diagnostics.borrow_mut().clear();
                });
            });
        }
    }
    group.finish();
}

fn bench_path_updates(c: &mut Criterion) {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let key = |value: &'static str| ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref(value),
    };
    let mut group = c.benchmark_group("mutate/path");
    for rows in [common::SLICE_ROWS, common::ROWS] {
        let originals = (0..16).map(|id| map_value(id, 0, 0)).collect::<Vec<_>>();
        let repeated = common::indexed(rows, originals.clone().into(), 16, 0);
        let replacement =
            Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(7));
        let dynamic = Dictionary::new(
            Int32Array::from(
                (0..rows)
                    .map(|row| i32::try_from((row / 16) % 2).expect("fixture key fits i32"))
                    .collect::<Vec<_>>(),
            )
            .into(),
            vec![
                ValueOrRef::String(StringValueOrRef::new_ref(LONG_KEY)),
                ValueOrRef::String(StringValueOrRef::new_ref("alt")),
            ]
            .into(),
        )
        .expect("valid dynamic selectors");
        let cases = [
            (
                "scalar_broadcast",
                Dictionary::new_scalar(DictionaryKeyType::Int32, rows, map_value(0, 0, 0)),
                vec![key(LONG_KEY)],
                vec![map_value(0, 7, 0)],
            ),
            (
                "null_broadcast",
                Dictionary::new_null(DictionaryKeyType::Int32, rows),
                vec![key(LONG_KEY)],
                vec![ValueOrRef::Null],
            ),
            (
                "repeated_long_key",
                repeated.clone(),
                vec![key(LONG_KEY)],
                (0..16).map(|id| map_value(id, 7, 0)).collect(),
            ),
            (
                "repeated_short_key",
                repeated.clone(),
                vec![key("alt")],
                (0..16).map(|id| map_value(id, 0, 7)).collect(),
            ),
            (
                "repeated_dynamic_key",
                repeated.clone(),
                vec![ColumnarEngineSelectionPath::Dictionary {
                    expression: &expression,
                    value: dynamic,
                }],
                (0..32)
                    .map(|row| {
                        if row < 16 {
                            map_value(row, 7, 0)
                        } else {
                            map_value(row - 16, 0, 7)
                        }
                    })
                    .collect(),
            ),
            (
                "missing_parent_static",
                repeated.clone(),
                vec![key("missing"), key(LONG_KEY)],
                originals.clone(),
            ),
            (
                "missing_parent_dynamic",
                repeated,
                vec![
                    key("missing"),
                    ColumnarEngineSelectionPath::Dictionary {
                        expression: &expression,
                        value: Dictionary::new_scalar(
                            DictionaryKeyType::Int32,
                            rows,
                            ValueOrRef::String(StringValueOrRef::new_ref(LONG_KEY)),
                        ),
                    },
                ],
                originals,
            ),
        ];
        group.throughput(Throughput::Elements(rows as u64));
        for (name, source, path, expected) in cases {
            assert_output(
                source
                    .clone()
                    .with_values_and_path(&receiver, None, &path, &replacement),
                &source,
                |row| expected[row % expected.len()].clone(),
            );
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(BenchmarkId::new(name, rows), |b| {
                b.iter(|| {
                    black_box(black_box(source.clone()).with_values_and_path(
                        &receiver,
                        None,
                        black_box(&path),
                        black_box(&replacement),
                    ));
                    diagnostics.borrow_mut().clear();
                });
            });
        }
    }
    group.finish();
}

fn bench_filtered_scalars(c: &mut Criterion) {
    let rows = common::ROWS;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let receiver = receiver.bind(&expression);
    let source = common::indexed(rows, common::integers(16), 16, 0);
    let scalar = Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(7));
    let invalid = Dictionary::new(
        DictionaryKeyArray::SingleValue {
            data_type: DictionaryKeyType::Int32,
            length: rows,
            value_index: Some(0),
        },
        TimestampSecondArray::from(vec![i64::MAX]).into(),
    )
    .expect("valid scalar fixture");
    let mut group = c.benchmark_group("mutate/filtered_scalar");
    for (name, step) in [("sparse", 64), ("dense", 2)] {
        let filter = (0..rows)
            .step_by(step)
            .map(|row| u32::try_from(row).expect("fixture row fits u32"))
            .collect::<RoaringBitmap>();
        group.throughput(Throughput::Elements(filter.len()));
        for (replacement_name, replacement, expected) in [
            ("valid", &scalar, ValueOrRef::Integer(7)),
            ("invalid", &invalid, ValueOrRef::Null),
        ] {
            assert_output(
                source
                    .clone()
                    .with_values(&receiver, Some(&filter), replacement),
                &source,
                |row| {
                    if filter.contains(u32::try_from(row).expect("fixture row fits u32")) {
                        expected.clone()
                    } else {
                        source.get_value(row).expect("valid fixture")
                    }
                },
            );
            let warnings = if replacement_name == "invalid" {
                vec![
                    "Encountered 1 Timestamp value(s) which could not be converted into 'DateTime'"
                        .to_owned(),
                ]
            } else {
                vec![]
            };
            common::assert_diagnostics(&diagnostics, &warnings);
            group.bench_function(BenchmarkId::new(name, replacement_name), |b| {
                b.iter(|| {
                    black_box(black_box(source.clone()).with_values(
                        &receiver,
                        Some(black_box(&filter)),
                        black_box(replacement),
                    ));
                    diagnostics.borrow_mut().clear();
                });
            });
        }
    }
    group.finish();
}

fn bench_source_failures(c: &mut Criterion) {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let empty_filter = RoaringBitmap::new();
    let mut group = c.benchmark_group("mutate/source_failures");
    for rows in [common::SLICE_ROWS, common::ROWS] {
        let replacement = Dictionary::new_null(DictionaryKeyType::Int32, rows);
        group.throughput(Throughput::Elements(rows as u64));
        for (name, stride) in [("none", 0), ("half", 2), ("all", 1)] {
            let source = common::indexed(rows, common::unsigned(rows, stride), rows, 0);
            for (level_name, level) in [
                ("warn", ColumnarEngineDiagnosticLevel::Warn),
                ("error", ColumnarEngineDiagnosticLevel::Error),
            ] {
                let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                let receiver = receiver.bind(&expression);
                assert_output(
                    source
                        .clone()
                        .with_values(&receiver, Some(&empty_filter), &replacement),
                    &source,
                    |row| {
                        if stride != 0 && row % stride == 0 {
                            ValueOrRef::Null
                        } else {
                            ValueOrRef::Integer(i64::try_from(row).expect("fixture row fits i64"))
                        }
                    },
                );
                let failures = (0..rows)
                    .filter(|row| stride != 0 && row % stride == 0)
                    .count();
                let warnings = if failures > 0 && level == ColumnarEngineDiagnosticLevel::Warn {
                    vec![format!(
                        "Encountered {failures} UInt64 value(s) which could not be converted into 'Integer'"
                    )]
                } else {
                    vec![]
                };
                common::assert_diagnostics(&diagnostics, &warnings);
                group.bench_function(
                    BenchmarkId::new(format!("{name}/{level_name}"), rows),
                    |b| {
                        b.iter(|| {
                            black_box(black_box(source.clone()).with_values(
                                &receiver,
                                Some(black_box(&empty_filter)),
                                black_box(&replacement),
                            ));
                            diagnostics.borrow_mut().clear();
                        });
                    },
                );
            }
        }
    }
    group.finish();
}

fn bench_overwrite_source_diagnostics(c: &mut Criterion) {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let mut group = c.benchmark_group("mutate/overwrite_source_diagnostics");
    for (name, rows, referenced, stride) in [
        ("sparse", common::SLICE_ROWS, 8, 2),
        ("sparse_tail", common::SLICE_ROWS, 8, 2),
        ("dense", common::ROWS, common::ROWS, 2),
        ("dense_valid", common::ROWS, common::ROWS, 0),
        ("dense_invalid", common::ROWS, common::ROWS, 1),
        ("repeated", common::ROWS, 8, 2),
        ("implicit_prefix", common::SLICE_ROWS, common::SLICE_ROWS, 2),
        ("implicit_dense", common::ROWS, common::ROWS, 2),
        ("scalar", common::ROWS, 1, 2),
        ("all_null", common::SLICE_ROWS, 0, 2),
    ] {
        let replacement = common::indexed(
            rows,
            DictionaryValueArray::Set(
                [ValueOrRef::Integer(7)]
                    .into_iter()
                    .collect::<ValueOrRefSet<'_>>()
                    .into(),
            ),
            1,
            0,
        );
        group.throughput(Throughput::Elements(rows as u64));
        for (value_name, values, message) in [
            (
                "uint64",
                common::unsigned(common::ROWS, stride),
                "UInt64 value(s) which could not be converted into 'Integer'",
            ),
            (
                "timestamp",
                common::timestamps(common::ROWS, stride),
                "Timestamp value(s) which could not be converted into 'DateTime'",
            ),
        ] {
            let source = match name {
                "implicit_prefix" | "implicit_dense" => common::implicit(rows, values),
                "scalar" | "all_null" => Dictionary::new(
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int32,
                        length: rows,
                        value_index: (referenced > 0).then_some(0),
                    },
                    values,
                )
                .expect("valid scalar fixture"),
                "sparse_tail" => Dictionary::new(
                    Int32Array::from(
                        (0..rows)
                            .map(|row| {
                                i32::try_from(common::ROWS - referenced + row % referenced)
                                    .expect("fixture key fits i32")
                            })
                            .collect::<Vec<_>>(),
                    )
                    .into(),
                    values,
                )
                .expect("valid sparse fixture"),
                _ => common::indexed(rows, values, referenced, 0),
            };
            for (level_name, level) in [
                ("warn", ColumnarEngineDiagnosticLevel::Warn),
                ("error", ColumnarEngineDiagnosticLevel::Error),
            ] {
                let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                let receiver = receiver.bind(&expression);
                assert_output(
                    source.clone().with_values(&receiver, None, &replacement),
                    &source,
                    |_| ValueOrRef::Integer(7),
                );
                let failures = if stride == 0 {
                    0
                } else {
                    referenced.div_ceil(stride)
                };
                let warnings = if failures > 0 && level == ColumnarEngineDiagnosticLevel::Warn {
                    vec![format!("Encountered {failures} {message}")]
                } else {
                    vec![]
                };
                common::assert_diagnostics(&diagnostics, &warnings);
                group.bench_function(
                    BenchmarkId::new(
                        format!("{value_name}/{name}/{level_name}"),
                        format!("rows_{rows}_values_{}", common::ROWS),
                    ),
                    |b| {
                        b.iter(|| {
                            black_box(black_box(source.clone()).with_values(
                                &receiver,
                                None,
                                black_box(&replacement),
                            ));
                            diagnostics.borrow_mut().clear();
                        });
                    },
                );
            }
        }
    }
    group.finish();
}

fn nested_scalar(target: i64) -> ValueOrRef<'static> {
    let mut children = (0..64).map(ValueOrRef::Integer).collect::<Vec<_>>();
    children[0] = map_value(0, target, 0);
    ValueOrRef::Map(
        [(
            "child".into(),
            ValueOrRef::Array(ArrayValueOrRef::Owned(
                OwnedArrayValue::from(children).into(),
            )),
        )]
        .into(),
    )
}

fn bench_scalar_ownership(c: &mut Criterion) {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let path = [
        ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref("child"),
        },
        ColumnarEngineSelectionPath::Index {
            expression: &expression,
            value: 0,
        },
        ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref(LONG_KEY),
        },
    ];
    let mut group = c.benchmark_group("mutate/scalar_ownership");
    for (name, shared) in [("unique", false), ("shared", true)] {
        for (operation, target) in [("change", 7), ("same", 0)] {
            let original = nested_scalar(0);
            let setup = || {
                if shared {
                    original.clone()
                } else {
                    nested_scalar(0)
                }
            };
            let mut actual = setup();
            actual.with_value_and_path(&receiver, &path, ValueOrRef::Integer(target));
            assert_eq!(actual, nested_scalar(target));
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(BenchmarkId::new(name, operation), |b| {
                // Bound live fixtures; setup and output destruction stay outside mutation timing.
                b.iter_batched(
                    setup,
                    |input| {
                        let mut input = black_box(input);
                        input.with_value_and_path(
                            &receiver,
                            black_box(&path),
                            black_box(ValueOrRef::Integer(target)),
                        );
                        diagnostics.borrow_mut().clear();
                        black_box(input)
                    },
                    BatchSize::NumIterations(32),
                );
            });
            assert_eq!(original, nested_scalar(0));
        }
    }
    group.finish();
}

fn bench_high_cardinality_maps(c: &mut Criterion) {
    let rows = 4_096;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let source = common::indexed(
        rows,
        (0..rows)
            .map(|id| map_value(id, 0, 0))
            .collect::<Vec<_>>()
            .into(),
        rows,
        0,
    );
    let path = [ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref(LONG_KEY),
    }];
    let mut group = c.benchmark_group("mutate/high_cardinality");
    group.throughput(Throughput::Elements(rows as u64));
    for (name, target) in [("change", 7), ("same", 0)] {
        let replacement =
            Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(target));
        assert_output(
            source
                .clone()
                .with_values_and_path(&receiver, None, &path, &replacement),
            &source,
            |row| map_value(row, target, 0),
        );
        common::assert_diagnostics(&diagnostics, &[]);
        group.bench_function(BenchmarkId::new(name, rows), |b| {
            b.iter(|| {
                black_box(black_box(source.clone()).with_values_and_path(
                    &receiver,
                    None,
                    black_box(&path),
                    black_box(&replacement),
                ));
                diagnostics.borrow_mut().clear();
            });
        });
    }
    group.finish();
}

fn bench_shared_set_filters(c: &mut Criterion) {
    let rows = 4_096;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let values: DictionaryValueArray<'_> = (0..rows)
        .map(|id| map_value(id, 0, 0))
        .collect::<ValueOrRefSet<'_>>()
        .into();
    let sources = [
        ("indexed", common::indexed(rows, values.clone(), rows, 0)),
        (
            "implicit",
            Dictionary::new_unique_values(DictionaryKeyType::Int32, values),
        ),
    ];
    let empty = RoaringBitmap::new();
    let one = RoaringBitmap::from_iter([0]);
    let replacement =
        Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(7));
    let path = [ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref(LONG_KEY),
    }];
    let mut group = c.benchmark_group("mutate/shared_set");
    group.throughput(Throughput::Elements(rows as u64));
    let DictionaryValueArray::Set(values) = sources[0].1.values() else {
        panic!("shared-set fixture must use interned values");
    };
    assert_eq!(&values.as_ref().clone(), values.as_ref());
    group.bench_function("clone_values", |b| {
        b.iter(|| black_box(values.as_ref().clone()));
    });
    for (name, source) in sources {
        for (operation, nested, filter) in [
            ("replace", false, &empty),
            ("path", true, &empty),
            ("replace_one", false, &one),
            ("path_one", true, &one),
        ] {
            let apply = |input: Dictionary<'static>| {
                if nested {
                    input.with_values_and_path(&receiver, Some(filter), &path, &replacement)
                } else {
                    input.with_values(&receiver.bind(&expression), Some(filter), &replacement)
                }
            };
            assert_output(apply(source.clone()), &source, |row| {
                if filter.contains(u32::try_from(row).expect("fixture row fits u32")) {
                    if nested {
                        map_value(row, 7, 0)
                    } else {
                        ValueOrRef::Integer(7)
                    }
                } else {
                    map_value(row, 0, 0)
                }
            });
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(BenchmarkId::new(name, operation), |b| {
                b.iter(|| {
                    black_box(apply(black_box(source.clone())));
                    diagnostics.borrow_mut().clear();
                });
            });
        }
    }
    group.finish();
}

fn bench_shared_set_noops(c: &mut Criterion) {
    let rows = 4_096;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let values: DictionaryValueArray<'_> = (0..rows)
        .map(|id| map_value(id, 0, 0))
        .collect::<ValueOrRefSet<'_>>()
        .into();
    let sources = [
        ("indexed", common::indexed(rows, values.clone(), rows, 0)),
        (
            "implicit",
            Dictionary::new_unique_values(DictionaryKeyType::Int32, values),
        ),
    ];
    let filter = RoaringBitmap::from_iter([0]);
    let path = [ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref(LONG_KEY),
    }];
    let mut group = c.benchmark_group("mutate/shared_set_noop");
    group.throughput(Throughput::Elements(rows as u64));
    for (name, source) in sources {
        for (operation, nested, same) in [
            ("replace_existing", false, false),
            ("replace_same", false, true),
            ("path_same", true, true),
        ] {
            let replacement = Dictionary::new_scalar(
                DictionaryKeyType::Int32,
                rows,
                if nested {
                    ValueOrRef::Integer(0)
                } else {
                    source
                        .get_value(usize::from(!same))
                        .expect("fixture contains the map")
                },
            );
            let apply = |input: Dictionary<'static>| {
                if nested {
                    input.with_values_and_path(&receiver, Some(&filter), &path, &replacement)
                } else {
                    input.with_values(&receiver.bind(&expression), Some(&filter), &replacement)
                }
            };
            assert_output(apply(source.clone()), &source, |row| {
                map_value(if !same && row == 0 { 1 } else { row }, 0, 0)
            });
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(BenchmarkId::new(name, operation), |b| {
                b.iter(|| black_box(apply(black_box(source.clone()))));
            });
        }
    }
    group.finish();
}

fn bench_key_copies(c: &mut Criterion) {
    let rows = common::ROWS;
    let mut group = c.benchmark_group("mutate/key_copy");
    group.throughput(Throughput::Bytes((rows * size_of::<u32>()) as u64));
    for nullable in [false, true] {
        let source = UInt32Array::from(
            (0..rows + 3)
                .map(|row| (!nullable || row % 7 != 0).then_some((row % 16) as u32))
                .collect::<Vec<_>>(),
        )
        .slice(3, rows);
        let keys: DictionaryKeyArray = source.clone().into();
        let copy = || {
            keys.copy_key_builder::<UInt32Type>()
                .expect("materialized keys support copying")
                .finish()
        };
        let actual = copy();
        assert_eq!(actual, source);
        assert_eq!(actual.values(), source.values());
        group.bench_function(
            if nullable {
                "sliced_nullable"
            } else {
                "sliced_valid"
            },
            |b| {
                b.iter(|| black_box(copy()));
            },
        );
    }
    group.finish();
}

fn bench_noncanonical_null_paths(c: &mut Criterion) {
    let rows = common::ROWS;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let path = [ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref(LONG_KEY),
    }];
    let replacement =
        Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(7));
    let mut group = c.benchmark_group("mutate/noncanonical_null");
    group.throughput(Throughput::Elements(rows as u64));
    for invalid in [false, true] {
        let source = common::indexed(
            rows,
            UInt64Array::from(vec![invalid.then_some(u64::MAX)]).into(),
            1,
            0,
        );
        for (level_name, level) in [
            ("warn", ColumnarEngineDiagnosticLevel::Warn),
            ("error", ColumnarEngineDiagnosticLevel::Error),
        ] {
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
            assert_output(
                source
                    .clone()
                    .with_values_and_path(&receiver, None, &path, &replacement),
                &source,
                |_| ValueOrRef::Null,
            );
            let warnings = if invalid && level == ColumnarEngineDiagnosticLevel::Warn {
                vec![
                    "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'"
                        .into(),
                ]
            } else {
                vec![]
            };
            common::assert_diagnostics(&diagnostics, &warnings);
            group.bench_function(
                BenchmarkId::new(if invalid { "invalid" } else { "null" }, level_name),
                |b| {
                    b.iter(|| {
                        black_box(black_box(source.clone()).with_values_and_path(
                            &receiver,
                            None,
                            black_box(&path),
                            black_box(&replacement),
                        ));
                        diagnostics.borrow_mut().clear();
                    });
                },
            );
        }
    }
    group.finish();
}

fn bench_sparse_paths(c: &mut Criterion) {
    let rows = common::ROWS;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let path = [ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref(LONG_KEY),
    }];
    let replacement =
        Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(7));
    let filter = (0..rows)
        .step_by(64)
        .map(|row| u32::try_from(row + 63).expect("fixture row fits u32"))
        .collect::<RoaringBitmap>();
    let mut group = c.benchmark_group("mutate/sparse_path");
    group.throughput(Throughput::Elements(rows as u64));
    for (name, null_stride) in [("non_null", 0), ("nullable", 128)] {
        let source = common::indexed(
            rows,
            (0..16)
                .map(|id| map_value(id, 0, 0))
                .collect::<Vec<_>>()
                .into(),
            16,
            null_stride,
        );
        assert_output(
            source
                .clone()
                .with_values_and_path(&receiver, Some(&filter), &path, &replacement),
            &source,
            |row| {
                if null_stride != 0 && (row + 1) % null_stride == 0 {
                    ValueOrRef::Null
                } else {
                    let target =
                        i64::from(filter.contains(u32::try_from(row).expect("row fits u32")));
                    map_value(row % 16, target * 7, 0)
                }
            },
        );
        common::assert_diagnostics(&diagnostics, &[]);
        group.bench_function(BenchmarkId::new(name, rows), |b| {
            b.iter(|| {
                black_box(black_box(source.clone()).with_values_and_path(
                    &receiver,
                    Some(black_box(&filter)),
                    black_box(&path),
                    black_box(&replacement),
                ));
                diagnostics.borrow_mut().clear();
            });
        });
    }
    group.finish();
}

fn bench_scalar_map_keys(c: &mut Criterion) {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let setup = || {
        ValueOrRef::Map(
            [
                (LONG_KEY.into(), ValueOrRef::Integer(0)),
                ("kept".into(), ValueOrRef::Integer(1)),
            ]
            .into(),
        )
    };
    let mut group = c.benchmark_group("mutate/map_keys");
    for (name, key) in [
        ("overwrite", LONG_KEY),
        ("insert", "new_attribute_with_a_long_name"),
    ] {
        let path = [ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref(key),
        }];
        let mut actual = setup();
        actual.with_value_and_path(&receiver, &path, ValueOrRef::Integer(7));
        let ValueOrRef::Map(MapValueOrRef::Owned(map)) = actual else {
            panic!("expected owned map");
        };
        assert_eq!(map.get_values()[key], ValueOrRef::Integer(7));
        assert_eq!(map.get_values()["kept"], ValueOrRef::Integer(1));
        assert_eq!(map.get_values().len(), if key == LONG_KEY { 2 } else { 3 });
        if key != LONG_KEY {
            assert_eq!(map.get_values()[LONG_KEY], ValueOrRef::Integer(0));
        }
        common::assert_diagnostics(&diagnostics, &[]);
        group.bench_function(name, |b| {
            // Match ownership benchmarks: exclude setup and destruction with bounded batches.
            b.iter_batched(
                setup,
                |input| {
                    let mut input = black_box(input);
                    input.with_value_and_path(
                        &receiver,
                        black_box(&path),
                        black_box(ValueOrRef::Integer(7)),
                    );
                    diagnostics.borrow_mut().clear();
                    black_box(input)
                },
                BatchSize::NumIterations(32),
            );
        });
    }
    group.finish();
}

fn bench_materialized_constants(c: &mut Criterion) {
    let rows = common::ROWS;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let path = [ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref(LONG_KEY),
    }];
    let replacement =
        Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(7));
    let mut group = c.benchmark_group("mutate/materialized_constant");
    for (name, source, expected) in [
        (
            "null_keys",
            Dictionary::new(
                Int32Array::new_null(rows).into(),
                UInt64Array::from(vec![u64::MAX; 4_096]).into(),
            )
            .expect("valid null keys"),
            ValueOrRef::Null,
        ),
        (
            "uniform_map",
            Dictionary::new(
                Int32Array::from(vec![0; rows]).into(),
                vec![map_value(0, 0, 0)].into(),
            )
            .expect("valid uniform keys"),
            map_value(0, 7, 0),
        ),
    ] {
        for (level_name, level) in [
            ("warn", ColumnarEngineDiagnosticLevel::Warn),
            ("error", ColumnarEngineDiagnosticLevel::Error),
        ] {
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
            assert_output(
                source
                    .clone()
                    .with_values_and_path(&receiver, None, &path, &replacement),
                &source,
                |_| expected.clone(),
            );
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(BenchmarkId::new(name, level_name), |b| {
                b.iter(|| {
                    black_box(black_box(source.clone()).with_values_and_path(
                        &receiver,
                        None,
                        black_box(&path),
                        black_box(&replacement),
                    ));
                    diagnostics.borrow_mut().clear();
                });
            });
        }
    }
    group.finish();
}

fn bench_sparse_key_patches(c: &mut Criterion) {
    let rows = common::ROWS;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let path = [ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref(LONG_KEY),
    }];
    let replacement =
        Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(7));
    let unchanged_replacement =
        Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(0));
    let filter = (63..rows)
        .step_by(64)
        .map(|row| u32::try_from(row).expect("fixture row fits u32"))
        .collect::<RoaringBitmap>();
    let originals = (0..16).map(|id| map_value(id, 0, 0)).collect::<Vec<_>>();
    let updated = (0..16).map(|id| map_value(id, 7, 0)).collect::<Vec<_>>();
    let mut group = c.benchmark_group("mutate/sparse_patch");
    for (key_name, unsigned) in [("signed", false), ("unsigned", true)] {
        for (null_name, nullable) in [("valid", false), ("nullable", true)] {
            let indexes = (0..rows + 2)
                .map(|row| {
                    (!nullable || row % 128 != 0)
                        .then(|| i32::try_from(row % 16).expect("fixture index fits i32"))
                })
                .collect::<Vec<_>>();
            let keys = if unsigned {
                UInt32Array::from(
                    indexes
                        .iter()
                        .map(|index| index.map(|index| index as u32))
                        .collect::<Vec<_>>(),
                )
                .slice(1, rows)
                .into()
            } else {
                Int32Array::from(indexes).slice(1, rows).into()
            };
            let source =
                Dictionary::new(keys, originals.clone().into()).expect("valid sliced keys");
            for (operation, nested, same) in [
                ("replace", false, false),
                ("path", true, false),
                ("path_same", true, true),
            ] {
                let apply = |input: Dictionary<'static>| {
                    if nested {
                        input.with_values_and_path(
                            &receiver,
                            Some(&filter),
                            &path,
                            if same {
                                &unchanged_replacement
                            } else {
                                &replacement
                            },
                        )
                    } else {
                        input.with_values(&receiver.bind(&expression), Some(&filter), &replacement)
                    }
                };
                assert_output(apply(source.clone()), &source, |row| {
                    let selected = filter.contains(u32::try_from(row).expect("row fits u32"));
                    if selected && !nested {
                        ValueOrRef::Integer(7)
                    } else if source.get_value_index(row).is_none() {
                        ValueOrRef::Null
                    } else if selected && !same {
                        updated[(row + 1) % 16].clone()
                    } else {
                        originals[(row + 1) % 16].clone()
                    }
                });
                common::assert_diagnostics(&diagnostics, &[]);
                group.bench_function(
                    BenchmarkId::new(format!("{key_name}_{null_name}"), operation),
                    |b| {
                        b.iter(|| {
                            black_box(apply(black_box(source.clone())));
                            diagnostics.borrow_mut().clear();
                        });
                    },
                );
            }
        }
    }
    group.finish();
}

fn bench_unique_source_updates(c: &mut Criterion) {
    let rows = 4_096;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let make_value = |id: usize, target| {
        ValueOrRef::Map(
            [
                ("id".into(), ValueOrRef::Integer(id as i64)),
                (LONG_KEY.into(), ValueOrRef::Integer(target)),
            ]
            .into(),
        )
    };
    let originals = (0..rows).map(|id| make_value(id, 0)).collect::<Vec<_>>();
    let values = originals.iter().cloned().collect::<ValueOrRefSet<'_>>();
    let path = [ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref(LONG_KEY),
    }];
    let mut group = c.benchmark_group("mutate/unique_source");
    for (key_name, source) in [
        (
            "implicit",
            Dictionary::new_unique_values(DictionaryKeyType::Int32, values.clone().into()),
        ),
        ("indexed", common::indexed(rows, values.into(), rows, 0)),
    ] {
        for (operation, target) in [("change", 7), ("same", 0)] {
            let replacement =
                Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(target));
            let expected = (0..rows)
                .map(|id| make_value(id, target))
                .collect::<Vec<_>>();
            assert_output(
                source
                    .clone()
                    .with_values_and_path(&receiver, None, &path, &replacement),
                &source,
                |row| expected[row].clone(),
            );
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(BenchmarkId::new(key_name, operation), |b| {
                b.iter(|| {
                    black_box(black_box(source.clone()).with_values_and_path(
                        &receiver,
                        None,
                        black_box(&path),
                        black_box(&replacement),
                    ));
                    diagnostics.borrow_mut().clear();
                });
            });
        }
    }
    group.finish();
}

fn bench_container_identity(c: &mut Criterion) {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let path = [ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref("child"),
    }];
    let mut group = c.benchmark_group("mutate/container_identity");
    for (kind, child) in [
        ("map", map_value(0, 0, 0)),
        (
            "array",
            ValueOrRef::Array(ArrayValueOrRef::Owned(
                OwnedArrayValue::from((0..4_096).map(ValueOrRef::Integer).collect::<Vec<_>>())
                    .into(),
            )),
        ),
    ] {
        let make_root = |id| {
            ValueOrRef::Map(
                [
                    ("id".into(), ValueOrRef::Integer(id)),
                    ("child".into(), child.clone()),
                ]
                .into(),
            )
        };
        let original = make_root(0);
        for (ownership, shared) in [("unique", false), ("shared", true)] {
            let setup = || {
                if shared {
                    original.clone()
                } else {
                    make_root(0)
                }
            };
            let mut actual = setup();
            actual.with_value_and_path(&receiver, &path, child.clone());
            assert_eq!(actual, original);
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(BenchmarkId::new(kind, ownership), |b| {
                b.iter_batched(
                    setup,
                    |input| {
                        let mut input = black_box(input);
                        input.with_value_and_path(
                            &receiver,
                            black_box(&path),
                            black_box(child.clone()),
                        );
                        diagnostics.borrow_mut().clear();
                        black_box(input)
                    },
                    BatchSize::NumIterations(32),
                );
            });
        }
        let roots = (0..16).map(make_root).collect::<ValueOrRefSet<'_>>();
        let source = common::indexed(16, roots.into(), 16, 0);
        let replacement = Dictionary::new_scalar(DictionaryKeyType::Int32, 16, child.clone());
        assert_output(
            source
                .clone()
                .with_values_and_path(&receiver, None, &path, &replacement),
            &source,
            |row| source.get_value(row).expect("valid source"),
        );
        common::assert_diagnostics(&diagnostics, &[]);
        group.bench_function(BenchmarkId::new(kind, "dictionary"), |b| {
            b.iter(|| {
                black_box(black_box(source.clone()).with_values_and_path(
                    &receiver,
                    None,
                    black_box(&path),
                    black_box(&replacement),
                ));
                diagnostics.borrow_mut().clear();
            });
        });
    }
    group.finish();
}

fn bench_conversion_caches(c: &mut Criterion) {
    let rows = common::ROWS;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let nested =
        |value| ValueOrRef::Map([("child".into(), ValueOrRef::Array([value].into()))].into());
    let source = Dictionary::new_scalar(
        DictionaryKeyType::Int32,
        rows,
        nested(ValueOrRef::Integer(0)),
    );
    let scalar = |values| {
        Dictionary::new(
            DictionaryKeyArray::SingleValue {
                data_type: DictionaryKeyType::Int32,
                length: rows,
                value_index: Some(0),
            },
            values,
        )
        .expect("valid scalar fixture")
    };
    let timestamp = chrono::DateTime::from_timestamp(0, 0)
        .unwrap()
        .fixed_offset();
    let mut group = c.benchmark_group("mutate/conversion_cache");
    group.throughput(Throughput::Elements(rows as u64));
    for name in [
        "selector_valid",
        "selector_invalid",
        "selector_out_of_range",
        "replacement_timestamp",
        "replacement_invalid",
    ] {
        let selector_invalid = name == "selector_invalid";
        let selector_out_of_range = name == "selector_out_of_range";
        let selector = scalar(
            UInt64Array::from(vec![if selector_invalid {
                u64::MAX
            } else {
                u64::from(selector_out_of_range)
            }])
            .into(),
        );
        let (replacement, expected) = match name {
            "replacement_timestamp" => (
                scalar(TimestampSecondArray::from(vec![0]).into()),
                ValueOrRef::DateTime(timestamp),
            ),
            "replacement_invalid" => (
                scalar(TimestampSecondArray::from(vec![i64::MAX]).into()),
                ValueOrRef::Null,
            ),
            _ => (
                scalar(vec![ValueOrRef::Integer(7)].into()),
                ValueOrRef::Integer(if selector_invalid || selector_out_of_range {
                    0
                } else {
                    7
                }),
            ),
        };
        let path = [
            ColumnarEngineSelectionPath::Key {
                expression: &expression,
                value: StringValueOrRef::new_ref("child"),
            },
            ColumnarEngineSelectionPath::Dictionary {
                expression: &expression,
                value: selector,
            },
        ];
        for (level_name, level) in [
            ("warn", ColumnarEngineDiagnosticLevel::Warn),
            ("error", ColumnarEngineDiagnosticLevel::Error),
        ] {
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
            assert_output(
                source
                    .clone()
                    .with_values_and_path(&receiver, None, &path, &replacement),
                &source,
                |_| nested(expected.clone()),
            );
            let warning = if selector_invalid {
                Some("Encountered 1 UInt64 value(s) which could not be converted into 'Integer'")
            } else if selector_out_of_range {
                Some("Array index '1' specified in accessor expression is invalid")
            } else if name == "replacement_invalid" {
                Some(
                    "Encountered 1 Timestamp value(s) which could not be converted into 'DateTime'",
                )
            } else {
                None
            };
            let warnings = warning
                .filter(|_| level == ColumnarEngineDiagnosticLevel::Warn)
                .into_iter()
                .flat_map(|warning| {
                    std::iter::repeat_n(
                        warning.to_owned(),
                        if selector_out_of_range { rows } else { 1 },
                    )
                })
                .collect::<Vec<_>>();
            common::assert_diagnostics(&diagnostics, &warnings);
            group.bench_function(BenchmarkId::new(name, level_name), |b| {
                b.iter(|| {
                    black_box(black_box(source.clone()).with_values_and_path(
                        &receiver,
                        None,
                        black_box(&path),
                        black_box(&replacement),
                    ));
                    diagnostics.borrow_mut().clear();
                });
            });
        }
    }
    group.finish();
}

fn bench_live_value_compaction(c: &mut Criterion) {
    let rows = common::ROWS;
    let cardinality = 128;
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let path = [ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref("x"),
    }];
    let sparse = (0..rows)
        .step_by(cardinality)
        .map(|row| u32::try_from(row).expect("fixture row fits u32"))
        .collect::<RoaringBitmap>();
    let scalar = Dictionary::new_scalar(
        DictionaryKeyType::Int8,
        rows,
        ValueOrRef::Integer(cardinality as i64),
    );
    let indexed = Dictionary::new(
        Int8Array::from(
            (0..rows)
                .map(|row| (row % cardinality) as i8)
                .collect::<Vec<_>>(),
        )
        .into(),
        (cardinality..cardinality * 2)
            .map(|value| ValueOrRef::Integer(value as i64))
            .collect::<Vec<_>>()
            .into(),
    )
    .unwrap();
    let mut group = c.benchmark_group("mutate/live_value_compaction");
    for nested in [false, true] {
        let wrap = |value| {
            let value = ValueOrRef::Integer(value);
            if nested {
                ValueOrRef::Map([("x".into(), value)].into())
            } else {
                value
            }
        };
        let source = Dictionary::new(
            indexed.keys().clone(),
            (0..cardinality)
                .map(|value| wrap(value as i64))
                .collect::<ValueOrRefSet<'_>>()
                .into(),
        )
        .unwrap();
        for (name, replacement, filter) in [
            ("one_value", &scalar, Some(&sparse)),
            ("full", &indexed, None),
        ] {
            let update = || {
                if nested {
                    source
                        .clone()
                        .with_values_and_path(&receiver, filter, &path, replacement)
                } else {
                    source
                        .clone()
                        .with_values(&receiver.bind(&expression), filter, replacement)
                }
            };
            assert_output(update(), &source, |row| {
                wrap(
                    (row % cardinality
                        + if filter.is_none() || row % cardinality == 0 {
                            cardinality
                        } else {
                            0
                        }) as i64,
                )
            });
            common::assert_diagnostics(&diagnostics, &[]);
            group.throughput(Throughput::Elements(
                filter.map_or(rows as u64, RoaringBitmap::len),
            ));
            group.bench_function(
                BenchmarkId::new(if nested { "path" } else { "replace" }, name),
                |b| {
                    b.iter(|| {
                        black_box(update());
                        diagnostics.borrow_mut().clear();
                    });
                },
            );
        }
    }
    group.finish();
}

fn bench_overflow_priority(c: &mut Criterion) {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let path = [ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref("x"),
    }];
    let filter = RoaringBitmap::from_iter(0_u32..128);
    let replacement = Dictionary::new_unique_values(
        DictionaryKeyType::Int16,
        (0..128).map(ValueOrRef::Integer).collect::<Vec<_>>().into(),
    );
    let mut group = c.benchmark_group("mutate/overflow_priority");
    for rows in [1_024, common::ROWS] {
        for nested in [false, true] {
            let wrap = |value| {
                let value = ValueOrRef::Integer(value);
                if nested {
                    ValueOrRef::Map([("x".into(), value)].into())
                } else {
                    value
                }
            };
            for (name, synthetic) in [("native_scalar", false), ("synthetic_scalar", true)] {
                let source = if synthetic {
                    Dictionary::new(
                        DictionaryKeyArray::SingleValue {
                            data_type: DictionaryKeyType::Int8,
                            length: rows,
                            value_index: Some(128),
                        },
                        (0..=128).map(wrap).collect::<Vec<_>>().into(),
                    )
                    .expect("valid synthetic scalar fixture")
                } else {
                    Dictionary::new_scalar(DictionaryKeyType::Int8, rows, wrap(128))
                };
                for (level_name, level) in [
                    ("warn", ColumnarEngineDiagnosticLevel::Warn),
                    ("error", ColumnarEngineDiagnosticLevel::Error),
                ] {
                    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                    let update = || {
                        if nested {
                            source.clone().with_values_and_path(
                                &receiver,
                                Some(&filter),
                                &path,
                                &replacement,
                            )
                        } else {
                            source.clone().with_values(
                                &receiver.bind(&expression),
                                Some(&filter),
                                &replacement,
                            )
                        }
                    };
                    assert_output(update(), &source, |row| {
                        if row < 127 {
                            wrap(row as i64)
                        } else if row == 127 {
                            ValueOrRef::Null
                        } else {
                            wrap(128)
                        }
                    });
                    let warnings = if level == ColumnarEngineDiagnosticLevel::Warn {
                        vec![
                            "Encountered 1 value(s) which could not be stored due to key overflow"
                                .into(),
                        ]
                    } else {
                        vec![]
                    };
                    common::assert_diagnostics(&diagnostics, &warnings);
                    group.throughput(Throughput::Elements(rows as u64));
                    group.bench_function(
                        BenchmarkId::new(
                            format!(
                                "{}_{name}/{level_name}",
                                if nested { "path" } else { "replace" }
                            ),
                            rows,
                        ),
                        |b| {
                            b.iter(|| {
                                black_box(update());
                                diagnostics.borrow_mut().clear();
                            });
                        },
                    );
                }
            }
        }
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_replacements,
    bench_replacement_cardinality,
    bench_full_replacements,
    bench_retained_mutation_values,
    bench_constant_roots,
    bench_path_updates,
    bench_filtered_scalars,
    bench_source_failures,
    bench_overwrite_source_diagnostics,
    bench_scalar_ownership,
    bench_high_cardinality_maps,
    bench_shared_set_filters,
    bench_shared_set_noops,
    bench_key_copies,
    bench_noncanonical_null_paths,
    bench_sparse_paths,
    bench_scalar_map_keys,
    bench_conversion_caches,
    bench_materialized_constants,
    bench_sparse_key_patches,
    bench_unique_source_updates,
    bench_container_identity,
    bench_live_value_compaction,
    bench_overflow_priority
);
criterion_main!(benches);
