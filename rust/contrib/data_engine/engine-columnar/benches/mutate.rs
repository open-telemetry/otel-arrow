// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

// Compile the library here to reach private kernels without widening its API.
#[allow(dead_code, unused_imports)]
mod benchmark_engine {
    include!("../src/lib.rs");
}

use benchmark_engine::*;

use std::{cell::RefCell, hint::black_box};

use arrow::array::*;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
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

criterion_group!(
    benches,
    bench_replacements,
    bench_path_updates,
    bench_source_failures
);
criterion_main!(benches);
