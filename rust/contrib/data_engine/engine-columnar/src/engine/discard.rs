// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Discard handling for [`ColumnarEngineBatch`].

use super::*;

pub(super) enum DiscardOutcome<'b, 'a, TRecords: ColumnarRecords<'a>, TState> {
    KeepAll(ExecutionContext<'b, 'a, TRecords>),
    DropAll,
    Filter(PendingDiscard<'a, TState>),
}

/// A decomposed context awaiting a row-wise discard. It holds no borrow of the batches.
pub(super) struct PendingDiscard<'a, TState> {
    state: TState,
    local_variables: Option<RefCell<VariableMap<'a>>>,
    keep_rows: BooleanArray,
}

impl<'a, TState> PendingDiscard<'a, TState> {
    /// Consumes the context so the caller can release its borrow of the batches.
    pub(super) fn new<TRecords: ColumnarRecords<'a> + Into<TState>>(
        execution_context: ExecutionContext<'_, 'a, TRecords>,
        keep_rows: BooleanArray,
    ) -> Self {
        let (records, local_variables) = execution_context.into_parts();
        Self {
            state: records.expect("has records").into(),
            local_variables,
            keep_rows,
        }
    }
}

impl<'a, const BATCH_SIZE: usize> ColumnarEngineBatch<'a, BATCH_SIZE> {
    /// Evaluates a discard predicate. Row-wise results consume the context so the
    /// caller can release its borrow of the batches before they are filtered.
    pub(super) fn evaluate_discard<'b, 'r, TRecordFactory: ColumnarRecordsFactory<BATCH_SIZE>>(
        execution_context: ExecutionContext<'b, 'a, TRecordFactory::Records<'a, 'r>>,
        discard: &'a DiscardDataExpression,
    ) -> DiscardOutcome<'b, 'a, TRecordFactory::Records<'a, 'r>, TRecordFactory::State<'a>> {
        if let Some(predicate) = discard.get_predicate() {
            // ColumnarEngine::new_with_options already inverted this predicate.
            // Only true results keep rows; false and null both drop them.
            match execute_logical_expression(&execution_context, predicate) {
                ResolvedLogicalValue::Single(Some(true)) => {
                    execution_context.add_diagnostic_if_enabled(
                        ColumnarEngineDiagnosticLevel::Verbose,
                        discard,
                        || "All records included".into(),
                    );
                    return DiscardOutcome::KeepAll(execution_context);
                }
                ResolvedLogicalValue::Array { values, .. } => {
                    // execute_logical_expression folds uniform arrays to
                    // Single, so this mask mixes kept and dropped rows.
                    debug_assert!(values.true_count() != values.len());
                    debug_assert!(values.false_count() != values.len());

                    return DiscardOutcome::Filter(PendingDiscard::new(execution_context, values));
                }
                ResolvedLogicalValue::Single(_) => {}
            }
        }
        execution_context.add_diagnostic_if_enabled(
            ColumnarEngineDiagnosticLevel::Info,
            discard,
            || "All records dropped".into(),
        );
        DiscardOutcome::DropAll
    }

    /// Filters the factory state and batches, then rebuilds the scope over the surviving
    /// rows with dictionary locals filtered to match. Pending writes stay in the factory
    /// state until `push_records` applies them once. Returns the new context and the number
    /// of dropped rows; `current_batch_record_count` is updated in place. `expression` is
    /// the discard or branch that produced the keep mask.
    pub(super) fn execute_discard_filter<
        'b,
        'r,
        TRecordFactory: ColumnarRecordsFactory<BATCH_SIZE>,
    >(
        scope: &ScopeTemplate<'b, 'a>,
        factory: &TRecordFactory,
        expression: &'a dyn Expression,
        pending: PendingDiscard<'a, TRecordFactory::State<'a>>,
        batches: &'r mut [Option<RecordBatch>; BATCH_SIZE],
        current_batch_record_count: &mut usize,
    ) -> (
        ExecutionContext<'b, 'a, TRecordFactory::Records<'a, 'r>>,
        &'r [Option<RecordBatch>; BATCH_SIZE],
        usize,
    ) {
        let PendingDiscard {
            mut state,
            local_variables,
            keep_rows,
        } = pending;

        factory.filter(&mut state, batches, &keep_rows);
        let batches: &'r [Option<RecordBatch>; BATCH_SIZE] = batches;

        let new_records = factory.create(Some(state), batches);
        let remaining_count = new_records.len();
        let dropped_count = *current_batch_record_count - remaining_count;
        *current_batch_record_count = remaining_count;

        let mut execution_context = scope.create(local_variables, new_records);
        if dropped_count != 0 {
            execution_context.filter_local_variables(expression, &keep_rows);
        }
        execution_context.add_diagnostic_if_enabled(
            ColumnarEngineDiagnosticLevel::Info,
            expression,
            || format!("Dropped {dropped_count} record(s)"),
        );

        (execution_context, batches, dropped_count)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashMap;

    use arrow::array::{AsArray, Int64Array, StringArray};
    use arrow::datatypes::*;

    use crate::engine::tests::*;
    use crate::test_helpers::*;

    use super::*;

    #[derive(Default)]
    struct TrackingFactory {
        created_state_row_count: Cell<Option<usize>>,
        filter_calls: Cell<usize>,
        apply_calls: Cell<usize>,
    }

    impl ColumnarRecordsFactory<2> for TrackingFactory {
        type Records<'pipeline, 'record> = TestRecords<'pipeline>;
        type State<'pipeline> = TestRecords<'pipeline>;

        fn create<'pipeline, 'record>(
            &self,
            state: Option<Self::State<'pipeline>>,
            batches: &'record [Option<RecordBatch>; 2],
        ) -> Self::Records<'pipeline, 'record> {
            self.created_state_row_count
                .set(state.as_ref().map(|records| records.len()));
            TestRecordsFactory {}.create(state, batches)
        }

        fn filter<'pipeline>(
            &self,
            state: &mut Self::State<'pipeline>,
            batches: &mut [Option<RecordBatch>; 2],
            filter: &BooleanArray,
        ) {
            self.filter_calls.set(self.filter_calls.get() + 1);
            TestRecordsFactory {}.filter(state, batches, filter);
        }

        fn apply<'pipeline, T: ColumnarEngineDiagnosticReceiver<'pipeline>>(
            &self,
            diagnostic_receiver: &T,
            expression: &'pipeline dyn Expression,
            state: &mut Self::State<'pipeline>,
            batches: &mut [Option<RecordBatch>; 2],
        ) {
            self.apply_calls.set(self.apply_calls.get() + 1);
            TestRecordsFactory {}.apply(diagnostic_receiver, expression, state, batches);
        }
    }

    fn push_with_tracking_factory<'a>(
        batch: &mut ColumnarEngineBatch<'a, 2>,
        factory: &TrackingFactory,
        mut records: TestRecords<'a>,
    ) {
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            batch.engine.diagnostic_level,
            &batch.diagnostics,
        );
        let diagnostic_receiver = receiver.bind(batch.engine.get_pipeline());
        batch.push_records(factory, records.take_batches(&diagnostic_receiver));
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

    /// Scenario: Set writes a map-valued `metadata` field, a row-wise discard drops one row,
    /// and a later set reads `metadata.id`.
    /// Guarantees: Pending typed writes survive the discard without string round-tripping, so
    /// the nested key resolves to each surviving row's ID.
    #[test]
    fn test_engine_discard_preserves_pending_map_writes() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set(
            ScalarExpression::Static(StaticScalarExpression::Map(MapScalarExpression::new(
                QueryLocation::new_fake(),
                HashMap::new(),
            ))),
            MutableValueExpression::Source(source(&["metadata"])),
        ));
        pipeline.push_expression(set(
            ScalarExpression::Source(source(&["ids"])),
            MutableValueExpression::Source(source(&["metadata", "id"])),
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
            ScalarExpression::Source(source(&["metadata", "id"])),
            MutableValueExpression::Source(source(&["after"])),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[30, 20, 10]);

        assert_eq!(results.included_record_count, 2);
        assert_eq!(results.dropped_record_count, 1);
        assert_attribute(only_records(&results), "after", &[Some("30"), Some("10")]);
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

    /// Scenario: A row-wise discard filters records while rebuilding the factory's records.
    /// Guarantees: The factory receives its filtered state when creating records for the surviving rows.
    #[test]
    fn test_engine_discard_reuses_filtered_factory_state() {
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
        let factory = TrackingFactory::default();
        let mut batch = engine.begin_batch();
        push_with_tracking_factory(
            &mut batch,
            &factory,
            TestRecords::new().with_ids(Int64Array::from(vec![20, 10])),
        );
        let results = batch.flush();

        assert_eq!(results.included_record_count, 1);
        assert_eq!(results.dropped_record_count, 1);
        assert_eq!(factory.created_state_row_count.get(), Some(1));
    }

    /// Scenario: A discard predicate produces an all-true keep mask between two pending source writes.
    /// Guarantees: The no-op discard avoids filtering and rebuilding records, while both writes reach output.
    #[test]
    fn test_engine_all_true_discard_mask_skips_filter_round_trip() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set(
            integer(7),
            MutableValueExpression::Source(source(&["before"])),
        ));
        pipeline.push_expression(DataExpression::Discard(
            DiscardDataExpression::new(QueryLocation::new_fake()).with_predicate(
                LogicalExpression::Scalar(ScalarExpression::Source(source(&["flag"]))),
            ),
        ));
        pipeline.push_expression(set(
            integer(8),
            MutableValueExpression::Source(source(&["after"])),
        ));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let factory = TrackingFactory::default();
        let mut batch = engine.begin_batch();
        push_with_tracking_factory(
            &mut batch,
            &factory,
            TestRecords::new().with_values(HashMap::from([(
                "flag".into(),
                build_dictionary(vec![Some(0), Some(0)], vec![ValueOrRef::Boolean(false)]),
            )])),
        );
        let results = batch.flush();

        assert_eq!(results.included_record_count, 2);
        assert_eq!(results.dropped_record_count, 0);
        assert_eq!(factory.created_state_row_count.get(), None);
        assert_eq!(factory.filter_calls.get(), 0);
        assert_eq!(factory.apply_calls.get(), 1);
        let records = only_records(&results);
        assert_attribute(records, "before", &[Some("7"), Some("7")]);
        assert_attribute(records, "after", &[Some("8"), Some("8")]);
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
}
