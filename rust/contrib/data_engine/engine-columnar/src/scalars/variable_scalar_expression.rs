// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::ops::Deref;

use otel_arrow_contrib_data_engine_expressions::*;

use crate::{execution_context::ExecutionContext, resolved_value::*, selection::select, *};

pub fn execute_variable_scalar_expression<'a, 'pipeline, TRecords: ColumnarRecords<'pipeline>>(
    execution_context: &'a ExecutionContext<'a, 'pipeline, TRecords>,
    variable_scalar_expression: &'pipeline VariableScalarExpression,
) -> ResolvedScalarValue<'pipeline, 'a> {
    let variable_name = variable_scalar_expression.get_name().get_value();

    if let Some(variable) = execution_context
        .get_variables()
        .get_global_or_local_variable(variable_name)
    {
        execution_context.add_diagnostic_if_enabled(
            ColumnarEngineDiagnosticLevel::Verbose,
            variable_scalar_expression,
            || format!("Resolved variable with name '{variable_name}'"),
        );

        select(
            execution_context,
            variable.deref().clone().into(),
            variable_scalar_expression
                .get_value_accessor()
                .get_selectors(),
        )
    } else {
        execution_context.add_diagnostic_if_enabled(
            ColumnarEngineDiagnosticLevel::Warn,
            variable_scalar_expression,
            || format!("Variable matching name '{variable_name}' could not be found"),
        );
        ResolvedScalarValue::new_null()
    }
}

#[cfg(test)]
mod tests {
    use ahash::AHashMap;
    use arrow::datatypes::DataType;

    use crate::test_helpers::*;

    use super::*;

