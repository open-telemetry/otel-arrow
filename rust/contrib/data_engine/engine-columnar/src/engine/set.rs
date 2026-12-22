// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Set transform handling for [`ColumnarEngineBatch`].

use super::*;
use arrow::datatypes::*;

fn widen_dictionary_keys<'a, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>(
    dictionary: Dictionary<'a>,
    key_type: DictionaryKeyType,
    receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
) -> Dictionary<'a> {
    if dictionary.keys().data_type() == key_type {
        return dictionary;
    }

    let (keys, values) = dictionary.into_parts();
    let keys = match key_type {
        DictionaryKeyType::UInt8 => keys.into_key_array::<UInt8Type, _>(receiver, None).into(),
        DictionaryKeyType::UInt16 => keys.into_key_array::<UInt16Type, _>(receiver, None).into(),
        DictionaryKeyType::UInt32 => keys.into_key_array::<UInt32Type, _>(receiver, None).into(),
        DictionaryKeyType::UInt64 => keys.into_key_array::<UInt64Type, _>(receiver, None).into(),
        DictionaryKeyType::Int8 => keys.into_key_array::<Int8Type, _>(receiver, None).into(),
        DictionaryKeyType::Int16 => keys.into_key_array::<Int16Type, _>(receiver, None).into(),
        DictionaryKeyType::Int32 => keys.into_key_array::<Int32Type, _>(receiver, None).into(),
        DictionaryKeyType::Int64 => keys.into_key_array::<Int64Type, _>(receiver, None).into(),
    };

    // SAFETY: The source dictionary was valid, the identity lookup preserves
    // every value index, and callers choose a key type wide enough for every
    // existing value index, so no key is nulled or made out of range.
    unsafe { Dictionary::new_unvalidated(keys, values) }
}

