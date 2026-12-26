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

    let ec = ExecutionContext::new_root(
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

    let ec = ExecutionContext::new_root(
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

    let ec = ExecutionContext::<EmptyRecords>::new_root(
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
        state: Option<Self::State<'pipeline>>,
        batches: &'record [Option<RecordBatch>; 2],
    ) -> Self::Records<'pipeline, 'record> {
        state.unwrap_or_else(|| TestRecords::from_batches(batches))
    }

    fn filter<'pipeline>(
        &self,
        state: &mut Self::State<'pipeline>,
        batches: &mut [Option<RecordBatch>; 2],
        filter: &BooleanArray,
    ) {
        state.filter_rows(filter);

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
        diagnostic_receiver: &T,
        expression: &'pipeline dyn Expression,
        state: &mut Self::State<'pipeline>,
        batches: &mut [Option<RecordBatch>; 2],
    ) {
        *batches = state.take_batches(&diagnostic_receiver.bind(expression));
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TestRecords<'pipeline> {
    row_count: usize,
    ids: Option<PrimitiveArray<Int64Type>>,
    values: Option<HashMap<Box<str>, Dictionary<'pipeline>>>,
    attached_records: Option<HashMap<Box<str>, TestRecords<'pipeline>>>,
}

impl<'pipeline> TestRecords<'pipeline> {
    pub fn new() -> TestRecords<'pipeline> {
        Self {
            row_count: 0,
            ids: None,
            values: None,
            attached_records: None,
        }
    }

    pub fn with_ids(mut self, ids: PrimitiveArray<Int64Type>) -> Self {
        self.row_count = ids.len();
        self.ids = Some(ids);
        self
    }

    pub fn with_values(mut self, values: HashMap<Box<str>, Dictionary<'pipeline>>) -> Self {
        if self.ids.is_none()
            && let Some(value) = values.values().next()
        {
            self.row_count = value.len();
        }
        self.values = Some(values);
        self
    }

    /// Retains rows with a non-null `true` entry in `keep_rows` without serializing typed values.
    pub fn filter_rows(&mut self, keep_rows: &BooleanArray) {
        let predicate = filter::FilterBuilder::new(keep_rows).build();
        self.filter_rows_with(keep_rows, &predicate);
    }

    fn filter_rows_with(&mut self, keep_rows: &BooleanArray, predicate: &filter::FilterPredicate) {
        if let Some(ids) = &self.ids {
            self.ids = Some(
                predicate
                    .filter(ids)
                    .expect("ids match the keep mask")
                    .as_primitive::<Int64Type>()
                    .clone(),
            );
        }
        if let Some(values) = &mut self.values {
            for value in values.values_mut() {
                value
                    .filter_rows(keep_rows, predicate)
                    .expect("values match the keep mask");
            }
        }
        if let Some(attached_records) = &mut self.attached_records {
            for records in attached_records.values_mut() {
                records.filter_rows_with(keep_rows, predicate);
            }
        }
        self.row_count = predicate.count();
    }

    pub fn with_attached_records(
        mut self,
        attached_records: HashMap<Box<str>, TestRecords<'pipeline>>,
    ) -> Self {
        self.attached_records = Some(attached_records);
        self
    }

    pub fn from_batches(batches: &[Option<RecordBatch>; 2]) -> Self {
        let mut state = TestRecords::new();

        if let Some(records) = &batches[0] {
            state.row_count = records.num_rows();
            let mut values: HashMap<Box<str>, Dictionary> = HashMap::new();

            for (id, field) in records.schema_ref().fields().iter().enumerate() {
                if field.name() == "ids" {
                    state = state.with_ids(records.column(id).as_primitive::<Int64Type>().clone())
                } else {
                    let d = records
                        .column(id)
                        .as_dictionary::<UInt16Type>()
                        .downcast_dict::<StringArray>()
                        .expect("string dict");

                    values.insert(field.name().as_str().into(), d.into());
                }
            }

            if !values.is_empty() {
                state = state.with_values(values);
            }
        }

        if let Some(attached_records) = &batches[1] {
            let mut values: HashMap<Box<str>, TestRecords> = HashMap::new();

            for (id, field) in attached_records.schema_ref().fields().iter().enumerate() {
                let name = field.name();

                let s = attached_records.column(id).as_struct();

                let mut field_values: HashMap<Box<str>, Dictionary> = HashMap::new();

                for (id, field) in s.fields().iter().enumerate() {
                    let v = s
                        .column(id)
                        .as_dictionary::<UInt16Type>()
                        .downcast_dict::<StringArray>()
                        .expect("has strings");

                    field_values.insert(field.name().as_str().into(), v.into());
                }

                if !field_values.is_empty() {
                    values.insert(
                        name.as_str().into(),
                        TestRecords::new().with_values(field_values),
                    );
                }
            }

            if !values.is_empty() {
                state = state.with_attached_records(values);
            }
        }

        state
    }

    pub fn take_batches<TDiagnostics: ColumnarEngineDiagnosticReceiver<'pipeline>>(
        &mut self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'pipeline, '_, TDiagnostics>,
    ) -> [Option<RecordBatch>; 2] {
        let mut schema = SchemaBuilder::new();
        let mut columns: Vec<ArrayRef> = vec![];

        if let Some(ids) = self.ids.take() {
            schema.push(Field::new("ids", DataType::Int64, ids.null_count() > 0));

            columns.push(Arc::new(ids));
        }

        if let Some(values) = self.values.take() {
            for (key, value) in values {
                let (keys, values) = value.into_parts();

                let (transformed_values, lookup) = values.into_string_array(diagnostic_receiver);

                let array = Arc::new(DictionaryArray::<UInt16Type>::new(
                    keys.into_key_array(diagnostic_receiver, lookup),
                    Arc::new(transformed_values),
                ));

                schema.push(Field::new(key, array.data_type().clone(), true));

                columns.push(array);
            }
        }

        let records = RecordBatch::try_new_with_options(
            schema.finish().into(),
            columns,
            &RecordBatchOptions::new().with_row_count(Some(self.row_count)),
        )
        .expect("valid batch");

        if let Some(attached_records) = self.attached_records.take() {
            let mut schema = SchemaBuilder::new();
            let mut columns: Vec<ArrayRef> = vec![];

            for (key, mut value) in attached_records {
                let mut struct_fields = vec![];
                let mut struct_columns = vec![];

                if let Some(values) = value.values.take() {
                    for (key, value) in values {
                        let (keys, values) = value.into_parts();

                        let (transformed_values, lookup) =
                            values.into_string_array(diagnostic_receiver);

                        let array: Arc<dyn Array> = Arc::new(DictionaryArray::<UInt16Type>::new(
                            keys.into_key_array(diagnostic_receiver, lookup),
                            Arc::new(transformed_values),
                        ));

                        struct_fields.push(Field::new(key, array.data_type().clone(), true));
                        struct_columns.push(array);
                    }
                }

                let struct_fields: Fields = struct_fields.into();

                let array = Arc::new(
                    StructArray::try_new(struct_fields.clone(), struct_columns, None).unwrap(),
                );

                schema.push(Field::new(key, DataType::Struct(struct_fields), true));
                columns.push(array);
            }

            [
                Some(records),
                Some(RecordBatch::try_new(schema.finish().into(), columns).expect("valid batch")),
            ]
        } else {
            [Some(records), None]
        }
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
        self.row_count
    }

    fn get_attached_records(&self, name: &str) -> Option<&dyn RecordTable<'pipeline>> {
        self.attached_records
            .as_ref()
            .and_then(|a| a.get(name).map(|v| v as &dyn RecordTable))
    }

    fn set_values<T: ColumnarEngineDiagnosticReceiver<'pipeline>>(
        &mut self,
        diagnostic_receiver: &T,
        _expression: &'pipeline dyn Expression,
        root: &ColumnarEngineSelectionPath<'pipeline>,
        path: &[ColumnarEngineSelectionPath<'pipeline>],
        key_filter: Option<&RoaringBitmap>,
        values: Dictionary<'pipeline>,
    ) -> ColumnarRecordsWriteResult {
        if key_filter.is_some_and(|v| v.is_empty()) {
            return ColumnarRecordsWriteResult::Success;
        }

        let path_length = path.len();

        match root {
            ColumnarEngineSelectionPath::Key {
                expression: key_expression,
                value: root_key,
            } => {
                match root_key.get_value() {
                    "ids" => {
                        if path_length > 0 {
                            diagnostic_receiver.add_diagnostic_if_enabled(
                                ColumnarEngineDiagnosticLevel::Warn,
                                *key_expression,
                                || "Cannot access into field 'ids'".into(),
                            );
                            return ColumnarRecordsWriteResult::NotFound;
                        }

                        let value = if let Some(key_filter) = key_filter {
                            let existing_values = match self.ids.as_ref() {
                                Some(v) => Dictionary::new_unique_values(
                                    DictionaryKeyType::UInt16,
                                    DictionaryValueArray::Array(DictionaryArrowValueArray::Int64(
                                        v.clone(),
                                    )),
                                ),
                                None => {
                                    let key_length = self.len();
                                    Dictionary::new_null(DictionaryKeyType::UInt16, key_length)
                                }
                            };

                            existing_values.with_values(
                                &diagnostic_receiver.bind(*key_expression),
                                Some(key_filter),
                                &values,
                            )
                        } else {
                            values
                        };

                        self.ids = value.into_primitive_array(
                            &diagnostic_receiver.bind(*key_expression),
                            |v| v.to_int::<i64>(),
                        );
                    }
                    key => {
                        let key_length = self.len();

                        let attribute_values = self.values.get_or_insert_with(HashMap::new);

                        let value = if path_length > 0 {
                            match attribute_values.remove(key) {
                                None => {
                                    diagnostic_receiver.add_diagnostic_if_enabled(
                                        ColumnarEngineDiagnosticLevel::Warn,
                                        *key_expression,
                                        || format!("Cannot access into empty '{key}'"),
                                    );
                                    return ColumnarRecordsWriteResult::NotFound;
                                }
                                Some(v) => v.with_values_and_path(
                                    diagnostic_receiver,
                                    key_filter,
                                    path,
                                    &values,
                                ),
                            }
                        } else if let Some(key_filter) = key_filter {
                            let existing_values = match attribute_values.remove(key) {
                                Some(v) => v,
                                None => Dictionary::new_null(DictionaryKeyType::UInt16, key_length),
                            };

                            existing_values.with_values(
                                &diagnostic_receiver.bind(*key_expression),
                                Some(key_filter),
                                &values,
                            )
                        } else {
                            values
                        };

                        if value.is_null() {
                            attribute_values.remove(key);
                        } else {
                            attribute_values.insert(key.into(), value);
                        }
                    }
                }

                ColumnarRecordsWriteResult::Success
            }
            ColumnarEngineSelectionPath::Dictionary {
                expression: _,
                value: _,
            } => {
                todo!()
            }
            ColumnarEngineSelectionPath::Index {
                expression,
                value: _,
            } => {
                diagnostic_receiver.add_diagnostic_if_enabled(
                    ColumnarEngineDiagnosticLevel::Warn,
                    *expression,
                    || "Test record cannot be accessed by array index".into(),
                );
                ColumnarRecordsWriteResult::NotFound
            }
        }
    }
}

