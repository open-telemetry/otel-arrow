// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use ahash::AHashMap;
use arrow::array::*;
use arrow::buffer::{BooleanBuffer, NullBuffer};
use otel_arrow_contrib_data_engine_expressions::*;

use crate::{
    dictionary_transform::BooleanArrayOrValue, execution_context::ExecutionContext,
    resolved_value::*, scalars::execute_scalar_expression, *,
};

pub fn execute_logical_expression<'a, 'pipeline, TRecords: ColumnarRecords<'pipeline>>(
    execution_context: &ExecutionContext<'a, 'pipeline, TRecords>,
    logical_expression: &'pipeline LogicalExpression,
) -> ResolvedLogicalValue {
    let value = match logical_expression {
        LogicalExpression::Scalar(s) => {
            let inner_value = execute_scalar_expression(execution_context, s);

            inner_value.map_into(
                |single| {
                    match single.to_value() {
                        Value::Null => ResolvedLogicalValue::Single(None),
                        Value::Boolean(b) => ResolvedLogicalValue::Single(Some(b.get_value())),
                        v => {
                            if let Some(b) = v.convert_to_bool() {
                                ResolvedLogicalValue::Single(Some(b))
                            } else {
                                execution_context.add_diagnostic_if_enabled(
                                    ColumnarEngineDiagnosticLevel::Warn,
                                    s,
                                    ||
                                        format!(
                                            "Value of '{}' type returned by scalar expression could not be converted to bool",
                                            v.get_value_type()
                                        ),
                                    );
                                ResolvedLogicalValue::Single(None)
                            }
                        }
                    }
                },
                |dictionary| {
                    let (keys, values) = match dictionary.into_parts() {
                        (
                            DictionaryKeyArray::BooleanArray { data_type, values },
                            DictionaryValueArray::Boolean,
                        ) => return convert_to_resolved(data_type, BooleanArrayOrValue::Array(values)),
                        parts => parts,
                    };

                    let data_type = keys.data_type();

                    let dictionary = unsafe { Dictionary::new_unvalidated(keys, values) };
                    let receiver = execution_context.get_diagnostic_receiver().bind(s);
                    let convert = |v: &ValueOrRef<'_>| {
                            match v.to_value() {
                                Value::Null => Ok(None),
                                Value::Boolean(b) => Ok(Some(b.get_value())),
                                v => {
                                    if let Some(b) = v.convert_to_bool() {
                                            Ok(Some(b))
                                    } else {
                                            Err(ExpressionError::TypeMismatch(
                                                s.get_query_location().clone(),
                                                format!(
                                                    "Value of '{}' type returned by scalar expression could not be converted to bool",
                                                    v.get_value_type()
                                                ),
                                            ))
                                    }
                                }
                            }
                        };
                    let transform_result = if !dictionary.is_empty()
                        && matches!(dictionary.keys(), DictionaryKeyArray::SingleValue { .. })
                    {
                        // This path already visits only the selected value; preserve its conversion diagnostics.
                        dictionary.transform_into_boolean(&receiver, |value| {
                            convert(value).unwrap_or_else(|error| {
                                receiver.add_diagnostic_if_enabled(
                                    ColumnarEngineDiagnosticLevel::Warn,
                                    || error.into_parts().1,
                                );
                                None
                            })
                        })
                    } else {
                        dictionary.evaluate_into_boolean(&receiver, convert)
                    };

                    convert_to_resolved(data_type, transform_result)
                },
                |_| {
                    execution_context.add_diagnostic_if_enabled(
                        ColumnarEngineDiagnosticLevel::Warn,
                        s,
                        ||
                            "Table type returned by scalar expression could not be converted to bool".into(),
                        );
                    ResolvedLogicalValue::Single(None)
                }
            )
        }
        LogicalExpression::EqualTo(e) => compare(
            &execution_context.get_diagnostic_receiver().bind(e),
            execute_scalar_expression(execution_context, e.get_left()),
            execute_scalar_expression(execution_context, e.get_right()),
            |l, r| Value::are_values_equal(e.get_query_location(), l, r, e.get_case_insensitive()),
        ),
        LogicalExpression::GreaterThan(g) => compare(
            &execution_context.get_diagnostic_receiver().bind(g),
            execute_scalar_expression(execution_context, g.get_left()),
            execute_scalar_expression(execution_context, g.get_right()),
            |l, r| match (l, r) {
                (Value::Null, _) | (_, Value::Null) => Ok(false),
                (l, r) => Value::compare_values(g.get_query_location(), l, r).map(|v| v > 0),
            },
        ),
        LogicalExpression::GreaterThanOrEqualTo(g) => compare(
            &execution_context.get_diagnostic_receiver().bind(g),
            execute_scalar_expression(execution_context, g.get_left()),
            execute_scalar_expression(execution_context, g.get_right()),
            |l, r| match (l, r) {
                (Value::Null, _) | (_, Value::Null) => Ok(false),
                (l, r) => Value::compare_values(g.get_query_location(), l, r).map(|v| v >= 0),
            },
        ),
        LogicalExpression::Not(n) => {
            match execute_logical_expression(execution_context, n.get_inner_expression()) {
                ResolvedLogicalValue::Single(s) => ResolvedLogicalValue::Single(s.map(|v| !v)),
                ResolvedLogicalValue::Array { data_type, values } => ResolvedLogicalValue::Array {
                    data_type,
                    values: arrow::compute::not(&values).unwrap(),
                },
            }
        }
        LogicalExpression::And(a) => execute_logical_expression(execution_context, a.get_left())
            .map_into(
                |left_single| match left_single {
                    Some(false) => ResolvedLogicalValue::Single(Some(false)),
                    Some(true) => execute_logical_expression(execution_context, a.get_right()),
                    None => {
                        and_with_null(execute_logical_expression(execution_context, a.get_right()))
                    }
                },
                |data_type, left_array| {
                    execute_logical_expression(execution_context, a.get_right())
                        .map_into_with_state(
                            left_array,
                            |left_array, right_single| match right_single {
                                Some(false) => ResolvedLogicalValue::Single(Some(false)),
                                Some(true) => ResolvedLogicalValue::Array {
                                    data_type,
                                    values: left_array,
                                },
                                None => and_with_null(ResolvedLogicalValue::Array {
                                    data_type,
                                    values: left_array,
                                }),
                            },
                            |left_array, data_type, right_array| ResolvedLogicalValue::Array {
                                data_type,
                                values: arrow::compute::and_kleene(&left_array, &right_array)
                                    .expect("and operation failed"),
                            },
                        )
                },
            ),
        LogicalExpression::Or(o) => execute_logical_expression(execution_context, o.get_left())
            .map_into(
                |left_single| match left_single {
                    Some(true) => ResolvedLogicalValue::Single(Some(true)),
                    Some(false) => execute_logical_expression(execution_context, o.get_right()),
                    None => {
                        or_with_null(execute_logical_expression(execution_context, o.get_right()))
                    }
                },
                |data_type, left_array| {
                    execute_logical_expression(execution_context, o.get_right())
                        .map_into_with_state(
                            left_array,
                            |left_array, right_single| match right_single {
                                Some(true) => ResolvedLogicalValue::Single(Some(true)),
                                Some(false) => ResolvedLogicalValue::Array {
                                    data_type,
                                    values: left_array,
                                },
                                None => or_with_null(ResolvedLogicalValue::Array {
                                    data_type,
                                    values: left_array,
                                }),
                            },
                            |left_array, data_type, right_array| ResolvedLogicalValue::Array {
                                data_type,
                                values: arrow::compute::or_kleene(&left_array, &right_array)
                                    .expect("or operation failed"),
                            },
                        )
                },
            ),
        LogicalExpression::Contains(c) => compare(
            &execution_context.get_diagnostic_receiver().bind(c),
            execute_scalar_expression(execution_context, c.get_haystack()),
            execute_scalar_expression(execution_context, c.get_needle()),
            |l, r| Value::contains(c.get_query_location(), l, r, c.get_case_insensitive()),
        ),
        LogicalExpression::Matches(m) => compare(
            &execution_context.get_diagnostic_receiver().bind(m),
            execute_scalar_expression(execution_context, m.get_haystack()),
            execute_scalar_expression(execution_context, m.get_pattern()),
            |l, r| Value::matches(m.get_query_location(), l, r),
        ),
    };

    let value = fold(value);

    execution_context.add_diagnostic_if_enabled(
        ColumnarEngineDiagnosticLevel::Verbose,
        logical_expression,
        || format!("Evaluated as: {value}"),
    );

    value
}

fn and_with_null(value: ResolvedLogicalValue) -> ResolvedLogicalValue {
    match value {
        ResolvedLogicalValue::Single(value) => {
            ResolvedLogicalValue::Single(value.filter(|value| !*value))
        }
        ResolvedLogicalValue::Array { data_type, values } => {
            let (bits, nulls) = values.into_parts();
            // Only valid false inputs remain valid; other value bits are ignored.
            let valid = match nulls {
                Some(nulls) => nulls.inner() & &!&bits,
                None => !&bits,
            };
            ResolvedLogicalValue::Array {
                data_type,
                values: BooleanArray::new(bits, Some(NullBuffer::new(valid))),
            }
        }
    }
}

fn or_with_null(value: ResolvedLogicalValue) -> ResolvedLogicalValue {
    match value {
        ResolvedLogicalValue::Single(value) => {
            ResolvedLogicalValue::Single(value.filter(|value| *value))
        }
        ResolvedLogicalValue::Array { data_type, values } => {
            let (bits, nulls) = values.into_parts();
            // Only valid true inputs remain valid; reuse their value bits.
            let valid = match nulls {
                Some(nulls) => nulls.inner() & &bits,
                None => bits.clone(),
            };
            ResolvedLogicalValue::Array {
                data_type,
                values: BooleanArray::new(bits, Some(NullBuffer::new(valid))),
            }
        }
    }
}

