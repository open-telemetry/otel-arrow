// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

// Compile the library here to reach private kernels without widening its API.
#[allow(dead_code, unused_imports)]
mod benchmark_engine {
    include!("../src/lib.rs");
}

use benchmark_engine::*;

use std::{cell::RefCell, collections::HashMap, hint::black_box};

use arrow::array::StringArray;
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use otel_arrow_contrib_data_engine_expressions::{
    BooleanScalarExpression, LogicalExpression, NullScalarExpression, PipelineExpression,
    QueryLocation, ScalarExpression, StaticScalarExpression, StringScalarExpression,
};

mod common;

fn bench_logical_cast(c: &mut Criterion) {
    let pipeline = PipelineExpression::default();
    let expression = LogicalExpression::Scalar(common::source("flag"));
    let mut group = c.benchmark_group("logical/cast_boolean");
    for (name, rows, stored, referenced, null_stride, invalid) in [
        ("dense", common::ROWS, 16, 16, 0, false),
        ("nullable_keys", common::ROWS, 16, 16, 4, false),
        (
            "high_cardinality",
            common::ROWS,
            common::ROWS,
            common::ROWS,
            0,
            false,
        ),
        (
            "sparse_retained",
            common::SLICE_ROWS,
            common::ROWS,
            16,
            0,
            false,
        ),
        ("unused_failure", common::ROWS, 16, 1, 0, true),
        ("referenced_failure", common::ROWS, 16, 16, 0, true),
        (
            "sparse_unused_failure",
            common::SLICE_ROWS,
            common::ROWS,
            16,
            0,
            true,
        ),
        ("empty_retained", 0, 16, 1, 0, true),
    ] {
        let values = StringArray::from(
            (0..stored)
                .map(|index| {
                    if invalid && index == stored - 1 {
                        "invalid"
                    } else if index % 2 == 0 {
                        "true"
                    } else {
                        "false"
                    }
                })
                .collect::<Vec<_>>(),
        );
        let dictionary = common::indexed(
            rows,
            DictionaryValueArray::from(&values),
            referenced,
            null_stride,
        );
        let expected = (0..rows)
            .map(|row| {
                dictionary
                    .get_value_index(row)
                    .and_then(|index| (!(invalid && index == stored - 1)).then_some(index % 2 == 0))
            })
            .collect::<Vec<_>>();
        let warnings = if rows > 0 && invalid && referenced == stored {
            vec!["Value of 'String' type returned by scalar expression could not be converted to bool".to_owned()]
        } else {
            Vec::new()
        };
        let records = test_helpers::TestRecords::new()
            .with_values(HashMap::from([("flag".into(), dictionary)]));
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
        common::assert_diagnostics(&diagnostics, &warnings);
        group.bench_function(
            BenchmarkId::new(name, format!("rows_{rows}_values_{stored}")),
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
    group.finish();
}

fn bench_scalar_logical_cast(c: &mut Criterion) {
    let pipeline = PipelineExpression::default();
    let mut group = c.benchmark_group("logical/cast_scalar");
    for (name, value, expected) in [
        (
            "boolean",
            StaticScalarExpression::Boolean(BooleanScalarExpression::new(
                QueryLocation::new_fake(),
                true,
            )),
            Some(true),
        ),
        (
            "null",
            StaticScalarExpression::Null(NullScalarExpression::new(QueryLocation::new_fake())),
            None,
        ),
        (
            "string",
            StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                "true",
            )),
            Some(true),
        ),
        (
            "invalid_string",
            StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                "invalid",
            )),
            None,
        ),
    ] {
        let expression = LogicalExpression::Scalar(ScalarExpression::Static(value));
        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            let diagnostics = RefCell::new(Vec::new());
            let context = execution_context::ExecutionContext::new(
                level,
                &diagnostics,
                &pipeline,
                Some(test_helpers::TestRecords::new()),
            );
            common::assert_logical_output(
                logical_expressions::execute_logical_expression(&context, &expression),
                &[expected],
            );
            let warnings = if name == "invalid_string"
                && level == ColumnarEngineDiagnosticLevel::Warn
            {
                vec!["Value of 'String' type returned by scalar expression could not be converted to bool".to_owned()]
            } else {
                Vec::new()
            };
            common::assert_diagnostics(&diagnostics, &warnings);
            group.bench_function(BenchmarkId::new(name, level.get_name()), |b| {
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

mod benches {
    use super::*;

    criterion_group!(
        name = benches;
        config = Criterion::default();
        targets = bench_logical_cast, bench_scalar_logical_cast
    );
}

criterion_main!(benches::benches);
