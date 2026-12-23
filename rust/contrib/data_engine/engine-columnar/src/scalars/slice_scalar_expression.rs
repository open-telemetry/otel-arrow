// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use otel_arrow_contrib_data_engine_expressions::*;

use crate::{
    execution_context::ExecutionContext, resolved_value::*, scalars::execute_scalar_expression, *,
};

pub fn execute_slice_scalar_expression<'a, 'pipeline, TRecords: ColumnarRecords<'pipeline>>(
    context: &'a ExecutionContext<'a, 'pipeline, TRecords>,
    expression: &'pipeline SliceScalarExpression,
) -> ResolvedScalarValue<'pipeline, 'a> {
    let source = execute_scalar_expression(context, expression.get_source());
    let start = resolve_bound(context, expression.get_range_start(), "start");
    let length = resolve_bound(context, expression.get_range_length(), "length");
    let receiver = context.get_diagnostic_receiver();
    let diagnostics = receiver.bind(expression);

    let (Ok(start), Ok(length)) = (start, length) else {
        return ResolvedScalarValue::new_null();
    };
    if matches!(source, ResolvedScalarValue::Table(_)) {
        diagnostics.add_diagnostic_if_enabled(ColumnarEngineDiagnosticLevel::Warn, || {
            "Cannot take a slice of Table input".into()
        });
        return ResolvedScalarValue::new_null();
    }

    if let (ResolvedScalarValue::Single(start), ResolvedScalarValue::Single(length)) =
        (&start, &length)
    {
        let start = bound_value(start).unwrap_or_default();
        let length = bound_value(length);
        return source.map_into(
            |value| match slice_value(value, start, length, expression.get_query_location()) {
                Ok(value) => ResolvedScalarValue::Single(value),
                Err(error) => {
                    let level = match error {
                        SliceError::Unsupported(_) => ColumnarEngineDiagnosticLevel::Warn,
                        SliceError::Range(_) => ColumnarEngineDiagnosticLevel::Error,
                    };
                    diagnostics.add_diagnostic_if_enabled(level, || error.to_string());
                    ResolvedScalarValue::new_null()
                }
            },
            |dictionary| {
                ResolvedScalarValue::Dictionary(dictionary.evaluate_into_any(
                    &diagnostics,
                    |value| {
                        slice_value(
                            value.clone(),
                            start,
                            length,
                            expression.get_query_location(),
                        )
                    },
                ))
            },
            |_| unreachable!("tables were rejected"),
        );
    }

    let (key_type, row_count) = ResolvedScalarValue::try_get_key_info(&[&source, &start, &length])
        .expect("at least one bound is a dictionary");
    let inputs = [source, start, length].map(|value| {
        value
            .try_into_dictionary(key_type.clone(), row_count)
            .expect("tables were rejected")
    });
    ResolvedScalarValue::Dictionary(dictionary_merge::merge(
        &diagnostics,
        inputs,
        |[source, start, length]| {
            slice_value(
                source,
                bound_value(&start).unwrap_or_default(),
                bound_value(&length),
                expression.get_query_location(),
            )
        },
    ))
}

// Missing or invalid bounds keep the prototype's defaults: zero start, unbounded length.
fn resolve_bound<'a, 'pipeline, TRecords: ColumnarRecords<'pipeline>>(
    context: &'a ExecutionContext<'a, 'pipeline, TRecords>,
    operand: Option<&'pipeline ScalarExpression>,
    name: &str,
) -> Result<ResolvedScalarValue<'pipeline, 'a>, ()> {
    let Some(operand) = operand else {
        return Ok(ResolvedScalarValue::new_null());
    };
    let location = operand.get_query_location();
    let receiver = context.get_diagnostic_receiver();
    let diagnostics = receiver.bind(operand);
    match execute_scalar_expression(context, operand) {
        ResolvedScalarValue::Single(value) => {
            let value = match validate_bound(location, name, &value) {
                Ok(value) => value,
                Err(error) => {
                    diagnostics
                        .add_diagnostic_if_enabled(ColumnarEngineDiagnosticLevel::Error, || {
                            error.into_parts().1
                        });
                    ValueOrRef::Null
                }
            };
            Ok(ResolvedScalarValue::Single(value))
        }
        ResolvedScalarValue::Dictionary(dictionary) => Ok(ResolvedScalarValue::Dictionary(
            dictionary.evaluate_into_any(&diagnostics, |value| match value {
                ValueOrRef::Null => Ok(ValueOrRef::Null),
                value => validate_bound(location, name, value),
            }),
        )),
        ResolvedScalarValue::Table(_) => {
            diagnostics.add_diagnostic_if_enabled(ColumnarEngineDiagnosticLevel::Warn, || {
                format!("Range {name} for a slice expression should be an integer type, encountered 'Table' type")
            });
            Err(())
        }
    }
}