fn compare<'a, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>, FCompare>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    left: ResolvedScalarValue<'a, '_>,
    right: ResolvedScalarValue<'a, '_>,
    compare: FCompare,
) -> ResolvedLogicalValue
where
    FCompare: Fn(&Value, &Value) -> Result<bool, ExpressionError>,
{
    let (left_single, left_dictionary) = match left {
        ResolvedScalarValue::Single(s) => (Some(s), None),
        ResolvedScalarValue::Dictionary(d) => (None, Some(d)),
        ResolvedScalarValue::Table(_) => {
            diagnostic_receiver
                .add_diagnostic_if_enabled(ColumnarEngineDiagnosticLevel::Warn, || {
                    "Table on left side of comparison operation is not currently supported".into()
                });
            return ResolvedLogicalValue::Single(None);
        }
    };

    let (right_single, right_dictionary) = match right {
        ResolvedScalarValue::Single(s) => (Some(s), None),
        ResolvedScalarValue::Dictionary(d) => (None, Some(d)),
        ResolvedScalarValue::Table(_) => {
            diagnostic_receiver
                .add_diagnostic_if_enabled(ColumnarEngineDiagnosticLevel::Warn, || {
                    "Table on right side of comparison operation is not currently supported".into()
                });
            return ResolvedLogicalValue::Single(None);
        }
    };

    let (data_type, compare_result) = if let Some(left) = left_single {
        if let Some(right) = right_single {
            return ResolvedLogicalValue::Single(Some(resolve_comparison_result(
                diagnostic_receiver,
                compare(&left.to_value(), &right.to_value()),
            )));
        }

        let data_type = right_dictionary
            .as_ref()
            .expect("right is dictionary")
            .keys()
            .data_type();

        let compare_result = compare_single_to_dictionary(
            diagnostic_receiver,
            &left,
            right_dictionary.expect("right is dictionary"),
            compare,
        );

        (data_type, compare_result)
    } else if let Some(right) = right_single {
        let data_type = left_dictionary
            .as_ref()
            .expect("left is dictionary")
            .keys()
            .data_type();

        let compare_result = compare_dictionary_to_single(
            diagnostic_receiver,
            left_dictionary.expect("left is dictionary"),
            &right,
            compare,
        );

        (data_type, compare_result)
    } else {
        let data_type = left_dictionary
            .as_ref()
            .expect("left is dictionary")
            .keys()
            .data_type();

        let compare_result = compare_dictionary_to_dictionary(
            diagnostic_receiver,
            left_dictionary.expect("left is dictionary"),
            right_dictionary.expect("right is dictionary"),
            |left, right| resolve_comparison_result(diagnostic_receiver, compare(left, right)),
        );

        (data_type, compare_result)
    };

    convert_to_resolved(data_type, compare_result)
}

fn compare_dictionary_to_single<'a, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>, FCompare>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    dictionary: Dictionary<'a>,
    value: &ValueOrRef,
    compare: FCompare,
) -> BooleanArrayOrValue
where
    FCompare: Fn(&Value, &Value) -> Result<bool, ExpressionError>,
{
    let right = value.to_value();

    dictionary.compare_into_boolean(diagnostic_receiver, |v| compare(&v.to_value(), &right))
}

fn compare_single_to_dictionary<'a, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>, FCompare>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    value: &ValueOrRef,
    dictionary: Dictionary<'a>,
    compare: FCompare,
) -> BooleanArrayOrValue
where
    FCompare: Fn(&Value, &Value) -> Result<bool, ExpressionError>,
{
    let left = value.to_value();

    dictionary.compare_into_boolean(diagnostic_receiver, |v| compare(&left, &v.to_value()))
}

fn resolve_comparison_result<'a, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    result: Result<bool, ExpressionError>,
) -> bool {
    result.unwrap_or_else(|error| {
        diagnostic_receiver.add_diagnostic_if_enabled(ColumnarEngineDiagnosticLevel::Warn, || {
            error.into_parts().1
        });
        false
    })
}

fn compare_dictionary_to_dictionary<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    FCompare,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    left: Dictionary<'a>,
    right: Dictionary<'a>,
    compare: FCompare,
) -> BooleanArrayOrValue
where
    FCompare: Fn(&Value, &Value) -> bool,
{
    let key_len = left.len();

    // Note: Left and Right should be the same length but it isn't a panic type
    // of issue if they aren't.
    debug_assert!(key_len == right.len());

    let left_keys = left.keys();
    let left_values = left.values();

    let right_keys = right.keys();
    let right_values = right.values();

    // Unequal lengths must retain the row-wise null fallback for missing right rows.
    let constant_pair = matches!(
        (left_keys, right_keys),
        (
            DictionaryKeyArray::SingleValue { .. },
            DictionaryKeyArray::SingleValue { .. }
        )
    ) && key_len == right.len();
    // Keep conversion lazy and avoid counts that depend on distinct comparison pairs.
    let mut conversion_failed = false;
    let mut get_value = |values: &DictionaryValueArray<'a>, index: Option<usize>| {
        index.map_or(ValueOrRef::Null, |index| {
            recover_value_conversion(values.get_value_at(index), |_| {
                conversion_failed = true;
            })
        })
    };

    let value_indices = |key_index| {
        (
            left_keys.get_value_index_for_key_index(key_index),
            right_keys.get_value_index_for_key_index(key_index),
        )
    };
    let mut compare_pair = |(left_value_index, right_value_index)| {
        let left_value = get_value(left_values, left_value_index);
        let right_value = get_value(right_values, right_value_index);

        compare(&left_value.to_value(), &right_value.to_value())
    };

    let result = if key_len > 0 && constant_pair {
        BooleanArrayOrValue::Value(compare_pair(value_indices(0)))
    } else {
        let bits = if matches!(left_keys, DictionaryKeyArray::UniqueValues(_))
            || matches!(right_keys, DictionaryKeyArray::UniqueValues(_))
        {
            // An implicit row index makes every pair unique, so caching cannot produce a hit.
            BooleanBuffer::collect_bool(key_len, |key_index| compare_pair(value_indices(key_index)))
        } else if matches!(
            (left_keys, right_keys),
            (
                DictionaryKeyArray::BooleanArray { .. },
                DictionaryKeyArray::BooleanArray { .. }
            )
        ) {
            // Each operand has two value indexes plus a null-key slot.
            let mut value_lookup = [[None; 3]; 3];
            BooleanBuffer::collect_bool(key_len, |key_index| {
                let indices = value_indices(key_index);
                *value_lookup[indices.0.unwrap_or(2)][indices.1.unwrap_or(2)]
                    .get_or_insert_with(|| compare_pair(indices))
            })
        } else {
            let mut value_lookup = AHashMap::with_capacity(
                key_len.min(std::cmp::max(left_values.len(), right_values.len())),
            );
            BooleanBuffer::collect_bool(key_len, |key_index| {
                let indices = value_indices(key_index);
                *value_lookup
                    .entry(indices)
                    .or_insert_with(|| compare_pair(indices))
            })
        };

        BooleanArrayOrValue::Array(BooleanArray::new(bits, None))
    };

    if conversion_failed {
        diagnostic_receiver.add_diagnostic_if_enabled(ColumnarEngineDiagnosticLevel::Warn, || {
            "Encountered value conversion failures while comparing dictionaries".into()
        });
    }

    result
}

fn convert_to_resolved(
    data_type: DictionaryKeyType,
    boolean_array_or_value: BooleanArrayOrValue,
) -> ResolvedLogicalValue {
    match boolean_array_or_value {
        BooleanArrayOrValue::Value(v) => ResolvedLogicalValue::Single(Some(v)),
        BooleanArrayOrValue::Array(values) => ResolvedLogicalValue::Array { data_type, values },
    }
}

