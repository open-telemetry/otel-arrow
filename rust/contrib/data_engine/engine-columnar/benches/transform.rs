// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

// Compile the library here to reach private kernels without widening its API.
#[allow(dead_code, unused_imports)]
mod benchmark_engine {
    include!("../src/lib.rs");
}

use benchmark_engine::*;

use std::{cell::RefCell, hint::black_box};

use arrow::{array::*, datatypes::*};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_contrib_data_engine_expressions::*;
use scalars::length_scalar_expression::{LengthError, evaluate_length};

mod common;

fn transform_set_value<'a>(value: &ValueOrRef<'a>, deduplicate: bool) -> ValueOrRef<'a> {
    if deduplicate {
        common::deduplicate(value)
    } else {
        value.clone()
    }
}

fn bench_key_builder(c: &mut Criterion) {
    let diagnostics = RefCell::new(Vec::new());
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let receiver = receiver.bind(&expression);
    let mut group = c.benchmark_group("transform/key_builder");
    for length in [common::SLICE_ROWS, common::ROWS] {
        let cases = [
            (
                "primitive_i32",
                DictionaryKeyArray::from(Int32Array::from(
                    (0..length)
                        .map(|row| (row % 256) as i32)
                        .collect::<Vec<_>>(),
                )),
                256,
            ),
            (
                "primitive_u64",
                DictionaryKeyArray::from(UInt64Array::from(
                    (0..length)
                        .map(|row| (row % 256) as u64)
                        .collect::<Vec<_>>(),
                )),
                256,
            ),
            (
                "nullable_sliced_u16",
                DictionaryKeyArray::from(
                    UInt16Array::from(
                        (0..=length)
                            .map(|row| (row % 4 != 0).then_some((row % 256) as u16))
                            .collect::<Vec<_>>(),
                    )
                    .slice(1, length),
                ),
                256,
            ),
            (
                "boolean",
                DictionaryKeyArray::BooleanArray {
                    data_type: DictionaryKeyType::UInt16,
                    values: BooleanArray::from(
                        (0..length)
                            .map(|row| (row % 4 != 0).then_some(row % 2 != 0))
                            .collect::<Vec<_>>(),
                    ),
                },
                2,
            ),
            (
                "unique",
                DictionaryKeyArray::new_unique_values(DictionaryKeyType::UInt16, length),
                length,
            ),
            (
                "single",
                DictionaryKeyArray::SingleValue {
                    data_type: DictionaryKeyType::UInt16,
                    length,
                    value_index: Some(1),
                },
                2,
            ),
            (
                "null",
                DictionaryKeyArray::SingleValue {
                    data_type: DictionaryKeyType::UInt16,
                    length,
                    value_index: None,
                },
                2,
            ),
        ];
        group.throughput(Throughput::Elements(length as u64));
        for (name, keys, value_count) in cases {
            for remap in [false, true] {
                let lookup: IndexLookup = remap.then(|| {
                    (0..value_count)
                        .map(|index| (index % 7 != 0).then_some(index / 2))
                        .collect()
                });
                let expected = (0..length)
                    .map(|row| {
                        keys.get_value_index_for_key_index(row).and_then(|index| {
                            lookup
                                .as_ref()
                                .map_or(Some(index), |lookup| lookup[index])
                                .map(|index| index as u16)
                        })
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    keys.clone()
                        .into_key_builder::<UInt16Type, _>(&receiver, lookup.clone())
                        .finish()
                        .iter()
                        .collect::<Vec<_>>(),
                    expected,
                );
                common::assert_diagnostics(&diagnostics, &[]);
                group.bench_function(
                    BenchmarkId::new(
                        name,
                        format!("{}_rows_{length}", if remap { "remap" } else { "identity" }),
                    ),
                    |b| {
                        // Match other transform benchmarks: include input clones and output drops.
                        b.iter(|| {
                            black_box(
                                black_box(keys.clone())
                                    .into_key_builder::<UInt16Type, _>(
                                        &receiver,
                                        black_box(lookup.clone()),
                                    )
                                    .finish(),
                            );
                        });
                    },
                );
            }
        }
    }
    group.finish();
}

fn bench_key_builder_overflow(c: &mut Criterion) {
    let length = common::ROWS;
    let cases = [
        (
            "primitive_rare",
            DictionaryKeyArray::from(UInt16Array::from(
                (0..length)
                    .map(|row| {
                        if row % 4096 == 0 {
                            256
                        } else {
                            (row % 256) as u16
                        }
                    })
                    .collect::<Vec<_>>(),
            )),
            None,
        ),
        (
            "primitive_all",
            DictionaryKeyArray::from(UInt16Array::from(vec![256; length])),
            None,
        ),
        (
            "boolean",
            DictionaryKeyArray::BooleanArray {
                data_type: DictionaryKeyType::UInt16,
                values: BooleanArray::from(
                    (0..length)
                        .map(|row| (row % 4 != 0).then_some(row % 2 != 0))
                        .collect::<Vec<_>>(),
                ),
            },
            Some(vec![Some(0), Some(256)]),
        ),
        (
            "unique",
            DictionaryKeyArray::new_unique_values(DictionaryKeyType::UInt16, length),
            None,
        ),
        (
            "single",
            DictionaryKeyArray::SingleValue {
                data_type: DictionaryKeyType::UInt16,
                length,
                value_index: Some(256),
            },
            None,
        ),
    ];
    let diagnostics = RefCell::new(Vec::new());
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let mut group = c.benchmark_group("transform/key_builder_overflow");
    group.throughput(Throughput::Elements(length as u64));
    for (name, keys, lookup) in cases {
        let mut overflows = 0;
        let expected = (0..length)
            .map(|row| {
                keys.get_value_index_for_key_index(row)
                    .and_then(|index| lookup.as_ref().map_or(Some(index), |lookup| lookup[index]))
                    .and_then(|index| {
                        let value = u8::try_from(index).ok();
                        overflows += usize::from(value.is_none());
                        value
                    })
            })
            .collect::<Vec<_>>();
        for (level_name, level) in [
            ("warn", ColumnarEngineDiagnosticLevel::Warn),
            ("error", ColumnarEngineDiagnosticLevel::Error),
        ] {
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
            let receiver = receiver.bind(&expression);
            let output = keys
                .clone()
                .into_key_array::<UInt8Type, _>(&receiver, lookup.clone());
            assert_eq!(output.iter().collect::<Vec<_>>(), expected);
            let warnings = if level == ColumnarEngineDiagnosticLevel::Warn {
                vec![format!(
                    "Encountered {overflows} value(s) which could not be stored due to key overflow"
                )]
            } else {
                vec![]
            };
            common::assert_diagnostics(&diagnostics, &warnings);
            group.bench_function(BenchmarkId::new(name, level_name), |b| {
                b.iter(|| {
                    black_box(
                        black_box(keys.clone())
                            .into_key_builder::<UInt8Type, _>(&receiver, black_box(lookup.clone()))
                            .finish(),
                    );
                    diagnostics.borrow_mut().clear();
                });
            });
        }
    }
    group.finish();
}

fn bench_transform(c: &mut Criterion) {
    // Fixtures and validation are untimed; iterations include clones, drops, and warning cleanup.
    let diagnostics = RefCell::new(Vec::new());
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let receiver = receiver.bind(&expression);
    let cases = common::values_cases();

    let mut group = c.benchmark_group("transform/boolean_values");
    for case in &cases {
        let mut warnings = common::ExpectedWarnings::default();
        let expected = (0..case.values.len())
            .map(|index| {
                common::boolean_transform(&warnings.convert(case.values.get_value_at(index)))
            })
            .collect::<Vec<_>>();
        let mut calls = 0;
        let actual = case
            .values
            .clone()
            .transform_into_boolean(&receiver, |value| {
                calls += 1;
                common::boolean_transform(value)
            });
        assert_eq!(calls, case.values.len());
        assert_eq!(actual.iter().collect::<Vec<_>>(), expected);
        common::assert_diagnostics(&diagnostics, &warnings.finish());

        group.bench_function(BenchmarkId::new(case.name, case.values.len()), |b| {
            b.iter(|| {
                let result = black_box(case.values.clone())
                    .transform_into_boolean(&receiver, common::boolean_transform);
                black_box(result);
                diagnostics.borrow_mut().clear();
            });
        });
    }
    group.finish();

    for deduplicate in [false, true] {
        let name = if deduplicate {
            "transform/set_deduplicate"
        } else {
            "transform/set_identity"
        };
        let mut group = c.benchmark_group(name);
        for case in &cases {
            let mut warnings = common::ExpectedWarnings::default();
            let expected = (0..case.values.len())
                .map(|index| {
                    transform_set_value(
                        &warnings.convert(case.values.get_value_at(index)),
                        deduplicate,
                    )
                })
                .collect::<Vec<_>>();
            let mut calls = 0;
            let (values, lookup) = case.values.clone().transform_into_set(&receiver, |value| {
                calls += 1;
                transform_set_value(value, deduplicate)
            });
            assert_eq!(calls, case.values.len());
            if let Some(lookup) = &lookup {
                assert_eq!(lookup.len(), expected.len());
            }
            for (index, expected) in expected.iter().enumerate() {
                let index = lookup.as_ref().map_or(Some(index), |lookup| lookup[index]);
                let actual = index.map_or(&ValueOrRef::Null, |index| {
                    values.get_index(index).expect("valid transformed index")
                });
                assert_eq!(actual, expected);
            }
            common::assert_diagnostics(&diagnostics, &warnings.finish());

            group.bench_function(BenchmarkId::new(case.name, case.values.len()), |b| {
                b.iter(|| {
                    let result = black_box(case.values.clone())
                        .transform_into_set(&receiver, |value| {
                            transform_set_value(value, deduplicate)
                        });
                    black_box(result);
                    diagnostics.borrow_mut().clear();
                });
            });
        }
        group.finish();
    }

    let mut cases = common::dictionary_cases();
    cases.push(common::DictionaryCase {
        name: "nullable_results",
        dictionary: common::indexed(
            common::ROWS,
            vec![
                ValueOrRef::Integer(0),
                ValueOrRef::Integer(-1),
                ValueOrRef::Integer(1),
                ValueOrRef::Integer(2),
            ]
            .into(),
            4,
            4,
        ),
        threshold: 0,
        reject_null: false,
    });
    for boolean in [true, false] {
        let name = if boolean {
            "transform/dictionary_boolean"
        } else {
            "transform/dictionary_deduplicate"
        };
        let mut group = c.benchmark_group(name);
        for case in &cases {
            let expected = (0..case.dictionary.len())
                .map(|row| {
                    case.dictionary
                        .get_value(row)
                        .expect("convertible numeric fixture")
                })
                .collect::<Vec<_>>();
            if boolean {
                let expected = expected
                    .iter()
                    .map(common::boolean_transform)
                    .collect::<Vec<_>>();
                common::assert_boolean_output(
                    case.dictionary
                        .clone()
                        .transform_into_boolean(&receiver, common::boolean_transform),
                    &expected,
                );
            } else {
                let actual = case
                    .dictionary
                    .clone()
                    .transform_into_any(&receiver, common::deduplicate);
                for (row, value) in expected.iter().enumerate() {
                    assert_eq!(
                        actual.get_value(row).expect("valid transformed row"),
                        common::deduplicate(value)
                    );
                }
            }
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(
                BenchmarkId::new(
                    case.name,
                    format!(
                        "rows_{}_values_{}",
                        case.dictionary.len(),
                        case.dictionary.values().len()
                    ),
                ),
                |b| {
                    b.iter(|| {
                        let input = black_box(case.dictionary.clone());
                        if boolean {
                            black_box(
                                input.transform_into_boolean(&receiver, common::boolean_transform),
                            );
                        } else {
                            black_box(input.transform_into_any(&receiver, common::deduplicate));
                        }
                        diagnostics.borrow_mut().clear();
                    });
                },
            );
        }
        group.finish();
    }
}

fn bench_null_replacements(c: &mut Criterion) {
    fn transform<'a>(value: &ValueOrRef<'a>, replacement: i64) -> ValueOrRef<'a> {
        match value {
            ValueOrRef::Null => ValueOrRef::Integer(replacement),
            value => value.clone(),
        }
    }

    let diagnostics = RefCell::new(Vec::new());
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let mut group = c.benchmark_group("transform/null_replacement");
    for rows in [common::SLICE_ROWS, common::ROWS] {
        for (name, value_count, replacement) in [
            ("primitive_fit", 127, -1),
            ("primitive_overflow", 128, -1),
            ("primitive_existing", 128, 0),
            ("boolean_fit", 2, -1),
        ] {
            let keys = if name == "boolean_fit" {
                DictionaryKeyArray::BooleanArray {
                    data_type: DictionaryKeyType::Int8,
                    values: BooleanArray::from(
                        (0..rows)
                            .map(|row| (row % 4 != 0).then_some(row % 2 != 0))
                            .collect::<Vec<_>>(),
                    ),
                }
            } else {
                Int8Array::from(
                    (0..rows)
                        .map(|row| (row % 4 != 0).then_some((row % value_count) as i8))
                        .collect::<Vec<_>>(),
                )
                .into()
            };
            let dictionary = Dictionary::new(
                keys,
                (0..value_count)
                    .map(|value| ValueOrRef::Integer(value as i64))
                    .collect::<ValueOrRefSet<'_>>()
                    .into(),
            )
            .expect("valid null-replacement fixture");
            for (level_name, level) in [
                ("warn", ColumnarEngineDiagnosticLevel::Warn),
                ("error", ColumnarEngineDiagnosticLevel::Error),
            ] {
                let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                let receiver = receiver.bind(&expression);
                let actual = dictionary
                    .clone()
                    .transform_into_any(&receiver, |value| transform(value, replacement));
                assert_eq!(actual.len(), rows);
                assert_eq!(actual.keys().data_type(), DictionaryKeyType::Int8);
                for row in 0..rows {
                    let original = dictionary.get_value(row).expect("valid source row");
                    assert_eq!(
                        actual.get_value(row),
                        Ok(if name == "primitive_overflow" {
                            original
                        } else {
                            transform(&original, replacement)
                        }),
                    );
                }
                let expected = if name == "primitive_overflow"
                    && level == ColumnarEngineDiagnosticLevel::Warn
                {
                    vec![
                        "Encountered 1 value(s) which could not be stored due to key overflow"
                            .into(),
                    ]
                } else {
                    Vec::new()
                };
                common::assert_diagnostics(&diagnostics, &expected);
                group.throughput(Throughput::Elements(rows as u64));
                group.bench_function(
                    BenchmarkId::new(format!("{name}_{level_name}"), rows),
                    |b| {
                        b.iter(|| {
                            black_box(
                                black_box(dictionary.clone())
                                    .transform_into_any(&receiver, |value| {
                                        transform(value, black_box(replacement))
                                    }),
                            );
                            diagnostics.borrow_mut().clear();
                        });
                    },
                );
            }
        }
    }
    group.finish();
}

