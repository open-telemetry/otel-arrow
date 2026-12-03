// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

// Compile the library here to reach private kernels without widening its API.
#[allow(dead_code, unused_imports)]
mod benchmark_engine {
    include!("../src/lib.rs");
}

use benchmark_engine::*;

use std::{cell::RefCell, collections::HashMap, hint::black_box};

use arrow::array::{BooleanArray, Int64Array, StringArray, UInt64Array};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_contrib_data_engine_expressions::{
    AsValue, EqualToLogicalExpression, ExpressionError, LogicalExpression, NullScalarExpression,
    PipelineExpression, QueryLocation, Value,
};

mod common;

fn bench_compare(c: &mut Criterion) {
    // Fixtures and validation are untimed; iterations include clones, drops, and warning cleanup.
    let diagnostics = RefCell::new(Vec::new());
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let receiver = receiver.bind(&expression);
    let mut cases = common::dictionary_cases();
    for (name, null_stride) in [("word_boundary", 0), ("word_boundary_nullable_keys", 4)] {
        cases.push(common::DictionaryCase {
            name,
            dictionary: common::indexed(65, common::integers(16), 16, null_stride),
            threshold: 8,
            reject_null: false,
        });
    }
    for (name, stride) in [
        ("conversion_none", 0),
        ("conversion_rare", 4096),
        ("conversion_half", 2),
        ("conversion_all", 1),
    ] {
        cases.push(common::DictionaryCase {
            name,
            dictionary: common::indexed(
                common::ROWS,
                common::unsigned(common::ROWS, stride),
                common::ROWS,
                0,
            ),
            threshold: 32_768,
            reject_null: false,
        });
    }
    for (name, referenced, null_stride, reject_null) in [
        ("unused_failure", 1, 0, false),
        ("referenced_failure", 2, 0, false),
        ("conversion_and_comparison_failure", 2, 0, true),
        ("null_key_and_conversion_failure", 2, 4, true),
    ] {
        cases.push(common::DictionaryCase {
            name,
            dictionary: common::indexed(
                common::ROWS,
                DictionaryValueArray::from(&UInt64Array::from(vec![0, u64::MAX])),
                referenced,
                null_stride,
            ),
            threshold: 1,
            reject_null,
        });
    }
    cases.push(common::DictionaryCase {
        name: "sparse_conversion_failure",
        dictionary: common::indexed(
            common::SLICE_ROWS,
            common::unsigned(common::ROWS, 4096),
            16,
            0,
        ),
        threshold: 8,
        reject_null: false,
    });
    cases.push(common::DictionaryCase {
        name: "timestamp_conversion_failure",
        dictionary: common::indexed(common::ROWS, common::timestamps(16, 16), 16, 0),
        threshold: 8,
        reject_null: false,
    });
    for (name, rows, referenced) in [
        ("sparse_nullable_values", common::SLICE_ROWS, 16),
        (
            "sparse_nullable_high_cardinality",
            common::ROWS / 8,
            common::ROWS / 8,
        ),
    ] {
        let values = Int64Array::from(
            (0..common::ROWS)
                .map(|index| {
                    (index % 4 != 0).then(|| i64::try_from(index).expect("fixture index fits i64"))
                })
                .collect::<Vec<_>>(),
        );
        cases.push(common::DictionaryCase {
            name,
            dictionary: common::indexed(rows, DictionaryValueArray::from(&values), referenced, 0),
            threshold: i64::try_from(referenced / 2).expect("fixture threshold fits i64"),
            reject_null: false,
        });
    }

    let mut group = c.benchmark_group("compare/numeric");
    for case in &cases {
        let compare = |value: &ValueOrRef<'_>| {
            if case.reject_null && matches!(value, ValueOrRef::Null) {
                Err(ExpressionError::TypeMismatch(
                    QueryLocation::new_fake(),
                    "benchmark null comparison failed".into(),
                ))
            } else {
                Ok(common::compare_number(value, case.threshold))
            }
        };
        let (expected, warnings) = common::expected_comparison(&case.dictionary, compare);
        common::assert_boolean_output(
            case.dictionary
                .clone()
                .compare_into_boolean(&receiver, compare),
            &expected,
        );
        common::assert_diagnostics(&diagnostics, &warnings);
        group.throughput(Throughput::Elements(case.dictionary.len() as u64));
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
                    let result =
                        black_box(case.dictionary.clone()).compare_into_boolean(&receiver, compare);
                    black_box(result);
                    diagnostics.borrow_mut().clear();
                });
            },
        );
    }
    group.finish();

    let location = QueryLocation::new_fake();
    let haystack = String::from("value7");
    let mut group = c.benchmark_group("compare/regex");
    for (name, rows, stored, referenced, invalid, precompiled) in [
        ("cached_dense", common::ROWS, 16, 16, false, false),
        (
            "cached_sparse",
            common::SLICE_ROWS,
            common::ROWS,
            16,
            false,
            false,
        ),
        ("precompiled_dense", common::ROWS, 16, 16, false, true),
        (
            "cache_churn_128_patterns",
            common::ROWS,
            128,
            128,
            false,
            false,
        ),
        ("invalid_referenced", common::ROWS, 16, 16, true, false),
        ("invalid_unreferenced", common::ROWS, 16, 1, true, false),
    ] {
        let patterns = (0..stored)
            .map(|index| {
                if invalid && index == stored - 1 {
                    "[".to_owned()
                } else {
                    format!("^value{index}$")
                }
            })
            .collect::<Vec<_>>();
        let values = if precompiled {
            patterns
                .iter()
                .map(|pattern| {
                    ValueOrRef::Regex(RegexValueOrRef::new_owned(
                        regex::Regex::new(pattern).expect("valid compiled fixture pattern"),
                    ))
                })
                .collect::<Vec<_>>()
                .into()
        } else {
            DictionaryValueArray::from(&StringArray::from(patterns))
        };
        let dictionary = common::indexed(rows, values, referenced, 0);
        let compare = |value: &ValueOrRef<'_>| {
            Value::matches(&location, &Value::String(&haystack), &value.to_value())
        };
        let (expected, warnings) = common::expected_comparison(&dictionary, compare);
        // Validation also primes the thread-local cache for cached and invalid-pattern cases.
        common::assert_boolean_output(
            dictionary.clone().compare_into_boolean(&receiver, compare),
            &expected,
        );
        common::assert_diagnostics(&diagnostics, &warnings);
        group.throughput(Throughput::Elements(rows as u64));
        group.bench_function(
            BenchmarkId::new(name, format!("rows_{rows}_values_{stored}")),
            |b| {
                b.iter(|| {
                    let result =
                        black_box(dictionary.clone()).compare_into_boolean(&receiver, compare);
                    black_box(result);
                    diagnostics.borrow_mut().clear();
                });
            },
        );
    }
    group.finish();
}