    fn build_var1_values_dict() -> Dictionary<'static> {
        build_dictionary(
            vec![Some(0), Some(0), None, Some(1), Some(2), Some(3)],
            vec![
                ValueOrRef::String(StringValueOrRef::new_owned("hello world".into())),
                ValueOrRef::String(StringValueOrRef::new_owned("goodbye world".into())),
                ValueOrRef::Map(MapValueOrRef::from([(
                    "key1".into(),
                    ValueOrRef::Integer(18),
                )])),
                ValueOrRef::Integer(0),
            ],
        )
    }

    fn build_var1_values() -> ResolvedSingleOrDictionaryValue<'static> {
        ResolvedSingleOrDictionaryValue::Dictionary(build_var1_values_dict())
    }

    fn build_var2_values() -> ResolvedSingleOrDictionaryValue<'static> {
        ResolvedSingleOrDictionaryValue::Dictionary(build_dictionary(
            vec![Some(0), Some(0), None, Some(1)],
            vec![
                ValueOrRef::Array(ArrayValueOrRef::from([
                    ValueOrRef::Integer(0),
                    ValueOrRef::Integer(1),
                    ValueOrRef::Integer(2),
                ])),
                ValueOrRef::Integer(0),
            ],
        ))
    }

    fn build_test_variables() -> AHashMap<Box<str>, ResolvedSingleOrDictionaryValue<'static>> {
        AHashMap::from([
            ("var1".into(), build_var1_values()),
            ("var2".into(), build_var2_values()),
        ])
    }

    /// Scenario: A requested global variable is absent with warnings enabled or disabled.
    /// Guarantees: The result is null, and only enabled warnings report the exact missing name on the variable expression.
    #[test]
    fn test_missing_variable_returns_null_with_diagnostics() {
        let expression = ScalarExpression::Variable(VariableScalarExpression::new(
            QueryLocation::new_fake(),
            StringScalarExpression::new(QueryLocation::new_fake(), "missing"),
            ValueAccessor::new(),
        ));

        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            run_scalar_expression_test_with_state(
                ExecutionContextState::new()
                    .with_global_variables(build_test_variables())
                    .with_diagnostic_level(level),
                &expression,
                |result, diagnostics| {
                    assert!(
                        matches!(result, ResolvedScalarValue::Single(ValueOrRef::Null)),
                        "{level:?}: {result:?}",
                    );
                    assert_eq!(
                        usize::from(level == ColumnarEngineDiagnosticLevel::Warn),
                        diagnostics.len(),
                        "{level:?}: {diagnostics:?}",
                    );
                    for diagnostic in diagnostics {
                        assert_eq!(
                            ColumnarEngineDiagnosticLevel::Warn,
                            diagnostic.get_diagnostic_level(),
                        );
                        assert_eq!(
                            "Variable matching name 'missing' could not be found",
                            diagnostic.get_message(),
                        );
                        let ScalarExpression::Variable(variable) = &expression else {
                            panic!("expected variable expression");
                        };
                        assert!(std::ptr::addr_eq(
                            diagnostic.get_expression(),
                            variable as &dyn Expression,
                        ));
                    }
                },
            );
        }
    }

    /// Scenario: Global variables hold an integer or explicit null without any accessor selectors.
    /// Guarantees: Both resolve as single values without warnings, so a present null is not treated as a missing variable.
    #[test]
    fn test_select_single_variable_without_accessors() {
        for expected in [ValueOrRef::Integer(42), ValueOrRef::Null] {
            let expression = ScalarExpression::Variable(VariableScalarExpression::new(
                QueryLocation::new_fake(),
                StringScalarExpression::new(QueryLocation::new_fake(), "value"),
                ValueAccessor::new(),
            ));

            run_scalar_expression_test_with_state(
                ExecutionContextState::new()
                    .with_global_variables(AHashMap::from([(
                        "value".into(),
                        ResolvedSingleOrDictionaryValue::Single(expected.clone()),
                    )]))
                    .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                &expression,
                |result, diagnostics| {
                    let ResolvedScalarValue::Single(actual) = result else {
                        panic!("expected single variable value, got {result:?}");
                    };
                    assert_eq!(expected, actual);
                    assert!(diagnostics.is_empty(), "{diagnostics:?}");
                },
            );
        }
    }

    /// Scenario: A scalar map variable is accessed by key and a scalar array variable by a negative index.
    /// Guarantees: Accessors select the expected single values without warnings or requiring source records.
    #[test]
    fn test_select_from_single_variable_using_accessors() {
        for (value, selector, expected) in [
            (
                ValueOrRef::Map([("key".into(), ValueOrRef::Integer(18))].into()),
                StaticScalarExpression::String(StringScalarExpression::new(
                    QueryLocation::new_fake(),
                    "key",
                )),
                ValueOrRef::Integer(18),
            ),
            (
                ValueOrRef::Array(
                    [
                        ValueOrRef::Integer(0),
                        ValueOrRef::Integer(1),
                        ValueOrRef::Integer(2),
                    ]
                    .into(),
                ),
                StaticScalarExpression::Integer(IntegerScalarExpression::new(
                    QueryLocation::new_fake(),
                    -1,
                )),
                ValueOrRef::Integer(2),
            ),
        ] {
            let expression = ScalarExpression::Variable(VariableScalarExpression::new(
                QueryLocation::new_fake(),
                StringScalarExpression::new(QueryLocation::new_fake(), "value"),
                ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(selector)]),
            ));

            run_scalar_expression_test_with_state(
                ExecutionContextState::new()
                    .with_global_variables(AHashMap::from([(
                        "value".into(),
                        ResolvedSingleOrDictionaryValue::Single(value),
                    )]))
                    .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Warn),
                &expression,
                |result, diagnostics| {
                    let ResolvedScalarValue::Single(actual) = result else {
                        panic!("expected selected single value, got {result:?}");
                    };
                    assert_eq!(expected, actual);
                    assert!(diagnostics.is_empty(), "{diagnostics:?}");
                },
            );
        }
    }

    /// Scenario: String selectors read variable columns and nested map fields, including missing keys.
    /// Guarantees: Selected dictionaries retain their row values and nulls, and missing nested keys yield null rows.
    #[test]
    fn test_select_from_variable_using_single_string() {
        let select_valid_var = VariableScalarExpression::new(
            QueryLocation::new_fake(),
            StringScalarExpression::new(QueryLocation::new_fake(), "var1"),
            ValueAccessor::new(),
        );

        run_scalar_expression_test_with_state(
            ExecutionContextState::new().with_global_variables(build_test_variables()),
            &ScalarExpression::Variable(select_valid_var),
            |r, _| match r {
                ResolvedScalarValue::Dictionary(actual) => {
                    assert_eq!(build_var1_values_dict(), actual)
                }
                _ => panic!("test failure"),
            },
        );

        let select_sub_key_valid = VariableScalarExpression::new(
            QueryLocation::new_fake(),
            StringScalarExpression::new(QueryLocation::new_fake(), "var1"),
            ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                StaticScalarExpression::String(StringScalarExpression::new(
                    QueryLocation::new_fake(),
                    "key1",
                )),
            )]),
        );

        run_scalar_expression_test_with_state(
            ExecutionContextState::new().with_global_variables(build_test_variables()),
            &ScalarExpression::Variable(select_sub_key_valid),
            |r, _| match r {
                ResolvedScalarValue::Dictionary(actual) => {
                    assert_eq!(
                        build_dictionary(
                            vec![None, None, None, None, Some(0), None],
                            vec![ValueOrRef::Integer(18)]
                        ),
                        actual
                    );
                }
                _ => panic!("test failure"),
            },
        );

        let select_sub_key_invalid = VariableScalarExpression::new(
            QueryLocation::new_fake(),
            StringScalarExpression::new(QueryLocation::new_fake(), "var1"),
            ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                StaticScalarExpression::String(StringScalarExpression::new(
                    QueryLocation::new_fake(),
                    "invalid",
                )),
            )]),
        );

        run_scalar_expression_test_with_state(
            ExecutionContextState::new().with_global_variables(build_test_variables()),
            &ScalarExpression::Variable(select_sub_key_invalid),
            |r, _| match r {
                ResolvedScalarValue::Dictionary(actual) => {
                    assert_eq!(Dictionary::new_null(DictionaryKeyType::UInt16, 6), actual);
                }
                _ => panic!("test failure"),
            },
        );
    }

    /// Scenario: Integer selectors index variable arrays from the start, from the end, or beyond their bounds.
    /// Guarantees: Valid indexes select the expected elements while invalid indexes and non-array rows yield null.
    #[test]
    fn test_select_from_variable_using_single_integer() {
        let select_sub_index = VariableScalarExpression::new(
            QueryLocation::new_fake(),
            StringScalarExpression::new(QueryLocation::new_fake(), "var2"),
            ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                StaticScalarExpression::Integer(IntegerScalarExpression::new(
                    QueryLocation::new_fake(),
                    0,
                )),
            )]),
        );

        run_scalar_expression_test_with_state(
            ExecutionContextState::new().with_global_variables(build_test_variables()),
            &ScalarExpression::Variable(select_sub_index),
            |r, _| match r {
                ResolvedScalarValue::Dictionary(actual) => {
                    assert_eq!(
                        build_dictionary(
                            vec![Some(0), Some(0), None, None],
                            vec![ValueOrRef::Integer(0)]
                        ),
                        actual
                    );
                }
                _ => panic!("test failure"),
            },
        );

        let select_sub_index_negative = VariableScalarExpression::new(
            QueryLocation::new_fake(),
            StringScalarExpression::new(QueryLocation::new_fake(), "var2"),
            ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                StaticScalarExpression::Integer(IntegerScalarExpression::new(
                    QueryLocation::new_fake(),
                    -1,
                )),
            )]),
        );

        run_scalar_expression_test_with_state(
            ExecutionContextState::new().with_global_variables(build_test_variables()),
            &ScalarExpression::Variable(select_sub_index_negative),
            |r, _| match r {
                ResolvedScalarValue::Dictionary(actual) => {
                    assert_eq!(
                        build_dictionary(
                            vec![Some(0), Some(0), None, None],
                            vec![ValueOrRef::Integer(2)]
                        ),
                        actual
                    );
                }
                _ => panic!("test failure"),
            },
        );

        let select_sub_index_invalid = VariableScalarExpression::new(
            QueryLocation::new_fake(),
            StringScalarExpression::new(QueryLocation::new_fake(), "var2"),
            ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                StaticScalarExpression::Integer(IntegerScalarExpression::new(
                    QueryLocation::new_fake(),
                    100,
                )),
            )]),
        );

        run_scalar_expression_test_with_state(
            ExecutionContextState::new().with_global_variables(build_test_variables()),
            &ScalarExpression::Variable(select_sub_index_invalid),
            |r, _| match r {
                ResolvedScalarValue::Dictionary(actual) => {
                    assert_eq!(Dictionary::new_null(DictionaryKeyType::UInt16, 4), actual);
                }
                _ => panic!("test failure"),
            },
        );
    }
}
