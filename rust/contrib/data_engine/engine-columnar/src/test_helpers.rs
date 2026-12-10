// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

#![allow(unused)]

use std::{cell::RefCell, collections::HashMap, fmt::Display, sync::Arc};

use ahash::AHashMap;
use arrow::{array::*, compute::kernels::filter, datatypes::*};
use otel_arrow_contrib_data_engine_expressions::*;
use roaring::RoaringBitmap;

use crate::{
    execution_context::*, logical_expressions::execute_logical_expression, resolved_value::*,
    scalars::execute_scalar_expression, *,
};

#[derive(Default)]
pub(crate) struct ExecutionContextState<'pipeline> {
    diagnostic_level: Option<ColumnarEngineDiagnosticLevel>,
    pipeline: Option<&'pipeline PipelineExpression>,
    global_variables: AHashMap<Box<str>, ResolvedSingleOrDictionaryValue<'pipeline>>,
    records: Option<TestRecords<'pipeline>>,
}

impl<'pipeline> ExecutionContextState<'pipeline> {
    pub fn new() -> ExecutionContextState<'pipeline> {
        Default::default()
    }

    pub fn with_diagnostic_level(
        mut self,
        diagnostic_level: ColumnarEngineDiagnosticLevel,
    ) -> Self {
        self.diagnostic_level = Some(diagnostic_level);
        self
    }

    pub fn with_pipeline(mut self, pipeline: &'pipeline PipelineExpression) -> Self {
        self.pipeline = Some(pipeline);
        self
    }

    pub fn with_global_variables(
        mut self,
        global_variables: AHashMap<Box<str>, ResolvedSingleOrDictionaryValue<'pipeline>>,
    ) -> Self {
        self.global_variables = global_variables;
        self
    }

    pub fn with_records(mut self, records: TestRecords<'pipeline>) -> Self {
        self.records = Some(records);
        self
    }
}

pub(crate) fn run_scalar_expression_test<FValidate>(
    records: TestRecords,
    expression: &ScalarExpression,
    validate: FValidate,
) where
    for<'a, 'b> FValidate: FnOnce(ResolvedScalarValue<'a, 'b>, &[ColumnarEngineDiagnostic]),
{
    run_scalar_expression_test_with_state(
        ExecutionContextState::new().with_records(records),
        expression,
        validate,
    )
}

pub(crate) fn run_scalar_expression_test_with_state<FValidate>(
    state: ExecutionContextState<'_>,
    expression: &ScalarExpression,
    validate: FValidate,
) where
    for<'a, 'b> FValidate: FnOnce(ResolvedScalarValue<'a, 'b>, &[ColumnarEngineDiagnostic]),
{
    let d = RefCell::new(vec![]);

    let mut local_pipeline = None;

    let p = state.pipeline.unwrap_or_else(|| {
        local_pipeline = Some(Default::default());
        local_pipeline.as_ref().expect("has pipeline")
    });

    let global_variables = RefCell::new(state.global_variables);

    let ec = ExecutionContext::new(
        state
            .diagnostic_level
            .unwrap_or(ColumnarEngineDiagnosticLevel::Verbose),
        &d,
        p,
        &global_variables,
        state.records,
    );

    let result = execute_scalar_expression(&ec, expression);

    println!("{ec}");

    validate(result, d.borrow().as_slice());
}

pub(crate) fn run_logical_expression_test<FValidate>(
    records: TestRecords,
    expression: &LogicalExpression,
    validate: FValidate,
) where
    FValidate: FnOnce(ResolvedLogicalValue, &[ColumnarEngineDiagnostic]),
{
    run_logical_expression_test_with_state(
        ExecutionContextState::new().with_records(records),
        expression,
        validate,
    )
}

pub(crate) fn run_logical_expression_test_with_state<FValidate>(
    state: ExecutionContextState<'_>,
    expression: &LogicalExpression,
    validate: FValidate,
) where
    FValidate: FnOnce(ResolvedLogicalValue, &[ColumnarEngineDiagnostic]),
{
    let d = RefCell::new(vec![]);

    let mut local_pipeline = None;

    let p = state.pipeline.unwrap_or_else(|| {
        local_pipeline = Some(Default::default());
        local_pipeline.as_ref().expect("has pipeline")
    });

    let global_variables = RefCell::new(state.global_variables);

    let ec = ExecutionContext::new(
        state
            .diagnostic_level
            .unwrap_or(ColumnarEngineDiagnosticLevel::Verbose),
        &d,
        p,
        &global_variables,
        state.records,
    );

    let result = execute_logical_expression(&ec, expression);

    println!("{ec}");

    validate(result, d.borrow().as_slice());
}

pub(crate) fn run_bound_diagnostic_test<FRun, FValidate>(run: FRun, validate: FValidate)
where
    for<'a, 'b> FRun: FnOnce(
        &ColumnarEngineBoundDiagnosticReceiver<'a, 'b, ColumnarEngineDiagnosticReceiverImpl<'a, 'b>>,
    ),
    FValidate: FnOnce(&[ColumnarEngineDiagnostic]),
{
    run_bound_diagnostic_test_with_level(ColumnarEngineDiagnosticLevel::Verbose, run, validate)
}