fn validate_bound<'a>(
    location: &QueryLocation,
    name: &str,
    value: &ValueOrRef<'a>,
) -> Result<ValueOrRef<'a>, ExpressionError> {
    SliceScalarExpression::validate_resolved_range_value(location, name, value.to_value())?;
    Ok(value.clone())
}

fn bound_value(value: &ValueOrRef<'_>) -> Option<usize> {
    match value {
        ValueOrRef::Null => None,
        ValueOrRef::Integer(value) => Some(usize::try_from(*value).expect("validated slice bound")),
        _ => unreachable!("validated slice bound"),
    }
}

#[derive(Debug, thiserror::Error)]
enum SliceError {
    #[error("Cannot take a slice of '{0}' input")]
    Unsupported(ValueType),
    #[error(transparent)]
    Range(#[from] ExpressionError),
}

fn slice_value<'a>(
    value: ValueOrRef<'a>,
    start: usize,
    length: Option<usize>,
    location: &QueryLocation,
) -> Result<ValueOrRef<'a>, SliceError> {
    match value {
        ValueOrRef::String(value) => {
            value
                .slice(start, length)
                .map(ValueOrRef::String)
                .map_err(|len| {
                    ExpressionError::ValidationFailure(
                    location.clone(),
                    format!(
                        "String slice index starts at '{start}' but target has a length of '{len}'"
                    ),
                )
                .into()
                })
        }
        ValueOrRef::Array(value) => {
            let len = value.len();
            let end =
                SliceScalarExpression::validate_slice_range(location, "Array", len, start, length)?;
            Ok(ValueOrRef::Array(if start == 0 && end == len {
                value
            } else {
                ArrayValueOrRef::Slice(ArrayValueOrRefSlice::new(value, start, end))
            }))
        }
        ValueOrRef::Null => Ok(ValueOrRef::Null),
        value => Err(SliceError::Unsupported(value.get_value_type())),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use arrow::array::{UInt8Array, UInt64Array};

    use crate::test_helpers::*;

    use super::*;

    fn literal(json: &str) -> ScalarExpression {
        ScalarExpression::Static(
            StaticScalarExpression::from_json(QueryLocation::new_fake(), json)
                .expect("valid JSON fixture"),
        )
    }

    fn column(name: &str) -> ScalarExpression {
        ScalarExpression::Source(SourceScalarExpression::new(
            QueryLocation::new_fake(),
            ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                StaticScalarExpression::String(StringScalarExpression::new(
                    QueryLocation::new_fake(),
                    name,
                )),
            )]),
        ))
    }

    fn slice(
        source: ScalarExpression,
        start: Option<ScalarExpression>,
        length: Option<ScalarExpression>,
    ) -> ScalarExpression {
        ScalarExpression::Slice(SliceScalarExpression::new(
            QueryLocation::new_fake(),
            source,
            start,
            length,
        ))
    }

    fn string(value: &str) -> ValueOrRef<'_> {
        ValueOrRef::String(StringValueOrRef::new_ref(value))
    }

    fn state(records: TestRecords<'_>) -> ExecutionContextState<'_> {
        ExecutionContextState::new()
            .with_records(records)
            .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn)
    }

    fn assert_rows(result: ResolvedScalarValue<'_, '_>, expected: &[ValueOrRef<'_>]) {
        let ResolvedScalarValue::Dictionary(result) = result else {
            panic!("expected dictionary, got {result:?}");
        };
        assert_eq!(expected.len(), result.len());
        for (row, value) in expected.iter().enumerate() {
            assert_eq!(Ok(value), result.get_value(row).as_ref(), "row {row}");
        }
    }

    /// Scenario: Scalar strings and arrays are sliced with missing, zero, Unicode, and oversized bounds.
    /// Guarantees: Defaults and clipping preserve the intended values, including an empty result for length zero.
    #[test]
    fn slice_scalar_values() {
        for (input, start, length, expected) in [
            (
                r#""a\u00e9\ud83d\ude00z""#,
                Some("1"),
                Some("2"),
                r#""\u00e9\ud83d\ude00""#,
            ),
            (r#""abc""#, None, None, r#""abc""#),
            (r#""abc""#, Some("1"), Some("0"), r#""""#),
            ("[0, 1, 2, 3]", Some("1"), Some("2"), "[1, 2]"),
            ("[0, 1, 2, 3]", Some("2"), Some("2147483647"), "[2, 3]"),
            ("[0, 1]", None, None, "[0, 1]"),
        ] {
            let expression = slice(literal(input), start.map(literal), length.map(literal));
            let ScalarExpression::Static(expected) = literal(expected) else {
                unreachable!()
            };
            run_scalar_expression_test_with_state(
                state(TestRecords::new()),
                &expression,
                |result, diagnostics| {
                    let ResolvedScalarValue::Single(value) = result else {
                        panic!("expected scalar, got {result:?}");
                    };
                    assert_eq!(expected.to_value(), value.to_value());
                    assert!(diagnostics.is_empty(), "{diagnostics:?}");
                },
            );
        }
    }

    /// Scenario: A scalar slice receives an invalid bound or starts at the end of its input.
    /// Guarantees: Invalid operands report an error and use their defaults; out-of-range slices report an error and return null.
    #[test]
    fn slice_invalid_scalar_ranges() {
        for (input, start, length, expected, message) in [
            (r#""abc""#, Some("-1"), None, r#""abc""#, "Range start"),
            ("[0, 1]", Some("1"), Some("false"), "[1]", "Range length"),
            (
                r#""a\u00e9""#,
                Some("2"),
                None,
                "null",
                "String slice index",
            ),
            ("[0, 1]", Some("2"), None, "null", "Array slice index"),
        ] {
            let expression = slice(literal(input), start.map(literal), length.map(literal));
            let ScalarExpression::Static(expected) = literal(expected) else {
                unreachable!()
            };
            run_scalar_expression_test_with_state(
                state(TestRecords::new()),
                &expression,
                |result, diagnostics| {
                    let ResolvedScalarValue::Single(value) = result else {
                        panic!("expected scalar, got {result:?}");
                    };
                    assert_eq!(expected.to_value(), value.to_value());
                    assert_eq!(1, diagnostics.len(), "{diagnostics:?}");
                    assert_eq!(
                        ColumnarEngineDiagnosticLevel::Error,
                        diagnostics[0].get_diagnostic_level()
                    );
                    assert!(
                        diagnostics[0].get_message().starts_with(message),
                        "{diagnostics:?}"
                    );
                },
            );
        }
    }

    /// Scenario: A fixed range slices repeated owned strings and arrays alongside null and unused values.
    /// Guarantees: Nested Unicode slices preserve their boundaries, and only referenced failures produce warnings.
    #[test]
    fn slice_dictionary_with_fixed_bounds() {
        let records = TestRecords::new().with_values(HashMap::from([(
            "values".into(),
            build_dictionary(
                vec![Some(0), Some(1), Some(0), None, Some(2), Some(2)],
                vec![
                    ValueOrRef::String(StringValueOrRef::new_owned("a\u{e9}\u{1f600}z".into())),
                    ValueOrRef::Array(
                        [
                            ValueOrRef::Integer(0),
                            ValueOrRef::Integer(1),
                            ValueOrRef::Integer(2),
                        ]
                        .into(),
                    ),
                    string("a"),
                    ValueOrRef::Integer(99),
                ],
            ),
        )]));
        let first = slice(column("values"), Some(literal("1")), None);
        let expression = slice(first, Some(literal("1")), Some(literal("1")));
        run_scalar_expression_test_with_state(
            state(records),
            &expression,
            |result, diagnostics| {
                assert_rows(
                    result,
                    &[
                        string("\u{1f600}"),
                        ValueOrRef::Array([ValueOrRef::Integer(2)].into()),
                        string("\u{1f600}"),
                        ValueOrRef::Null,
                        ValueOrRef::Null,
                        ValueOrRef::Null,
                    ],
                );
                assert_eq!(1, diagnostics.len(), "{diagnostics:?}");
                assert_eq!(
                    "String slice index starts at '1' but target has a length of '1'",
                    diagnostics[0].get_message()
                );
            },
        );
    }

    /// Scenario: Row-wise slicing combines independent source and bound keys, with repeated invalid and missing bounds.
    /// Guarantees: Rows retain order and defaults; a referenced invalid bound warns once on the operand, and unused bounds do not warn.
    #[test]
    fn slice_dictionary_with_row_bounds() {
        let records = TestRecords::new().with_values(HashMap::from([
            (
                "values".into(),
                build_dictionary(
                    vec![Some(0), Some(0), Some(1), Some(1), None],
                    vec![
                        string("hello"),
                        ValueOrRef::Array([ValueOrRef::Integer(0), ValueOrRef::Integer(1)].into()),
                    ],
                ),
            ),
            (
                "starts".into(),
                build_dictionary(
                    vec![Some(0), None, Some(1), Some(1), None],
                    vec![
                        ValueOrRef::Integer(1),
                        string("invalid"),
                        ValueOrRef::Integer(-1),
                    ],
                ),
            ),
            (
                "lengths".into(),
                build_dictionary(
                    vec![Some(0), Some(0), None, Some(0), Some(0)],
                    vec![ValueOrRef::Integer(2)],
                ),
            ),
        ]));
        let expression = slice(
            column("values"),
            Some(column("starts")),
            Some(column("lengths")),
        );
        let ScalarExpression::Slice(s) = &expression else {
            unreachable!()
        };
        run_scalar_expression_test_with_state(
            state(records),
            &expression,
            |result, diagnostics| {
                let full_array =
                    ValueOrRef::Array([ValueOrRef::Integer(0), ValueOrRef::Integer(1)].into());
                assert_rows(
                    result,
                    &[
                        string("el"),
                        string("he"),
                        full_array.clone(),
                        full_array,
                        ValueOrRef::Null,
                    ],
                );
                assert_eq!(1, diagnostics.len(), "{diagnostics:?}");
                assert_eq!(
                    ColumnarEngineDiagnosticLevel::Warn,
                    diagnostics[0].get_diagnostic_level()
                );
                assert!(diagnostics[0].get_message().starts_with("Range start"));
                assert!(std::ptr::addr_eq(
                    diagnostics[0].get_expression(),
                    s.get_range_start().unwrap() as &dyn Expression,
                ));
            },
        );
    }

    /// Scenario: Several bound tuples reference the same unconvertible Arrow source slot beside an unused bad slot.
    /// Guarantees: Conversion failure produces null rows and one aggregate warning counting only the referenced slot.
    #[test]
    fn slice_row_bounds_report_arrow_conversion_once() {
        let values = Dictionary::new(
            UInt8Array::from(vec![Some(0), Some(0), None]).into(),
            UInt64Array::from(vec![u64::MAX, u64::MAX - 1]).into(),
        )
        .expect("valid dictionary");
        let records = TestRecords::new().with_values(HashMap::from([
            ("values".into(), values),
            (
                "starts".into(),
                build_dictionary(
                    vec![Some(0), Some(1), Some(1)],
                    vec![ValueOrRef::Integer(0), ValueOrRef::Integer(1)],
                ),
            ),
        ]));
        let expression = slice(column("values"), Some(column("starts")), None);
        run_scalar_expression_test_with_state(
            state(records),
            &expression,
            |result, diagnostics| {
                assert_rows(result, &[const { ValueOrRef::Null }; 3]);
                assert_eq!(1, diagnostics.len(), "{diagnostics:?}");
                assert_eq!(
                    "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                    diagnostics[0].get_message()
                );
            },
        );
    }

    /// Scenario: A scalar source is broadcast over valid, missing, and unconvertible Arrow lengths.
    /// Guarantees: Zero gives an empty slice, missing or failed lengths use the remainder, and disabling warnings leaves results unchanged.
    #[test]
    fn slice_scalar_source_with_arrow_lengths() {
        let lengths = Dictionary::new(
            UInt8Array::from(vec![Some(0), Some(1), None, Some(1)]).into(),
            UInt64Array::from(vec![0, u64::MAX]).into(),
        )
        .expect("valid dictionary");
        let expression = slice(
            literal(r#""abc""#),
            Some(literal("1")),
            Some(column("lengths")),
        );
        let ScalarExpression::Slice(s) = &expression else {
            unreachable!()
        };
        for (level, warning_count) in [
            (ColumnarEngineDiagnosticLevel::Warn, 1),
            (ColumnarEngineDiagnosticLevel::Error, 0),
        ] {
            let records = TestRecords::new()
                .with_values(HashMap::from([("lengths".into(), lengths.clone())]));
            run_scalar_expression_test_with_state(
                state(records).with_diagnostic_level(level),
                &expression,
                |result, diagnostics| {
                    assert_rows(
                        result,
                        &[string(""), string("bc"), string("bc"), string("bc")],
                    );
                    assert_eq!(warning_count, diagnostics.len(), "{diagnostics:?}");
                    if let [warning] = diagnostics {
                        assert!(warning.get_message().contains("Encountered 1 UInt64"));
                        assert!(std::ptr::addr_eq(
                            warning.get_expression(),
                            s.get_range_length().unwrap() as &dyn Expression,
                        ));
                    }
                },
            );
        }
    }
}
