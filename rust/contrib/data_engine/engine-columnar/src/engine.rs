// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

#![allow(unused)]

use std::{
    cell::RefCell,
    collections::hash_map::Entry,
    fmt::{Debug, Display, Write},
};

use ahash::{AHashMap, AHashSet};
use arrow::array::*;
use otel_arrow_contrib_data_engine_expressions::*;

use crate::{
    engine_diagnostic::{ColumnarEngineDiagnostic, ColumnarEngineDiagnosticLevel},
    execution_context::ExecutionContext,
    logical_expressions::execute_logical_expression,
    resolved_value::*,
    scalars::execute_scalar_expression,
    selection::{CapturedSelectionPath, capture_selector_values},
    *,
};

pub struct ColumnarEngineOptions {
    pub(crate) diagnostic_level: ColumnarEngineDiagnosticLevel,
}

impl Default for ColumnarEngineOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl ColumnarEngineOptions {
    pub fn new() -> ColumnarEngineOptions {
        Self {
            diagnostic_level: ColumnarEngineDiagnosticLevel::Warn,
        }
    }

    pub fn with_diagnostic_level(
        mut self,
        diagnostic_level: ColumnarEngineDiagnosticLevel,
    ) -> ColumnarEngineOptions {
        self.diagnostic_level = diagnostic_level;
        self
    }
}

#[derive(Debug)]
pub struct ColumnarEngine {
    diagnostic_level: ColumnarEngineDiagnosticLevel,
    pipeline: PipelineExpression,
}

impl ColumnarEngine {
    pub fn new(pipeline: PipelineExpression) -> ColumnarEngine {
        Self::new_with_options(pipeline, ColumnarEngineOptions::new())
    }

    pub fn new_with_options(
        mut pipeline: PipelineExpression,
        options: ColumnarEngineOptions,
    ) -> ColumnarEngine {
        for expression in pipeline.get_expressions_mut() {
            if let DataExpression::Discard(d) = expression
                && let Some(predicate) = d.get_predicate_mut()
            {
                // Note: The arrow filter operation used for discard by the
                // engine works inversely to what the expression tree is set up
                // to express so we invert the predicate once at construction.
                predicate.invert();
            }
        }

        Self {
            diagnostic_level: options.diagnostic_level,
            pipeline,
        }
    }

    pub fn get_pipeline(&self) -> &PipelineExpression {
        &self.pipeline
    }

    pub fn begin_batch<const BATCH_SIZE: usize>(&self) -> ColumnarEngineBatch<'_, BATCH_SIZE> {
        let mut batch = ColumnarEngineBatch::new(self);
        batch.initialize();
        batch
    }
}

pub struct ColumnarEngineBatch<'a, const BATCH_SIZE: usize> {
    engine: &'a ColumnarEngine,
    diagnostics: RefCell<Vec<ColumnarEngineDiagnostic<'a>>>,
    global_variables: RefCell<AHashMap<Box<str>, ResolvedSingleOrDictionaryValue<'a>>>,
    included_batches: Vec<[Option<RecordBatch>; BATCH_SIZE]>,
    included_record_count: usize,
    dropped_record_count: usize,
}