fn bench_compare_dictionaries(c: &mut Criterion) {
    #[derive(Clone, Copy)]
    enum PairLayout {
        Implicit,
        Indexed,
        Independent,
        ConstantLeft,
        ConstantBoth,
    }

    let pipeline = PipelineExpression::default();
    let expression = LogicalExpression::EqualTo(EqualToLogicalExpression::new(
        QueryLocation::new_fake(),
        common::source("left"),
        common::source("right"),
        false,
    ));
    let mut group = c.benchmark_group("compare/dictionary");
    group.throughput(Throughput::Elements(common::ROWS as u64));
    for (name, nullable, layout, stored, referenced) in [
        (
            "implicit_non_null",
            false,
            PairLayout::Implicit,
            common::ROWS,
            common::ROWS,
        ),
        (
            "implicit_nullable",
            true,
            PairLayout::Implicit,
            common::ROWS,
            common::ROWS,
        ),
        (
            "indexed_non_null",
            false,
            PairLayout::Indexed,
            common::ROWS,
            common::ROWS,
        ),
        (
            "indexed_nullable",
            true,
            PairLayout::Indexed,
            common::ROWS,
            common::ROWS,
        ),
        ("repeated_pairs", false, PairLayout::Indexed, 16, 16),
        ("independent_pairs", false, PairLayout::Independent, 16, 16),
        (
            "retained_repeated_pairs",
            false,
            PairLayout::Indexed,
            common::ROWS,
            16,
        ),
        ("constant_left", false, PairLayout::ConstantLeft, 16, 16),
        ("constant_pairs", false, PairLayout::ConstantBoth, 1, 1),
        ("constant_null_pairs", true, PairLayout::ConstantBoth, 1, 1),
    ] {
        let dictionary = |null_remainder: usize, subtract: bool| {
            if matches!(layout, PairLayout::ConstantBoth)
                || (matches!(layout, PairLayout::ConstantLeft) && !subtract)
            {
                if nullable && subtract {
                    return Dictionary::new_null(DictionaryKeyType::Int32, common::ROWS);
                }
                return Dictionary::new_scalar(
                    DictionaryKeyType::Int32,
                    common::ROWS,
                    ValueOrRef::Integer(1),
                );
            }
            let values = Int64Array::from(
                (0..=stored)
                    .map(|row| {
                        (!nullable || row % 4 != null_remainder).then(|| {
                            i64::try_from(row).expect("fixture index fits i64")
                                - i64::from(subtract && row % 4 == 3)
                        })
                    })
                    .collect::<Vec<_>>(),
            )
            .slice(1, stored);
            let values = DictionaryValueArray::from(&values);
            if matches!(layout, PairLayout::Implicit) {
                Dictionary::new_unique_values(DictionaryKeyType::Int32, values)
            } else if matches!(layout, PairLayout::Independent) && subtract {
                let keys = Int64Array::from(
                    (0..common::ROWS)
                        .map(|row| {
                            i64::try_from((row / referenced) % referenced)
                                .expect("fixture index fits i64")
                        })
                        .collect::<Vec<_>>(),
                );
                Dictionary::new(keys.into(), values).expect("valid independent fixture")
            } else {
                common::indexed(common::ROWS, values, referenced, 0)
            }
        };
        let records = test_helpers::TestRecords::new().with_values(HashMap::from([
            ("left".into(), dictionary(0, false)),
            ("right".into(), dictionary(2, true)),
        ]));
        let diagnostics = RefCell::new(Vec::new());
        let context = execution_context::ExecutionContext::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
            &pipeline,
            Some(records),
        );
        let expected = (0..common::ROWS)
            .map(|row| {
                if matches!(layout, PairLayout::ConstantBoth) {
                    return Some(!nullable);
                }
                let left_index = row % referenced + 1;
                let right_index = if matches!(layout, PairLayout::Independent) {
                    (row / referenced) % referenced + 1
                } else {
                    left_index
                };
                let left = if matches!(layout, PairLayout::ConstantLeft) {
                    1
                } else {
                    left_index
                };
                let right = right_index - usize::from(right_index % 4 == 3);
                Some((!nullable || (left_index % 4 != 0 && right_index % 4 != 2)) && left == right)
            })
            .collect::<Vec<_>>();
        common::assert_logical_output(
            logical_expressions::execute_logical_expression(&context, &expression),
            &expected,
        );
        common::assert_diagnostics(&diagnostics, &[]);
        group.bench_function(BenchmarkId::new(name, common::ROWS), |b| {
            b.iter(|| {
                black_box(logical_expressions::execute_logical_expression(
                    black_box(&context),
                    black_box(&expression),
                ));
                diagnostics.borrow_mut().clear();
            });
        });
    }
    group.finish();
}

