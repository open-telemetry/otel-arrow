// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use otel_arrow_contrib_data_engine_expressions::*;

use crate::*;

use crate::{
    execution_context::ExecutionContext, resolved_value::*, scalars::execute_scalar_expression,
};

pub fn execute_length_scalar_expression<'a, 'pipeline, TRecords: ColumnarRecords<'pipeline>>(
    execution_context: &'a ExecutionContext<'a, 'pipeline, TRecords>,
    length_scalar_expression: &'pipeline LengthScalarExpression,
) -> ResolvedScalarValue<'pipeline, 'a> {
    let inner_value = execute_scalar_expression(
        execution_context,
        length_scalar_expression.get_inner_expression(),
    );

    inner_value.map_into(
        |single| match single {
            ValueOrRef::String(s) => ResolvedScalarValue::new_int(s.char_len() as i64),
            ValueOrRef::Array(a) => ResolvedScalarValue::new_int(a.as_array_value().len() as i64),
            ValueOrRef::Map(m) => ResolvedScalarValue::new_int(m.as_map_value().len() as i64),
            v => {
                execution_context.add_diagnostic_if_enabled(
                    ColumnarEngineDiagnosticLevel::Warn,
                    length_scalar_expression,
                    || {
                        format!(
                            "Cannot calculate the length of '{}' input",
                            v.get_value_type()
                        )
                    },
                );
                ResolvedScalarValue::new_null()
            }
        },
        |dictionary| {
            ResolvedScalarValue::Dictionary(
                dictionary.evaluate_into_any(
                    &execution_context
                        .get_diagnostic_receiver()
                        .bind(length_scalar_expression),
                    evaluate_length,
                ),
            )
        },
        |_| {
            // what is length of table? a dictionary where each record points to a count of key\values?
            // that would make it equivalent to len(single_map)
            execution_context.add_diagnostic_if_enabled(
                ColumnarEngineDiagnosticLevel::Warn,
                length_scalar_expression,
                || "Table on left side of length operation is not currently supported".into(),
            );
            ResolvedScalarValue::Single(ValueOrRef::Null)
        },
    )
}

#[derive(Debug, thiserror::Error)]
#[error("Cannot calculate the length of '{0}' input")]
pub(crate) struct LengthError(ValueType);

