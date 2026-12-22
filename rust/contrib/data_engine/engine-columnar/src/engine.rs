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
    execution_context::{ExecutionContext, VariableMap},
    logical_expressions::execute_logical_expression,
    resolved_value::*,
    scalars::execute_scalar_expression,
    selection::{CapturedSelectionPath, capture_selector_values},
    *,
};

mod discard;
mod set;

use discard::DiscardOutcome;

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

/// Engine-owned inputs shared by every scope created while processing one push.
struct ScopeTemplate<'b, 'a> {
    diagnostic_level: ColumnarEngineDiagnosticLevel,
    diagnostics: &'b RefCell<Vec<ColumnarEngineDiagnostic<'a>>>,
    pipeline: &'a PipelineExpression,
    global_variables: &'b RefCell<VariableMap<'a>>,
}

impl<'b, 'a> ScopeTemplate<'b, 'a> {
    fn create<TRecords: ColumnarRecords<'a>>(
        &self,
        local_variables: Option<RefCell<VariableMap<'a>>>,
        records: TRecords,
    ) -> ExecutionContext<'b, 'a, TRecords> {
        ExecutionContext::new_scope(
            self.diagnostic_level,
            self.diagnostics,
            self.pipeline,
            self.global_variables,
            local_variables,
            Some(records),
        )
    }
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
        mut batches: [Option<RecordBatch>; BATCH_SIZE]
    ) {
        self.process_records(factory, batches, self.engine.pipeline.get_expressions(), None, true)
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

    fn process_records<TRecordFactory: ColumnarRecordsFactory<BATCH_SIZE>>(
        &mut self,
        factory: &TRecordFactory,
        mut batches: [Option<RecordBatch>; BATCH_SIZE],
        expressions: &'a [DataExpression],
        mut key_filter: Option<BooleanArray>,
        store_batches: bool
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
        let receiver =
            ColumnarEngineDiagnosticReceiverImpl::new(diagnostic_level, &self.diagnostics);
        let scope = ScopeTemplate {
            diagnostic_level,
            diagnostics: &self.diagnostics,
            pipeline,
            global_variables: &self.global_variables,
        };

        let mut execution_context = scope.create(None, records);

        if let Some(key_filter) = key_filter.as_ref() {
            execution_context = execution_context.with_key_filter(key_filter);
        }

        for expression in expressions {
            match expression {
                DataExpression::Discard(d) => {
                    let pending =
                        match Self::evaluate_discard::<TRecordFactory>(execution_context, d) {
                            DiscardOutcome::KeepAll(context) => {
                                execution_context = context;
                                continue;
                            }
                            DiscardOutcome::DropAll => {
                                self.dropped_record_count += current_batch_record_count;
                                return;
                            }
                            DiscardOutcome::Filter(pending) => pending,
                        };

                    let (context, dropped_count) = Self::execute_discard_filter(
                        &scope,
                        factory,
                        d,
                        pending,
                        &mut batches,
                        &mut current_batch_record_count,
                    );
                    self.dropped_record_count += dropped_count;
                    if current_batch_record_count == 0 {
                        return;
                    }
                    execution_context = context;
                }
                DataExpression::Summary(_) => todo!(),
                DataExpression::Transform(t) => match t {
                    TransformExpression::Move(_) => todo!(),
                    TransformExpression::ReduceMap(_) => todo!(),
                    TransformExpression::Remove(_) => todo!(),
                    TransformExpression::RemoveMapKeys(_) => todo!(),
                    TransformExpression::RenameMapKeys(_) => todo!(),
                    TransformExpression::Scale(_) => todo!(),
                    TransformExpression::Set(s) => {
                        Self::execute_set(&mut execution_context, &receiver, expression, s);
                    }
                },
                DataExpression::Branch(b) => {
                    let mut key_filter = execution_context.get_key_filter().map(|v| v.clone());

                    let batches = if !b.branches_consume_records() {
                        // Note: If the branch doesn't consume we need to create a copy to process.
                        batches.clone()
                    } else {
                        batches
                    };

                    for branch in b.get_branches() {
                        let predicate_filter = if let Some(predicate) = branch.get_condition() {
                            let filter = execute_logical_expression(&execution_context, predicate);
                            if matches!(filter, ResolvedLogicalValue::Single(Some(false)) | ResolvedLogicalValue::Single(None)) {
                                execution_context.add_diagnostic_if_enabled(
                                    ColumnarEngineDiagnosticLevel::Info,
                                    predicate,
                                    || "No records matched branch condition".into(),
                                );
                                continue;
                            }
                            if let ResolvedLogicalValue::Array { data_type: _, values: filter } = filter {
                                if let Some(key_filter) = key_filter.as_ref() {
                                    // If we have a key_filter we want to
                                    // process the records in that filter which
                                    // matched the predicate.
                                    Some(arrow::compute::and(key_filter, &filter).unwrap())
                                } else {
                                    Some(filter)
                                }
                            } else {
                                None
                            }
                        } else { None };

                        self.process_records(
                            factory,
                            batches,
                            branch.get_expressions(),
                            key_filter.as_ref().map(|v| v.clone()),
                            false);

                        match predicate_filter {
                            None => {
                                // We processed all the records so we don't execute any other branches.
                                break;
                            }
                            Some(predicate_filter) => {
                                key_filter = match key_filter {
                                    None => {
                                        // We don't have a key_filter. What we
                                        // need to do here is build a key_filter
                                        // for the records NOT processed by this
                                        // branch.
                                        Some(arrow::compute::not(&predicate_filter).unwrap())
                                    }
                                    Some(key_filter) => {
                                        // We have a key filter. What we need to
                                        // do here is build a new key_filter
                                        // with the processed records removed.
                                        Some(
                                            arrow::compute::and(
                                                &key_filter,
                                                &arrow::compute::not(&predicate_filter).unwrap()).unwrap())
                                    }
                                }
                            }
                        }
                    }

                    // todo: Log a warning if there are any unprocessed
                    // records remaining which did not match a branch.

                    if !b.branches_consume_records() {
                        // todo: We need to store the batch copy we made for this branch.
                    } else {
                        // If we consumed everything don't process any further expressions.
                        break;
                    }
                }
                DataExpression::Output(_) => todo!(),
            }
        }

        if store_batches {
            let mut state = execution_context
                .into_parts()
                .0
                .expect("has records")
                .into();
            factory.apply(&receiver, pipeline, &mut state, &mut batches);
            self.included_record_count += current_batch_record_count;
            self.included_batches.push(batches);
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

    pub(super) fn integer(value: i64) -> ScalarExpression {
        ScalarExpression::Static(StaticScalarExpression::Integer(
            IntegerScalarExpression::new(QueryLocation::new_fake(), value),
        ))
    }

    pub(super) fn accessor(path: &[&str]) -> ValueAccessor {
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

    pub(super) fn source(path: &[&str]) -> SourceScalarExpression {
        SourceScalarExpression::new(QueryLocation::new_fake(), accessor(path))
    }

    pub(super) fn variable(name: &str, path: &[&str]) -> VariableScalarExpression {
        VariableScalarExpression::new(
            QueryLocation::new_fake(),
            StringScalarExpression::new(QueryLocation::new_fake(), name),
            accessor(path),
        )
    }

    pub(super) fn set(
        value: ScalarExpression,
        destination: MutableValueExpression,
    ) -> DataExpression {
        DataExpression::Transform(TransformExpression::Set(SetTransformExpression::new(
            QueryLocation::new_fake(),
            value,
            destination,
        )))
    }

    pub(super) fn run<'a>(engine: &'a ColumnarEngine, ids: &[i64]) -> ColumnarEngineResults<'a, 2> {
        run_records(
            engine,
            TestRecords::new().with_ids(Int64Array::from_iter_values(ids.iter().copied())),
        )
    }

    pub(super) fn run_records<'a>(
        engine: &'a ColumnarEngine,
        records: TestRecords<'a>,
    ) -> ColumnarEngineResults<'a, 2> {
        let mut batch = engine.begin_batch();
        push_test_records(&mut batch, records);
        batch.flush()
    }

    pub(super) fn push_test_records<'a>(
        batch: &mut ColumnarEngineBatch<'a, 2>,
        mut records: TestRecords<'a>,
    ) {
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

    pub(super) fn only_records<'a>(results: &'a ColumnarEngineResults<'_, 2>) -> &'a RecordBatch {
        let [batches] = results.included_batches.as_slice() else {
            panic!("expected exactly one included batch");
        };
        batches[0].as_ref().expect("has records")
    }

    pub(super) fn assert_attribute(records: &RecordBatch, name: &str, expected: &[Option<&str>]) {
        let column = records
            .column_by_name(name)
            .unwrap_or_else(|| panic!("missing column '{name}'"))
            .as_dictionary::<UInt16Type>()
            .downcast_dict::<StringArray>()
            .expect("string dictionary");
        assert_eq!(column.into_iter().collect::<Vec<_>>(), expected);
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
}
