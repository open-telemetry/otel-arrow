// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Save a local baseline with
//! `cargo bench -p otel-arrow-contrib-data-engine-columnar --bench merge -- --save-baseline merge-initial`.
//! Replace `--save-baseline` with `--baseline` to compare future changes.

// Compile the library here to reach private kernels without widening its API.
#[allow(dead_code, unused_imports)]
mod benchmark_engine {
    include!("../src/lib.rs");
}

use benchmark_engine::*;

use std::{cell::RefCell, hint::black_box};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use otel_arrow_contrib_data_engine_expressions::*;

mod common;

// Keep the callback cheap so the measurements emphasize tuple lookup and output construction.
fn combine<'a>(inputs: [ValueOrRef<'a>; 3]) -> ValueOrRef<'a> {
    match inputs {
        [
            ValueOrRef::Integer(source),
            ValueOrRef::Integer(start),
            ValueOrRef::Integer(length),
        ] => ValueOrRef::Integer(source * 32 + start + length),
        _ => ValueOrRef::Null,
    }
}

fn bench_merge(c: &mut Criterion) {
    let diagnostics = RefCell::new(Vec::new());
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let receiver = receiver.bind(&expression);
    let mut group = c.benchmark_group("merge/three_inputs");
    for rows in [common::SLICE_ROWS, common::ROWS] {
        let starts = common::indexed(rows, common::integers(7), 7, 0);
        let length = Dictionary::new_scalar(DictionaryKeyType::Int32, rows, ValueOrRef::Integer(3));
        group.throughput(Throughput::Elements(rows as u64));
        for (name, source, cardinality, failure_stride) in [
            (
                "indexed_repeated",
                common::indexed(rows, common::integers(4), 4, 0),
                4,
                0,
            ),
            (
                "indexed_distinct",
                common::indexed(rows, common::integers(rows), rows, 0),
                rows,
                0,
            ),
            (
                "implicit_distinct",
                common::implicit(rows, common::integers(rows)),
                rows,
                0,
            ),
            (
                "indexed_repeated_arrow_failures",
                common::indexed(rows, common::unsigned(4, 2), 4, 0),
                4,
                2,
            ),
        ] {
            let inputs = [source, starts.clone(), length.clone()];
            let output = dictionary_merge::merge(&receiver, inputs.clone(), combine);
            assert_eq!(output.len(), rows);
            for row in 0..rows {
                let source = row % cardinality;
                let expected = if failure_stride != 0 && source % failure_stride == 0 {
                    ValueOrRef::Null
                } else {
                    ValueOrRef::Integer((source * 32 + row % 7 + 3) as i64)
                };
                assert_eq!(Ok(expected), output.get_value(row), "{name}, row {row}");
            }
            if failure_stride == 0 {
                common::assert_diagnostics(&diagnostics, &[]);
            } else {
                common::assert_diagnostics(
                    &diagnostics,
                    &[
                        "Encountered 2 UInt64 value(s) which could not be converted into 'Integer'"
                            .into(),
                    ],
                );
            }
            drop(output);

            group.bench_function(BenchmarkId::new(name, rows), |b| {
                b.iter(|| {
                    black_box(dictionary_merge::merge(
                        &receiver,
                        black_box(inputs.clone()),
                        combine,
                    ));
                    diagnostics.borrow_mut().clear();
                });
            });
        }
    }
    group.finish();
}

criterion_group!(benches, bench_merge);
criterion_main!(benches);