fn bench_null_output_transform(c: &mut Criterion) {
    let diagnostics = RefCell::new(Vec::new());
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let receiver = receiver.bind(&expression);
    let mut group = c.benchmark_group("transform/null_output");
    for (name, dictionary) in [
        (
            "indexed",
            common::indexed(common::ROWS, common::integers(16), 16, 0),
        ),
        (
            "nullable_keys",
            common::indexed(common::ROWS, common::integers(16), 16, 4),
        ),
        (
            "boolean_keys",
            Dictionary::new_boolean(
                DictionaryKeyType::Int8,
                BooleanArray::from(
                    (0..common::ROWS)
                        .map(|row| row % 2 != 0)
                        .collect::<Vec<_>>(),
                ),
            ),
        ),
        (
            "implicit_prefix",
            common::implicit(common::SLICE_ROWS, common::integers(common::ROWS)),
        ),
        (
            "implicit_full",
            common::implicit(common::ROWS, common::integers(common::ROWS)),
        ),
    ] {
        let has_null_keys = dictionary
            .keys()
            .nulls()
            .is_some_and(|nulls| nulls.null_count() > 0);
        group.throughput(Throughput::Elements(dictionary.len() as u64));
        for boolean in [false, true] {
            let mut calls = 0;
            if boolean {
                let result = dictionary.clone().transform_into_boolean(&receiver, |_| {
                    calls += 1;
                    None
                });
                let dictionary_transform::BooleanArrayOrValue::Array(values) = result else {
                    panic!("null results must retain an array");
                };
                assert_eq!(values.len(), dictionary.len());
                assert_eq!(values.null_count(), dictionary.len());
            } else {
                let result = dictionary.clone().transform_into_any(&receiver, |_| {
                    calls += 1;
                    ValueOrRef::Null
                });
                assert_eq!(
                    result,
                    Dictionary::new_null(dictionary.keys().data_type(), dictionary.len())
                );
            }
            let stored =
                if !boolean && matches!(dictionary.keys(), DictionaryKeyArray::UniqueValues(_)) {
                    dictionary.len()
                } else {
                    dictionary.values().len()
                };
            assert_eq!(calls, stored + usize::from(has_null_keys));
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(
                BenchmarkId::new(if boolean { "boolean" } else { "any" }, name),
                |b| {
                    b.iter(|| {
                        let dictionary = black_box(dictionary.clone());
                        if boolean {
                            black_box(dictionary.transform_into_boolean(&receiver, |_| None));
                        } else {
                            black_box(
                                dictionary.transform_into_any(&receiver, |_| ValueOrRef::Null),
                            );
                        }
                        diagnostics.borrow_mut().clear();
                    });
                },
            );
        }
    }
    group.finish();
}