fn bench_compare_boolean_keys(c: &mut Criterion) {
    let pipeline = PipelineExpression::default();
    let expression = LogicalExpression::EqualTo(EqualToLogicalExpression::new(
        QueryLocation::new_fake(),
        common::source("left"),
        common::source("right"),
        false,
    ));
    let mut group = c.benchmark_group("compare/boolean_keys");
    for rows in [0, 1, 65, common::ROWS] {
        for nullable in [false, true] {
            for integers in [false, true] {
                let key_index = |row: usize, right: bool| {
                    let index = if right { (row / 3) % 3 } else { row % 3 };
                    if nullable && index == 2 {
                        None
                    } else {
                        Some(index % 2)
                    }
                };
                let dictionary = |right: bool| {
                    let keys = BooleanArray::from(
                        (0..=rows)
                            .map(|row| key_index(row, right).map(|index| index != 0))
                            .collect::<Vec<_>>(),
                    )
                    .slice(1, rows);
                    let values = if integers {
                        DictionaryValueArray::from(&Int64Array::from(if right {
                            vec![3, 1]
                        } else {
                            vec![1, 3]
                        }))
                    } else {
                        DictionaryValueArray::Boolean
                    };
                    Dictionary::new(
                        DictionaryKeyArray::BooleanArray {
                            data_type: DictionaryKeyType::Int8,
                            values: keys,
                        },
                        values,
                    )
                    .expect("valid Boolean-key dictionary")
                };
                let records = test_helpers::TestRecords::new().with_values(HashMap::from([
                    ("left".into(), dictionary(false)),
                    ("right".into(), dictionary(true)),
                ]));
                let diagnostics = RefCell::new(Vec::new());
                let context = execution_context::ExecutionContext::new(
                    ColumnarEngineDiagnosticLevel::Warn,
                    &diagnostics,
                    &pipeline,
                    Some(records),
                );
                let expected = (1..=rows)
                    .map(|row| {
                        Some(match (key_index(row, false), key_index(row, true)) {
                            (None, None) => true,
                            (Some(left), Some(right)) => (left == right) != integers,
                            _ => false,
                        })
                    })
                    .collect::<Vec<_>>();
                common::assert_logical_output(
                    logical_expressions::execute_logical_expression(&context, &expression),
                    &expected,
                );
                common::assert_diagnostics(&diagnostics, &[]);
                group.throughput(Throughput::Elements(rows as u64));
                group.bench_function(
                    BenchmarkId::new(
                        format!(
                            "{}{}",
                            if integers { "integers" } else { "booleans" },
                            if nullable { "_nullable" } else { "" }
                        ),
                        rows,
                    ),
                    |b| {
                        b.iter(|| {
                            black_box(logical_expressions::execute_logical_expression(
                                black_box(&context),
                                black_box(&expression),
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

mod benches {
    use super::*;

    criterion_group!(
        name = benches;
        config = Criterion::default();
        targets = bench_compare, bench_compare_dictionaries, bench_compare_boolean_keys
    );
}

criterion_main!(benches::benches);