impl<'pipeline> RecordTable<'pipeline> for TestRecords<'pipeline> {
    fn get_values(&self, key: &str) -> Option<RecordTableValue<'pipeline, '_>> {
        match key {
            "ids" => self.ids.as_ref().map(|ids| {
                RecordTableValue::Dictionary(Dictionary::new_unique_values(
                    DictionaryKeyType::UInt16,
                    DictionaryValueArray::Array(DictionaryArrowValueArray::Int64(ids.clone())),
                ))
            }),
            key => self
                .values
                .as_ref()
                .and_then(|v| v.get(key).map(|v| RecordTableValue::Dictionary(v.clone()))),
        }
    }
}

impl Display for TestRecords<'_> {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

/// Scenario: An attribute is overwritten with null and a filter clears one of two IDs.
/// Guarantees: The all-null attribute is removed, and the serialized ID column keeps the unselected row.
#[test]
fn test_records_omit_null_attributes_and_preserve_unselected_ids() {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(vec![]);
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let key = |name| ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref(name),
    };
    let mut records = TestRecords::new()
        .with_ids(Int64Array::from(vec![10, 20]))
        .with_values(HashMap::from([(
            "tag".into(),
            Dictionary::new_scalar(DictionaryKeyType::UInt16, 2, ValueOrRef::Integer(1)),
        )]));
    let nulls = Dictionary::new_null(DictionaryKeyType::UInt16, 2);

    assert_eq!(
        records.set_values(
            &receiver,
            &expression,
            &key("tag"),
            &[],
            None,
            nulls.clone()
        ),
        ColumnarRecordsWriteResult::Success,
    );
    assert!(records.get_values("tag").is_none());
    assert_eq!(
        records.set_values(
            &receiver,
            &expression,
            &key("ids"),
            &[],
            Some(&RoaringBitmap::from_iter([0])),
            nulls,
        ),
        ColumnarRecordsWriteResult::Success,
    );

    let [batch, _] = records.take_batches(&receiver.bind(&expression));
    let batch = batch.expect("unselected ID keeps batch present");
    let ids = batch.column_by_name("ids").expect("ID column remains");
    assert_eq!(
        ids.as_primitive::<Int64Type>(),
        &Int64Array::from(vec![None, Some(20)])
    );
    assert!(diagnostics.borrow().is_empty());
}