impl<'a, const BATCH_SIZE: usize> ColumnarEngineBatch<'a, BATCH_SIZE> {
    pub(crate) fn new(engine: &'a ColumnarEngine) -> ColumnarEngineBatch<'a, BATCH_SIZE> {
        Self {
            engine,
            diagnostics: RefCell::new(Vec::new()),
            global_variables: RefCell::new(AHashMap::new()),
            included_batches: Vec::new(),
            included_record_count: 0,
            dropped_record_count: 0,
        }
    }

    pub(crate) fn initialize(&mut self) {
        let pipeline = &self.engine.pipeline;

        let initializations = pipeline.get_initializations();

        if initializations.is_empty() {
            return;
        }

        let execution_context = ExecutionContext::<EmptyRecords>::new_root(
            self.engine.diagnostic_level,
            &self.diagnostics,
            pipeline,
            &self.global_variables,
            None,
        );

        if execution_context.is_diagnostic_level_enabled(ColumnarEngineDiagnosticLevel::Verbose) {
            for (constant_id, constant) in pipeline.get_constants().iter().enumerate() {
                execution_context.add_diagnostic(ColumnarEngineDiagnostic::new(
                    ColumnarEngineDiagnosticLevel::Verbose,
                    constant,
                    format!("Constant defined with id '{constant_id}'"),
                ));
            }
        }

        for init in initializations {
            match init {
                PipelineInitialization::SetGlobalVariable {
                    name,
                    value: scalar,
                } => {
                    let value = match execute_scalar_expression(&execution_context, scalar) {
                        ResolvedScalarValue::Single(s) => {
                            ResolvedSingleOrDictionaryValue::Single(s)
                        }
                        ResolvedScalarValue::Dictionary(d) => {
                            ResolvedSingleOrDictionaryValue::Dictionary(d)
                        }
                        ResolvedScalarValue::Table(_) => {
                            execution_context.add_diagnostic_if_enabled(
                                ColumnarEngineDiagnosticLevel::Warn,
                                scalar,
                                || {
                                    "Setting a global variable to a table value is not supported"
                                        .into()
                                },
                            );
                            ResolvedSingleOrDictionaryValue::Single(ValueOrRef::Null)
                        }
                    };

                    self.global_variables
                        .borrow_mut()
                        .insert(name.as_str().into(), value);

                    execution_context.add_diagnostic_if_enabled(
                        ColumnarEngineDiagnosticLevel::Verbose,
                        scalar,
                        || format!("Global variable defined with name '{name}'"),
                    );
                }
            }
        }
    }

    /// Processes records in a fresh local scope. Row-wise discards keep dictionary locals
    /// aligned with the surviving records; scalar locals and initialized globals are unchanged.
    pub fn push_records<TRecordFactory: ColumnarRecordsFactory<BATCH_SIZE>>(
        &mut self,
        factory: &TRecordFactory,
        mut batches: [Option<RecordBatch>; BATCH_SIZE],
    ) {
        let pipeline = &self.engine.pipeline;

        let records = factory.create(None, &batches);

        let mut current_batch_record_count = records.len();

        if current_batch_record_count == 0 {
            return;
        }

        let diagnostic_level = records
            .get_diagnostic_level()
            .unwrap_or(self.engine.diagnostic_level);

        let mut execution_context = ExecutionContext::new_scope(
            diagnostic_level,
            &self.diagnostics,
            pipeline,
            &self.global_variables,
            None,
            Some(records),
        );

        for expression in pipeline.get_expressions() {
            match expression {
                DataExpression::Discard(d) => {
                    if current_batch_record_count == 0 {
                        execution_context.add_diagnostic_if_enabled(
                            ColumnarEngineDiagnosticLevel::Verbose,
                            d,
                            || "No records to discard".into(),
                        );
                        continue;
                    }
                    if let Some(predicate) = d.get_predicate() {
                        match execute_logical_expression(&execution_context, predicate) {
                            ResolvedLogicalValue::Single(single) => {
                                if let Some(true) = single {
                                    execution_context.add_diagnostic_if_enabled(
                                        ColumnarEngineDiagnosticLevel::Verbose,
                                        d,
                                        || "All records included".into(),
                                    );
                                    continue;
                                }
                            }
                            ResolvedLogicalValue::Array {
                                data_type: _,
                                values,
                            } => {
                                let (records, local_variables) = execution_context.into_parts();

                                let mut state = records.expect("has records").into();

                                factory.apply(
                                    &ColumnarEngineDiagnosticReceiverImpl::new(
                                        diagnostic_level,
                                        &self.diagnostics,
                                    ),
                                    d,
                                    &mut state,
                                    &mut batches,
                                );

                                factory.filter(&mut state, &mut batches, &values);

                                let new_records = factory.create(None, &batches);

                                let dropped_count = current_batch_record_count - new_records.len();

                                execution_context = ExecutionContext::new_scope(
                                    diagnostic_level,
                                    &self.diagnostics,
                                    pipeline,
                                    &self.global_variables,
                                    local_variables,
                                    Some(new_records),
                                );

                                if dropped_count != 0 {
                                    execution_context.filter_local_variables(d, &values);
                                }

                                current_batch_record_count -= dropped_count;
                                self.dropped_record_count += dropped_count;

                                execution_context.add_diagnostic_if_enabled(
                                    ColumnarEngineDiagnosticLevel::Info,
                                    d,
                                    || format!("Dropped {dropped_count} record(s)"),
                                );

                                if current_batch_record_count == 0 {
                                    return;
                                }

                                continue;
                            }
                        }
                    }

                    execution_context.add_diagnostic_if_enabled(
                        ColumnarEngineDiagnosticLevel::Info,
                        d,
                        || "All records dropped".into(),
                    );

                    self.dropped_record_count += current_batch_record_count;

                    return;
                }
                DataExpression::Summary(_) => todo!(),
                DataExpression::Transform(t) => {
                    match t {
                        TransformExpression::Move(_) => todo!(),
                        TransformExpression::ReduceMap(_) => todo!(),
                        TransformExpression::Remove(_) => todo!(),
                        TransformExpression::RemoveMapKeys(_) => todo!(),
                        TransformExpression::RenameMapKeys(_) => todo!(),
                        TransformExpression::Scale(_) => todo!(),
                        TransformExpression::Set(s) => {
                            let value = match execute_scalar_expression(
                                &execution_context,
                                s.get_source(),
                            ) {
                                ResolvedScalarValue::Single(s) => {
                                    ResolvedSingleOrDictionaryValue::Single(s)
                                }
                                ResolvedScalarValue::Dictionary(d) => {
                                    ResolvedSingleOrDictionaryValue::Dictionary(d)
                                }
                                ResolvedScalarValue::Table(_) => {
                                    execution_context.add_diagnostic_if_enabled(
                                        ColumnarEngineDiagnosticLevel::Warn,
                                        s,
                                        || {
                                            "Cannot set a table value because table-to-map conversion is not supported".into()
                                        },
                                    );
                                    continue;
                                }
                            };

                            match s.get_destination() {
                                MutableValueExpression::Source(s) => {
                                    let (key_data_type, key_count) =
                                        match execution_context.get_records() {
                                            Some(r) => (r.get_key_data_type(), r.len()),
                                            None => {
                                                execution_context.add_diagnostic_if_enabled(
                                                    ColumnarEngineDiagnosticLevel::Warn,
                                                    s,
                                                    || "Source could not be found".into(),
                                                );
                                                continue;
                                            }
                                        };

                                    let CapturedSelectionPath { path, .. } =
                                        match capture_selector_values(
                                            &execution_context,
                                            s.get_value_accessor().get_selectors(),
                                        ) {
                                            Ok(p) => p,
                                            Err(()) => {
                                                execution_context.add_diagnostic_if_enabled(
                                                    ColumnarEngineDiagnosticLevel::Warn,
                                                    s,
                                                    || {
                                                        "Destination path could not be resolved"
                                                            .into()
                                                    },
                                                );
                                                continue;
                                            }
                                        };

                                    if path.is_empty() {
                                        execution_context.add_diagnostic_if_enabled(
                                            ColumnarEngineDiagnosticLevel::Warn,
                                            s,
                                            || "Source cannot be set directly".into(),
                                        );
                                        continue;
                                    }

                                    let root = &path[0];
                                    let path = &path[1..];

                                    let write_result = execution_context
                                        .get_records_mut()
                                        .expect("has records")
                                        .set_values(
                                            &ColumnarEngineDiagnosticReceiverImpl::new(
                                                diagnostic_level,
                                                &self.diagnostics,
                                            ),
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
                                            || "Data could not be set on Source because path could not be found".into(),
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
                                        &execution_context,
                                        v.get_value_accessor().get_selectors(),
                                    ) {
                                        Ok(p) => p,
                                        Err(()) => {
                                            execution_context.add_diagnostic_if_enabled(
                                                ColumnarEngineDiagnosticLevel::Warn,
                                                v,
                                                || "Destination path could not be resolved".into(),
                                            );
                                            continue;
                                        }
                                    };

                                    let mut variables =
                                        execution_context.get_variables().get_variables_mut();

                                    if path.is_empty() {
                                        match variables.entry(variable_name.into()) {
                                            Entry::Vacant(vacant) => {
                                                vacant.insert(value);

                                                execution_context.add_diagnostic_if_enabled(
                                                    ColumnarEngineDiagnosticLevel::Verbose,
                                                    v,
                                                    || {
                                                        format!(
                                                            "Variable '{variable_name}' defined"
                                                        )
                                                    },
                                                );

                                                continue;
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
                                                continue;
                                            }
                                            Some(v) => v,
                                        };

                                        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
                                            diagnostic_level,
                                            &self.diagnostics,
                                        );
                                        match variable {
                                            ResolvedSingleOrDictionaryValue::Single(current) => {
                                                let replacement = match value {
                                                    ResolvedSingleOrDictionaryValue::Single(
                                                        value,
                                                    ) => {
                                                        if let Some((key_type, row_count)) =
                                                            first_dictionary_key_info
                                                        {
                                                            Some(value.into_dictionary(
                                                                key_type, row_count,
                                                            ))
                                                        } else {
                                                            current.with_value_and_path(
                                                                &receiver, &path, value,
                                                            );
                                                            None
                                                        }
                                                    }
                                                    ResolvedSingleOrDictionaryValue::Dictionary(
                                                        value,
                                                    ) => Some(value),
                                                };
                                                if let Some(replacement) = replacement {
                                                    let current = current.clone().into_dictionary(
                                                        replacement.keys().data_type(),
                                                        replacement.len(),
                                                    );
                                                    *variable =
                                                        ResolvedSingleOrDictionaryValue::Dictionary(
                                                            current.with_values_and_path(
                                                                &receiver,
                                                                None,
                                                                &path,
                                                                &replacement,
                                                            ),
                                                        );
                                                }
                                            }
                                            ResolvedSingleOrDictionaryValue::Dictionary(
                                                current,
                                            ) => {
                                                let replacement = value.into_dictionary(
                                                    current.keys().data_type(),
                                                    current.len(),
                                                );
                                                *current = current.clone().with_values_and_path(
                                                    &receiver,
                                                    None,
                                                    &path,
                                                    &replacement,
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
                }
                DataExpression::Branch(_) => todo!(),
                DataExpression::Output(_) => todo!(),
            }
        }

        if current_batch_record_count > 0 {
            let mut state = execution_context
                .into_parts()
                .0
                .expect("has records")
                .into();

            factory.apply(
                &ColumnarEngineDiagnosticReceiverImpl::new(diagnostic_level, &self.diagnostics),
                pipeline,
                &mut state,
                &mut batches,
            );

            self.included_record_count += current_batch_record_count;
        } else {
            std::mem::drop(execution_context);
        }

        self.included_batches.push(batches);
    }

    pub fn flush(self) -> ColumnarEngineResults<'a, BATCH_SIZE> {
        ColumnarEngineResults {
            pipeline: &self.engine.pipeline,
            included_batches: self.included_batches,
            included_record_count: self.included_record_count,
            dropped_record_count: self.dropped_record_count,
            diagnostics: self.diagnostics.take(),
        }
    }
}

#[derive(Debug)]
pub struct ColumnarEngineResults<'a, const BATCH_SIZE: usize> {
    pub pipeline: &'a PipelineExpression,
    pub included_batches: Vec<[Option<RecordBatch>; BATCH_SIZE]>,
    pub included_record_count: usize,
    pub dropped_record_count: usize,
    pub diagnostics: Vec<ColumnarEngineDiagnostic<'a>>,
}

impl<const BATCH_SIZE: usize> Display for ColumnarEngineResults<'_, BATCH_SIZE> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        format_diagnostics(self.pipeline.get_query(), &self.diagnostics, f)
    }
}

pub(crate) fn format_diagnostics(
    query: &str,
    diagnostics: &[ColumnarEngineDiagnostic<'_>],
    output: &mut dyn Write,
) -> std::fmt::Result {
    write_diagnostics(query, diagnostics, true, output)
}

fn write_diagnostics(
    query: &str,
    diagnostics: &[ColumnarEngineDiagnostic<'_>],
    all_lines: bool,
    output: &mut dyn Write,
) -> std::fmt::Result {
    let mut lines: Vec<(&str, Vec<&ColumnarEngineDiagnostic<'_>>)> = Vec::new();

    for line in query.lines() {
        lines.push((line, Vec::new()));
    }

    if lines.is_empty() {
        lines.push(("", Vec::new()));
    }

    for log in diagnostics {
        let location = log.get_expression().get_query_location();
        let (line, _) = location.get_line_and_column_numbers();
        if let Some(l) = lines.get_mut(line - 1) {
            l.1.push(log);
        } else {
            lines[0].1.push(log);
        }
    }

    let mut line_number = 1;
    let mut is_first_line = true;

    for (query_line, messages) in lines.iter_mut() {
        if !all_lines && messages.is_empty() {
            line_number += 1;
            continue;
        }

        if is_first_line {
            is_first_line = false;
        } else {
            output.write_char('\n')?;
        }

        messages.sort_by(|a, b| {
            let l = a
                .get_expression()
                .get_query_location()
                .get_line_and_column_numbers()
                .1;
            let r = b
                .get_expression()
                .get_query_location()
                .get_line_and_column_numbers()
                .1;
            r.cmp(&l)
        });

        let mut diagnostics = Vec::with_capacity(messages.len());
        let mut columns = AHashSet::new();

        for message in messages {
            let mut diagnostic = String::new();

            let (_, column) = message
                .get_expression()
                .get_query_location()
                .get_line_and_column_numbers();

            diagnostic.push_str(&" ".repeat(column + 7));
            diagnostic.push_str("| [");
            diagnostic.push_str(message.get_diagnostic_level().get_name());
            diagnostic.push_str("] ");
            diagnostic.push_str(message.get_expression().get_name());
            diagnostic.push_str(": ");
            diagnostic.push_str(message.get_message());

            diagnostics.push((column, diagnostic));

            columns.insert(column);

            if let Some(nested_diagnostics) = message.get_nested_diagnostics() {
                let mut nested = String::new();
                write_diagnostics(query, nested_diagnostics, false, &mut nested)?;
                for line in nested.lines() {
                    diagnostics.push((column, format!("{}|    {line}", " ".repeat(column + 7))));
                }
            }
        }

        let mut line = String::new();
        line.push_str(query_line);
        for (diagnostic_column, mut diagnostic) in diagnostics {
            line.push('\n');
            for column in &columns {
                if diagnostic_column > *column {
                    diagnostic.replace_range(column + 7..column + 8, "|");
                }
            }
            line.push_str(&diagnostic);
        }

        write!(output, "ln {line_number:>3}: {line}")?;
        line_number += 1;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use arrow::array::{AsArray, Int64Array, StringArray};
    use arrow::datatypes::*;

    use crate::test_helpers::*;

    use super::*;

    fn integer(value: i64) -> ScalarExpression {
        ScalarExpression::Static(StaticScalarExpression::Integer(
            IntegerScalarExpression::new(QueryLocation::new_fake(), value),
        ))
    }

    fn accessor(path: &[&str]) -> ValueAccessor {
        ValueAccessor::new_with_selectors(
            path.iter()
                .map(|key| {
                    ScalarExpression::Static(StaticScalarExpression::String(
                        StringScalarExpression::new(QueryLocation::new_fake(), key),
                    ))
                })
                .collect(),
        )
    }

    fn source(path: &[&str]) -> SourceScalarExpression {
        SourceScalarExpression::new(QueryLocation::new_fake(), accessor(path))
    }

    fn variable(name: &str, path: &[&str]) -> VariableScalarExpression {
        VariableScalarExpression::new(
            QueryLocation::new_fake(),
            StringScalarExpression::new(QueryLocation::new_fake(), name),
            accessor(path),
        )
    }

    fn set(value: ScalarExpression, destination: MutableValueExpression) -> DataExpression {
        DataExpression::Transform(TransformExpression::Set(SetTransformExpression::new(
            QueryLocation::new_fake(),
            value,
            destination,
        )))
    }

    fn run<'a>(engine: &'a ColumnarEngine, ids: &[i64]) -> ColumnarEngineResults<'a, 2> {
        run_records(
            engine,
            TestRecords::new().with_ids(Int64Array::from_iter_values(ids.iter().copied())),
        )
    }

    fn run_records<'a>(
        engine: &'a ColumnarEngine,
        records: TestRecords<'a>,
    ) -> ColumnarEngineResults<'a, 2> {
        let mut batch = engine.begin_batch();
        push_test_records(&mut batch, records);
        batch.flush()
    }

    fn push_test_records<'a>(batch: &mut ColumnarEngineBatch<'a, 2>, mut records: TestRecords<'a>) {
        batch.push_records(
            &TestRecordsFactory {},
            records.take_batches(
                &ColumnarEngineDiagnosticReceiverImpl::new(
                    batch.engine.diagnostic_level,
                    &batch.diagnostics,
                )
                .bind(batch.engine.get_pipeline()),
            ),
        );
    }

    fn only_records<'a>(results: &'a ColumnarEngineResults<'_, 2>) -> &'a RecordBatch {
        let [batches] = results.included_batches.as_slice() else {
            panic!("expected exactly one included batch");
        };
        batches[0].as_ref().expect("has records")
    }

    fn assert_attribute(records: &RecordBatch, name: &str, expected: &[Option<&str>]) {
        let column = records
            .column_by_name(name)
            .unwrap_or_else(|| panic!("missing column '{name}'"))
            .as_dictionary::<UInt16Type>()
            .downcast_dict::<StringArray>()
            .expect("string dictionary");
        assert_eq!(column.into_iter().collect::<Vec<_>>(), expected);
    }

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

    /// Scenario: A batch initializes a scalar global and assigns it to a source field.
    /// Guarantees: The initialized value is broadcast to every record without dropping any rows.
    #[test]
    fn test_engine_with_initialization() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_global_variable("gvar1", integer(42));
        pipeline.push_expression(set(
            ScalarExpression::Variable(variable("gvar1", &[])),
            MutableValueExpression::Source(source(&["tag"])),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[1, 2]);

        assert_eq!(results.included_record_count, 2);
        assert_eq!(results.dropped_record_count, 0);
        assert_attribute(only_records(&results), "tag", &[Some("42"), Some("42")]);
    }

    /// Scenario: Two row-wise discard predicates read the same initialized global cutoff.
    /// Guarantees: The cutoff remains visible after the first filter, so only IDs below it survive.
    #[test]
    fn test_engine_discard_sees_initialized_global_after_filtering() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_global_variable("cutoff", integer(20));
        for predicate in [
            LogicalExpression::GreaterThan(GreaterThanLogicalExpression::new(
                QueryLocation::new_fake(),
                ScalarExpression::Source(source(&["ids"])),
                ScalarExpression::Variable(variable("cutoff", &[])),
            )),
            LogicalExpression::EqualTo(EqualToLogicalExpression::new(
                QueryLocation::new_fake(),
                ScalarExpression::Source(source(&["ids"])),
                ScalarExpression::Variable(variable("cutoff", &[])),
                false,
            )),
        ] {
            pipeline.push_expression(DataExpression::Discard(
                DiscardDataExpression::new(QueryLocation::new_fake()).with_predicate(predicate),
            ));
        }
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[30, 20, 10]);

        assert_eq!(results.included_record_count, 1);
        assert_eq!(results.dropped_record_count, 2);
        let ids = only_records(&results)
            .column_by_name("ids")
            .expect("ID column remains")
            .as_primitive::<Int64Type>();
        assert_eq!(ids, &Int64Array::from(vec![10]));
    }

    /// Scenario: Set copies IDs to an attribute, discard matches one ID, and a later set reads the filtered attribute.
    /// Guarantees: Only matching rows are dropped; earlier writes survive filtering in order and are visible to later expressions.
    #[test]
    fn test_engine_filters_rows_between_source_writes() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set(
            ScalarExpression::Source(source(&["ids"])),
            MutableValueExpression::Source(source(&["before"])),
        ));
        pipeline.push_expression(DataExpression::Discard(
            DiscardDataExpression::new(QueryLocation::new_fake()).with_predicate(
                LogicalExpression::EqualTo(EqualToLogicalExpression::new(
                    QueryLocation::new_fake(),
                    ScalarExpression::Source(source(&["ids"])),
                    integer(20),
                    false,
                )),
            ),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Source(source(&["before"])),
            MutableValueExpression::Source(source(&["after"])),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[30, 20, 10, 20]);

        assert_eq!(results.included_record_count, 2);
        assert_eq!(results.dropped_record_count, 2);
        let records = only_records(&results);
        let ids = records
            .column_by_name("ids")
            .unwrap()
            .as_primitive::<Int64Type>();
        assert_eq!(ids.values().as_ref(), &[30, 10]);
        assert_attribute(records, "before", &[Some("30"), Some("10")]);
        assert_attribute(records, "after", &[Some("30"), Some("10")]);
    }