fn fallible_deduplicate<'a>(value: &ValueOrRef<'a>) -> Result<ValueOrRef<'a>, ExpressionError> {
    match value {
        ValueOrRef::Integer(value) if *value < 0 => Err(ExpressionError::ValidationFailure(
            QueryLocation::new_fake(),
            "negative transform input".into(),
        )),
        value => Ok(common::deduplicate(value)),
    }
}

fn bench_fallible_transform(c: &mut Criterion) {
    let diagnostics = RefCell::new(Vec::new());
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let receiver = receiver.bind(&expression);
    let mut group = c.benchmark_group("transform/fallible_deduplicate");
    for case in common::dictionary_cases().into_iter().filter(|case| {
        matches!(
            case.name,
            "dense_repeated" | "high_cardinality" | "nullable_keys"
        )
    }) {
        for deferred in [false, true] {
            // Healthy fixtures isolate deferred reporting overhead from error formatting and logging.
            let apply = |input: Dictionary<'static>| {
                if deferred {
                    input.evaluate_into_any(&receiver, fallible_deduplicate)
                } else {
                    input.transform_into_any(&receiver, |value| {
                        fallible_deduplicate(value).unwrap_or_else(|error| {
                            receiver.add_diagnostic_if_enabled(
                                ColumnarEngineDiagnosticLevel::Warn,
                                || error.into_parts().1,
                            );
                            ValueOrRef::Null
                        })
                    })
                }
            };
            let actual = apply(case.dictionary.clone());
            assert_eq!(actual.len(), case.dictionary.len());
            for row in 0..actual.len() {
                assert_eq!(
                    actual.get_value(row).expect("valid transformed row"),
                    common::deduplicate(&case.dictionary.get_value(row).expect("valid input row")),
                );
            }
            common::assert_diagnostics(&diagnostics, &[]);
            group.bench_function(
                BenchmarkId::new(if deferred { "deferred" } else { "immediate" }, case.name),
                |b| {
                    b.iter(|| {
                        black_box(apply(black_box(case.dictionary.clone())));
                        diagnostics.borrow_mut().clear();
                    });
                },
            );
        }
    }
    group.finish();
}