pub(crate) fn evaluate_length<'a>(value: &ValueOrRef<'a>) -> Result<ValueOrRef<'a>, LengthError> {
    match value {
        ValueOrRef::String(value) => Ok(ValueOrRef::Integer(value.char_len() as i64)),
        ValueOrRef::Map(value) => Ok(ValueOrRef::Integer(value.as_map_value().len() as i64)),
        ValueOrRef::Array(value) => Ok(ValueOrRef::Integer(value.as_array_value().len() as i64)),
        value => Err(LengthError(value.get_value_type())),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::test_helpers::*;

    use super::*;

    fn assert_length_warning(diagnostics: &[ColumnarEngineDiagnostic<'_>], expected_message: &str) {
        assert_eq!(1, diagnostics.len(), "{diagnostics:?}");
        let warning = &diagnostics[0];
        assert_eq!(
            ColumnarEngineDiagnosticLevel::Warn,
            warning.get_diagnostic_level(),
        );
        assert_eq!(expected_message, warning.get_message());
        assert_eq!(
            "LengthScalarExpression",
            warning.get_expression().get_name()
        );
    }

    /// Scenario: Scalar strings and collections are empty, Unicode, nested, or contain nulls.
    /// Guarantees: Length counts Unicode scalar values or top-level entries without warnings.
    #[test]
    fn test_length_single() {
        for (input, expected) in [
            (r#""hello world""#, 11_i64),
            (r#""""#, 0),
            (r#""a\u00e9\ud83d\ude00""#, 3),
            (r#""e\u0301""#, 2),
            ("[]", 0),
            (r#"[null, [1, 2], {"nested": [3, 4]}]"#, 3),
            ("{}", 0),
            (r#"{"null": null, "nested": {"a": 1, "b": 2}}"#, 2),
        ] {
            let expression = ScalarExpression::Length(LengthScalarExpression::new(
                QueryLocation::new_fake(),
                ScalarExpression::Static(
                    StaticScalarExpression::from_json(QueryLocation::new_fake(), input)
                        .expect("valid JSON fixture"),
                ),
            ));
            run_scalar_expression_test_with_state(
                ExecutionContextState::new()
                    .with_records(TestRecords::new())
                    .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                &expression,
                |result, diagnostics| {
                    let ResolvedScalarValue::Single(actual) = result else {
                        panic!("expected scalar length for {input}, got {result:?}");
                    };
                    assert_eq!(Value::Integer(&expected), actual.to_value(), "{input}");
                    assert!(diagnostics.is_empty(), "{input}: {diagnostics:?}");
                },
            );
        }
    }

    /// Scenario: Dictionary rows repeat strings, collections, invalid values, and both forms of null.
    /// Guarantees: Character and top-level entry counts deduplicate while row order and nulls survive.
    #[test]
    fn test_length_dictionary() {
        let values_dictionary = build_dictionary(
            vec![
                Some(0),
                Some(0),
                None,
                Some(1),
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
                Some(7),
                Some(8),
                Some(9),
            ],
            vec![
                ValueOrRef::String(StringValueOrRef::new_owned("hello world".into())),
                ValueOrRef::Array([].into()),
                ValueOrRef::Map([].into()),
                ValueOrRef::Integer(0),
                ValueOrRef::String(StringValueOrRef::new_owned("a\u{00e9}\u{1f600}".into())),
                ValueOrRef::String(StringValueOrRef::new_owned("".into())),
                ValueOrRef::Array(
                    [
                        ValueOrRef::Null,
                        ValueOrRef::Array([ValueOrRef::Integer(1), ValueOrRef::Integer(2)].into()),
                        ValueOrRef::Map([("nested".into(), ValueOrRef::Integer(3))].into()),
                    ]
                    .into(),
                ),
                ValueOrRef::Map(
                    [
                        ("null".into(), ValueOrRef::Null),
                        (
                            "nested".into(),
                            ValueOrRef::Map(
                                [
                                    ("a".into(), ValueOrRef::Integer(1)),
                                    ("b".into(), ValueOrRef::Integer(2)),
                                ]
                                .into(),
                            ),
                        ),
                    ]
                    .into(),
                ),
                ValueOrRef::Null,
                ValueOrRef::String(StringValueOrRef::new_owned("e\u{0301}".into())),
            ],
        );

        let length = LengthScalarExpression::new(
            QueryLocation::new_fake(),
            ScalarExpression::Source(SourceScalarExpression::new(
                QueryLocation::new_fake(),
                ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                    StaticScalarExpression::String(StringScalarExpression::new(
                        QueryLocation::new_fake(),
                        "values",
                    )),
                )]),
            )),
        );

        run_scalar_expression_test(
            TestRecords::new().with_values(HashMap::from([("values".into(), values_dictionary)])),
            &ScalarExpression::Length(length),
            |r, _| match r {
                ResolvedScalarValue::Dictionary(actual) => {
                    assert_eq!(
                        build_dictionary(
                            vec![
                                Some(0),
                                Some(0),
                                None,
                                Some(1),
                                Some(1),
                                None,
                                Some(2),
                                Some(1),
                                Some(2),
                                Some(3),
                                None,
                                Some(3),
                            ],
                            vec![
                                ValueOrRef::Integer(11),
                                ValueOrRef::Integer(0),
                                ValueOrRef::Integer(3),
                                ValueOrRef::Integer(2),
                            ],
                        ),
                        actual
                    );
                }
                _ => panic!("test failure"),
            },
        );
    }

    /// Scenario: Compact, sparse, and empty dictionaries retain unsupported integers that no row selects.
    /// Guarantees: Length preserves selected string lengths and empty row counts without warnings for unused values.
    #[test]
    fn test_length_dictionary_ignores_unreferenced_values() {
        for (keys, stored) in [
            (vec![Some(0), Some(0)], 2),
            (vec![Some(0), Some(0)], 32),
            (vec![], 32),
        ] {
            let row_count = keys.len();
            let mut values = vec![ValueOrRef::Integer(42); stored];
            values[0] = ValueOrRef::String(StringValueOrRef::new_ref("ok"));
            let records = TestRecords::new().with_values(HashMap::from([(
                "values".into(),
                build_dictionary(keys, values),
            )]));
            let expression = ScalarExpression::Length(LengthScalarExpression::new(
                QueryLocation::new_fake(),
                ScalarExpression::Source(SourceScalarExpression::new(
                    QueryLocation::new_fake(),
                    ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                        StaticScalarExpression::String(StringScalarExpression::new(
                            QueryLocation::new_fake(),
                            "values",
                        )),
                    )]),
                )),
            ));

            run_scalar_expression_test_with_state(
                ExecutionContextState::new()
                    .with_records(records)
                    .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                &expression,
                |result, diagnostics| {
                    let ResolvedScalarValue::Dictionary(actual) = result else {
                        panic!("expected dictionary, got {result:?}");
                    };
                    assert_eq!(actual.len(), row_count);
                    for row in 0..row_count {
                        assert_eq!(
                            actual.get_value(row).expect("valid row"),
                            ValueOrRef::Integer(2)
                        );
                    }
                    assert!(diagnostics.is_empty(), "{diagnostics:?}");
                },
            );
        }
    }

    /// Scenario: Length receives an integer, boolean, or null scalar.
    /// Guarantees: Each unsupported input yields null and one warning attributed to the length expression.
    #[test]
    fn test_length_invalid_single() {
        for (input, expected_message) in [
            ("42", "Cannot calculate the length of 'Integer' input"),
            ("true", "Cannot calculate the length of 'Boolean' input"),
            ("null", "Cannot calculate the length of 'Null' input"),
        ] {
            let expression = LengthScalarExpression::new(
                QueryLocation::new_fake(),
                ScalarExpression::Static(
                    StaticScalarExpression::from_json(QueryLocation::new_fake(), input)
                        .expect("valid JSON fixture"),
                ),
            );
            run_scalar_expression_test_with_state(
                ExecutionContextState::new()
                    .with_records(TestRecords::new())
                    .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                &ScalarExpression::Length(expression),
                |result, diagnostics| {
                    assert!(
                        matches!(result, ResolvedScalarValue::Single(ValueOrRef::Null)),
                        "{input}: {result:?}",
                    );
                    assert_length_warning(diagnostics, expected_message);
                },
            );
        }
    }

    /// Scenario: Repeated dictionary keys reference an integer, boolean, or stored null beside a valid string.
    /// Guarantees: Only invalid rows become null, and each stored invalid value emits one correctly attributed warning.
    #[test]
    fn test_length_invalid_dictionary_values() {
        for (input, expected_message) in [
            (
                ValueOrRef::Integer(42),
                "Cannot calculate the length of 'Integer' input",
            ),
            (
                ValueOrRef::Boolean(true),
                "Cannot calculate the length of 'Boolean' input",
            ),
            (
                ValueOrRef::Null,
                "Cannot calculate the length of 'Null' input",
            ),
        ] {
            let values = build_dictionary(
                vec![Some(0), Some(1), Some(0)],
                vec![
                    input,
                    ValueOrRef::String(StringValueOrRef::new_owned("ok".into())),
                ],
            );
            let expression = LengthScalarExpression::new(
                QueryLocation::new_fake(),
                ScalarExpression::Source(SourceScalarExpression::new(
                    QueryLocation::new_fake(),
                    ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                        StaticScalarExpression::String(StringScalarExpression::new(
                            QueryLocation::new_fake(),
                            "values",
                        )),
                    )]),
                )),
            );
            run_scalar_expression_test_with_state(
                ExecutionContextState::new()
                    .with_records(
                        TestRecords::new().with_values(HashMap::from([("values".into(), values)])),
                    )
                    .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                &ScalarExpression::Length(expression),
                |result, diagnostics| {
                    let ResolvedScalarValue::Dictionary(actual) = result else {
                        panic!("expected dictionary, got {result:?}");
                    };
                    assert_eq!(3, actual.len());
                    for (row, expected) in
                        [ValueOrRef::Null, ValueOrRef::Integer(2), ValueOrRef::Null]
                            .iter()
                            .enumerate()
                    {
                        assert_eq!(Ok(expected), actual.get_value(row).as_ref(), "row {row}");
                    }
                    assert_length_warning(diagnostics, expected_message);
                },
            );
        }
    }

    /// Scenario: Length receives the source table itself through an empty accessor.
    /// Guarantees: Tables yield a scalar null and one unsupported-operation warning on the length expression.
    #[test]
    fn test_length_table_is_unsupported() {
        let expression = LengthScalarExpression::new(
            QueryLocation::new_fake(),
            ScalarExpression::Source(SourceScalarExpression::new(
                QueryLocation::new_fake(),
                ValueAccessor::new(),
            )),
        );
        let values = build_dictionary(vec![Some(0), Some(0)], vec![ValueOrRef::Integer(42)]);
        let records = TestRecords::new().with_values(HashMap::from([("values".into(), values)]));
        run_scalar_expression_test_with_state(
            ExecutionContextState::new()
                .with_records(records)
                .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
            &ScalarExpression::Length(expression),
            |result, diagnostics| {
                assert!(matches!(
                    result,
                    ResolvedScalarValue::Single(ValueOrRef::Null),
                ));
                assert_length_warning(
                    diagnostics,
                    "Table on left side of length operation is not currently supported",
                );
            },
        );
    }
}