/// Scenario: The final ID column is overwritten with null values.
/// Guarantees: The record count remains two and serialization emits a zero-column batch with two rows.
#[test]
fn test_records_preserve_row_count_after_removing_last_field() {
    let expression = NullScalarExpression::new(QueryLocation::new_fake());
    let diagnostics = RefCell::new(vec![]);
    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
        ColumnarEngineDiagnosticLevel::Warn,
        &diagnostics,
    );
    let mut records = TestRecords::new().with_ids(Int64Array::from(vec![10, 20]));
    let nulls = Dictionary::new_null(DictionaryKeyType::UInt16, 2);
    let root = ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref("ids"),
    };

    assert_eq!(
        records.set_values(&receiver, &expression, &root, &[], None, nulls),
        ColumnarRecordsWriteResult::Success,
    );
    assert_eq!(records.len(), 2);

    let [batch, _] = records.take_batches(&receiver.bind(&expression));
    let batch = batch.expect("zero-column records retain a batch");
    assert_eq!(batch.num_rows(), 2);
    assert!(batch.schema().fields().is_empty());

    let batches = [Some(batch), None];
    let mut records = TestRecords::from_batches(&batches);
    assert_eq!(records.len(), 2);

    let tag = Dictionary::new_scalar(
        DictionaryKeyType::UInt16,
        records.len(),
        ValueOrRef::String(StringValueOrRef::new_ref("ok")),
    );
    let tag_root = ColumnarEngineSelectionPath::Key {
        expression: &expression,
        value: StringValueOrRef::new_ref("tag"),
    };
    assert_eq!(
        records.set_values(&receiver, &expression, &tag_root, &[], None, tag),
        ColumnarRecordsWriteResult::Success,
    );

    let [batch, _] = records.take_batches(&receiver.bind(&expression));
    assert_eq!(batch.expect("tag is written for every row").num_rows(), 2);
    assert!(diagnostics.borrow().is_empty());
}