pub(crate) fn run_bound_diagnostic_test_with_level<FRun, FValidate>(
    diagnostic_level: ColumnarEngineDiagnosticLevel,
    run: FRun,
    validate: FValidate,
) where
    for<'a, 'b> FRun: FnOnce(
        &ColumnarEngineBoundDiagnosticReceiver<'a, 'b, ColumnarEngineDiagnosticReceiverImpl<'a, 'b>>,
    ),
    FValidate: FnOnce(&[ColumnarEngineDiagnostic]),
{
    let d = RefCell::new(vec![]);

    let pipeline = Default::default();

    let expression = NullScalarExpression::new(QueryLocation::new_fake());

    let global_variables = RefCell::new(AHashMap::new());

    let ec = ExecutionContext::<EmptyRecords>::new(
        diagnostic_level,
        &d,
        &pipeline,
        &global_variables,
        None,
    );

    let receiver = ec.get_diagnostic_receiver().bind(&expression);

    run(&receiver);

    println!("{ec}");

    let diagnostics = d.take();
    for diagnostic in &diagnostics {
        assert!(std::ptr::addr_eq(
            diagnostic.get_expression(),
            &expression as &dyn Expression,
        ));
    }

    validate(diagnostics.as_slice())
}

pub(crate) fn build_dictionary(
    keys: Vec<Option<u16>>,
    values: Vec<ValueOrRef<'static>>,
) -> Dictionary<'static> {
    let mut key_builder = PrimitiveBuilder::<UInt16Type>::new();

    for key in keys {
        match key {
            None => key_builder.append_null(),
            Some(k) => key_builder.append_value(k),
        }
    }

    let keys = key_builder.finish();

    Dictionary::new(keys.into(), DictionaryValueArray::Vec(values.into())).expect("valid")
}

pub(crate) struct TestRecordsFactory {}

impl ColumnarRecordsFactory<2> for TestRecordsFactory {
    type Records<'pipeline, 'record> = TestRecords<'pipeline>;
    type State<'pipeline> = TestRecords<'pipeline>;

    fn create<'pipeline, 'record>(
        &self,
        _state: Option<Self::State<'pipeline>>,
        _batches: &'record [Option<RecordBatch>; 2],
    ) -> Self::Records<'pipeline, 'record> {
        todo!()
    }

    fn filter<'pipeline>(
        &self,
        _state: &mut Self::State<'pipeline>,
        batches: &mut [Option<RecordBatch>; 2],
        filter: &BooleanArray,
    ) {
        if let Some(records) = &batches[0] {
            batches[0] = Some(filter::filter_record_batch(records, filter).unwrap());

            if let Some(attached_records) = &batches[1] {
                batches[1] = Some(filter::filter_record_batch(attached_records, filter).unwrap());
            }

            return;
        }

        batches[1] = None;
    }

    fn apply<'pipeline, T: ColumnarEngineDiagnosticReceiver<'pipeline>>(
        &self,
        _diagnostic_receiver: &T,
        _expression: &'pipeline dyn Expression,
        _state: &mut Self::State<'pipeline>,
        _batches: &mut [Option<RecordBatch>; 2],
    ) {
        todo!()
    }
}

#[derive(Debug)]
pub(crate) struct TestRecords<'pipeline> {
    ids: Option<PrimitiveArray<Int64Type>>,
    values: Option<HashMap<Box<str>, Dictionary<'pipeline>>>,
    attached_records: Option<HashMap<Box<str>, TestRecords<'pipeline>>>,
}

impl<'pipeline> TestRecords<'pipeline> {
    pub fn new() -> TestRecords<'pipeline> {
        Self {
            ids: None,
            values: None,
            attached_records: None,
        }
    }

    pub fn with_ids(mut self, ids: PrimitiveArray<Int64Type>) -> Self {
        self.ids = Some(ids);
        self
    }

    pub fn with_values(mut self, values: HashMap<Box<str>, Dictionary<'pipeline>>) -> Self {
        self.values = Some(values);
        self
    }

    pub fn with_attached_records(
        mut self,
        attached_records: HashMap<Box<str>, TestRecords<'pipeline>>,
    ) -> Self {
        self.attached_records = Some(attached_records);
        self
    }
}

impl<'pipeline> ColumnarRecords<'pipeline> for TestRecords<'pipeline> {
    fn get_diagnostic_level(&self) -> Option<ColumnarEngineDiagnosticLevel> {
        None
    }

    fn get_key_data_type(&self) -> DictionaryKeyType {
        DictionaryKeyType::UInt16
    }

    fn len(&self) -> usize {
        if let Some(ids) = self.ids.as_ref() {
            ids.len()
        } else if let Some(values) = self.values.as_ref()
            && !values.is_empty()
        {
            values.iter().next().expect("has value").1.len()
        } else {
            0
        }
    }

    fn get_attached_records(&self, name: &str) -> Option<&dyn RecordTable<'pipeline>> {
        self.attached_records
            .as_ref()
            .and_then(|a| a.get(name).map(|v| v as &dyn RecordTable))
    }

    fn set_values<T: ColumnarEngineDiagnosticReceiver<'pipeline>>(
        &mut self,
        _diagnostic_receiver: &T,
        _expression: &'pipeline dyn Expression,
        _root: &ColumnarEngineSelectionPath<'pipeline>,
        _path: &[ColumnarEngineSelectionPath<'pipeline>],
        _key_filter: Option<&RoaringBitmap>,
        _values: Dictionary<'pipeline>,
    ) -> ColumnarRecordsWriteResult {
        todo!()
    }
}

impl<'pipeline> RecordTable<'pipeline> for TestRecords<'pipeline> {
    fn get_values(&self, key: &str) -> Option<RecordTableValue<'pipeline, '_>> {
        self.values
            .as_ref()
            .and_then(|v| v.get(key).map(|v| RecordTableValue::Dictionary(v.clone())))
    }
}

impl Display for TestRecords<'_> {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}