impl<'a, const BATCH_SIZE: usize> ColumnarEngineBatch<'a, BATCH_SIZE> {
    pub(super) fn execute_set<TRecords: ColumnarRecords<'a>>(
        execution_context: &mut ExecutionContext<'_, 'a, TRecords>,
        receiver: &ColumnarEngineDiagnosticReceiverImpl<'_, 'a>,
        expression: &'a DataExpression,
        s: &'a SetTransformExpression,
    ) {
        let value = match execute_scalar_expression(execution_context, s.get_source()) {
            ResolvedScalarValue::Single(s) => ResolvedSingleOrDictionaryValue::Single(s),
            ResolvedScalarValue::Dictionary(d) => ResolvedSingleOrDictionaryValue::Dictionary(d),
            ResolvedScalarValue::Table(_) => {
                execution_context.add_diagnostic_if_enabled(
                    ColumnarEngineDiagnosticLevel::Warn,
                    s,
                    || {
                        "Cannot set a table value because table-to-map conversion is not supported"
                            .into()
                    },
                );
                return;
            }
        };

        match s.get_destination() {
            MutableValueExpression::Source(s) => {
                let (key_data_type, key_count) = match execution_context.get_records() {
                    Some(r) => (r.get_key_data_type(), r.len()),
                    None => {
                        execution_context.add_diagnostic_if_enabled(
                            ColumnarEngineDiagnosticLevel::Warn,
                            s,
                            || "Source could not be found".into(),
                        );
                        return;
                    }
                };

                let CapturedSelectionPath { path, .. } = match capture_selector_values(
                    execution_context,
                    s.get_value_accessor().get_selectors(),
                ) {
                    Ok(p) => p,
                    Err(()) => {
                        execution_context.add_diagnostic_if_enabled(
                            ColumnarEngineDiagnosticLevel::Warn,
                            s,
                            || "Destination path could not be resolved".into(),
                        );
                        return;
                    }
                };

                if path.is_empty() {
                    execution_context.add_diagnostic_if_enabled(
                        ColumnarEngineDiagnosticLevel::Warn,
                        s,
                        || "Source cannot be set directly".into(),
                    );
                    return;
                }

                let root = &path[0];
                let path = &path[1..];

                let write_result = execution_context
                    .get_records_mut()
                    .expect("has records")
                    .set_values(
                        receiver,
                        expression,
                        root,
                        path,
                        None,
                        value.into_dictionary(key_data_type, key_count),
                    );

                match write_result {
                    ColumnarRecordsWriteResult::Success => {
                        execution_context.add_diagnostic_if_enabled(
                            ColumnarEngineDiagnosticLevel::Verbose,
                            s,
                            || "Data set on Source".into(),
                        );
                    }
                    ColumnarRecordsWriteResult::PartialSuccess => {
                        execution_context.add_diagnostic_if_enabled(
                            ColumnarEngineDiagnosticLevel::Info,
                            s,
                            || "Data partially set on Source".into(),
                        );
                    }
                    ColumnarRecordsWriteResult::NotFound => {
                        execution_context.add_diagnostic_if_enabled(
                            ColumnarEngineDiagnosticLevel::Warn,
                            s,
                            || {
                                "Data could not be set on Source because path could not be found"
                                    .into()
                            },
                        );
                    }
                }
            }
            MutableValueExpression::Variable(v) => {
                let variable_name = v.get_name().get_value();

                let CapturedSelectionPath {
                    path,
                    first_dictionary_key_info,
                } = match capture_selector_values(
                    execution_context,
                    v.get_value_accessor().get_selectors(),
                ) {
                    Ok(p) => p,
                    Err(()) => {
                        execution_context.add_diagnostic_if_enabled(
                            ColumnarEngineDiagnosticLevel::Warn,
                            v,
                            || "Destination path could not be resolved".into(),
                        );
                        return;
                    }
                };

                let mut variables = execution_context.get_variables().get_variables_mut();

                if path.is_empty() {
                    match variables.entry(variable_name.into()) {
                        Entry::Vacant(vacant) => {
                            vacant.insert(value);

                            execution_context.add_diagnostic_if_enabled(
                                ColumnarEngineDiagnosticLevel::Verbose,
                                v,
                                || format!("Variable '{variable_name}' defined"),
                            );

                            return;
                        }
                        Entry::Occupied(mut o) => {
                            // todo: should this respect key filter?
                            o.insert(value);
                        }
                    }
                } else {
                    let variable = match variables.get_mut(variable_name) {
                        None => {
                            execution_context.add_diagnostic_if_enabled(
                                ColumnarEngineDiagnosticLevel::Warn,
                                v,
                                || format!("Cannot access into empty '{variable_name}' variable"),
                            );
                            return;
                        }
                        Some(v) => v,
                    };

                    match variable {
                        ResolvedSingleOrDictionaryValue::Single(current) => {
                            let replacement = match value {
                                ResolvedSingleOrDictionaryValue::Single(value) => {
                                    if let Some((key_type, row_count)) = first_dictionary_key_info {
                                        let key_type = widen_result_key_type(
                                            key_type,
                                            row_count.saturating_sub(1),
                                        );
                                        Some(value.into_dictionary(key_type, row_count))
                                    } else {
                                        current.with_value_and_path(receiver, &path, value);
                                        None
                                    }
                                }
                                ResolvedSingleOrDictionaryValue::Dictionary(value) => Some(value),
                            };
                            if let Some(replacement) = replacement {
                                let key_type = widen_result_key_type(
                                    replacement.keys().data_type(),
                                    replacement.len().saturating_sub(1),
                                );
                                let current =
                                    current.clone().into_dictionary(key_type, replacement.len());
                                *variable = ResolvedSingleOrDictionaryValue::Dictionary(
                                    current.with_values_and_path(
                                        receiver,
                                        None,
                                        &path,
                                        &replacement,
                                    ),
                                );
                            }
                        }
                        ResolvedSingleOrDictionaryValue::Dictionary(current) => {
                            let key_type = widen_result_key_type(
                                current.keys().data_type(),
                                current.len().max(current.values().len()).saturating_sub(1),
                            );
                            let bound_receiver = receiver.bind(expression);
                            let current = widen_dictionary_keys(
                                current.clone(),
                                key_type.clone(),
                                &bound_receiver,
                            );
                            let replacement = value.into_dictionary(key_type, current.len());
                            *variable = ResolvedSingleOrDictionaryValue::Dictionary(
                                current.with_values_and_path(receiver, None, &path, &replacement),
                            );
                        }
                    }
                }

                execution_context.add_diagnostic_if_enabled(
                    ColumnarEngineDiagnosticLevel::Verbose,
                    v,
                    || format!("Variable '{variable_name}' updated"),
                );
            }
            MutableValueExpression::Argument(_) => todo!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow::array::{AsArray, Int64Array, RecordBatchOptions, StringArray};
    use arrow::datatypes::*;

    use crate::engine::tests::*;
    use crate::test_helpers::*;

    use super::*;

    /// Scenario: A single Set expression writes a string literal to a new attribute.
    /// Guarantees: Every input row receives the same value without changing the existing IDs.
    #[test]
    fn test_engine_sets_scalar_attribute() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set(
            ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                "production",
            ))),
            MutableValueExpression::Source(source(&["environment"])),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[20, 10]);

        assert_eq!(results.included_record_count, 2);
        assert_eq!(results.dropped_record_count, 0);
        let records = only_records(&results);
        let ids = records
            .column_by_name("ids")
            .unwrap()
            .as_primitive::<Int64Type>();
        assert_eq!(ids.values().as_ref(), &[20, 10]);
        assert_attribute(
            records,
            "environment",
            &[Some("production"), Some("production")],
        );
    }

    /// Scenario: Set evaluates str_len on an existing string attribute with repeated, empty, multibyte, and null values.
    /// Guarantees: The new attribute stores per-row character counts, preserves nulls, and leaves the input attribute unchanged.
    #[test]
    fn test_engine_enriches_records_with_string_lengths() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set(
            ScalarExpression::Length(LengthScalarExpression::new(
                QueryLocation::new_fake(),
                ScalarExpression::Source(source(&["message"])),
            )),
            MutableValueExpression::Source(source(&["message_length"])),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let messages = build_dictionary(
            vec![Some(0), Some(1), None, Some(0), Some(2)],
            ["hello", "\u{e9}", ""]
                .into_iter()
                .map(|value| ValueOrRef::String(StringValueOrRef::new_ref(value)))
                .collect(),
        );
        let results = run_records(
            &engine,
            TestRecords::new().with_values(HashMap::from([("message".into(), messages)])),
        );

        assert_eq!(results.included_record_count, 5);
        assert_eq!(results.dropped_record_count, 0);
        let records = only_records(&results);
        assert_attribute(
            records,
            "message",
            &[Some("hello"), Some("\u{e9}"), None, Some("hello"), Some("")],
        );
        assert_attribute(
            records,
            "message_length",
            &[Some("5"), Some("1"), None, Some("5"), Some("0")],
        );
    }

    /// Scenario: Set replaces a nested source attribute with per-row IDs and later expressions read both map entries.
    /// Guarantees: The nested write stays aligned with its source rows and leaves sibling attributes unchanged.
    #[test]
    fn test_engine_sets_nested_source_attribute() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        let map = MapScalarExpression::new(
            QueryLocation::new_fake(),
            HashMap::from([
                (
                    "id".into(),
                    StaticScalarExpression::Integer(IntegerScalarExpression::new(
                        QueryLocation::new_fake(),
                        0,
                    )),
                ),
                (
                    "kind".into(),
                    StaticScalarExpression::String(StringScalarExpression::new(
                        QueryLocation::new_fake(),
                        "event",
                    )),
                ),
            ]),
        );
        pipeline.push_expression(set(
            ScalarExpression::Static(StaticScalarExpression::Map(map)),
            MutableValueExpression::Source(source(&["metadata"])),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Source(source(&["ids"])),
            MutableValueExpression::Source(source(&["metadata", "id"])),
        ));
        for field in ["id", "kind"] {
            pipeline.push_expression(set(
                ScalarExpression::Source(source(&["metadata", field])),
                MutableValueExpression::Source(source(&[field])),
            ));
        }
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[20, 10]);
        let records = only_records(&results);

        assert_attribute(records, "id", &[Some("20"), Some("10")]);
        assert_attribute(records, "kind", &[Some("event"), Some("event")]);
    }

    /// Scenario: A local variable holding a map is updated with a scalar and then per-row data before it is replaced.
    /// Guarantees: Scalar updates broadcast, per-row updates preserve row-specific values and other fields, and replacing the variable clears its old value.
    #[test]
    fn test_engine_updates_and_replaces_local_variable() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set(
            ScalarExpression::Static(StaticScalarExpression::Map(MapScalarExpression::new(
                QueryLocation::new_fake(),
                HashMap::new(),
            ))),
            MutableValueExpression::Variable(variable("local", &[])),
        ));
        pipeline.push_expression(set(
            integer(7),
            MutableValueExpression::Variable(variable("local", &["flag"])),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Variable(variable("local", &["flag"])),
            MutableValueExpression::Source(source(&["initial_flag"])),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Source(source(&["ids"])),
            MutableValueExpression::Variable(variable("local", &["id"])),
        ));
        pipeline.push_expression(set(
            integer(8),
            MutableValueExpression::Variable(variable("local", &["flag"])),
        ));
        for name in ["id", "flag"] {
            pipeline.push_expression(set(
                ScalarExpression::Variable(variable("local", &[name])),
                MutableValueExpression::Source(source(&[name])),
            ));
        }
        pipeline.push_expression(set(
            integer(9),
            MutableValueExpression::Variable(variable("local", &[])),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Variable(variable("local", &[])),
            MutableValueExpression::Source(source(&["replacement"])),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[20, 10]);
        let records = only_records(&results);

        assert_attribute(records, "initial_flag", &[Some("7"), Some("7")]);
        assert_attribute(records, "id", &[Some("20"), Some("10")]);
        assert_attribute(records, "flag", &[Some("8"), Some("8")]);
        assert_attribute(records, "replacement", &[Some("9"), Some("9")]);
    }

    /// Scenario: A scalar is assigned into a local map using a different source key for each row.
    /// Guarantees: The write updates only each row's selected map entry and preserves other rows' entries as null.
    #[test]
    fn test_engine_sets_scalar_on_dictionary_selected_local_path() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set(
            ScalarExpression::Static(StaticScalarExpression::Map(MapScalarExpression::new(
                QueryLocation::new_fake(),
                HashMap::new(),
            ))),
            MutableValueExpression::Variable(variable("local", &[])),
        ));
        let dynamic_destination = VariableScalarExpression::new(
            QueryLocation::new_fake(),
            StringScalarExpression::new(QueryLocation::new_fake(), "local"),
            ValueAccessor::new_with_selectors(vec![ScalarExpression::Source(source(&["key"]))]),
        );
        pipeline.push_expression(set(
            integer(7),
            MutableValueExpression::Variable(dynamic_destination),
        ));
        for key in ["left", "right"] {
            pipeline.push_expression(set(
                ScalarExpression::Variable(variable("local", &[key])),
                MutableValueExpression::Source(source(&[key])),
            ));
        }

        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let keys = build_dictionary(
            vec![Some(0), Some(1), Some(0), Some(1)],
            ["left", "right"]
                .into_iter()
                .map(|value| ValueOrRef::String(StringValueOrRef::new_ref(value)))
                .collect(),
        );
        let results = run_records(
            &engine,
            TestRecords::new().with_values(HashMap::from([("key".into(), keys)])),
        );

        assert_eq!(results.included_record_count, 4);
        assert_eq!(results.dropped_record_count, 0);
        let records = only_records(&results);
        assert_attribute(records, "left", &[Some("7"), None, Some("7"), None]);
        assert_attribute(records, "right", &[None, Some("7"), None, Some("7")]);
    }

    /// Hands the engine prebuilt records on initial creation so fixtures keep their
    /// dictionary key types and map values instead of round-tripping through
    /// UInt16 string batches.
    struct FixtureFactory {
        records: RefCell<Option<TestRecords<'static>>>,
    }

    impl ColumnarRecordsFactory<2> for FixtureFactory {
        type Records<'pipeline, 'record> = TestRecords<'pipeline>;
        type State<'pipeline> = TestRecords<'pipeline>;

        fn create<'pipeline, 'record>(
            &self,
            state: Option<Self::State<'pipeline>>,
            batches: &'record [Option<RecordBatch>; 2],
        ) -> Self::Records<'pipeline, 'record> {
            match self.records.borrow_mut().take() {
                Some(records) if state.is_none() => records,
                _ => TestRecordsFactory {}.create(state, batches),
            }
        }

        fn filter<'pipeline>(
            &self,
            state: &mut Self::State<'pipeline>,
            batches: &mut [Option<RecordBatch>; 2],
            filter: &BooleanArray,
        ) {
            TestRecordsFactory {}.filter(state, batches, filter);
        }

        fn apply<'pipeline, T: ColumnarEngineDiagnosticReceiver<'pipeline>>(
            &self,
            diagnostic_receiver: &T,
            expression: &'pipeline dyn Expression,
            state: &mut Self::State<'pipeline>,
            batches: &mut [Option<RecordBatch>; 2],
        ) {
            TestRecordsFactory {}.apply(diagnostic_receiver, expression, state, batches);
        }
    }

    fn run_fixture<'a>(
        engine: &'a ColumnarEngine,
        records: TestRecords<'static>,
    ) -> ColumnarEngineResults<'a, 2> {
        let row_count = records.len();
        let mut batch = engine.begin_batch();
        let factory = FixtureFactory {
            records: RefCell::new(Some(records)),
        };
        let placeholder = RecordBatch::try_new_with_options(
            Arc::new(Schema::empty()),
            vec![],
            &RecordBatchOptions::new().with_row_count(Some(row_count)),
        )
        .expect("valid placeholder batch");
        batch.push_records(&factory, [Some(placeholder), None]);
        batch.flush()
    }

    /// Scenario: Over 300 rows with distinct selector keys, a UInt8 dictionary value is
    /// written into a scalar map local, and a constant is written into a UInt8 dictionary
    /// map local.
    /// Guarantees: Both locals widen their keys past UInt8, so every row keeps its own
    /// written map instead of being nulled by key overflow.
    #[test]
    fn test_engine_nested_local_writes_widen_dictionary_keys() {
        let row_count = 300;
        let dynamic_destination = |name| {
            MutableValueExpression::Variable(VariableScalarExpression::new(
                QueryLocation::new_fake(),
                StringScalarExpression::new(QueryLocation::new_fake(), name),
                ValueAccessor::new_with_selectors(vec![ScalarExpression::Source(source(&["key"]))]),
            ))
        };

        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set(
            ScalarExpression::Static(StaticScalarExpression::Map(MapScalarExpression::new(
                QueryLocation::new_fake(),
                HashMap::new(),
            ))),
            MutableValueExpression::Variable(variable("scalar_local", &[])),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Source(source(&["base"])),
            MutableValueExpression::Variable(variable("dictionary_local", &[])),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Source(source(&["seven"])),
            dynamic_destination("scalar_local"),
        ));
        pipeline.push_expression(set(integer(7), dynamic_destination("dictionary_local")));
        pipeline.push_expression(set(
            ScalarExpression::Variable(variable("scalar_local", &[])),
            MutableValueExpression::Source(source(&["scalar_result"])),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Variable(variable("dictionary_local", &[])),
            MutableValueExpression::Source(source(&["dictionary_result"])),
        ));

        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let keys = Dictionary::new_unique_values(
            DictionaryKeyType::UInt16,
            StringArray::from_iter_values((0..row_count).map(|index| format!("key-{index}")))
                .into(),
        );
        let base = Dictionary::new_scalar(
            DictionaryKeyType::UInt8,
            row_count,
            ValueOrRef::Map(MapValueOrRef::from([(
                "seed".into(),
                ValueOrRef::Integer(1),
            )])),
        );
        let seven =
            Dictionary::new_scalar(DictionaryKeyType::UInt8, row_count, ValueOrRef::Integer(7));
        let results = run_fixture(
            &engine,
            TestRecords::new().with_values(HashMap::from([
                ("key".into(), keys),
                ("base".into(), base),
                ("seven".into(), seven),
            ])),
        );

        assert_eq!(results.included_record_count, row_count);
        let records = only_records(&results);
        let scalar_expected: Vec<String> = (0..row_count)
            .map(|index| format!(r#"{{"key-{index}":7}}"#))
            .collect();
        let dictionary_expected: Vec<String> = (0..row_count)
            .map(|index| format!(r#"{{"key-{index}":7,"seed":1}}"#))
            .collect();
        for (name, expected) in [
            ("scalar_result", scalar_expected),
            ("dictionary_result", dictionary_expected),
        ] {
            let expected: Vec<_> = expected.iter().map(|value| Some(value.as_str())).collect();
            assert_attribute(records, name, &expected);
        }
        assert!(
            results
                .diagnostics
                .iter()
                .all(|diagnostic| !diagnostic.get_message().contains("key overflow"))
        );
    }

    /// Scenario: Set targets the source root, a missing source path, and a nested path on an undefined variable.
    /// Guarantees: Invalid destinations warn without mutating records or preventing subsequent valid writes.
    #[test]
    fn test_engine_warns_and_continues_after_invalid_set_destinations() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        for destination in [
            MutableValueExpression::Source(source(&[])),
            MutableValueExpression::Source(source(&["missing", "key"])),
            MutableValueExpression::Variable(variable("missing", &["key"])),
            MutableValueExpression::Source(source(&["valid"])),
        ] {
            pipeline.push_expression(set(integer(7), destination));
        }
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[1]);
        let warnings: Vec<_> = results
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.get_diagnostic_level() == ColumnarEngineDiagnosticLevel::Warn
            })
            .map(|diagnostic| diagnostic.get_message())
            .collect();
        assert_eq!(
            warnings,
            [
                "Source cannot be set directly",
                "Cannot access into empty 'missing'",
                "Data could not be set on Source because path could not be found",
                "Cannot access into empty 'missing' variable",
            ],
        );
        let records = only_records(&results);
        assert!(records.column_by_name("missing").is_none());
        assert_attribute(records, "valid", &[Some("7")]);
    }

    /// Scenario: A Set source resolves to the current source table, followed by a supported scalar Set.
    /// Guarantees: The unsupported table assignment warns and is skipped without preventing later transforms.
    #[test]
    fn test_engine_warns_and_skips_table_set_source() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set(
            ScalarExpression::Source(source(&[])),
            MutableValueExpression::Source(source(&["table"])),
        ));
        pipeline.push_expression(set(
            integer(7),
            MutableValueExpression::Source(source(&["after"])),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[1]);

        assert_attribute(only_records(&results), "after", &[Some("7")]);
        assert!(results.diagnostics.iter().any(|diagnostic| {
            diagnostic.get_diagnostic_level() == ColumnarEngineDiagnosticLevel::Warn
                && diagnostic.get_message()
                    == "Cannot set a table value because table-to-map conversion is not supported"
        }));
        assert!(only_records(&results).column_by_name("table").is_none());
    }
}