    /// Scenario: A row-wise discard predicate matches every record in the batch.
    /// Guarantees: The engine counts every record as dropped and omits the empty batch from results.
    #[test]
    fn test_engine_row_wise_discard_drops_all_records() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(DataExpression::Discard(
            DiscardDataExpression::new(QueryLocation::new_fake()).with_predicate(
                LogicalExpression::EqualTo(EqualToLogicalExpression::new(
                    QueryLocation::new_fake(),
                    ScalarExpression::Source(source(&["ids"])),
                    integer(20),
                    false,
                )),
            ),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[20, 20]);

        assert_eq!(results.included_record_count, 0);
        assert_eq!(results.dropped_record_count, 2);
        assert!(results.included_batches.is_empty());
    }

    /// Scenario: A nullable row-wise discard mask contains no true entries.
    /// Guarantees: Every row is counted as dropped, no empty batch is emitted, and later transforms do not execute.
    #[test]
    fn test_engine_nullable_discard_drops_all_and_stops_transforms() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(DataExpression::Discard(
            DiscardDataExpression::new(QueryLocation::new_fake()).with_predicate(
                LogicalExpression::Scalar(ScalarExpression::Source(source(&["flag"]))),
            ),
        ));
        pipeline.push_expression(set(
            integer(7),
            MutableValueExpression::Source(source(&["after"])),
        ));
        let engine = ColumnarEngine::new_with_options(
            pipeline.build().unwrap(),
            ColumnarEngineOptions::new()
                .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Verbose),
        );
        let flags = build_dictionary(vec![None, Some(0)], vec![ValueOrRef::Boolean(true)]);
        let results = run_records(
            &engine,
            TestRecords::new().with_values(HashMap::from([("flag".into(), flags)])),
        );

        assert_eq!(results.included_record_count, 0);
        assert_eq!(results.dropped_record_count, 2);
        assert!(results.included_batches.is_empty());
        assert!(
            results
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.get_message() == "Dropped 2 record(s)")
        );
        assert!(
            !results
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.get_message() == "Data set on Source")
        );
    }

    /// Scenario: One engine batch receives empty, fully retained, fully discarded, and partly retained inputs.
    /// Guarantees: Row-wise discard preserves order, omits empty outputs, and accumulates counts across inputs.
    #[test]
    fn test_engine_row_wise_discard_accumulates_counts_across_batches() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(DataExpression::Discard(
            DiscardDataExpression::new(QueryLocation::new_fake()).with_predicate(
                LogicalExpression::EqualTo(EqualToLogicalExpression::new(
                    QueryLocation::new_fake(),
                    ScalarExpression::Source(source(&["ids"])),
                    integer(20),
                    false,
                )),
            ),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let mut batch = engine.begin_batch();
        for ids in [vec![], vec![30, 10], vec![20, 20], vec![20, 40]] {
            push_test_records(
                &mut batch,
                TestRecords::new().with_ids(Int64Array::from(ids)),
            );
        }
        let results = batch.flush();

        assert_eq!(results.included_record_count, 3);
        assert_eq!(results.dropped_record_count, 3);
        let [first, second] = results.included_batches.as_slice() else {
            panic!("expected exactly two nonempty outputs");
        };
        for (batches, expected) in [(first, vec![30, 10]), (second, vec![40])] {
            let ids = batches[0]
                .as_ref()
                .expect("primary records")
                .column_by_name("ids")
                .expect("ID column remains")
                .as_primitive::<Int64Type>();
            assert_eq!(ids, &Int64Array::from(expected));
        }
    }

    /// Scenario: A row-wise discard evaluates to false, null, and true with attached data present.
    /// Guarantees: Only false rows survive, and later enrichment reads the matching attached values.
    #[test]
    fn test_engine_nullable_discard_keeps_attachments_aligned() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(DataExpression::Discard(
            DiscardDataExpression::new(QueryLocation::new_fake()).with_predicate(
                LogicalExpression::Scalar(ScalarExpression::Source(source(&["ids"]))),
            ),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Attached(AttachedScalarExpression::new(
                QueryLocation::new_fake(),
                StringScalarExpression::new(QueryLocation::new_fake(), "context"),
                accessor(&["label"]),
            )),
            MutableValueExpression::Source(source(&["label"])),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let labels = Dictionary::new_unique_values(
            DictionaryKeyType::UInt16,
            StringArray::from(vec!["first", "null", "true", "last"]).into(),
        );
        let results = run_records(
            &engine,
            TestRecords::new()
                .with_ids(Int64Array::from(vec![Some(0), None, Some(12), Some(0)]))
                .with_attached_records(HashMap::from([(
                    "context".into(),
                    TestRecords::new().with_values(HashMap::from([("label".into(), labels)])),
                )])),
        );

        assert_eq!(results.included_record_count, 2);
        assert_eq!(results.dropped_record_count, 2);
        assert_attribute(
            only_records(&results),
            "label",
            &[Some("first"), Some("last")],
        );
    }

    /// Scenario: A discard predicate is always false, always true, or absent.
    /// Guarantees: False keeps every record and permits later writes; true or absent drops all records and stops evaluation.
    #[test]
    fn test_engine_discard_scalar_and_unconditional() {
        for predicate in [Some(false), Some(true), None] {
            let mut pipeline = PipelineExpressionBuilder::new("");
            let mut discard = DiscardDataExpression::new(QueryLocation::new_fake());
            if let Some(value) = predicate {
                discard = discard.with_predicate(LogicalExpression::Scalar(
                    ScalarExpression::Static(StaticScalarExpression::Boolean(
                        BooleanScalarExpression::new(QueryLocation::new_fake(), value),
                    )),
                ));
            }
            pipeline.push_expression(DataExpression::Discard(discard));
            pipeline.push_expression(set(
                integer(7),
                MutableValueExpression::Source(source(&["after"])),
            ));
            let engine = ColumnarEngine::new_with_options(
                pipeline.build().unwrap(),
                ColumnarEngineOptions::new()
                    .with_diagnostic_level(ColumnarEngineDiagnosticLevel::Verbose),
            );
            let results = run(&engine, &[1, 2]);

            if predicate == Some(false) {
                assert_eq!(results.included_record_count, 2);
                assert_eq!(results.dropped_record_count, 0);
                assert_attribute(only_records(&results), "after", &[Some("7"), Some("7")]);
            } else {
                assert_eq!(results.included_record_count, 0);
                assert_eq!(results.dropped_record_count, 2);
                assert!(results.included_batches.is_empty());
                assert!(
                    !results
                        .diagnostics
                        .iter()
                        .any(|diagnostic| { diagnostic.get_message() == "Data set on Source" })
                );
            }
        }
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

    /// Scenario: Two pushes read an initialized global, shadow it with a per-row local, and read the local.
    /// Guarantees: Locals last only for their push, so the next push and the global map still see the initialized value.
    #[test]
    fn test_engine_locals_do_not_leak_across_pushes() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_global_variable("value", integer(1));
        pipeline.push_expression(set(
            ScalarExpression::Variable(variable("value", &[])),
            MutableValueExpression::Source(source(&["before"])),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Source(source(&["ids"])),
            MutableValueExpression::Variable(variable("value", &[])),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Variable(variable("value", &[])),
            MutableValueExpression::Source(source(&["after"])),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let mut batch = engine.begin_batch();
        push_test_records(
            &mut batch,
            TestRecords::new().with_ids(Int64Array::from(vec![20, 10])),
        );
        push_test_records(
            &mut batch,
            TestRecords::new().with_ids(Int64Array::from(vec![30])),
        );
        assert!(matches!(
            batch.global_variables.borrow().get("value"),
            Some(ResolvedSingleOrDictionaryValue::Single(
                ValueOrRef::Integer(1)
            )),
        ));
        let results = batch.flush();

        let [first, second] = results.included_batches.as_slice() else {
            panic!("expected two included batches");
        };
        let first = first[0].as_ref().expect("has records");
        let second = second[0].as_ref().expect("has records");
        assert_attribute(first, "before", &[Some("1"), Some("1")]);
        assert_attribute(first, "after", &[Some("20"), Some("10")]);
        assert_attribute(second, "before", &[Some("1")]);
        assert_attribute(second, "after", &[Some("30")]);
    }

    /// Scenario: A scalar local is set, a row-wise discard drops one row, and a later set reads the local.
    /// Guarantees: Locals are carried into the context rebuilt after filtering and remain visible to surviving rows.
    #[test]
    fn test_engine_scalar_local_survives_row_wise_discard() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set(
            integer(7),
            MutableValueExpression::Variable(variable("local", &[])),
        ));
        pipeline.push_expression(DataExpression::Discard(
            DiscardDataExpression::new(QueryLocation::new_fake()).with_predicate(
                LogicalExpression::EqualTo(EqualToLogicalExpression::new(
                    QueryLocation::new_fake(),
                    ScalarExpression::Source(source(&["ids"])),
                    integer(20),
                    false,
                )),
            ),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Variable(variable("local", &[])),
            MutableValueExpression::Source(source(&["tag"])),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[20, 10]);

        assert_eq!(results.dropped_record_count, 1);
        assert_attribute(only_records(&results), "tag", &[Some("7")]);
    }

    /// Scenario: Set saves name lengths in a local, then successive discards use the source and the local.
    /// Guarantees: Both discards keep the saved lengths aligned with surviving rows, even when earlier rows are dropped.
    #[test]
    fn test_engine_dictionary_local_tracks_successive_discards() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set(
            ScalarExpression::Length(LengthScalarExpression::new(
                QueryLocation::new_fake(),
                ScalarExpression::Source(source(&["name"])),
            )),
            MutableValueExpression::Variable(variable("name_length", &[])),
        ));
        for predicate in [
            LogicalExpression::EqualTo(EqualToLogicalExpression::new(
                QueryLocation::new_fake(),
                ScalarExpression::Source(source(&["ids"])),
                integer(0),
                false,
            )),
            LogicalExpression::GreaterThan(GreaterThanLogicalExpression::new(
                QueryLocation::new_fake(),
                integer(3),
                ScalarExpression::Variable(variable("name_length", &[])),
            )),
        ] {
            pipeline.push_expression(DataExpression::Discard(
                DiscardDataExpression::new(QueryLocation::new_fake()).with_predicate(predicate),
            ));
        }
        pipeline.push_expression(set(
            ScalarExpression::Variable(variable("name_length", &[])),
            MutableValueExpression::Source(source(&["saved_length"])),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let names = Dictionary::new_unique_values(
            DictionaryKeyType::UInt16,
            StringArray::from(vec!["Clara", "Bob", "Bo", "Al", "Diana"]).into(),
        );
        let results = run_records(
            &engine,
            TestRecords::new()
                .with_ids(Int64Array::from(vec![0, 1, 2, 0, 3]))
                .with_values(HashMap::from([("name".into(), names)])),
        );

        assert_eq!(results.included_record_count, 2);
        assert_eq!(results.dropped_record_count, 3);
        let records = only_records(&results);
        assert_attribute(records, "name", &[Some("Bob"), Some("Diana")]);
        assert_attribute(records, "saved_length", &[Some("3"), Some("5")]);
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
