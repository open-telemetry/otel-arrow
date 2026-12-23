// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::hash_map::Entry;

use ahash::{AHashMap, AHashSet, RandomState};
use arrow::{array::*, datatypes::*};
use indexmap::IndexMap;

use crate::*;

#[derive(Clone)]
struct Evaluation {
    result_index: Option<usize>,
    failure: Option<(usize, String)>,
    failure_group: Option<usize>,
}

fn register_failure(
    evaluation: &mut Evaluation,
    reported_failures: &mut IndexMap<(usize, String), usize>,
    reported_failure_counts: &mut Vec<usize>,
) {
    if let Some((level, message)) = evaluation.failure.take() {
        let group = match reported_failures.entry((level, message)) {
            indexmap::map::Entry::Occupied(entry) => *entry.get(),
            indexmap::map::Entry::Vacant(entry) => {
                let group = reported_failure_counts.len();
                reported_failure_counts.push(0);
                entry.insert(group);
                group
            }
        };
        evaluation.failure_group = Some(group);
    }
}

/// Evaluates each referenced tuple of value indexes once. Missing keys and
/// failed Arrow conversions are passed to the evaluator as nulls unless the
/// evaluator opts to propagate conversion failures directly.
/// Callback failures are aggregated by severity and message, counting affected rows.
pub(crate) fn merge<'a, TDiagnostics, FMerge, TResult, const COUNT: usize>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    values: [Dictionary<'a>; COUNT],
    merge: FMerge,
) -> Dictionary<'a>
where
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    FMerge: FnMut([ValueOrRef<'a>; COUNT]) -> TResult,
    TResult: ValueEvaluationResult<'a>,
{
    let first = values
        .first()
        .expect("merge requires at least one dictionary");
    let row_count = first.len();
    let key_type = first.keys().data_type();
    if values.iter().any(|value| value.len() != row_count) {
        diagnostic_receiver.add_diagnostic_if_enabled(ColumnarEngineDiagnosticLevel::Error, || {
            "Cannot merge dictionaries with different row counts".into()
        });
        return Dictionary::new_null(key_type, row_count);
    }

    // A tuple can contribute at most one result, including when some of its keys are null.
    let tuple_limit = values.iter().fold(1usize, |count, value| {
        count.saturating_mul(value.values().len().saturating_add(1))
    });
    macro_rules! merge_keys {
        ($key:ty) => {
            merge_typed::<$key, _, _, _, COUNT>(diagnostic_receiver, values, merge, row_count)
        };
    }
    match widen_result_key_type(key_type, row_count.min(tuple_limit).saturating_sub(1)) {
        DictionaryKeyType::UInt8 => merge_keys!(UInt8Type),
        DictionaryKeyType::UInt16 => merge_keys!(UInt16Type),
        DictionaryKeyType::UInt32 => merge_keys!(UInt32Type),
        DictionaryKeyType::UInt64 => merge_keys!(UInt64Type),
        DictionaryKeyType::Int8 => merge_keys!(Int8Type),
        DictionaryKeyType::Int16 => merge_keys!(Int16Type),
        DictionaryKeyType::Int32 => merge_keys!(Int32Type),
        DictionaryKeyType::Int64 => merge_keys!(Int64Type),
    }
}

fn merge_typed<'a, K, TDiagnostics, FMerge, TResult, const COUNT: usize>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    values: [Dictionary<'a>; COUNT],
    mut merge: FMerge,
    row_count: usize,
) -> Dictionary<'a>
where
    K: ArrowDictionaryKeyType,
    DictionaryKeyArray: From<PrimitiveArray<K>>,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    FMerge: FnMut([ValueOrRef<'a>; COUNT]) -> TResult,
    TResult: ValueEvaluationResult<'a>,
{
    let mut visited: AHashMap<[Option<usize>; COUNT], Evaluation> = AHashMap::new();
    let mut merged_values = ValueOrRefSet::with_hasher(RandomState::new());
    let mut failures = ConversionFailures::default();
    let mut failed_indexes: [AHashSet<usize>; COUNT] = std::array::from_fn(|_| AHashSet::new());
    let mut reported_failures: IndexMap<(usize, String), usize> = IndexMap::new();
    let mut reported_failure_counts = Vec::new();
    let track_failures =
        diagnostic_receiver.is_diagnostic_level_enabled(ColumnarEngineDiagnosticLevel::Warn);
    let distinct_tuples = values
        .iter()
        .any(|value| matches!(value.keys(), DictionaryKeyArray::UniqueValues(_)));

    let mut evaluate = |indexes: [Option<usize>; COUNT]| {
        let mut skip_evaluation = false;
        let inputs = std::array::from_fn(|i| {
            let Some(index) = indexes[i] else {
                return ValueOrRef::Null;
            };
            match values[i].values().get_value_at(index) {
                Ok(value) => value,
                Err(error) => {
                    skip_evaluation |= !TResult::EVALUATE_FAILED_CONVERSIONS;
                    if track_failures && failed_indexes[i].insert(index) {
                        failures.record(error);
                    }
                    ValueOrRef::Null
                }
            }
        });
        if skip_evaluation {
            return Evaluation {
                result_index: None,
                failure: None,
                failure_group: None,
            };
        }
        let mut failure = None;
        let result = merge(inputs).into_value(|error| {
            let level = TResult::diagnostic_level(&error);
            if diagnostic_receiver.is_diagnostic_level_enabled(level) {
                failure = Some((level as usize, error.to_string()));
            }
        });
        let result_index = match result {
            ValueOrRef::Null => None,
            value => Some(merged_values.insert_full(value).0),
        };
        Evaluation {
            result_index,
            failure,
            failure_group: None,
        }
    };

    let keys = collect_key_indexes::<K, _>(
        diagnostic_receiver,
        (0..row_count).map(|row| {
            let indexes = std::array::from_fn(|i| values[i].get_value_index(row));
            let evaluation = if distinct_tuples {
                let mut evaluation = evaluate(indexes);
                register_failure(
                    &mut evaluation,
                    &mut reported_failures,
                    &mut reported_failure_counts,
                );
                evaluation
            } else {
                match visited.entry(indexes) {
                    Entry::Occupied(entry) => entry.get().clone(),
                    Entry::Vacant(entry) => {
                        let mut evaluation = evaluate(indexes);
                        register_failure(
                            &mut evaluation,
                            &mut reported_failures,
                            &mut reported_failure_counts,
                        );
                        entry.insert(evaluation.clone());
                        evaluation
                    }
                }
            };
            if let Some(group) = evaluation.failure_group {
                reported_failure_counts[group] += 1;
            }
            Ok(evaluation.result_index)
        }),
    );
    drop(evaluate);
    for ((level, message), group) in reported_failures {
        let level = ColumnarEngineDiagnosticLevel::from_usize(level)
            .expect("diagnostic level is a valid enum value");
        let count = reported_failure_counts[group];
        diagnostic_receiver.add_diagnostic_if_enabled(level, || {
            format!("Encountered {count} row(s) which failed: {message}")
        });
    }
    failures.report(diagnostic_receiver);

    let has_nulls = keys.has_nulls();
    let keys = DictionaryKeyArray::from(keys.finish());
    match merged_values.len() {
        0 => Dictionary::new_null(keys.data_type(), row_count),
        1 if !has_nulls => Dictionary::new_scalar(
            keys.data_type(),
            row_count,
            merged_values.pop().expect("one merged value"),
        ),
        // Every written key comes from the merged value set and fits the widened key type.
        _ => unsafe { Dictionary::new_unvalidated(keys, merged_values.into()) },
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, fmt, rc::Rc};

    use crate::test_helpers::{run_bound_diagnostic_test, run_bound_diagnostic_test_with_level};

    use super::*;

    /// Scenario: Two narrow dictionaries yield more distinct tuples than either input's key type can encode.
    /// Guarantees: Output keys widen without losing rows, and repeated tuples are evaluated just once.
    #[test]
    fn merge_widens_keys_and_memoizes_tuples() {
        let values = || (0..17).map(ValueOrRef::Integer).collect::<Vec<_>>().into();
        let left = Dictionary::new(
            UInt8Array::from(
                (0..290)
                    .map(|row| (row % 289 / 17) as u8)
                    .collect::<Vec<_>>(),
            )
            .into(),
            values(),
        )
        .expect("valid left input");
        let right = Dictionary::new(
            Int8Array::from(
                (0..290)
                    .map(|row| (row % 289 % 17) as i8)
                    .collect::<Vec<_>>(),
            )
            .into(),
            values(),
        )
        .expect("valid right input");

        run_bound_diagnostic_test(
            |diagnostics| {
                let mut evaluations = 0;
                let result = merge(diagnostics, [left, right], |values| {
                    evaluations += 1;
                    let [ValueOrRef::Integer(a), ValueOrRef::Integer(b)] = values else {
                        panic!("expected two integers");
                    };
                    ValueOrRef::Integer(a * 17 + b)
                });
                assert_eq!(289, evaluations);
                assert_eq!(290, result.len());
                assert_eq!(DictionaryKeyType::UInt16, result.keys().data_type());
                for row in 0..290 {
                    assert_eq!(
                        Ok(ValueOrRef::Integer((row % 289) as i64)),
                        result.get_value(row)
                    );
                }
            },
            |diagnostics| assert!(diagnostics.is_empty(), "{diagnostics:?}"),
        );
    }

    /// Scenario: A fallible merge callback fails at a severity disabled by the diagnostic receiver.
    /// Guarantees: The output is null without formatting or retaining the filtered diagnostic.
    #[test]
    fn merge_skips_formatting_disabled_diagnostics() {
        struct CountedError(Rc<Cell<usize>>);

        impl fmt::Display for CountedError {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.set(self.0.get() + 1);
                formatter.write_str("filtered failure")
            }
        }

        let values = Dictionary::new_scalar(DictionaryKeyType::UInt8, 1, ValueOrRef::Integer(1));
        let format_count = Rc::new(Cell::new(0));
        run_bound_diagnostic_test_with_level(
            ColumnarEngineDiagnosticLevel::Error,
            |diagnostics| {
                let result = merge(diagnostics, [values.clone()], |_| {
                    Err(CountedError(format_count.clone()))
                });
                assert_eq!(Ok(ValueOrRef::Null), result.get_value(0));
                assert_eq!(0, format_count.get());
            },
            |diagnostics| assert!(diagnostics.is_empty(), "{diagnostics:?}"),
        );
    }
}