fn evaluate_length_with_full_error<'a>(
    value: &ValueOrRef<'a>,
) -> Result<ValueOrRef<'a>, ExpressionError> {
    match value {
        ValueOrRef::String(value) => Ok(ValueOrRef::Integer(value.char_len() as i64)),
        ValueOrRef::Map(value) => Ok(ValueOrRef::Integer(value.as_map_value().len() as i64)),
        ValueOrRef::Array(value) => Ok(ValueOrRef::Integer(value.as_array_value().len() as i64)),
        value => Err(ExpressionError::TypeMismatch(
            QueryLocation::new_fake(),
            format!(
                "Cannot calculate the length of '{}' input",
                value.get_value_type()
            ),
        )),
    }
}

fn bench_length_transform(c: &mut Criterion) {
    eprintln!(
        "Length callback result sizes: rich={}, compact={}",
        std::mem::size_of::<Result<ValueOrRef<'_>, ExpressionError>>(),
        std::mem::size_of::<Result<ValueOrRef<'_>, LengthError>>(),
    );
    let diagnostics = RefCell::new(Vec::new());
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let receiver = receiver.bind(&expression);
    let mut group = c.benchmark_group("transform/length");
    for (name, stored, nullable) in [
        ("dense", 16, false),
        ("large", common::ROWS, false),
        ("nullable", 16, true),
    ] {
        let strings = StringArray::from_iter_values(
            (0..stored).map(|index| format!("length benchmark value {index}")),
        );
        let dictionary = common::indexed(
            common::ROWS,
            (&strings).into(),
            stored,
            if nullable { 4 } else { 0 },
        );
        for compact in [false, true] {
            let apply = |input: Dictionary<'static>| {
                if compact {
                    input.evaluate_into_any(&receiver, evaluate_length)
                } else {
                    input.evaluate_into_any(&receiver, evaluate_length_with_full_error)
                }
            };
            let actual = apply(dictionary.clone());
            assert_eq!(actual.len(), dictionary.len());
            assert_eq!(actual.keys().data_type(), dictionary.keys().data_type());
            for row in 0..dictionary.len() {
                let expected = match dictionary.get_value(row).expect("valid string fixture") {
                    ValueOrRef::String(value) => ValueOrRef::Integer(value.char_len() as i64),
                    ValueOrRef::Null => ValueOrRef::Null,
                    other => panic!("unexpected length input: {other:?}"),
                };
                assert_eq!(
                    actual.get_value(row).expect("valid length result"),
                    expected
                );
            }
            let expected_warnings = if nullable {
                vec!["Cannot calculate the length of 'Null' input".into()]
            } else {
                vec![]
            };
            common::assert_diagnostics(&diagnostics, &expected_warnings);
            group.bench_function(
                BenchmarkId::new(if compact { "compact" } else { "rich" }, name),
                |b| {
                    b.iter(|| {
                        black_box(apply(black_box(dictionary.clone())));
                        diagnostics.borrow_mut().clear();
                    });
                },
            );
        }
    }
    group.finish();
}

