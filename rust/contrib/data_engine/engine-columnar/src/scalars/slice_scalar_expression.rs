// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use otel_arrow_contrib_data_engine_expressions::*;

use crate::{
    execution_context::ExecutionContext, resolved_value::*, scalars::execute_scalar_expression, *,
};

/// Defaults apply only to omitted operands. A supplied null or invalid bound
/// yields null for the affected rows.
pub fn execute_slice_scalar_expression<'a, 'pipeline, TRecords: ColumnarRecords<'pipeline>>(
    context: &'a ExecutionContext<'a, 'pipeline, TRecords>,
    expression: &'pipeline SliceScalarExpression,
) -> ResolvedScalarValue<'pipeline, 'a> {
    let source = execute_scalar_expression(context, expression.get_source());
    let start = expression.get_range_start().map_or_else(
        || Ok(ResolvedScalarValue::new_int(0)),
        |operand| resolve_bound(context, operand, "start"),
    );
    let length_operand = expression.get_range_length();
    let length = length_operand.map_or_else(
        || Ok(ResolvedScalarValue::new_null()),
        |operand| resolve_bound(context, operand, "length"),
    );
    let length_omitted = length_operand.is_none();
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
        let Some((start, length)) = slice_bounds(start, length, length_omitted) else {
            return source.map_into(
                |_| ResolvedScalarValue::new_null(),
                |dictionary| {
                    ResolvedScalarValue::Dictionary(Dictionary::new_null(
                        dictionary.keys().data_type(),
                        dictionary.len(),
                    ))
                },
                |_| unreachable!("tables were rejected"),
            );
        };
        return source.map_into(
            |value| {
                ResolvedScalarValue::Single(
                    SliceEvaluation(slice_value(
                        value,
                        start,
                        length,
                        expression.get_query_location(),
                    ))
                    .into_value(|error| {
                        diagnostics.add_diagnostic_if_enabled(error.level(), || error.to_string());
                    }),
                )
            },
            |dictionary| {
                ResolvedScalarValue::Dictionary(dictionary.evaluate_into_any(
                    &diagnostics,
                    |value| {
                        SliceEvaluation(slice_value(
                            value.clone(),
                            start,
                            length,
                            expression.get_query_location(),
                        ))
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
            SliceEvaluation(match slice_bounds(&start, &length, length_omitted) {
                Some((start, length)) => {
                    slice_value(source, start, length, expression.get_query_location())
                }
                None => Ok(ValueOrRef::Null),
            })
        },
    ))
}

fn resolve_bound<'a, 'pipeline, TRecords: ColumnarRecords<'pipeline>>(
    context: &'a ExecutionContext<'a, 'pipeline, TRecords>,
    operand: &'pipeline ScalarExpression,
    name: &str,
) -> Result<ResolvedScalarValue<'pipeline, 'a>, ()> {
    let location = operand.get_query_location();
    let receiver = context.get_diagnostic_receiver();
    let diagnostics = receiver.bind(operand);
    match execute_scalar_expression(context, operand) {
        ResolvedScalarValue::Single(value) => {
            let value = match validate_bound(location, name, &value) {
                Ok(value) => value,
                Err(error) => {
                    diagnostics.add_diagnostic_if_enabled(error.level(), || error.to_string());
                    ValueOrRef::Null
                }
            };
            Ok(ResolvedScalarValue::Single(value))
        }
        ResolvedScalarValue::Dictionary(dictionary) => Ok(ResolvedScalarValue::Dictionary(
            dictionary.evaluate_into_any(&diagnostics, |value| {
                SliceEvaluation(validate_bound(location, name, value))
            }),
        )),
        ResolvedScalarValue::Table(_) => {
            diagnostics.add_diagnostic_if_enabled(ColumnarEngineDiagnosticLevel::Error, || {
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
) -> Result<ValueOrRef<'a>, SliceError> {
    SliceScalarExpression::validate_resolved_range_value(location, name, value.to_value())?;
    Ok(value.clone())
}

fn slice_bounds(
    start: &ValueOrRef<'_>,
    length: &ValueOrRef<'_>,
    length_omitted: bool,
) -> Option<(usize, Option<usize>)> {
    let length = if length_omitted {
        None
    } else {
        Some(bound_value(length)?)
    };
    Some((bound_value(start)?, length))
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

impl SliceError {
    fn level(&self) -> ColumnarEngineDiagnosticLevel {
        match self {
            Self::Unsupported(_) => ColumnarEngineDiagnosticLevel::Warn,
            Self::Range(_) => ColumnarEngineDiagnosticLevel::Error,
        }
    }
}

struct SliceEvaluation<'a>(Result<ValueOrRef<'a>, SliceError>);

impl<'a> ValueEvaluationResult<'a> for SliceEvaluation<'a> {
    type Error = SliceError;

    const MAX_DIAGNOSTIC_LEVEL: ColumnarEngineDiagnosticLevel =
        ColumnarEngineDiagnosticLevel::Error;
    const EVALUATE_FAILED_CONVERSIONS: bool = false;

    fn diagnostic_level(error: &SliceError) -> ColumnarEngineDiagnosticLevel {
        error.level()
    }

    fn into_value(self, on_error: impl FnOnce(SliceError)) -> ValueOrRef<'a> {
        self.0.into_value(on_error)
    }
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

    use arrow::array::{StringArray, UInt8Array, UInt64Array};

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

    /// Scenario: A supplied bound is negative, non-integer, null, or outside the source range.
    /// Guarantees: Scalar and dictionary evaluation both return null and report the same error at Error verbosity.
    #[test]
    fn slice_invalid_ranges_across_representations() {
        for (is_start, input, bound, message) in [
            (true, "abc", "-1", "Range start"),
            (false, "abc", "false", "Range length"),
            (true, "abc", "null", "Range start"),
            (false, "abc", "null", "Range length"),
            (true, "a\u{e9}", "2", "String slice index"),
        ] {
            for (dictionary_source, dictionary_bound) in
                [(false, false), (true, false), (true, true)]
            {
                let source = if dictionary_source {
                    column("values")
                } else {
                    ScalarExpression::Static(StaticScalarExpression::String(
                        StringScalarExpression::new(QueryLocation::new_fake(), input),
                    ))
                };
                let scalar_bound = literal(bound);
                let fixture_bound = match bound {
                    "false" => ValueOrRef::Boolean(false),
                    "null" => ValueOrRef::Null,
                    bound => ValueOrRef::Integer(bound.parse().expect("integer fixture bound")),
                };
                let records = TestRecords::new().with_values(HashMap::from([
                    (
                        "values".into(),
                        build_dictionary(vec![Some(0), Some(0)], vec![string(input)]),
                    ),
                    (
                        "bounds".into(),
                        build_dictionary(vec![Some(0), Some(0)], vec![fixture_bound]),
                    ),
                ]));
                let bound = if dictionary_bound {
                    column("bounds")
                } else {
                    scalar_bound
                };
                let expression = if is_start {
                    slice(source, Some(bound), None)
                } else {
                    slice(source, None, Some(bound))
                };
                run_scalar_expression_test_with_state(
                    state(records).with_diagnostic_level(ColumnarEngineDiagnosticLevel::Error),
                    &expression,
                    |result, diagnostics| {
                        if dictionary_source {
                            assert_rows(result, &[ValueOrRef::Null, ValueOrRef::Null]);
                        } else {
                            assert!(matches!(
                                result,
                                ResolvedScalarValue::Single(ValueOrRef::Null)
                            ));
                        }
                        assert_eq!(1, diagnostics.len(), "{diagnostics:?}");
                        assert_eq!(
                            ColumnarEngineDiagnosticLevel::Error,
                            diagnostics[0].get_diagnostic_level()
                        );
                        assert!(
                            diagnostics[0].get_message().contains(message),
                            "{diagnostics:?}"
                        );
                    },
                );
            }
        }
    }

    /// Scenario: A fixed range slices repeated owned strings and arrays alongside null and unused values.
    /// Guarantees: Nested Unicode slices preserve their boundaries, and only referenced failures produce errors.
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
    /// Guarantees: Invalid and null bounds null out only their rows, diagnostics point to their operands, and unused bounds do not report.
    #[test]
    fn slice_dictionary_with_row_bounds() {
        let records = TestRecords::new().with_values(HashMap::from([
            (
                "values".into(),
                build_dictionary(
                    vec![Some(0), Some(0), Some(1), Some(1), Some(1)],
                    vec![
                        string("hello"),
                        ValueOrRef::Array([ValueOrRef::Integer(0), ValueOrRef::Integer(1)].into()),
                    ],
                ),
            ),
            (
                "starts".into(),
                build_dictionary(
                    vec![Some(0), None, Some(1), Some(1), Some(0)],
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
                    vec![Some(0), Some(0), Some(0), Some(0), Some(0)],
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
                assert_rows(
                    result,
                    &[
                        string("el"),
                        ValueOrRef::Null,
                        ValueOrRef::Null,
                        ValueOrRef::Null,
                        ValueOrRef::Array([ValueOrRef::Integer(1)].into()),
                    ],
                );
                assert_eq!(2, diagnostics.len(), "{diagnostics:?}");
                for diagnostic in diagnostics {
                    assert_eq!(
                        ColumnarEngineDiagnosticLevel::Error,
                        diagnostic.get_diagnostic_level()
                    );
                    assert!(diagnostic.get_message().starts_with("Range start"));
                    assert!(std::ptr::addr_eq(
                        diagnostic.get_expression(),
                        s.get_range_start().unwrap() as &dyn Expression,
                    ));
                }
            },
        );
    }

    /// Scenario: Indexed and implicit keys encode repeated tuples, equivalent errors, and different range failures.
    /// Guarantees: Outputs match row-for-row and diagnostics count distinct failing tuples in first-seen order.
    #[test]
    fn slice_row_bounds_aggregate_failures_by_distinct_tuple() {
        for implicit_keys in [false, true] {
            let make_dictionary = |keys: Vec<Option<u16>>, values: Vec<ValueOrRef<'static>>| {
                if implicit_keys {
                    Dictionary::new_unique_values(DictionaryKeyType::UInt8, values.into())
                } else {
                    build_dictionary(keys, values)
                }
            };
            let records = TestRecords::new().with_values(HashMap::from([
                (
                    "values".into(),
                    make_dictionary(
                        vec![Some(0); 6],
                        vec![string("abc"); if implicit_keys { 6 } else { 1 }],
                    ),
                ),
                (
                    "starts".into(),
                    make_dictionary(
                        vec![Some(0), Some(1), Some(2), Some(3), Some(1), Some(4)],
                        if implicit_keys {
                            vec![
                                ValueOrRef::Integer(1),
                                ValueOrRef::Integer(3),
                                ValueOrRef::Integer(3),
                                ValueOrRef::Integer(0),
                                ValueOrRef::Integer(3),
                                ValueOrRef::Integer(4),
                            ]
                        } else {
                            vec![
                                ValueOrRef::Integer(1),
                                ValueOrRef::Integer(3),
                                ValueOrRef::Integer(3),
                                ValueOrRef::Integer(0),
                                ValueOrRef::Integer(4),
                            ]
                        },
                    ),
                ),
                (
                    "lengths".into(),
                    make_dictionary(
                        vec![Some(0), Some(0), Some(1), Some(2), Some(0), Some(3)],
                        if implicit_keys {
                            vec![
                                ValueOrRef::Integer(1),
                                ValueOrRef::Integer(1),
                                ValueOrRef::Integer(2),
                                ValueOrRef::Integer(0),
                                ValueOrRef::Integer(1),
                                ValueOrRef::Integer(3),
                            ]
                        } else {
                            vec![
                                ValueOrRef::Integer(1),
                                ValueOrRef::Integer(2),
                                ValueOrRef::Integer(0),
                                ValueOrRef::Integer(3),
                            ]
                        },
                    ),
                ),
            ]));
            let expression = slice(
                column("values"),
                Some(column("starts")),
                Some(column("lengths")),
            );
            run_scalar_expression_test_with_state(
                state(records).with_diagnostic_level(ColumnarEngineDiagnosticLevel::Error),
                &expression,
                |result, diagnostics| {
                    assert_rows(
                        result,
                        &[
                            string("b"),
                            ValueOrRef::Null,
                            ValueOrRef::Null,
                            string(""),
                            ValueOrRef::Null,
                            ValueOrRef::Null,
                        ],
                    );
                    let actual = diagnostics
                        .iter()
                        .map(|diagnostic| diagnostic.get_message().to_owned())
                        .collect::<Vec<_>>();
                    let expected_counts = if implicit_keys { (3, 1) } else { (2, 1) };
                    let expected = vec![
                        format!(
                            "Encountered {} distinct tuple(s) which failed: String slice index starts at '3' but target has a length of '3'",
                            expected_counts.0
                        ),
                        format!(
                            "Encountered {} distinct tuple(s) which failed: String slice index starts at '4' but target has a length of '3'",
                            expected_counts.1
                        ),
                    ];
                    assert_eq!(expected, actual);
                    assert!(diagnostics.iter().all(|diagnostic| {
                        diagnostic.get_diagnostic_level() == ColumnarEngineDiagnosticLevel::Error
                    }));
                },
            );
        }
    }

    /// Scenario: A row-wise slice batch contains a valid string, an unsupported integer, and an out-of-range string.
    /// Guarantees: Row results are stable, warnings and errors follow row order, and Error verbosity filters only the warning.
    #[test]
    fn slice_row_bounds_keep_mixed_diagnostic_order_and_levels() {
        let values = build_dictionary(
            vec![Some(0), Some(1), Some(0)],
            vec![string("abc"), ValueOrRef::Integer(7)],
        );
        let starts = build_dictionary(
            vec![Some(0), Some(0), Some(1)],
            vec![ValueOrRef::Integer(0), ValueOrRef::Integer(3)],
        );
        let expression = slice(
            ScalarExpression::Source(SourceScalarExpression::new(
                QueryLocation::new_fake(),
                ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                    StaticScalarExpression::String(StringScalarExpression::new(
                        QueryLocation::new_fake(),
                        "values",
                    )),
                )]),
            )),
            Some(ScalarExpression::Source(SourceScalarExpression::new(
                QueryLocation::new_fake(),
                ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                    StaticScalarExpression::String(StringScalarExpression::new(
                        QueryLocation::new_fake(),
                        "starts",
                    )),
                )]),
            ))),
            None,
        );
        let expected_rows = [string("abc"), ValueOrRef::Null, ValueOrRef::Null];
        let unsupported =
            "Encountered 1 distinct tuple(s) which failed: Cannot take a slice of 'Integer' input";
        let range = "Encountered 1 distinct tuple(s) which failed: String slice index starts at '3' but target has a length of '3'";

        for (level, expected_diagnostics) in [
            (
                ColumnarEngineDiagnosticLevel::Warn,
                vec![
                    (ColumnarEngineDiagnosticLevel::Warn, unsupported),
                    (ColumnarEngineDiagnosticLevel::Error, range),
                ],
            ),
            (
                ColumnarEngineDiagnosticLevel::Error,
                vec![(ColumnarEngineDiagnosticLevel::Error, range)],
            ),
        ] {
            let records = TestRecords::new().with_values(HashMap::from([
                ("values".into(), values.clone()),
                ("starts".into(), starts.clone()),
            ]));
            run_scalar_expression_test_with_state(
                state(records).with_diagnostic_level(level),
                &expression,
                |result, diagnostics| {
                    assert_rows(result, &expected_rows);
                    assert_eq!(
                        expected_diagnostics.len(),
                        diagnostics.len(),
                        "{diagnostics:?}"
                    );
                    for (diagnostic, (expected_level, expected_message)) in
                        diagnostics.iter().zip(&expected_diagnostics)
                    {
                        assert_eq!(*expected_level, diagnostic.get_diagnostic_level());
                        assert_eq!(*expected_message, diagnostic.get_message());
                    }
                },
            );
        }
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
    /// Guarantees: Zero gives an empty slice, null and failed lengths yield null, and only conversion diagnostics are filtered at Error.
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
                        &[
                            string(""),
                            ValueOrRef::Null,
                            ValueOrRef::Null,
                            ValueOrRef::Null,
                        ],
                    );
                    assert_eq!(1 + warning_count, diagnostics.len(), "{diagnostics:?}");
                    assert_eq!(
                        warning_count,
                        diagnostics
                            .iter()
                            .filter(
                                |d| d.get_diagnostic_level() == ColumnarEngineDiagnosticLevel::Warn
                            )
                            .count()
                    );
                    for diagnostic in diagnostics {
                        match diagnostic.get_diagnostic_level() {
                            ColumnarEngineDiagnosticLevel::Error => assert!(
                                diagnostic.get_message().contains("encountered 'Null' type")
                            ),
                            ColumnarEngineDiagnosticLevel::Warn => {
                                assert!(diagnostic.get_message().contains("Encountered 1 UInt64"))
                            }
                            level => panic!("unexpected diagnostic level {level:?}"),
                        }
                        assert!(std::ptr::addr_eq(
                            diagnostic.get_expression(),
                            s.get_range_length().unwrap() as &dyn Expression,
                        ));
                    }
                },
            );
        }
    }

    /// Scenario: A repeated Arrow UTF-8 value contains multibyte characters and a null row.
    /// Guarantees: The result slices on character boundaries, preserves the null row, and keeps Arrow buffer storage.
    #[test]
    fn slice_arrow_unicode_strings() {
        let values = Dictionary::new(
            UInt8Array::from(vec![Some(0), None, Some(0)]).into(),
            StringArray::from(vec!["a\u{e9}\u{1f600}z"]).into(),
        )
        .expect("valid dictionary");
        let records = TestRecords::new().with_values(HashMap::from([("values".into(), values)]));
        let expression = slice(column("values"), Some(literal("1")), Some(literal("2")));
        run_scalar_expression_test_with_state(
            state(records),
            &expression,
            |result, diagnostics| {
                let ResolvedScalarValue::Dictionary(dictionary) = &result else {
                    panic!("expected dictionary, got {result:?}");
                };
                assert!(matches!(
                    dictionary.get_value(0),
                    Ok(ValueOrRef::String(StringValueOrRef::Buffer(_)))
                ));
                let expected = string("\u{e9}\u{1f600}");
                assert_rows(result, &[expected.clone(), ValueOrRef::Null, expected]);
                assert!(diagnostics.is_empty(), "{diagnostics:?}");
            },
        );
    }

    /// Scenario: The source dictionary contains nulls, a supported string, and an unsupported integer.
    /// Guarantees: Null input remains quietly null, supported input is sliced, and only the integer emits a warning.
    #[test]
    fn slice_null_and_unsupported_source_values() {
        let values = build_dictionary(
            vec![Some(0), Some(1), Some(2), None],
            vec![ValueOrRef::Null, ValueOrRef::Integer(7), string("abc")],
        );
        let expression = slice(column("values"), Some(literal("1")), None);
        for (level, warning_count) in [
            (ColumnarEngineDiagnosticLevel::Warn, 1),
            (ColumnarEngineDiagnosticLevel::Error, 0),
        ] {
            let records =
                TestRecords::new().with_values(HashMap::from([("values".into(), values.clone())]));
            run_scalar_expression_test_with_state(
                state(records).with_diagnostic_level(level),
                &expression,
                |result, diagnostics| {
                    assert_rows(
                        result,
                        &[
                            ValueOrRef::Null,
                            ValueOrRef::Null,
                            string("bc"),
                            ValueOrRef::Null,
                        ],
                    );
                    assert_eq!(warning_count, diagnostics.len(), "{diagnostics:?}");
                    if let [warning] = diagnostics {
                        assert_eq!(
                            ColumnarEngineDiagnosticLevel::Warn,
                            warning.get_diagnostic_level()
                        );
                        assert_eq!(
                            "Cannot take a slice of 'Integer' input",
                            warning.get_message()
                        );
                    }
                },
            );
        }
    }
}
