// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

// Compile the library here to reach private kernels without widening its API.
#[allow(dead_code, unused_imports)]
mod benchmark_engine {
    include!("../src/lib.rs");
}

use benchmark_engine::*;

use std::{cell::RefCell, collections::HashMap, hint::black_box};

use arrow::array::BooleanArray;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_contrib_data_engine_expressions::{
    AndLogicalExpression, BooleanScalarExpression, LogicalExpression, NullScalarExpression,
    OrLogicalExpression, PipelineExpression, QueryLocation, ScalarExpression,
    StaticScalarExpression,
};

mod common;

fn operand(name: &str, scalar: Option<Option<bool>>) -> LogicalExpression {
    LogicalExpression::Scalar(match scalar {
        None => common::source(name),
        Some(Some(value)) => ScalarExpression::Static(StaticScalarExpression::Boolean(
            BooleanScalarExpression::new(QueryLocation::new_fake(), value),
        )),
        Some(None) => ScalarExpression::Static(StaticScalarExpression::Null(
            NullScalarExpression::new(QueryLocation::new_fake()),
        )),
    })
}

fn bench_logical(c: &mut Criterion) {
    let pipeline = PipelineExpression::default();
    for is_and in [true, false] {
        let mut group = c.benchmark_group(if is_and { "logical/and" } else { "logical/or" });
        for rows in [65, common::ROWS] {
            group.throughput(Throughput::Elements(rows as u64));
            for (name, nullable, left_scalar, right_scalar) in [
                ("arrays_non_null", false, None, None),
                ("arrays_nullable", true, None, None),
                ("null_left", false, Some(None), None),
                ("null_right", false, None, Some(None)),
                ("null_left_nullable", true, Some(None), None),
                ("null_right_nullable", true, None, Some(None)),
                ("true_left", false, Some(Some(true)), None),
                ("false_left", false, Some(Some(false)), None),
            ] {
                let left = BooleanArray::from(
                    (0..=rows)
                        .map(|row| (!nullable || row % 4 != 0).then_some(row % 2 == 0))
                        .collect::<Vec<_>>(),
                )
                .slice(1, rows);
                let right = BooleanArray::from(
                    (0..=rows)
                        .map(|row| (!nullable || row % 5 != 0).then_some(row % 3 == 0))
                        .collect::<Vec<_>>(),
                )
                .slice(1, rows);
                let expected = left
                    .iter()
                    .zip(right.iter())
                    .map(|(left, right)| {
                        let left = left_scalar.unwrap_or(left);
                        let right = right_scalar.unwrap_or(right);
                        if is_and {
                            match (left, right) {
                                (Some(false), _) | (_, Some(false)) => Some(false),
                                (Some(true), Some(true)) => Some(true),
                                _ => None,
                            }
                        } else {
                            match (left, right) {
                                (Some(true), _) | (_, Some(true)) => Some(true),
                                (Some(false), Some(false)) => Some(false),
                                _ => None,
                            }
                        }
                    })
                    .collect::<Vec<_>>();
                let expression = if is_and {
                    LogicalExpression::And(AndLogicalExpression::new(
                        QueryLocation::new_fake(),
                        operand("left", left_scalar),
                        operand("right", right_scalar),
                    ))
                } else {
                    LogicalExpression::Or(OrLogicalExpression::new(
                        QueryLocation::new_fake(),
                        operand("left", left_scalar),
                        operand("right", right_scalar),
                    ))
                };
                let records = test_helpers::TestRecords::new().with_values(HashMap::from([
                    (
                        "left".into(),
                        Dictionary::new_boolean(DictionaryKeyType::Int32, left),
                    ),
                    (
                        "right".into(),
                        Dictionary::new_boolean(DictionaryKeyType::Int32, right),
                    ),
                ]));
                let diagnostics = RefCell::new(Vec::new());
                let context = execution_context::ExecutionContext::new(
                    ColumnarEngineDiagnosticLevel::Warn,
                    &diagnostics,
                    &pipeline,
                    Some(records),
                );
                common::assert_logical_output(
                    logical_expressions::execute_logical_expression(&context, &expression),
                    &expected,
                );
                common::assert_diagnostics(&diagnostics, &[]);
                group.bench_function(BenchmarkId::new(name, rows), |b| {
                    b.iter(|| {
                        black_box(logical_expressions::execute_logical_expression(
                            black_box(&context),
                            black_box(&expression),
                        ));
                        diagnostics.borrow_mut().clear();
                    });
                });
            }
        }
        group.finish();
    }
}

mod benches {
    use super::*;

    criterion_group!(
        name = benches;
        config = Criterion::default();
        targets = bench_logical
    );
}

criterion_main!(benches::benches);