fn bench_callback_failures(c: &mut Criterion) {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(Vec::new());
    let mut group = c.benchmark_group("transform/callback_failures");
    group.throughput(Throughput::Elements(common::ROWS as u64));
    for (name, stride) in [("none", 0), ("half", 2), ("all", 1)] {
        let inputs = (0..common::ROWS)
            .map(|row| {
                let value = i64::try_from(row).expect("fixture row fits i64");
                if stride != 0 && row % stride == 0 {
                    -value - 1
                } else {
                    value
                }
            })
            .collect::<Vec<_>>();
        let dictionary = common::indexed(
            common::ROWS,
            Int64Array::from(inputs.clone()).into(),
            common::ROWS,
            0,
        );
        let transform = |value: &ValueOrRef<'_>| match value {
            ValueOrRef::Integer(value) if *value < 0 => Err("negative transform input"),
            ValueOrRef::Integer(value) => Ok(ValueOrRef::Integer(*value)),
            value => panic!("unexpected callback fixture: {value:?}"),
        };
        let failures = inputs.iter().filter(|value| **value < 0).count();
        for (level_name, level) in [
            ("enabled", ColumnarEngineDiagnosticLevel::Warn),
            ("disabled", ColumnarEngineDiagnosticLevel::Error),
        ] {
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
            let receiver = receiver.bind(&expression);
            let actual = dictionary.clone().evaluate_into_any(&receiver, transform);
            assert_eq!(actual.len(), inputs.len());
            assert_eq!(actual.keys().data_type(), dictionary.keys().data_type());
            for (row, value) in inputs.iter().enumerate() {
                assert_eq!(
                    actual.get_value(row),
                    Ok(if *value < 0 {
                        ValueOrRef::Null
                    } else {
                        ValueOrRef::Integer(*value)
                    }),
                );
            }
            let warnings = if level == ColumnarEngineDiagnosticLevel::Warn {
                vec!["negative transform input".into(); failures]
            } else {
                vec![]
            };
            common::assert_diagnostics(&diagnostics, &warnings);
            group.bench_function(BenchmarkId::new(name, level_name), |b| {
                b.iter(|| {
                    black_box(
                        black_box(dictionary.clone()).evaluate_into_any(&receiver, transform),
                    );
                    diagnostics.borrow_mut().clear();
                });
            });
        }
    }
    group.finish();
}