/// Collapses uniform arrays (all true, all false, or all null) into `Single`.
/// Arrays mixing only false and null stay row-wise because `not` treats them differently.
fn fold(value: ResolvedLogicalValue) -> ResolvedLogicalValue {
    let ResolvedLogicalValue::Array { data_type, values } = value else {
        return value;
    };

    let len = values.len();
    let true_count = values.true_count();
    if true_count == len {
        return ResolvedLogicalValue::Single(Some(true));
    }

    let null_count = values.null_count();
    if true_count == 0 && null_count == 0 {
        ResolvedLogicalValue::Single(Some(false))
    } else if null_count == len {
        ResolvedLogicalValue::Single(None)
    } else {
        ResolvedLogicalValue::Array { data_type, values }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        collections::{HashMap, HashSet},
    };

    use crate::test_helpers::{
        ExecutionContextState, TestRecords, run_bound_diagnostic_test_with_level,
        run_logical_expression_test, run_logical_expression_test_with_state,
    };

    use super::*;

    fn boolean_keys() -> BooleanArray {
        BooleanArray::from(vec![None, Some(false), Some(true), None, Some(false), None]).slice(1, 5)
    }

    fn source_expression(name: &str) -> ScalarExpression {
        ScalarExpression::Source(SourceScalarExpression::new(
            QueryLocation::new_fake(),
            ValueAccessor::new_with_selectors(vec![string_literal(name)]),
        ))
    }

    fn string_literal(value: &str) -> ScalarExpression {
        ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
            QueryLocation::new_fake(),
            value,
        )))
    }

    fn logical_source_expression(name: &str) -> LogicalExpression {
        LogicalExpression::Scalar(source_expression(name))
    }

    fn ordering_literal(value: Option<i64>) -> ScalarExpression {
        ScalarExpression::Static(match value {
            Some(value) => StaticScalarExpression::Integer(IntegerScalarExpression::new(
                QueryLocation::new_fake(),
                value,
            )),
            None => {
                StaticScalarExpression::Null(NullScalarExpression::new(QueryLocation::new_fake()))
            }
        })
    }

    fn logical_boolean_literal(value: Option<bool>) -> LogicalExpression {
        LogicalExpression::Scalar(match value {
            Some(value) => ScalarExpression::Static(StaticScalarExpression::Boolean(
                BooleanScalarExpression::new(QueryLocation::new_fake(), value),
            )),
            None => ordering_literal(None),
        })
    }

    fn assert_logical_rows(result: ResolvedLogicalValue, expected: &[Option<bool>]) {
        let dictionary = ResolvedScalarValue::from(result)
            .try_into_dictionary(DictionaryKeyType::Int8, expected.len())
            .expect("expected scalar or dictionary result");
        assert_eq!(dictionary.len(), expected.len());
        let nulls = dictionary.nulls();
        for (row, expected) in expected.iter().copied().enumerate() {
            assert_eq!(
                dictionary.get_value(row),
                Ok(expected.map_or(ValueOrRef::Null, ValueOrRef::Boolean)),
                "row {row}",
            );
            assert_eq!(
                nulls.as_ref().is_some_and(|nulls| nulls.is_null(row)),
                expected.is_none(),
                "row {row} validity",
            );
        }
    }

    /// Scenario: Implicit keys occur on either or both sides of comparisons with repeated values, null keys, stored nulls, and overflowing UInt64 entries.
    /// Guarantees: Streaming preserves row results and one conversion warning, while explicit repeated index pairs still invoke comparison only once.
    #[test]
    fn dictionary_comparison_preserves_unique_and_repeated_pairs() {
        for (left_unique, right_unique) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            run_bound_diagnostic_test_with_level(
                ColumnarEngineDiagnosticLevel::Warn,
                |receiver| {
                    let left = if left_unique {
                        Dictionary::new_unique_values(
                            DictionaryKeyType::Int8,
                            DictionaryValueArray::from(&UInt64Array::from(vec![
                                Some(2),
                                None,
                                Some(3),
                                Some(u64::MAX),
                                Some(2),
                                None,
                            ])),
                        )
                    } else {
                        Dictionary::new(
                            Int8Array::from(vec![Some(0), None, Some(1), Some(2), Some(0), None])
                                .into(),
                            DictionaryValueArray::from(&UInt64Array::from(vec![2, 3, u64::MAX])),
                        )
                        .expect("valid left dictionary")
                    };
                    let right = if right_unique {
                        Dictionary::new_unique_values(
                            DictionaryKeyType::UInt8,
                            DictionaryValueArray::from(&UInt64Array::from(vec![
                                Some(1),
                                Some(2),
                                None,
                                Some(1),
                                Some(1),
                                Some(u64::MAX),
                            ])),
                        )
                    } else {
                        Dictionary::new(
                            UInt8Array::from(vec![
                                Some(0),
                                Some(1),
                                None,
                                Some(0),
                                Some(0),
                                Some(2),
                            ])
                            .into(),
                            DictionaryValueArray::from(&UInt64Array::from(vec![1, 2, u64::MAX])),
                        )
                        .expect("valid right dictionary")
                    };
                    let comparison_count = Cell::new(0);
                    let BooleanArrayOrValue::Array(result) =
                        compare_dictionary_to_dictionary(receiver, left, right, |l, r| {
                            comparison_count.set(comparison_count.get() + 1);
                            match (l, r) {
                                (Value::Null, _) | (_, Value::Null) => false,
                                _ => {
                                    Value::compare_values(&QueryLocation::new_fake(), l, r)
                                        .expect("converted integer operands")
                                        >= 0
                                }
                            }
                        })
                    else {
                        panic!("expected row-dependent comparison");
                    };
                    assert_eq!(
                        result.iter().collect::<Vec<_>>(),
                        [
                            Some(true),
                            Some(false),
                            Some(false),
                            Some(false),
                            Some(true),
                            Some(false),
                        ],
                    );
                    assert_eq!(
                        comparison_count.get(),
                        if left_unique || right_unique { 6 } else { 5 },
                    );
                },
                |diagnostics| {
                    assert_eq!(diagnostics.len(), 1);
                    assert_eq!(
                        diagnostics[0].get_diagnostic_level(),
                        ColumnarEngineDiagnosticLevel::Warn,
                    );
                    assert_eq!(
                        diagnostics[0].get_message(),
                        "Encountered value conversion failures while comparing dictionaries",
                    );
                },
            );
        }
    }

    /// Scenario: Boolean-key dictionaries select canonical, reversed, null, overflowing, or invalid-string values with all nine repeated index pairs.
    /// Guarantees: Comparison respects stored values rather than key truth, evaluates each referenced pair once, and preserves conversion and comparison warnings.
    #[test]
    fn dictionary_comparison_preserves_boolean_index_pairs() {
        for length in [0, 1, 63, 64, 65] {
            for (left_values, right_values) in [
                (DictionaryValueArray::Boolean, DictionaryValueArray::Boolean),
                (
                    DictionaryValueArray::from(&Int64Array::from(vec![1, 3])),
                    DictionaryValueArray::from(&Int64Array::from(vec![3, 1])),
                ),
                (
                    DictionaryValueArray::from(&Int64Array::from(vec![None, Some(1)])),
                    DictionaryValueArray::from(&Int64Array::from(vec![Some(1), None])),
                ),
                (
                    DictionaryValueArray::from(&UInt64Array::from(vec![u64::MAX, 1])),
                    DictionaryValueArray::from(&Int64Array::from(vec![3, 1])),
                ),
                (
                    DictionaryValueArray::Boolean,
                    DictionaryValueArray::from(&StringArray::from(vec!["invalid", "true"])),
                ),
            ] {
                for level in [
                    ColumnarEngineDiagnosticLevel::Warn,
                    ColumnarEngineDiagnosticLevel::Error,
                ] {
                    let dictionary = |values, right: bool| {
                        let keys = BooleanArray::from(
                            (0..=length)
                                .map(|row| {
                                    let index = if right { (row / 3) % 3 } else { row % 3 };
                                    (index != 2).then_some(index != 0)
                                })
                                .collect::<Vec<_>>(),
                        )
                        .slice(1, length);
                        Dictionary::new(
                            DictionaryKeyArray::BooleanArray {
                                data_type: if right {
                                    DictionaryKeyType::UInt16
                                } else {
                                    DictionaryKeyType::Int8
                                },
                                values: keys,
                            },
                            values,
                        )
                        .expect("valid Boolean-key dictionary")
                    };
                    let left = dictionary(left_values.clone(), false);
                    let right = dictionary(right_values.clone(), true);
                    let location = QueryLocation::new_fake();
                    let mut pairs = HashSet::new();
                    let mut conversion_failed = false;
                    let mut warnings = Vec::new();
                    let expected = (0..length)
                        .map(|row| {
                            let first = pairs
                                .insert((left.get_value_index(row), right.get_value_index(row)));
                            let mut convert = |result| match result {
                                Ok(value) => value,
                                Err(DictionaryValueError::IntegerConversionFailure { .. }) => {
                                    conversion_failed = true;
                                    ValueOrRef::Null
                                }
                                Err(error) => panic!("unexpected fixture conversion: {error}"),
                            };
                            let left = convert(left.get_value(row));
                            let right = convert(right.get_value(row));
                            Some(
                                match Value::are_values_equal(
                                    &location,
                                    &left.to_value(),
                                    &right.to_value(),
                                    false,
                                ) {
                                    Ok(value) => value,
                                    Err(error) => {
                                        if first {
                                            warnings.push(error.into_parts().1);
                                        }
                                        false
                                    }
                                },
                            )
                        })
                        .collect::<Vec<_>>();
                    if conversion_failed {
                        warnings.push(
                            "Encountered value conversion failures while comparing dictionaries"
                                .into(),
                        );
                    }
                    if level == ColumnarEngineDiagnosticLevel::Error {
                        warnings.clear();
                    }
                    run_bound_diagnostic_test_with_level(
                        level,
                        |receiver| {
                            let calls = Cell::new(0);
                            let result = compare_dictionary_to_dictionary(
                                receiver,
                                left,
                                right,
                                |left, right| {
                                    calls.set(calls.get() + 1);
                                    resolve_comparison_result(
                                        receiver,
                                        Value::are_values_equal(&location, left, right, false),
                                    )
                                },
                            );
                            let BooleanArrayOrValue::Array(values) = result else {
                                panic!("Boolean keys retain row-dependent output");
                            };
                            assert_eq!(values.iter().collect::<Vec<_>>(), expected);
                            assert_eq!(values.null_count(), 0);
                            assert_eq!(calls.get(), pairs.len());
                        },
                        |diagnostics| {
                            assert!(
                                diagnostics
                                    .iter()
                                    .all(|diagnostic| diagnostic.get_diagnostic_level()
                                        == ColumnarEngineDiagnosticLevel::Warn)
                            );
                            assert_eq!(
                                diagnostics
                                    .iter()
                                    .map(|diagnostic| diagnostic.get_message())
                                    .collect::<Vec<_>>(),
                                warnings.iter().map(String::as_str).collect::<Vec<_>>()
                            );
                        },
                    );
                }
            }
        }
    }

    /// Scenario: Constant dictionary pairs select valid, null, or overflowing values from sliced tables, including empty and bitmap-boundary batches.
    /// Guarantees: Nonempty pairs compare once and return scalar results; empty batches skip callbacks, and only referenced conversion failures warn.
    #[test]
    fn dictionary_comparison_preserves_constant_pairs() {
        let values = DictionaryValueArray::from(
            &UInt64Array::from(vec![Some(777), Some(1), Some(3), None, Some(u64::MAX)]).slice(1, 4),
        );
        for length in [0, 1, 63, 64, 65] {
            for (left_index, right_index, expected) in [
                (Some(1), Some(0), true),
                (Some(0), Some(1), false),
                (None, Some(0), false),
                (Some(0), None, false),
                (None, None, false),
                (Some(2), Some(2), false),
                (Some(3), Some(0), false),
                (Some(0), Some(3), false),
                (Some(3), Some(3), false),
            ] {
                for level in [
                    ColumnarEngineDiagnosticLevel::Warn,
                    ColumnarEngineDiagnosticLevel::Error,
                ] {
                    run_bound_diagnostic_test_with_level(
                        level,
                        |receiver| {
                            let dictionary = |data_type, value_index| {
                                Dictionary::new(
                                    DictionaryKeyArray::SingleValue {
                                        data_type,
                                        length,
                                        value_index,
                                    },
                                    values.clone(),
                                )
                                .expect("valid constant dictionary")
                            };
                            let calls = Cell::new(0);
                            let result = compare_dictionary_to_dictionary(
                                receiver,
                                dictionary(DictionaryKeyType::Int8, left_index),
                                dictionary(DictionaryKeyType::UInt16, right_index),
                                |left, right| {
                                    calls.set(calls.get() + 1);
                                    match (left, right) {
                                        (Value::Null, _) | (_, Value::Null) => false,
                                        _ => {
                                            Value::compare_values(
                                                &QueryLocation::new_fake(),
                                                left,
                                                right,
                                            )
                                            .expect("converted integer operands")
                                                > 0
                                        }
                                    }
                                },
                            );
                            match result {
                                BooleanArrayOrValue::Value(value) => {
                                    assert!(length > 0);
                                    assert_eq!(value, expected);
                                }
                                BooleanArrayOrValue::Array(values) => {
                                    assert_eq!(length, 0);
                                    assert!(values.is_empty());
                                }
                            }
                            assert_eq!(calls.get(), usize::from(length > 0));
                        },
                        |diagnostics| {
                            let warns = length > 0
                                && (left_index == Some(3) || right_index == Some(3))
                                && level == ColumnarEngineDiagnosticLevel::Warn;
                            assert_eq!(diagnostics.len(), usize::from(warns));
                            if warns {
                                assert_eq!(
                                    diagnostics[0].get_diagnostic_level(),
                                    ColumnarEngineDiagnosticLevel::Warn,
                                );
                                assert_eq!(
                                    diagnostics[0].get_message(),
                                    "Encountered value conversion failures while comparing dictionaries",
                                );
                            }
                        },
                    );
                }
            }
        }
    }

    /// Scenario: Release-mode comparisons encounter constant dictionaries whose row counts differ.
    /// Guarantees: Output retains the left row count, missing right rows compare as null, and repeated pairs are evaluated once.
    #[cfg(not(debug_assertions))]
    #[test]
    fn dictionary_comparison_preserves_mismatched_constant_lengths() {
        for (left_len, right_len) in [(0, 2), (2, 0), (65, 63), (63, 65)] {
            run_bound_diagnostic_test_with_level(
                ColumnarEngineDiagnosticLevel::Warn,
                |receiver| {
                    let calls = Cell::new(0);
                    let BooleanArrayOrValue::Array(result) = compare_dictionary_to_dictionary(
                        receiver,
                        Dictionary::new_scalar(
                            DictionaryKeyType::Int8,
                            left_len,
                            ValueOrRef::Integer(3),
                        ),
                        Dictionary::new_scalar(
                            DictionaryKeyType::UInt16,
                            right_len,
                            ValueOrRef::Integer(1),
                        ),
                        |left, right| {
                            calls.set(calls.get() + 1);
                            match (left, right) {
                                (Value::Null, _) | (_, Value::Null) => false,
                                _ => {
                                    Value::compare_values(&QueryLocation::new_fake(), left, right)
                                        .expect("integer operands")
                                        > 0
                                }
                            }
                        },
                    ) else {
                        panic!("expected row-wise length-mismatch fallback");
                    };
                    assert_eq!(
                        result.iter().collect::<Vec<_>>(),
                        (0..left_len)
                            .map(|row| Some(row < right_len))
                            .collect::<Vec<_>>(),
                    );
                    assert_eq!(
                        calls.get(),
                        usize::from(left_len > 0)
                            + usize::from(right_len > 0 && right_len < left_len),
                    );
                },
                |diagnostics| assert!(diagnostics.is_empty(), "{diagnostics:?}"),
            );
        }
    }

    /// Scenario: Sliced explicit or implicit dictionaries produce empty, single-row, and bitmap-word-boundary comparisons.
    /// Guarantees: Packed results retain every row and tail bit, and pair caching preserves comparison callback counts.
    #[test]
    fn dictionary_comparison_preserves_packed_word_boundaries() {
        for length in [0, 1, 63, 64, 65] {
            for (left_unique, right_unique) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                run_bound_diagnostic_test_with_level(
                    ColumnarEngineDiagnosticLevel::Warn,
                    |receiver| {
                        let dictionary = |unique: bool, right: bool| {
                            let stored: Vec<i64> =
                                if right { vec![3, 2, 1] } else { vec![1, 2, 3] };
                            let index = |row: usize| {
                                if right { (row / 3) % 3 } else { row % 3 }
                            };
                            if unique {
                                let values = Int64Array::from(
                                    (0..=length)
                                        .map(|row| stored[index(row)])
                                        .collect::<Vec<_>>(),
                                )
                                .slice(1, length);
                                Dictionary::new_unique_values(
                                    DictionaryKeyType::Int8,
                                    DictionaryValueArray::from(&values),
                                )
                            } else {
                                let keys = UInt8Array::from(
                                    (0..=length)
                                        .map(|row| {
                                            u8::try_from(index(row)).expect("fixture key fits")
                                        })
                                        .collect::<Vec<_>>(),
                                )
                                .slice(1, length);
                                Dictionary::new(
                                    keys.into(),
                                    DictionaryValueArray::from(&Int64Array::from(stored)),
                                )
                                .expect("valid repeated-pair fixture")
                            }
                        };
                        let calls = Cell::new(0);
                        let BooleanArrayOrValue::Array(result) = compare_dictionary_to_dictionary(
                            receiver,
                            dictionary(left_unique, false),
                            dictionary(right_unique, true),
                            |left, right| {
                                calls.set(calls.get() + 1);
                                Value::compare_values(&QueryLocation::new_fake(), left, right)
                                    .expect("integer comparison")
                                    <= 0
                            },
                        ) else {
                            panic!("expected row-dependent comparison");
                        };
                        let expected = (1..=length)
                            .map(|row| Some(row % 3 < 3 - (row / 3) % 3))
                            .collect::<Vec<_>>();
                        assert_eq!(result.iter().collect::<Vec<_>>(), expected);
                        assert_eq!(
                            calls.get(),
                            if left_unique || right_unique {
                                length
                            } else {
                                length.min(9)
                            },
                        );
                    },
                    |diagnostics| assert!(diagnostics.is_empty(), "{diagnostics:?}"),
                );
            }
        }
    }

    /// Scenario: Empty or two-row sliced key arrays retain a large value table containing unused overflowing UInt64 values on either side.
    /// Guarantees: Comparison visits only referenced pairs, preserves operand orientation and row counts, and emits no warnings for unused values.
    #[test]
    fn dictionary_comparison_preserves_sparse_sliced_value_tables() {
        let mut stored_values = vec![u64::MAX; 16_384];
        stored_values[0] = 3;
        stored_values[1] = 1;
        let values = DictionaryValueArray::from(&UInt64Array::from(stored_values));
        for length in [0, 2] {
            for reversed in [false, true] {
                run_bound_diagnostic_test_with_level(
                    ColumnarEngineDiagnosticLevel::Warn,
                    |receiver| {
                        let large = Dictionary::new(
                            Int8Array::from(vec![None, Some(0), Some(1), None])
                                .slice(1, length)
                                .into(),
                            values.clone(),
                        )
                        .expect("valid large value table");
                        let small = Dictionary::new(
                            UInt8Array::from(vec![None, None, Some(0), Some(1)])
                                .slice(2, length)
                                .into(),
                            DictionaryValueArray::from(&UInt64Array::from(vec![1, 2])),
                        )
                        .expect("valid small value table");
                        let (left, right) = if reversed {
                            (small, large)
                        } else {
                            (large, small)
                        };
                        let comparison_count = Cell::new(0);
                        let BooleanArrayOrValue::Array(result) =
                            compare_dictionary_to_dictionary(receiver, left, right, |l, r| {
                                comparison_count.set(comparison_count.get() + 1);
                                Value::compare_values(&QueryLocation::new_fake(), l, r)
                                    .expect("referenced integer operands")
                                    >= 0
                            })
                        else {
                            panic!("expected row-dependent comparison");
                        };
                        let expected = if reversed {
                            [Some(false), Some(true)]
                        } else {
                            [Some(true), Some(false)]
                        };
                        assert_eq!(result.iter().collect::<Vec<_>>(), &expected[..length],);
                        assert_eq!(result.len(), length);
                        assert_eq!(comparison_count.get(), length);
                    },
                    |diagnostics| assert!(diagnostics.is_empty(), "{diagnostics:?}"),
                );
            }
        }
    }

    /// Scenario: Tables occur on either or both sides of equality, opposite scalar nulls or nullable dictionaries.
    /// Guarantees: Unsupported tables return null without panicking or comparing as null values, and emit one warning attributed to the comparison.
    #[test]
    fn logical_table_comparisons_return_null_with_diagnostics() {
        for (left_table, right_table, other_dictionary) in [
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (true, false, true),
            (false, true, true),
        ] {
            let operand = |is_table, name| {
                if is_table {
                    ScalarExpression::Source(SourceScalarExpression::new(
                        QueryLocation::new_fake(),
                        ValueAccessor::new_with_selectors(vec![]),
                    ))
                } else if other_dictionary {
                    source_expression(name)
                } else {
                    ordering_literal(None)
                }
            };
            let expression = LogicalExpression::EqualTo(EqualToLogicalExpression::new(
                QueryLocation::new_fake(),
                operand(left_table, "left"),
                operand(right_table, "right"),
                false,
            ));
            let records = TestRecords::new().with_values(HashMap::from([
                (
                    "left".into(),
                    Dictionary::new_null(DictionaryKeyType::Int8, 3),
                ),
                (
                    "right".into(),
                    Dictionary::new_null(DictionaryKeyType::UInt8, 3),
                ),
            ]));
            run_logical_expression_test_with_state(
                ExecutionContextState::new()
                    .with_records(records)
                    .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                &expression,
                |result, diagnostics| {
                    assert_logical_rows(result, &[None; 3]);
                    assert_eq!(diagnostics.len(), 1);
                    assert_eq!(
                        diagnostics[0].get_diagnostic_level(),
                        ColumnarEngineDiagnosticLevel::Warn,
                    );
                    assert_eq!(
                        diagnostics[0].get_message(),
                        if left_table {
                            "Table on left side of comparison operation is not currently supported"
                        } else {
                            "Table on right side of comparison operation is not currently supported"
                        },
                    );
                    let LogicalExpression::EqualTo(comparison) = &expression else {
                        panic!("expected equality comparison");
                    };
                    assert!(std::ptr::addr_eq(
                        diagnostics[0].get_expression(),
                        comparison as &dyn Expression,
                    ));
                },
            );
        }
    }

    /// Scenario: Equality, contains, and regex matching mix scalar and row-dependent dictionaries with repeated value-index pairs.
    /// Guarantees: All four operand representations preserve argument orientation, case sensitivity, row order, and pair-cache results without warnings.
    #[test]
    fn logical_string_comparisons_match_operand_representations() {
        enum Operator {
            EqualTo(bool),
            Contains(bool),
            Matches,
        }

        for (operator, left_value, right_value, expected) in [
            (Operator::EqualTo(false), "Alpha", "alpha", false),
            (Operator::EqualTo(true), "Alpha", "alpha", true),
            (Operator::Contains(false), "AlphaBeta", "beta", false),
            (Operator::Contains(true), "AlphaBeta", "beta", true),
            (Operator::Matches, "AlphaBeta", "^Alpha", true),
            (Operator::Matches, "AlphaBeta", "^alpha", false),
        ] {
            for (left_dictionary, right_dictionary) in
                [(false, false), (false, true), (true, false), (true, true)]
            {
                let left = if left_dictionary {
                    source_expression("left")
                } else {
                    string_literal(left_value)
                };
                let right = if right_dictionary {
                    source_expression("right")
                } else {
                    string_literal(right_value)
                };
                let expression =
                    match &operator {
                        Operator::EqualTo(case_insensitive) => {
                            LogicalExpression::EqualTo(EqualToLogicalExpression::new(
                                QueryLocation::new_fake(),
                                left,
                                right,
                                *case_insensitive,
                            ))
                        }
                        Operator::Contains(case_insensitive) => {
                            LogicalExpression::Contains(ContainsLogicalExpression::new(
                                QueryLocation::new_fake(),
                                left,
                                right,
                                *case_insensitive,
                            ))
                        }
                        Operator::Matches => LogicalExpression::Matches(
                            MatchesLogicalExpression::new(QueryLocation::new_fake(), left, right),
                        ),
                    };
                let records = TestRecords::new().with_values(HashMap::from([
                    (
                        "left".into(),
                        Dictionary::new(
                            Int8Array::from(vec![0, 1, 0]).into(),
                            DictionaryValueArray::from(&StringArray::from(vec![
                                left_value,
                                "unrelated",
                            ])),
                        )
                        .expect("valid left dictionary"),
                    ),
                    (
                        "right".into(),
                        Dictionary::new(
                            UInt8Array::from(vec![0, 1, 0]).into(),
                            DictionaryValueArray::from(&StringArray::from(vec![
                                right_value,
                                "unrelated",
                            ])),
                        )
                        .expect("valid right dictionary"),
                    ),
                ]));
                let expected = match (left_dictionary, right_dictionary) {
                    (false, false) => [Some(expected); 3],
                    (true, true) => [Some(expected), Some(true), Some(expected)],
                    _ => [Some(expected), Some(false), Some(expected)],
                };
                run_logical_expression_test_with_state(
                    ExecutionContextState::new()
                        .with_records(records)
                        .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                    &expression,
                    |result, diagnostics| {
                        assert_logical_rows(result, &expected);
                        assert!(diagnostics.is_empty(), "{diagnostics:?}");
                    },
                );
            }
        }
    }

    /// Scenario: Scalar comparisons use compact tables, sparse slices, implicit prefixes, or empty rows with unused invalid patterns or UInt64 values.
    /// Guarantees: Both scalar operand orientations suppress unused failures, including when speculative results are uniformly false.
    #[test]
    fn logical_hybrid_comparisons_ignore_unreferenced_failures() {
        for (implicit, value_count) in [(false, 3), (false, 128), (true, 128)] {
            for empty in [false, true] {
                for matches in [false, true] {
                    let mut patterns = vec!["["; value_count];
                    patterns[..2].copy_from_slice(&["^a$", "^a$"]);
                    let mut numbers = vec![u64::MAX; value_count];
                    numbers[..2].copy_from_slice(&[3, 3]);
                    for (dictionary_left, values, scalar) in [
                        (
                            false,
                            DictionaryValueArray::from(&StringArray::from(patterns)),
                            if matches { "a" } else { "b" },
                        ),
                        (
                            false,
                            DictionaryValueArray::from(&UInt64Array::from(numbers.clone())),
                            if matches { "3" } else { "b" },
                        ),
                        (
                            true,
                            DictionaryValueArray::from(&UInt64Array::from(numbers)),
                            if matches { "^3$" } else { "^b$" },
                        ),
                    ] {
                        let length = if empty {
                            0
                        } else if implicit {
                            2
                        } else {
                            4
                        };
                        let keys = if implicit {
                            DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, length)
                        } else {
                            Int8Array::from(vec![None, Some(0), Some(0), Some(0), Some(0), None])
                                .slice(1, length)
                                .into()
                        };
                        let dictionary =
                            Dictionary::new(keys, values).expect("valid comparison input");
                        let (left, right) = if dictionary_left {
                            (source_expression("input"), string_literal(scalar))
                        } else {
                            (string_literal(scalar), source_expression("input"))
                        };
                        let expression = LogicalExpression::Matches(MatchesLogicalExpression::new(
                            QueryLocation::new_fake(),
                            left,
                            right,
                        ));
                        let records = TestRecords::new()
                            .with_values(HashMap::from([("input".into(), dictionary)]));
                        run_logical_expression_test_with_state(
                            ExecutionContextState::new()
                                .with_records(records)
                                .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                            &expression,
                            |result, diagnostics| {
                                assert_logical_rows(result, &vec![Some(matches); length]);
                                assert!(diagnostics.is_empty(), "{diagnostics:?}");
                            },
                        );
                    }
                }
            }
        }
    }

    /// Scenario: Scalar or dictionary haystacks and patterns repeatedly reference one invalid regex pattern.
    /// Guarantees: Regex failures produce valid false rows and one parse warning attributed to the matches expression across every operand representation.
    #[test]
    fn logical_matches_preserves_invalid_pattern_diagnostics() {
        for (left_dictionary, right_dictionary) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let left = if left_dictionary {
                source_expression("left")
            } else {
                string_literal("Alpha")
            };
            let right = if right_dictionary {
                source_expression("right")
            } else {
                string_literal("[")
            };
            let expression = LogicalExpression::Matches(MatchesLogicalExpression::new(
                QueryLocation::new_fake(),
                left,
                right,
            ));
            let records = TestRecords::new().with_values(HashMap::from([
                (
                    "left".into(),
                    Dictionary::new(
                        Int8Array::from(vec![0; 3]).into(),
                        DictionaryValueArray::from(&StringArray::from(vec!["Alpha"])),
                    )
                    .expect("valid left dictionary"),
                ),
                (
                    "right".into(),
                    Dictionary::new(
                        UInt8Array::from(vec![0; 3]).into(),
                        DictionaryValueArray::from(&StringArray::from(vec!["["])),
                    )
                    .expect("valid right dictionary"),
                ),
            ]));
            run_logical_expression_test_with_state(
                ExecutionContextState::new()
                    .with_records(records)
                    .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                &expression,
                |result, diagnostics| {
                    assert_logical_rows(result, &[Some(false); 3]);
                    assert_eq!(diagnostics.len(), 1);
                    assert_eq!(
                        diagnostics[0].get_diagnostic_level(),
                        ColumnarEngineDiagnosticLevel::Warn,
                    );
                    assert!(
                        diagnostics[0]
                            .get_message()
                            .starts_with("Failed to parse Regex from pattern:"),
                        "{:?}",
                        diagnostics[0].get_message(),
                    );
                    let LogicalExpression::Matches(matches) = &expression else {
                        panic!("expected matches expression");
                    };
                    assert!(std::ptr::addr_eq(
                        diagnostics[0].get_expression(),
                        matches as &dyn Expression,
                    ));
                },
            );
        }
    }

    /// Scenario: NOT evaluates a sliced Boolean dictionary containing null, false, and true rows.
    /// Guarantees: Negation preserves row alignment, null validity, and the dictionary key type while flipping non-null values.
    #[test]
    fn logical_not_preserves_sliced_nullable_rows() {
        let values =
            BooleanArray::from(vec![Some(false), None, Some(false), Some(true)]).slice(1, 3);
        let records = TestRecords::new().with_values(HashMap::from([(
            "flag".into(),
            Dictionary::new_boolean(DictionaryKeyType::UInt8, values),
        )]));
        let expression = LogicalExpression::Not(NotLogicalExpression::new(
            QueryLocation::new_fake(),
            logical_source_expression("flag"),
        ));
        run_logical_expression_test(records, &expression, |result, _| {
            let ResolvedLogicalValue::Array { data_type, .. } = &result else {
                panic!("expected Boolean array");
            };
            assert_eq!(*data_type, DictionaryKeyType::UInt8);
            assert_logical_rows(result, &[None, Some(true), Some(false)]);
        });
    }

    /// Scenario: Overflowing UInt64 and timestamp entries on either operand participate in several distinct and repeated comparison pairs.
    /// Guarantees: Failed conversions retain null comparison semantics and emit one count-free warning per comparison, even when both failure categories occur.
    #[test]
    fn dictionary_comparison_conversion_failures_emit_one_warning() {
        for (left_values, right_values, expected, reversed_expected) in [
            (
                DictionaryValueArray::from(&UInt64Array::from(vec![u64::MAX, 2])),
                DictionaryValueArray::from(&UInt64Array::from(vec![0, 1, 2])),
                [false, false, false, true, true, false, false, false],
                [false, false, false, false, true, false, false, false],
            ),
            (
                DictionaryValueArray::from(&TimestampSecondArray::from(vec![i64::MAX, 2])),
                DictionaryValueArray::from(&TimestampSecondArray::from(vec![0, 1, 2])),
                [false, false, false, true, true, false, false, false],
                [false, false, false, false, true, false, false, false],
            ),
            (
                DictionaryValueArray::from(&UInt64Array::from(vec![u64::MAX, 2])),
                DictionaryValueArray::from(&TimestampSecondArray::from(vec![
                    i64::MAX,
                    i64::MIN,
                    i64::MAX - 1,
                ])),
                [false; 8],
                [false; 8],
            ),
        ] {
            for reversed in [false, true] {
                let left = Dictionary::new(
                    Int8Array::from(vec![
                        Some(0),
                        Some(0),
                        Some(0),
                        Some(1),
                        Some(1),
                        None,
                        Some(1),
                        Some(0),
                    ])
                    .into(),
                    left_values.clone(),
                )
                .expect("valid left dictionary");
                let right = Dictionary::new(
                    UInt8Array::from(vec![
                        Some(0),
                        Some(1),
                        Some(2),
                        Some(1),
                        Some(2),
                        Some(2),
                        None,
                        Some(0),
                    ])
                    .into(),
                    right_values.clone(),
                )
                .expect("valid right dictionary");
                let (left, right, expected) = if reversed {
                    (right, left, reversed_expected)
                } else {
                    (left, right, expected)
                };
                let records = TestRecords::new().with_values(HashMap::from([
                    ("left".into(), left),
                    ("right".into(), right),
                ]));
                let expression = LogicalExpression::GreaterThanOrEqualTo(
                    GreaterThanOrEqualToLogicalExpression::new(
                        QueryLocation::new_fake(),
                        source_expression("left"),
                        source_expression("right"),
                    ),
                );
                run_logical_expression_test_with_state(
                    ExecutionContextState::new()
                        .with_records(records)
                        .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                    &expression,
                    |result, diagnostics| {
                        assert_logical_rows(result, &expected.map(Some));
                        assert_eq!(diagnostics.len(), 1);
                        assert_eq!(
                            diagnostics[0].get_diagnostic_level(),
                            ColumnarEngineDiagnosticLevel::Warn,
                        );
                        assert_eq!(
                            diagnostics[0].get_message(),
                            "Encountered value conversion failures while comparing dictionaries",
                        );
                        let LogicalExpression::GreaterThanOrEqualTo(comparison) = &expression
                        else {
                            panic!("expected greater-than-or-equal comparison");
                        };
                        assert!(std::ptr::addr_eq(
                            diagnostics[0].get_expression(),
                            comparison as &dyn Expression,
                        ));
                    },
                );
            }
        }
    }

    /// Scenario: Dictionary comparisons reference valid values and null keys while overflowing UInt64 or timestamp entries remain unused.
    /// Guarantees: Comparison stays lazy, preserves valid and null row results, and emits no warnings for unreferenced conversion failures.
    #[test]
    fn dictionary_comparison_ignores_unused_conversion_failures() {
        for values in [
            DictionaryValueArray::from(&UInt64Array::from(vec![2, u64::MAX])),
            DictionaryValueArray::from(&TimestampSecondArray::from(vec![2, i64::MAX])),
        ] {
            let left = Dictionary::new(
                Int8Array::from(vec![None, Some(0), Some(0), Some(0)]).into(),
                values.clone(),
            )
            .expect("valid left dictionary");
            let right = Dictionary::new(
                UInt8Array::from(vec![Some(0), None, Some(0), Some(0)]).into(),
                values,
            )
            .expect("valid right dictionary");
            let records = TestRecords::new().with_values(HashMap::from([
                ("left".into(), left),
                ("right".into(), right),
            ]));
            let expression = LogicalExpression::GreaterThanOrEqualTo(
                GreaterThanOrEqualToLogicalExpression::new(
                    QueryLocation::new_fake(),
                    source_expression("left"),
                    source_expression("right"),
                ),
            );
            run_logical_expression_test_with_state(
                ExecutionContextState::new()
                    .with_records(records)
                    .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                &expression,
                |result, diagnostics| {
                    assert_logical_rows(
                        result,
                        &[Some(false), Some(false), Some(true), Some(true)],
                    );
                    assert!(diagnostics.is_empty(), "{diagnostics:?}");
                },
            );
        }
    }

    /// Scenario: Scalar and dictionary operands cover both-null, one-null, and greater/equal/less integer comparisons.
    /// Guarantees: Greater-than-or-equal returns false for any null operand without warnings and preserves non-null ordering across every operand representation.
    #[test]
    fn logical_greater_than_or_equal_matches_null_policy_across_representations() {
        for (left_value, right_value, expected) in [
            (None, None, false),
            (None, Some(1), false),
            (Some(1), None, false),
            (Some(2), Some(1), true),
            (Some(1), Some(1), true),
            (Some(0), Some(1), false),
        ] {
            for (left_dictionary, right_dictionary) in
                [(false, false), (false, true), (true, false), (true, true)]
            {
                let left = if left_dictionary {
                    source_expression("left")
                } else {
                    ordering_literal(left_value)
                };
                let right = if right_dictionary {
                    source_expression("right")
                } else {
                    ordering_literal(right_value)
                };
                let expression = LogicalExpression::GreaterThanOrEqualTo(
                    GreaterThanOrEqualToLogicalExpression::new(
                        QueryLocation::new_fake(),
                        left,
                        right,
                    ),
                );
                let records = TestRecords::new().with_values(HashMap::from([
                    (
                        "left".into(),
                        Dictionary::new_unique_values(
                            DictionaryKeyType::Int8,
                            DictionaryValueArray::from(&Int64Array::from(vec![left_value; 3])),
                        ),
                    ),
                    (
                        "right".into(),
                        Dictionary::new_unique_values(
                            DictionaryKeyType::Int8,
                            DictionaryValueArray::from(&Int64Array::from(vec![right_value; 3])),
                        ),
                    ),
                ]));
                run_logical_expression_test_with_state(
                    ExecutionContextState::new()
                        .with_records(records)
                        .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                    &expression,
                    |result, diagnostics| {
                        assert_logical_rows(result, &[Some(expected); 3]);
                        assert!(diagnostics.is_empty(), "{diagnostics:?}");
                    },
                );
            }
        }
    }

    /// Scenario: Row-dependent dictionary comparisons mix null keys, stored null values, and integer ordering boundaries.
    /// Guarantees: Null comparisons produce valid false rows, non-null comparisons retain row order and results, and ordinary nulls emit no warnings.
    #[test]
    fn logical_greater_than_or_equal_preserves_mixed_dictionary_rows() {
        let left = Dictionary::new(
            Int8Array::from(vec![None, Some(0), Some(1), Some(1), Some(2), Some(0)]).into(),
            DictionaryValueArray::from(&Int64Array::from(vec![Some(1), Some(2), None])),
        )
        .expect("valid left dictionary");
        let right = Dictionary::new(
            UInt8Array::from(vec![Some(0), None, Some(1), Some(2), Some(1), Some(2)]).into(),
            DictionaryValueArray::from(&Int64Array::from(vec![None, Some(1), Some(2)])),
        )
        .expect("valid right dictionary");
        let records = TestRecords::new().with_values(HashMap::from([
            ("left".into(), left),
            ("right".into(), right),
        ]));
        let expression =
            LogicalExpression::GreaterThanOrEqualTo(GreaterThanOrEqualToLogicalExpression::new(
                QueryLocation::new_fake(),
                source_expression("left"),
                source_expression("right"),
            ));
        run_logical_expression_test_with_state(
            ExecutionContextState::new()
                .with_records(records)
                .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
            &expression,
            |result, diagnostics| {
                assert_logical_rows(
                    result,
                    &[
                        Some(false),
                        Some(false),
                        Some(true),
                        Some(true),
                        Some(false),
                        Some(false),
                    ],
                );
                assert!(diagnostics.is_empty(), "{diagnostics:?}");
            },
        );
    }

    /// Scenario: Sliced Boolean columns contain all nine combinations of false, true, and null operands.
    /// Guarantees: AND and OR follow Kleene truth tables, including dominating false/true values and null results for indeterminate rows.
    #[test]
    fn logical_and_or_arrays_follow_kleene_truth_tables() {
        let left = BooleanArray::from(vec![
            Some(true),
            Some(false),
            Some(false),
            Some(false),
            Some(true),
            Some(true),
            Some(true),
            None,
            None,
            None,
        ])
        .slice(1, 9);
        let right = BooleanArray::from(vec![
            None,
            Some(false),
            Some(false),
            Some(true),
            None,
            Some(false),
            Some(true),
            None,
            Some(false),
            Some(true),
            None,
        ])
        .slice(2, 9);

        for (is_and, expected) in [
            (
                true,
                [
                    Some(false),
                    Some(false),
                    Some(false),
                    Some(false),
                    Some(true),
                    None,
                    Some(false),
                    None,
                    None,
                ],
            ),
            (
                false,
                [
                    Some(false),
                    Some(true),
                    None,
                    Some(true),
                    Some(true),
                    Some(true),
                    None,
                    Some(true),
                    None,
                ],
            ),
        ] {
            let left_expression = logical_source_expression("left");
            let right_expression = logical_source_expression("right");
            let expression = if is_and {
                LogicalExpression::And(AndLogicalExpression::new(
                    QueryLocation::new_fake(),
                    left_expression,
                    right_expression,
                ))
            } else {
                LogicalExpression::Or(OrLogicalExpression::new(
                    QueryLocation::new_fake(),
                    left_expression,
                    right_expression,
                ))
            };
            let records = TestRecords::new().with_values(HashMap::from([
                (
                    "left".into(),
                    Dictionary::new_boolean(DictionaryKeyType::Int8, left.clone()),
                ),
                (
                    "right".into(),
                    Dictionary::new_boolean(DictionaryKeyType::Int8, right.clone()),
                ),
            ]));
            run_logical_expression_test(records, &expression, |result, _| {
                assert_logical_rows(result, &expected)
            });
        }
    }

    /// Scenario: All nine false/true/null scalar pairs are evaluated with AND and OR.
    /// Guarantees: Both operators follow Kleene truth tables in either operand order, and ordinary nulls emit no conversion warnings.
    #[test]
    fn logical_and_or_scalars_follow_kleene_truth_tables() {
        for (left, right, expected_and, expected_or) in [
            (Some(false), Some(false), Some(false), Some(false)),
            (Some(false), Some(true), Some(false), Some(true)),
            (Some(false), None, Some(false), None),
            (Some(true), Some(false), Some(false), Some(true)),
            (Some(true), Some(true), Some(true), Some(true)),
            (Some(true), None, None, Some(true)),
            (None, Some(false), Some(false), None),
            (None, Some(true), None, Some(true)),
            (None, None, None, None),
        ] {
            for (is_and, expected) in [(true, expected_and), (false, expected_or)] {
                let expression = if is_and {
                    LogicalExpression::And(AndLogicalExpression::new(
                        QueryLocation::new_fake(),
                        logical_boolean_literal(left),
                        logical_boolean_literal(right),
                    ))
                } else {
                    LogicalExpression::Or(OrLogicalExpression::new(
                        QueryLocation::new_fake(),
                        logical_boolean_literal(left),
                        logical_boolean_literal(right),
                    ))
                };
                run_logical_expression_test_with_state(
                    ExecutionContextState::new()
                        .with_records(TestRecords::new())
                        .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                    &expression,
                    |result, diagnostics| {
                        assert_logical_rows(result, &[expected; 3]);
                        assert!(diagnostics.is_empty(), "{diagnostics:?}");
                    },
                );
            }
        }
    }

    /// Scenario: Null literals and unconvertible strings are evaluated directly and through NOT.
    /// Guarantees: Both produce null results, genuine nulls remain quiet, and invalid strings retain one warning attributed to the scalar operand.
    #[test]
    fn logical_scalar_nulls_preserve_conversion_diagnostics() {
        for is_null in [true, false] {
            for is_not in [true, false] {
                let scalar = if is_null {
                    ordering_literal(None)
                } else {
                    ScalarExpression::Static(StaticScalarExpression::String(
                        StringScalarExpression::new(QueryLocation::new_fake(), "invalid"),
                    ))
                };
                let operand = LogicalExpression::Scalar(scalar);
                let expression = if is_not {
                    LogicalExpression::Not(NotLogicalExpression::new(
                        QueryLocation::new_fake(),
                        operand,
                    ))
                } else {
                    operand
                };
                run_logical_expression_test_with_state(
                    ExecutionContextState::new()
                        .with_records(TestRecords::new())
                        .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                    &expression,
                    |result, diagnostics| {
                        assert_logical_rows(result, &[None; 3]);
                        if is_null {
                            assert!(diagnostics.is_empty(), "{diagnostics:?}");
                        } else {
                            assert_eq!(diagnostics.len(), 1);
                            assert_eq!(
                                diagnostics[0].get_diagnostic_level(),
                                ColumnarEngineDiagnosticLevel::Warn,
                            );
                            assert_eq!(
                                diagnostics[0].get_message(),
                                "Value of 'String' type returned by scalar expression could not be converted to bool",
                            );
                            let operand = match &expression {
                                LogicalExpression::Not(not) => not.get_inner_expression(),
                                operand => operand,
                            };
                            let LogicalExpression::Scalar(scalar) = operand else {
                                panic!("expected scalar operand");
                            };
                            assert!(std::ptr::addr_eq(
                                diagnostics[0].get_expression(),
                                scalar as &dyn Expression,
                            ));
                        }
                    },
                );
            }
        }
    }

    /// Scenario: False AND or true OR left operands are scalars, uniform columns, or nullable columns, with an invalid string on the right.
    /// Guarantees: Only non-null dominating operands short-circuit; nullable columns preserve null rows and right-operand warnings.
    #[test]
    fn logical_and_or_preserve_dominating_short_circuits() {
        for is_and in [true, false] {
            for (left_array, nullable) in [(true, false), (false, false), (true, true)] {
                let dominating = !is_and;
                let left = if left_array {
                    logical_source_expression("flag")
                } else {
                    logical_boolean_literal(Some(dominating))
                };
                let right = LogicalExpression::Scalar(ScalarExpression::Static(
                    StaticScalarExpression::String(StringScalarExpression::new(
                        QueryLocation::new_fake(),
                        "invalid",
                    )),
                ));
                let expression = if is_and {
                    LogicalExpression::And(AndLogicalExpression::new(
                        QueryLocation::new_fake(),
                        left,
                        right,
                    ))
                } else {
                    LogicalExpression::Or(OrLogicalExpression::new(
                        QueryLocation::new_fake(),
                        left,
                        right,
                    ))
                };
                let records = TestRecords::new().with_values(HashMap::from([(
                    "flag".into(),
                    Dictionary::new_boolean(
                        DictionaryKeyType::Int8,
                        BooleanArray::from(vec![
                            Some(dominating),
                            (!nullable).then_some(dominating),
                            Some(dominating),
                        ]),
                    ),
                )]));
                run_logical_expression_test_with_state(
                    ExecutionContextState::new()
                        .with_records(records)
                        .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                    &expression,
                    |result, diagnostics| {
                        assert_logical_rows(
                            result,
                            &[
                                Some(dominating),
                                (!nullable).then_some(dominating),
                                Some(dominating),
                            ],
                        );
                        if nullable {
                            assert_eq!(diagnostics.len(), 1);
                            assert_eq!(
                                diagnostics[0].get_message(),
                                "Value of 'String' type returned by scalar expression could not be converted to bool",
                            );
                        } else {
                            assert!(diagnostics.is_empty(), "{diagnostics:?}");
                        }
                    },
                );
            }
        }
    }

    /// Scenario: False, true, or null scalar operands appear on either side of a sliced nullable Boolean column.
    /// Guarantees: Scalar broadcasting follows Kleene logic in both operand orders, preserves sliced row alignment, and propagates scalar nulls except for dominating row values.
    #[test]
    fn logical_and_or_broadcast_scalar_truth_values() {
        let values =
            BooleanArray::from(vec![Some(true), None, Some(false), Some(true)]).slice(1, 3);
        for is_and in [true, false] {
            for scalar in [Some(false), Some(true), None] {
                for scalar_on_left in [true, false] {
                    let scalar_expression = logical_boolean_literal(scalar);
                    let column_expression = logical_source_expression("flag");
                    let (left, right) = if scalar_on_left {
                        (scalar_expression, column_expression)
                    } else {
                        (column_expression, scalar_expression)
                    };
                    let expression = if is_and {
                        LogicalExpression::And(AndLogicalExpression::new(
                            QueryLocation::new_fake(),
                            left,
                            right,
                        ))
                    } else {
                        LogicalExpression::Or(OrLogicalExpression::new(
                            QueryLocation::new_fake(),
                            left,
                            right,
                        ))
                    };
                    let expected = match (is_and, scalar) {
                        (true, Some(false)) => [Some(false); 3],
                        (false, Some(true)) => [Some(true); 3],
                        (true, None) => [None, Some(false), None],
                        (false, None) => [None, None, Some(true)],
                        _ => [None, Some(false), Some(true)],
                    };
                    let records = TestRecords::new().with_values(HashMap::from([(
                        "flag".into(),
                        Dictionary::new_boolean(DictionaryKeyType::Int8, values.clone()),
                    )]));
                    run_logical_expression_test(records, &expression, |result, _| {
                        assert_logical_rows(result, &expected)
                    });
                }
            }
        }
    }

    /// Scenario: AND/OR combine mixed Boolean columns or scalar nulls into uniform or false/null-only rows.
    /// Guarantees: Uniform compound results fold to the matching Single, while false/null mixes stay row-wise.
    #[test]
    fn logical_compound_results_fold_uniform_arrays() {
        let column = |values: Vec<Option<bool>>| {
            Dictionary::new_boolean(DictionaryKeyType::Int8, BooleanArray::from(values))
        };
        let records = || {
            TestRecords::new().with_values(HashMap::from([
                ("left".into(), column(vec![Some(true), Some(false)])),
                ("right".into(), column(vec![Some(false), Some(true)])),
                ("partial".into(), column(vec![Some(true), None])),
                ("falsy".into(), column(vec![Some(false), None])),
            ]))
        };
        let and = |left, right| {
            LogicalExpression::And(AndLogicalExpression::new(
                QueryLocation::new_fake(),
                left,
                right,
            ))
        };
        let or = |left, right| {
            LogicalExpression::Or(OrLogicalExpression::new(
                QueryLocation::new_fake(),
                left,
                right,
            ))
        };

        for (expression, expected) in [
            (
                or(
                    logical_source_expression("left"),
                    logical_source_expression("right"),
                ),
                Some(true),
            ),
            (
                and(
                    logical_source_expression("left"),
                    logical_source_expression("right"),
                ),
                Some(false),
            ),
            (
                and(
                    logical_source_expression("partial"),
                    logical_boolean_literal(None),
                ),
                None,
            ),
        ] {
            run_logical_expression_test(records(), &expression, |result, _| {
                assert!(
                    matches!(result, ResolvedLogicalValue::Single(actual) if actual == expected),
                    "{result:?}",
                );
            });
        }

        run_logical_expression_test(
            records(),
            &and(
                logical_source_expression("falsy"),
                logical_boolean_literal(Some(true)),
            ),
            |result, _| {
                let ResolvedLogicalValue::Array { values, .. } = result else {
                    panic!("false/null mix must stay row-wise: {result:?}");
                };
                assert_eq!(values.iter().collect::<Vec<_>>(), [Some(false), None]);
            },
        );
    }

    /// Scenario: Scalar-null AND/OR receive empty, sliced, and word-boundary Boolean arrays with independently offset validity buffers or all-null inputs.
    /// Guarantees: Bitmap specialization preserves Kleene results, row counts, array shape, and key type regardless of unused null-row value bits.
    #[test]
    fn logical_scalar_nulls_preserve_sliced_bitmap_rows() {
        for offset in [0, 1, 7, 63] {
            for length in [0, 1, 2, 63, 64, 65] {
                let bits = BooleanBuffer::collect_bool(offset + length, |row| row % 2 != 0)
                    .slice(offset, length);
                let validity = BooleanBuffer::collect_bool(offset + length + 3, |row| row % 3 != 0)
                    .slice(offset + 3, length);
                for nulls in [
                    None,
                    Some(NullBuffer::new(validity)),
                    Some(NullBuffer::new_null(length)),
                ] {
                    let input = BooleanArray::new(bits.clone(), nulls);
                    for is_and in [true, false] {
                        let expected = input
                            .iter()
                            .map(|value| match (is_and, value) {
                                (true, Some(false)) => Some(false),
                                (false, Some(true)) => Some(true),
                                _ => None,
                            })
                            .collect::<Vec<_>>();
                        let value = ResolvedLogicalValue::Array {
                            data_type: DictionaryKeyType::Int16,
                            values: input.clone(),
                        };
                        let result = if is_and {
                            and_with_null(value)
                        } else {
                            or_with_null(value)
                        };
                        let ResolvedLogicalValue::Array { data_type, values } = result else {
                            panic!("scalar-null array operation must preserve array shape");
                        };
                        assert_eq!(data_type, DictionaryKeyType::Int16);
                        assert_eq!(values.iter().collect::<Vec<_>>(), expected);
                    }
                }
            }
        }
    }

    /// Scenario: A logical scalar expression reads sliced Boolean keys with an implicit Boolean value table.
    /// Guarantees: The canonical fast path preserves row values, key type, and both bitmap buffers without copying.
    #[test]
    fn scalar_logical_boolean_fast_path_reuses_key_buffers() {
        let original = boolean_keys();
        let records = TestRecords::new().with_values(HashMap::from([(
            "flag".into(),
            Dictionary::new_boolean(DictionaryKeyType::Int8, original.clone()),
        )]));
        run_logical_expression_test(records, &logical_source_expression("flag"), |result, _| {
            let ResolvedLogicalValue::Array { data_type, values } = result else {
                panic!("expected Boolean array");
            };
            assert_eq!(data_type, DictionaryKeyType::Int8);
            assert_eq!(
                values.iter().collect::<Vec<_>>(),
                original.iter().collect::<Vec<_>>()
            );
            assert_eq!(
                values.values().values().as_ptr(),
                original.values().values().as_ptr()
            );
            assert_eq!(values.values().offset(), original.values().offset());
            let actual_nulls = values.nulls().expect("nullable rows");
            let original_nulls = original.nulls().expect("nullable rows");
            assert_eq!(
                actual_nulls.inner().values().as_ptr(),
                original_nulls.inner().values().as_ptr(),
            );
            assert_eq!(actual_nulls.offset(), original_nulls.offset());
        });
    }

    /// Scenario: Boolean keys address reversed Boolean, integer, string, or explicit canonical value tables.
    /// Guarantees: Logical conversion resolves the stored values across Vec, Set, and Arrow storage instead of interpreting key bits as truth values.
    #[test]
    fn scalar_logical_boolean_keys_transform_explicit_values() {
        let reversed = vec![ValueOrRef::Boolean(true), ValueOrRef::Boolean(false)];
        for (values, first, second) in [
            (reversed.clone().into(), true, false),
            (
                reversed.into_iter().collect::<ValueOrRefSet<'_>>().into(),
                true,
                false,
            ),
            (
                DictionaryValueArray::from(&Int32Array::from(vec![1, 0])),
                true,
                false,
            ),
            (
                DictionaryValueArray::from(&StringArray::from(vec!["true", "false"])),
                true,
                false,
            ),
            (
                vec![ValueOrRef::Boolean(false), ValueOrRef::Boolean(true)].into(),
                false,
                true,
            ),
        ] {
            let dictionary = Dictionary::new(
                DictionaryKeyArray::BooleanArray {
                    data_type: DictionaryKeyType::Int8,
                    values: boolean_keys(),
                },
                values,
            )
            .expect("valid Boolean keys");
            let records =
                TestRecords::new().with_values(HashMap::from([("flag".into(), dictionary)]));
            run_logical_expression_test(
                records,
                &logical_source_expression("flag"),
                |result, _| {
                    let ResolvedLogicalValue::Array { data_type, .. } = &result else {
                        panic!("expected Boolean array");
                    };
                    assert_eq!(*data_type, DictionaryKeyType::Int8);
                    let expected = [Some(first), Some(second), None, Some(first), None];
                    assert_logical_rows(result, &expected);
                },
            );
        }
    }

    /// Scenario: Compact and sparse logical columns retain invalid strings, integers, or timestamps that their rows never reference.
    /// Guarantees: Explicit, Boolean, implicit-prefix, scalar, null, and empty keys ignore unused failures across Arrow, Vec, and Set storage.
    #[test]
    fn scalar_logical_cast_ignores_unreferenced_failures() {
        for value_count in [2, 64] {
            let strings = DictionaryValueArray::from(&StringArray::from(
                (0..value_count)
                    .map(|index| if index == 0 { "true" } else { "invalid" })
                    .collect::<Vec<_>>(),
            ));
            let owned = (0..value_count)
                .map(|index| strings.get_value_at(index).expect("valid string"))
                .collect::<Vec<_>>();
            for values in [
                strings,
                owned.clone().into(),
                owned.into_iter().collect::<ValueOrRefSet<'_>>().into(),
                DictionaryValueArray::from(&UInt64Array::from(
                    (0..value_count)
                        .map(|index| if index == 0 { 1 } else { u64::MAX })
                        .collect::<Vec<_>>(),
                )),
                DictionaryValueArray::from(&TimestampSecondArray::from(
                    (0..value_count)
                        .map(|index| if index == 0 { 1 } else { i64::MAX })
                        .collect::<Vec<_>>(),
                )),
            ] {
                let mut key_arrays = vec![
                    Int32Array::from(vec![Some(0), None, Some(0)]).into(),
                    Int32Array::from(vec![None::<i32>; 3]).into(),
                    Int32Array::from(Vec::<i32>::new()).into(),
                    DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int32, 1),
                    DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int32, 0),
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int32,
                        length: 3,
                        value_index: Some(0),
                    },
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int32,
                        length: 3,
                        value_index: None,
                    },
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int32,
                        length: 0,
                        value_index: Some(1),
                    },
                ];
                if values.len() == 2 {
                    key_arrays.push(DictionaryKeyArray::BooleanArray {
                        data_type: DictionaryKeyType::Int8,
                        values: BooleanArray::from(vec![Some(false), None, Some(false)]),
                    });
                }
                for keys in key_arrays {
                    let expected = (0..keys.len())
                        .map(|row| keys.get_value_index_for_key_index(row).map(|_| true))
                        .collect::<Vec<_>>();
                    let records = TestRecords::new().with_values(HashMap::from([(
                        "flag".into(),
                        Dictionary::new(keys, values.clone()).expect("valid retained values"),
                    )]));
                    let expression = logical_source_expression("flag");
                    run_logical_expression_test_with_state(
                        ExecutionContextState::new()
                            .with_records(records)
                            .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                        &expression,
                        |result, diagnostics| {
                            assert_logical_rows(result, &expected);
                            assert!(diagnostics.is_empty(), "{diagnostics:?}");
                        },
                    );
                }
            }
        }
    }

    /// Scenario: Compact, sparse, implicit, and scalar logical columns reference repeated invalid values alongside false, true, and null rows.
    /// Guarantees: Failures remain null even without true rows or enabled warnings, and each referenced stored failure warns once on the scalar operand.
    #[test]
    fn scalar_logical_cast_preserves_referenced_failures() {
        for value_count in [4, 64] {
            let mut strings = vec![Some("invalid"); value_count];
            strings[1] = Some("true");
            strings[2] = None;
            strings[3] = Some("false");
            let mut integers = vec![Some(u64::MAX); value_count];
            integers[1] = Some(1);
            integers[2] = None;
            integers[3] = Some(0);
            let mut timestamps = vec![Some(i64::MAX); value_count];
            timestamps[1] = Some(1);
            timestamps[2] = None;
            timestamps[3] = Some(0);
            for (values, message) in [
                (
                    DictionaryValueArray::from(&StringArray::from(strings)),
                    "Value of 'String' type returned by scalar expression could not be converted to bool",
                ),
                (
                    DictionaryValueArray::from(&UInt64Array::from(integers)),
                    "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                ),
                (
                    DictionaryValueArray::from(&TimestampSecondArray::from(timestamps)),
                    "Encountered 1 Timestamp value(s) which could not be converted into 'DateTime'",
                ),
            ] {
                for keys in [
                    Int32Array::from(vec![Some(0), Some(0), Some(1), Some(2), Some(3), None])
                        .into(),
                    Int32Array::from(vec![Some(0), Some(0), Some(3), None]).into(),
                    DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int32, 4),
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int32,
                        length: 3,
                        value_index: Some(0),
                    },
                ] {
                    let message = if matches!(keys, DictionaryKeyArray::SingleValue { .. }) {
                        match values.get_value_at(0) {
                            Err(error) => error.to_string(),
                            Ok(_) => message.to_owned(),
                        }
                    } else {
                        message.to_owned()
                    };
                    let expected = (0..keys.len())
                        .map(|row| {
                            keys.get_value_index_for_key_index(row)
                                .and_then(|index| [None, Some(true), None, Some(false)][index])
                        })
                        .collect::<Vec<_>>();
                    for level in [
                        ColumnarEngineDiagnosticLevel::Warn,
                        ColumnarEngineDiagnosticLevel::Error,
                    ] {
                        let records = TestRecords::new().with_values(HashMap::from([(
                            "flag".into(),
                            Dictionary::new(keys.clone(), values.clone())
                                .expect("valid logical column"),
                        )]));
                        let expression = logical_source_expression("flag");
                        run_logical_expression_test_with_state(
                            ExecutionContextState::new()
                                .with_records(records)
                                .with_diagnostic_level(level),
                            &expression,
                            |result, diagnostics| {
                                assert_logical_rows(result, &expected);
                                assert_eq!(
                                    diagnostics.len(),
                                    usize::from(level == ColumnarEngineDiagnosticLevel::Warn),
                                );
                                for diagnostic in diagnostics {
                                    assert_eq!(diagnostic.get_message(), message);
                                    assert_eq!(
                                        diagnostic.get_diagnostic_level(),
                                        ColumnarEngineDiagnosticLevel::Warn
                                    );
                                    let LogicalExpression::Scalar(scalar) = &expression else {
                                        panic!("expected scalar logical expression");
                                    };
                                    assert!(std::ptr::addr_eq(
                                        diagnostic.get_expression(),
                                        scalar as &dyn Expression,
                                    ));
                                }
                            },
                        );
                    }
                }
            }
        }
    }

    /// Scenario: Boolean keys repeatedly reference an overflowing UInt64 value alongside a convertible integer and null keys.
    /// Guarantees: Conversion failures produce null rows and one warning attributed to the scalar operand, counting the stored failure once.
    #[test]
    fn scalar_logical_boolean_keys_preserve_conversion_diagnostics() {
        let dictionary = Dictionary::new(
            DictionaryKeyArray::BooleanArray {
                data_type: DictionaryKeyType::Int8,
                values: boolean_keys(),
            },
            DictionaryValueArray::from(&UInt64Array::from(vec![u64::MAX, 1])),
        )
        .expect("valid Boolean keys");
        let records = TestRecords::new().with_values(HashMap::from([("flag".into(), dictionary)]));
        let expression = logical_source_expression("flag");
        run_logical_expression_test_with_state(
            ExecutionContextState::new()
                .with_records(records)
                .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
            &expression,
            |result, diagnostics| {
                let ResolvedLogicalValue::Array { data_type, values } = result else {
                    panic!("expected nullable Boolean array");
                };
                assert_eq!(data_type, DictionaryKeyType::Int8);
                assert_eq!(
                    values.iter().collect::<Vec<_>>(),
                    [None, Some(true), None, None, None]
                );
                assert_eq!(diagnostics.len(), 1);
                assert_eq!(
                    diagnostics[0].get_diagnostic_level(),
                    ColumnarEngineDiagnosticLevel::Warn
                );
                assert_eq!(
                    diagnostics[0].get_message(),
                    "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                );
                let LogicalExpression::Scalar(scalar) = &expression else {
                    panic!("expected scalar logical expression");
                };
                assert!(std::ptr::addr_eq(
                    diagnostics[0].get_expression(),
                    scalar as &dyn Expression,
                ));
            },
        );
    }
}