fn bench_warning_filtering(c: &mut Criterion) {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let mut group = c.benchmark_group("transform/warning_filter");
    for (name, invalid, referenced) in [
        ("healthy", false, 16),
        ("unused_failure", true, 15),
        ("referenced_failure", true, 16),
    ] {
        let values = UInt64Array::from(
            (0..16)
                .map(|index| {
                    if invalid && index == 15 {
                        u64::MAX
                    } else {
                        index
                    }
                })
                .collect::<Vec<_>>(),
        );
        let dictionary = common::indexed(common::ROWS, (&values).into(), referenced, 0);
        let expected = (0..common::ROWS)
            .map(|row| {
                let index = row % referenced;
                if invalid && index == 15 {
                    ValueOrRef::Null
                } else {
                    ValueOrRef::Integer(index as i64)
                }
            })
            .collect::<Vec<_>>();
        let logical = |value: &ValueOrRef<'_>| {
            Ok(match value {
                ValueOrRef::Null => None,
                value => common::boolean_transform(value),
            })
        };
        let compare = |value: &ValueOrRef<'_>| Ok(common::compare_number(value, 8));
        for operation in ["general", "logical", "comparison"] {
            for (level_name, level) in [
                ("enabled", ColumnarEngineDiagnosticLevel::Warn),
                ("disabled", ColumnarEngineDiagnosticLevel::Error),
            ] {
                let diagnostics = RefCell::new(Vec::new());
                let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                let receiver = receiver.bind(&expression);
                match operation {
                    "general" => {
                        let actual = dictionary
                            .clone()
                            .transform_into_any(&receiver, Clone::clone);
                        assert_eq!(actual.len(), expected.len());
                        assert_eq!(actual.keys().data_type(), dictionary.keys().data_type());
                        for (row, expected) in expected.iter().enumerate() {
                            assert_eq!(actual.get_value(row).as_ref(), Ok(expected));
                        }
                    }
                    "logical" => common::assert_boolean_output(
                        dictionary.clone().evaluate_into_boolean(&receiver, logical),
                        &expected
                            .iter()
                            .map(|value| logical(value).expect("infallible fixture"))
                            .collect::<Vec<_>>(),
                    ),
                    "comparison" => common::assert_boolean_output(
                        dictionary.clone().compare_into_boolean(&receiver, compare),
                        &expected
                            .iter()
                            .map(|value| Some(compare(value).expect("infallible fixture")))
                            .collect::<Vec<_>>(),
                    ),
                    _ => unreachable!("known benchmark operation"),
                }
                let warnings = if invalid && referenced == 16 && level_name == "enabled" {
                    vec![
                        "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'"
                            .into(),
                    ]
                } else {
                    vec![]
                };
                common::assert_diagnostics(&diagnostics, &warnings);
                group.bench_function(
                    BenchmarkId::new(operation, format!("{name}/{level_name}")),
                    |b| {
                        b.iter(|| {
                            let input = black_box(dictionary.clone());
                            match operation {
                                "general" => {
                                    black_box(input.transform_into_any(&receiver, Clone::clone));
                                }
                                "logical" => {
                                    black_box(input.evaluate_into_boolean(&receiver, logical));
                                }
                                "comparison" => {
                                    black_box(input.compare_into_boolean(&receiver, compare));
                                }
                                _ => unreachable!("known benchmark operation"),
                            }
                            diagnostics.borrow_mut().clear();
                        });
                    },
                );
            }
        }
    }
    group.finish();
}

mod benches {
    use super::*;

    criterion_group!(
        name = benches;
        config = Criterion::default();
        targets = bench_transform, bench_null_output_transform, bench_fallible_transform,
            bench_length_transform, bench_callback_failures, bench_warning_filtering, bench_key_builder,
            bench_key_builder_overflow, bench_null_replacements
    );
}

criterion_main!(benches::benches);
