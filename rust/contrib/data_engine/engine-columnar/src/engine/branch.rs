// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Branch handling for [`ColumnarEngineBatch`], matching the OPL `if` and `fork` operators.
//!
//! Consuming branch expressions (`if`/`else`) run in the caller's execution context. Each
//! branch narrows the context key filter to the rows it claims, so source writes only touch
//! those rows, and runs in its own variable scope, so variable writes shadow outer
//! variables until the branch ends. Rows matching no branch pass through, and every
//! surviving row continues with the expressions after the branch expression. Rows
//! discarded inside a branch are collected and returned instead of being filtered
//! immediately, which keeps row indexes stable until the caller physically filters the
//! batch.
//!
//! Copying branch expressions (`fork`) give each branch its own copy of the selected rows.
//! A copy runs its branch, then the remaining expressions of every enclosing expression
//! list (the [`Continuation`]), and is emitted as a separate included batch. The selected
//! rows leave the original records, matching a fork stage whose output replaces its input.

use roaring::RoaringBitmap;

use super::*;

/// Returns the rows of `values` which are true and not null.
fn true_rows(values: &BooleanArray) -> RoaringBitmap {
    let bits = match values.nulls() {
        Some(nulls) => values.values() & nulls.inner(),
        None => values.values().clone(),
    };
    RoaringBitmap::from_sorted_iter(bits.set_indices().map(|row| row as u32))
        .expect("set indices are sorted")
}

/// Returns the rows of `selection` which satisfy `predicate`. False and null rows are
/// excluded.
fn select_rows<'a, TRecords: ColumnarRecords<'a>>(
    execution_context: &ExecutionContext<'_, 'a, TRecords>,
    predicate: &'a LogicalExpression,
    selection: &RoaringBitmap,
) -> RoaringBitmap {
    match execute_logical_expression(execution_context, predicate) {
        ResolvedLogicalValue::Single(Some(true)) => selection.clone(),
        ResolvedLogicalValue::Single(_) => RoaringBitmap::new(),
        ResolvedLogicalValue::Array { values, .. } => true_rows(&values) & selection,
    }
}

fn all_rows(row_count: usize) -> RoaringBitmap {
    let mut rows = RoaringBitmap::new();
    rows.insert_range(0..row_count as u32);
    rows
}

/// Builds a mask which keeps every row except `removed_rows`.
pub(super) fn keep_mask(row_count: usize, removed_rows: &RoaringBitmap) -> BooleanArray {
    let mut keep_rows = BooleanBufferBuilder::new(row_count);
    keep_rows.append_n(row_count, true);
    for row in removed_rows {
        keep_rows.set_bit(row as usize, false);
    }
    BooleanArray::new(keep_rows.finish(), None)
}

/// Expressions which still run once the current expression list finishes, innermost first.
/// Only copies created by a fork run them; the original records return to the caller,
/// which runs the rest of its own list.
#[derive(Clone, Copy)]
pub(super) struct Continuation<'c, 'a> {
    /// Ends the branch scope opened for the list which just finished.
    ends_branch_scope: bool,
    expressions: &'a [DataExpression],
    parent: Option<&'c Continuation<'c, 'a>>,
}

impl<'c, 'a> Continuation<'c, 'a> {
    /// The rest of a branch-free expression list, followed by `parent`.
    pub(super) fn new(
        expressions: &'a [DataExpression],
        parent: Option<&'c Continuation<'c, 'a>>,
    ) -> Self {
        Self {
            ends_branch_scope: false,
            expressions,
            parent,
        }
    }

    /// Leaves the branch scope of a finished branch, then continues with `parent`.
    fn end_branch(parent: Option<&'c Continuation<'c, 'a>>) -> Self {
        Self {
            ends_branch_scope: true,
            expressions: &[],
            parent,
        }
    }
}

/// Where branch copies are emitted and records are counted.
pub(super) struct BranchOutputs<'o, TRecordFactory, const BATCH_SIZE: usize> {
    pub(super) factory: &'o TRecordFactory,
    pub(super) included_batches: &'o mut Vec<[Option<RecordBatch>; BATCH_SIZE]>,
    pub(super) included_record_count: &'o mut usize,
    pub(super) dropped_record_count: &'o mut usize,
}

impl<'a, const BATCH_SIZE: usize> ColumnarEngineBatch<'a, BATCH_SIZE> {
    /// Executes a branch expression over the selected rows (or every row when the context
    /// has no key filter). `batches` are the batches the context records were created from
    /// and `continuation` holds the expressions which run after the branch expression.
    /// Returns the rows removed from the records: rows discarded inside consuming branches
    /// (already added to the dropped count) and rows forwarded to fork copies. The context
    /// key filter is restored to its previous selection minus the removed rows.
    pub(super) fn execute_branch<'r, TRecordFactory: ColumnarRecordsFactory<BATCH_SIZE>>(
        execution_context: &mut ExecutionContext<'_, 'a, TRecordFactory::Records<'a, 'r>>,
        receiver: &ColumnarEngineDiagnosticReceiverImpl<'_, 'a>,
        outputs: &mut BranchOutputs<'_, TRecordFactory, BATCH_SIZE>,
        batches: &[Option<RecordBatch>; BATCH_SIZE],
        branch_expression: &'a BranchDataExpression,
        continuation: Option<&Continuation<'_, 'a>>,
    ) -> RoaringBitmap {
        if branch_expression.branches_consume_records() {
            Self::route_branches(
                execution_context,
                receiver,
                outputs,
                batches,
                branch_expression,
                continuation,
            )
        } else {
            Self::fork(
                execution_context,
                receiver,
                outputs,
                batches,
                branch_expression,
                continuation,
            )
        }
    }

    /// Gives every branch its own copy of the selected rows and removes those rows from the
    /// records.
    fn fork<'r, TRecordFactory: ColumnarRecordsFactory<BATCH_SIZE>>(
        execution_context: &mut ExecutionContext<'_, 'a, TRecordFactory::Records<'a, 'r>>,
        receiver: &ColumnarEngineDiagnosticReceiverImpl<'_, 'a>,
        outputs: &mut BranchOutputs<'_, TRecordFactory, BATCH_SIZE>,
        batches: &[Option<RecordBatch>; BATCH_SIZE],
        branch_expression: &'a BranchDataExpression,
        continuation: Option<&Continuation<'_, 'a>>,
    ) -> RoaringBitmap {
        let row_count = execution_context.get_records().expect("has records").len();
        let selection = match execution_context.get_key_filter() {
            Some(selection) => selection.clone(),
            None => all_rows(row_count),
        };
        if selection.is_empty() {
            return selection;
        }

        let branches = branch_expression.get_branches();
        execution_context.add_diagnostic_if_enabled(
            ColumnarEngineDiagnosticLevel::Info,
            branch_expression,
            || {
                format!(
                    "Forked {} record(s) into {} branch(es)",
                    selection.len(),
                    branches.len()
                )
            },
        );

        let mut unselected = all_rows(row_count);
        unselected -= &selection;
        let keep_rows = keep_mask(row_count, &unselected);
        for branch in branches {
            Self::execute_copy(
                execution_context,
                receiver,
                outputs,
                batches,
                branch_expression,
                &keep_rows,
                selection.len() as usize,
                branch.get_expressions(),
                continuation,
            );
        }

        if let Some(key_filter) = execution_context.replace_key_filter(None) {
            execution_context.replace_key_filter(Some(key_filter - &selection));
        }
        selection
    }

    /// Runs one fork branch, then `continuation`, over a copy of the rows kept by
    /// `keep_rows`, and emits the surviving rows as a new included batch.
    #[allow(clippy::too_many_arguments)]
    fn execute_copy<'r, TRecordFactory: ColumnarRecordsFactory<BATCH_SIZE>>(
        execution_context: &ExecutionContext<'_, 'a, TRecordFactory::Records<'a, 'r>>,
        receiver: &ColumnarEngineDiagnosticReceiverImpl<'_, 'a>,
        outputs: &mut BranchOutputs<'_, TRecordFactory, BATCH_SIZE>,
        batches: &[Option<RecordBatch>; BATCH_SIZE],
        branch_expression: &'a BranchDataExpression,
        keep_rows: &BooleanArray,
        selected_count: usize,
        expressions: &'a [DataExpression],
        continuation: Option<&Continuation<'_, 'a>>,
    ) {
        let factory = outputs.factory;
        let records = execution_context
            .get_records()
            .expect("has records")
            .clone();
        let filter = selected_count != records.len();
        let mut state: TRecordFactory::State<'a> = records.into();
        let mut copy_batches = batches.clone();
        if filter {
            factory.filter(&mut state, &mut copy_batches, keep_rows);
        }

        let mut removed_rows = RoaringBitmap::new();
        let state = {
            let mut copy_context =
                execution_context.new_copy(factory.create(Some(state), &copy_batches));
            if filter {
                copy_context.filter_local_variables(branch_expression, keep_rows);
            }
            copy_context.replace_key_filter(Some(all_rows(selected_count)));
            copy_context.begin_branch_scope();

            let branch_end = Continuation::end_branch(continuation);
            Self::execute_expressions(
                &mut copy_context,
                receiver,
                outputs,
                &copy_batches,
                expressions,
                Some(&branch_end),
                &mut removed_rows,
            );
            Self::execute_continuation(
                &mut copy_context,
                receiver,
                outputs,
                &copy_batches,
                Some(&branch_end),
                &mut removed_rows,
            );

            if removed_rows.len() as usize == selected_count {
                return;
            }
            copy_context.into_parts().0.expect("has records").into()
        };

        let mut state = state;
        if !removed_rows.is_empty() {
            factory.filter(
                &mut state,
                &mut copy_batches,
                &keep_mask(selected_count, &removed_rows),
            );
        }
        factory.apply(receiver, branch_expression, &mut state, &mut copy_batches);
        outputs.included_batches.push(copy_batches);
        *outputs.included_record_count += selected_count - removed_rows.len() as usize;
    }

    /// Runs `continuation` over the context key filter, ending each branch scope it leaves.
    fn execute_continuation<'r, TRecordFactory: ColumnarRecordsFactory<BATCH_SIZE>>(
        execution_context: &mut ExecutionContext<'_, 'a, TRecordFactory::Records<'a, 'r>>,
        receiver: &ColumnarEngineDiagnosticReceiverImpl<'_, 'a>,
        outputs: &mut BranchOutputs<'_, TRecordFactory, BATCH_SIZE>,
        batches: &[Option<RecordBatch>; BATCH_SIZE],
        mut continuation: Option<&Continuation<'_, 'a>>,
        removed_rows: &mut RoaringBitmap,
    ) {
        while let Some(current) = continuation {
            if current.ends_branch_scope {
                execution_context.end_branch_scope();
            }
            let has_rows = execution_context
                .get_key_filter()
                .is_some_and(|rows| !rows.is_empty());
            if has_rows {
                Self::execute_expressions(
                    execution_context,
                    receiver,
                    outputs,
                    batches,
                    current.expressions,
                    current.parent,
                    removed_rows,
                );
            }
            continuation = current.parent;
        }
    }

    /// Routes the selected rows (or every row when the context has no key filter) to the
    /// first branch whose condition they satisfy. Rows matching no branch pass through
    /// unchanged.
    fn route_branches<'r, TRecordFactory: ColumnarRecordsFactory<BATCH_SIZE>>(
        execution_context: &mut ExecutionContext<'_, 'a, TRecordFactory::Records<'a, 'r>>,
        receiver: &ColumnarEngineDiagnosticReceiverImpl<'_, 'a>,
        outputs: &mut BranchOutputs<'_, TRecordFactory, BATCH_SIZE>,
        batches: &[Option<RecordBatch>; BATCH_SIZE],
        branch_expression: &'a BranchDataExpression,
        continuation: Option<&Continuation<'_, 'a>>,
    ) -> RoaringBitmap {
        let row_count = execution_context.get_records().expect("has records").len();
        let parent_selection = execution_context.replace_key_filter(None);
        let mut remaining = parent_selection
            .clone()
            .unwrap_or_else(|| all_rows(row_count));
        let mut removed_rows = RoaringBitmap::new();
        let branch_end = Continuation::end_branch(continuation);

        for branch in branch_expression.get_branches() {
            if remaining.is_empty() {
                break;
            }

            let matched = match branch.get_condition() {
                None => remaining.clone(),
                Some(condition) => {
                    let matched = select_rows(execution_context, condition, &remaining);
                    if matched.is_empty() {
                        execution_context.add_diagnostic_if_enabled(
                            ColumnarEngineDiagnosticLevel::Verbose,
                            condition,
                            || "No records matched branch condition".into(),
                        );
                        continue;
                    }
                    execution_context.add_diagnostic_if_enabled(
                        ColumnarEngineDiagnosticLevel::Verbose,
                        condition,
                        || format!("{} record(s) matched branch condition", matched.len()),
                    );
                    matched
                }
            };

            remaining -= &matched;
            execution_context.replace_key_filter(Some(matched));
            execution_context.begin_branch_scope();
            Self::execute_expressions(
                execution_context,
                receiver,
                outputs,
                batches,
                branch.get_expressions(),
                Some(&branch_end),
                &mut removed_rows,
            );
            execution_context.end_branch_scope();
        }

        if !remaining.is_empty() {
            execution_context.add_diagnostic_if_enabled(
                ColumnarEngineDiagnosticLevel::Info,
                branch_expression,
                || {
                    format!(
                        "{} record(s) did not match any branch and were passed through",
                        remaining.len()
                    )
                },
            );
        }

        execution_context.replace_key_filter(parent_selection.map(|s| s - &removed_rows));

        removed_rows
    }

    /// Runs `expressions` over the context key filter, which must be set. Discards and
    /// forks remove rows from the key filter and record them in `removed_rows`;
    /// `continuation` holds the expressions which run after this list.
    fn execute_expressions<'r, TRecordFactory: ColumnarRecordsFactory<BATCH_SIZE>>(
        execution_context: &mut ExecutionContext<'_, 'a, TRecordFactory::Records<'a, 'r>>,
        receiver: &ColumnarEngineDiagnosticReceiverImpl<'_, 'a>,
        outputs: &mut BranchOutputs<'_, TRecordFactory, BATCH_SIZE>,
        batches: &[Option<RecordBatch>; BATCH_SIZE],
        expressions: &'a [DataExpression],
        continuation: Option<&Continuation<'_, 'a>>,
        removed_rows: &mut RoaringBitmap,
    ) {
        for (index, expression) in expressions.iter().enumerate() {
            match expression {
                DataExpression::Discard(d) => {
                    let selection = execution_context
                        .get_key_filter()
                        .expect("branch has a key filter")
                        .clone();
                    // ColumnarEngine::new_with_options already inverted this predicate.
                    // Only true results keep rows; false and null both drop them.
                    let kept = match d.get_predicate() {
                        Some(predicate) => select_rows(execution_context, predicate, &selection),
                        None => RoaringBitmap::new(),
                    };
                    let dropped = &selection - &kept;
                    execution_context.add_diagnostic_if_enabled(
                        ColumnarEngineDiagnosticLevel::Info,
                        d,
                        || format!("Dropped {} record(s)", dropped.len()),
                    );
                    if dropped.is_empty() {
                        continue;
                    }

                    *outputs.dropped_record_count += dropped.len() as usize;
                    *removed_rows |= dropped;
                    let empty = kept.is_empty();
                    execution_context.replace_key_filter(Some(kept));
                    if empty {
                        return;
                    }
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
                        Self::execute_set(execution_context, receiver, expression, s);
                    }
                },
                DataExpression::Branch(b) => {
                    let rest = Continuation::new(&expressions[index + 1..], continuation);
                    *removed_rows |= Self::execute_branch(
                        execution_context,
                        receiver,
                        outputs,
                        batches,
                        b,
                        Some(&rest),
                    );
                    if execution_context
                        .get_key_filter()
                        .is_none_or(RoaringBitmap::is_empty)
                    {
                        return;
                    }
                }
                DataExpression::Output(_) => todo!(),
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use arrow::array::{AsArray, Int64Array};
    use arrow::datatypes::*;

    use crate::engine::tests::*;
    use crate::test_helpers::*;

    use super::*;

    fn string(value: &str) -> ScalarExpression {
        ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
            QueryLocation::new_fake(),
            value,
        )))
    }

    fn set_route(value: &str) -> DataExpression {
        set(
            string(value),
            MutableValueExpression::Source(source(&["route"])),
        )
    }

    fn set_column(value: &str, column: &str) -> DataExpression {
        set(
            string(value),
            MutableValueExpression::Source(source(&[column])),
        )
    }

    fn set_label(value: &str) -> DataExpression {
        set(
            string(value),
            MutableValueExpression::Variable(variable("label", &[])),
        )
    }

    fn copy_label(column: &str) -> DataExpression {
        set(
            ScalarExpression::Variable(variable("label", &[])),
            MutableValueExpression::Source(source(&[column])),
        )
    }

    fn ids_greater_than(value: i64) -> LogicalExpression {
        LogicalExpression::GreaterThan(GreaterThanLogicalExpression::new(
            QueryLocation::new_fake(),
            ScalarExpression::Source(source(&["ids"])),
            integer(value),
        ))
    }

    fn discard_ids_equal_to(value: i64) -> DataExpression {
        DataExpression::Discard(
            DiscardDataExpression::new(QueryLocation::new_fake()).with_predicate(
                LogicalExpression::EqualTo(EqualToLogicalExpression::new(
                    QueryLocation::new_fake(),
                    ScalarExpression::Source(source(&["ids"])),
                    integer(value),
                    false,
                )),
            ),
        )
    }

    fn branches(branches: Vec<(Option<LogicalExpression>, Vec<DataExpression>)>) -> DataExpression {
        let mut expression = BranchDataExpression::new(QueryLocation::new_fake(), true);
        for (condition, expressions) in branches {
            expression = expression.with_branch(DataExpressionBranch::new(
                QueryLocation::new_fake(),
                condition,
                expressions,
            ));
        }
        DataExpression::Branch(expression)
    }

    fn copy_branches(
        branches: Vec<(Option<LogicalExpression>, Vec<DataExpression>)>,
    ) -> DataExpression {
        let mut expression = BranchDataExpression::new(QueryLocation::new_fake(), false);
        for (condition, expressions) in branches {
            expression = expression.with_branch(DataExpressionBranch::new(
                QueryLocation::new_fake(),
                condition,
                expressions,
            ));
        }
        DataExpression::Branch(expression)
    }

    fn records_at<'a>(results: &'a ColumnarEngineResults<'_, 2>, index: usize) -> &'a RecordBatch {
        results.included_batches[index][0]
            .as_ref()
            .expect("has records")
    }

    fn ids_of(records: &RecordBatch) -> Vec<i64> {
        records
            .column_by_name("ids")
            .expect("ID column remains")
            .as_primitive::<Int64Type>()
            .values()
            .to_vec()
    }

    fn ids(results: &ColumnarEngineResults<'_, 2>) -> Vec<i64> {
        only_records(results)
            .column_by_name("ids")
            .expect("ID column remains")
            .as_primitive::<Int64Type>()
            .values()
            .to_vec()
    }

    /// Scenario: Two overlapping row-wise branch conditions are followed by a default branch.
    /// Guarantees: Each row runs only the first branch it matches and the default branch
    /// claims every remaining row.
    #[test]
    fn test_branch_routes_rows_to_first_matching_branch() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(branches(vec![
            (Some(ids_greater_than(25)), vec![set_route("high")]),
            (Some(ids_greater_than(15)), vec![set_route("mid")]),
            (None, vec![set_route("low")]),
        ]));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[10, 30, 20, 40]);

        assert_eq!(results.included_record_count, 4);
        assert_eq!(results.dropped_record_count, 0);
        assert_attribute(
            only_records(&results),
            "route",
            &[Some("low"), Some("high"), Some("mid"), Some("high")],
        );
    }

    /// Scenario: A branch condition compares an attribute which is null for one row.
    /// Guarantees: Rows whose condition is null are not claimed by that branch and fall
    /// through to the default branch.
    #[test]
    fn test_branch_null_condition_falls_through() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(branches(vec![
            (
                Some(LogicalExpression::EqualTo(EqualToLogicalExpression::new(
                    QueryLocation::new_fake(),
                    ScalarExpression::Source(source(&["level"])),
                    string("a"),
                    false,
                ))),
                vec![set_route("a")],
            ),
            (None, vec![set_route("other")]),
        ]));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let level = build_dictionary(
            vec![Some(0), None, Some(1)],
            ["a", "b"]
                .into_iter()
                .map(|value| ValueOrRef::String(StringValueOrRef::new_ref(value)))
                .collect(),
        );
        let results = run_records(
            &engine,
            TestRecords::new().with_values(HashMap::from([("level".into(), level)])),
        );

        assert_eq!(results.included_record_count, 3);
        assert_attribute(
            only_records(&results),
            "route",
            &[Some("a"), Some("other"), Some("other")],
        );
    }

    /// Scenario: A branch expression without a default branch leaves some rows unmatched.
    /// Guarantees: Unmatched rows pass through unmodified and an Info diagnostic reports them.
    #[test]
    fn test_branch_unmatched_rows_pass_through() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(branches(vec![(
            Some(ids_greater_than(15)),
            vec![set_route("matched")],
        )]));
        let engine = ColumnarEngine::new_with_options(
            pipeline.build().unwrap(),
            ColumnarEngineOptions::new().with_diagnostic_level(ColumnarEngineDiagnosticLevel::Info),
        );
        let results = run(&engine, &[10, 20, 5]);

        assert_eq!(results.included_record_count, 3);
        assert_eq!(results.dropped_record_count, 0);
        assert_eq!(ids(&results), vec![10, 20, 5]);
        assert_attribute(
            only_records(&results),
            "route",
            &[None, Some("matched"), None],
        );
        assert!(
            results.diagnostics.iter().any(|d| d.get_message()
                == "2 record(s) did not match any branch and were passed through")
        );
    }

    /// Scenario: A branch discards one of its rows and then writes to the rows it kept.
    /// Guarantees: The discard drops only rows the branch claimed, later writes skip dropped
    /// rows, and dropped counts and surviving attributes stay aligned with the IDs.
    #[test]
    fn test_branch_discard_drops_only_branch_rows() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(branches(vec![
            (
                Some(ids_greater_than(15)),
                vec![discard_ids_equal_to(30), set_route("kept")],
            ),
            (None, vec![discard_ids_equal_to(5), set_route("default")]),
        ]));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[10, 30, 20, 40, 30]);

        assert_eq!(results.included_record_count, 3);
        assert_eq!(results.dropped_record_count, 2);
        assert_eq!(ids(&results), vec![10, 20, 40]);
        assert_attribute(
            only_records(&results),
            "route",
            &[Some("default"), Some("kept"), Some("kept")],
        );
    }

    /// Scenario: Every row is discarded across two branches.
    /// Guarantees: All rows are counted as dropped and no batch is emitted.
    #[test]
    fn test_branch_discarding_every_row_drops_batch() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(branches(vec![
            (Some(ids_greater_than(15)), vec![discard_ids_equal_to(20)]),
            (
                None,
                vec![DataExpression::Discard(DiscardDataExpression::new(
                    QueryLocation::new_fake(),
                ))],
            ),
        ]));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[10, 20]);

        assert_eq!(results.included_record_count, 0);
        assert_eq!(results.dropped_record_count, 2);
        assert!(results.included_batches.is_empty());
    }

    /// Scenario: A branch whose condition matches no row is followed by a default branch and
    /// a top-level set.
    /// Guarantees: The unmatched branch writes nothing, and rows leaving a consuming branch
    /// expression continue with the expressions after it.
    #[test]
    fn test_branch_continues_with_later_expressions() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(branches(vec![
            (Some(ids_greater_than(100)), vec![set_route("never")]),
            (None, vec![set_route("default")]),
        ]));
        pipeline.push_expression(set_column("after", "stage"));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[10, 20]);

        assert_eq!(results.included_record_count, 2);
        assert_attribute(
            only_records(&results),
            "route",
            &[Some("default"), Some("default")],
        );
        assert_attribute(
            only_records(&results),
            "stage",
            &[Some("after"), Some("after")],
        );
    }
    /// Scenario: One branch overwrites an initialized global and defines a new variable,
    /// then a later branch reads both names.
    /// Guarantees: Branch variable writes are private to the branch, so later branches see
    /// the unchanged global and not the branch-defined variable, and the global map is
    /// never modified.
    #[test]
    fn test_branch_variables_are_scoped_to_branch() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_global_variable("label", string("global"));
        let copy = |name: &str, destination: &str| {
            set(
                ScalarExpression::Variable(variable(name, &[])),
                MutableValueExpression::Source(source(&[destination])),
            )
        };
        pipeline.push_expression(branches(vec![
            (
                Some(ids_greater_than(15)),
                vec![
                    set(
                        string("branch"),
                        MutableValueExpression::Variable(variable("label", &[])),
                    ),
                    set(
                        string("private"),
                        MutableValueExpression::Variable(variable("temp", &[])),
                    ),
                    copy("label", "route"),
                ],
            ),
            (
                None,
                vec![copy("label", "route"), copy("temp", "temp_seen")],
            ),
        ]));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let mut batch = engine.begin_batch();
        push_test_records(
            &mut batch,
            TestRecords::new().with_ids(Int64Array::from(vec![10, 20, 5, 30])),
        );
        assert!(matches!(
            batch.global_variables.borrow().get("label"),
            Some(ResolvedSingleOrDictionaryValue::Single(ValueOrRef::String(s)))
                if s.get_value() == "global"
        ));
        assert!(!batch.global_variables.borrow().contains_key("temp"));
        let results = batch.flush();

        let records = only_records(&results);
        assert_attribute(
            records,
            "route",
            &[
                Some("global"),
                Some("branch"),
                Some("global"),
                Some("branch"),
            ],
        );
        assert!(
            records
                .column_by_name("temp_seen")
                .is_none_or(|column| column.null_count() == column.len())
        );
    }

    /// Scenario: A push-local map is written before a branch, one branch updates a nested key
    /// of it, and a branch nested inside that branch reads the key.
    /// Guarantees: Path writes copy the outer value into the branch scope, nested branches
    /// read their parent's copy, and other branches still see the original value.
    #[test]
    fn test_branch_path_writes_shadow_outer_variable() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        let copy_tag = || {
            set(
                ScalarExpression::Variable(variable("meta", &["tag"])),
                MutableValueExpression::Source(source(&["route"])),
            )
        };
        pipeline.push_expression(set(
            ScalarExpression::Static(StaticScalarExpression::Map(MapScalarExpression::new(
                QueryLocation::new_fake(),
                HashMap::new(),
            ))),
            MutableValueExpression::Variable(variable("meta", &[])),
        ));
        pipeline.push_expression(set(
            string("outer"),
            MutableValueExpression::Variable(variable("meta", &["tag"])),
        ));
        pipeline.push_expression(branches(vec![
            (
                Some(ids_greater_than(15)),
                vec![
                    set(
                        string("branch"),
                        MutableValueExpression::Variable(variable("meta", &["tag"])),
                    ),
                    branches(vec![(None, vec![copy_tag()])]),
                ],
            ),
            (None, vec![copy_tag()]),
        ]));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[10, 20, 5, 30]);

        assert_attribute(
            only_records(&results),
            "route",
            &[Some("outer"), Some("branch"), Some("outer"), Some("branch")],
        );
    }
    /// Scenario: A branch contains a nested branch expression with its own discard and
    /// default, followed by a write in the outer branch.
    /// Guarantees: Nested branches only see their parent's rows, nested discard predicates
    /// drop the rows they match, surviving rows continue with the rest of the outer branch,
    /// and the outer default claims the rest.
    #[test]
    fn test_branch_nested_branches() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(branches(vec![
            (
                Some(ids_greater_than(15)),
                vec![
                    branches(vec![
                        (
                            Some(ids_greater_than(25)),
                            vec![discard_ids_equal_to(40), set_route("high")],
                        ),
                        (None, vec![set_route("mid")]),
                    ]),
                    set_column("outer", "stage"),
                ],
            ),
            (None, vec![set_route("low")]),
        ]));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[40, 10, 20, 30]);

        assert_eq!(results.included_record_count, 3);
        assert_eq!(results.dropped_record_count, 1);
        assert_eq!(ids(&results), vec![10, 20, 30]);
        assert_attribute(
            only_records(&results),
            "route",
            &[Some("low"), Some("mid"), Some("high")],
        );
        assert_attribute(
            only_records(&results),
            "stage",
            &[None, Some("outer"), Some("outer")],
        );
    }

    /// Scenario: A top-level fork with two branches writes a different value in each branch
    /// and is followed by a top-level set.
    /// Guarantees: Each branch receives its own copy of every record, each copy continues
    /// with the expressions after the fork, the original records are replaced by the copies,
    /// and forwarded records are not counted as dropped.
    #[test]
    fn test_fork_branches_each_receive_a_copy() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(copy_branches(vec![
            (None, vec![set_route("a")]),
            (None, vec![set_route("b")]),
        ]));
        pipeline.push_expression(set_column("after", "stage"));
        let engine = ColumnarEngine::new_with_options(
            pipeline.build().unwrap(),
            ColumnarEngineOptions::new().with_diagnostic_level(ColumnarEngineDiagnosticLevel::Info),
        );
        let results = run(&engine, &[10, 20]);

        assert_eq!(results.included_batches.len(), 2);
        assert_eq!(results.included_record_count, 4);
        assert_eq!(results.dropped_record_count, 0);
        for (index, route) in ["a", "b"].into_iter().enumerate() {
            let copy = records_at(&results, index);
            assert_eq!(ids_of(copy), vec![10, 20]);
            assert_attribute(copy, "route", &[Some(route), Some(route)]);
            assert_attribute(copy, "stage", &[Some("after"), Some("after")]);
        }
        assert!(
            results
                .diagnostics
                .iter()
                .any(|d| d.get_message() == "Forked 2 record(s) into 2 branch(es)")
        );
    }

    /// Scenario: A fork has an empty branch and a branch which discards one record, followed
    /// by a top-level set.
    /// Guarantees: The empty branch passes its copy through unchanged, discards only drop
    /// records from their own copy, and both copies continue after the fork.
    #[test]
    fn test_fork_empty_branch_passes_records_through() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(copy_branches(vec![
            (None, vec![]),
            (None, vec![discard_ids_equal_to(20), set_route("b")]),
        ]));
        pipeline.push_expression(set_column("after", "stage"));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[10, 20]);

        assert_eq!(results.included_batches.len(), 2);
        assert_eq!(results.included_record_count, 3);
        assert_eq!(results.dropped_record_count, 1);
        let first = records_at(&results, 0);
        assert_eq!(ids_of(first), vec![10, 20]);
        assert!(first.column_by_name("route").is_none());
        assert_attribute(first, "stage", &[Some("after"), Some("after")]);
        let second = records_at(&results, 1);
        assert_eq!(ids_of(second), vec![10]);
        assert_attribute(second, "route", &[Some("b")]);
        assert_attribute(second, "stage", &[Some("after")]);
    }

    /// Scenario: A fork branch contains a consuming branch expression with overlapping
    /// conditions, a discard, and no default branch.
    /// Guarantees: Rows inside the copy run only their first matching branch, discards drop
    /// rows from the copy, and unmatched rows stay in the copy unmodified.
    #[test]
    fn test_fork_routes_copy_rows() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(copy_branches(vec![(
            None,
            vec![branches(vec![
                (
                    Some(ids_greater_than(25)),
                    vec![discard_ids_equal_to(40), set_route("high")],
                ),
                (Some(ids_greater_than(15)), vec![set_route("mid")]),
            ])],
        )]));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[10, 30, 20, 40]);

        assert_eq!(results.included_record_count, 3);
        assert_eq!(results.dropped_record_count, 1);
        assert_eq!(ids(&results), vec![10, 30, 20]);
        assert_attribute(
            only_records(&results),
            "route",
            &[None, Some("high"), Some("mid")],
        );
    }

    /// Scenario: A consuming branch writes a branch variable and forks, then writes a source
    /// field, while the default branch handles the other rows; a top-level read of an outer
    /// variable follows.
    /// Guarantees: The copy holds only the consuming branch's rows and sees its branch
    /// variables, the copy continues with the rest of the consuming branch and then the
    /// top-level expressions after leaving the branch scope, the forked rows leave the
    /// original records, and the remaining original rows continue as well.
    #[test]
    fn test_fork_nested_in_consuming_branch() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set_label("outer"));
        pipeline.push_expression(branches(vec![
            (
                Some(ids_greater_than(15)),
                vec![
                    set_label("branch"),
                    copy_branches(vec![(None, vec![copy_label("tag")])]),
                    set_route("forked"),
                ],
            ),
            (None, vec![set_route("low")]),
        ]));
        pipeline.push_expression(copy_label("stage"));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[10, 20, 30]);

        assert_eq!(results.included_batches.len(), 2);
        assert_eq!(results.included_record_count, 3);
        assert_eq!(results.dropped_record_count, 0);
        let copy = records_at(&results, 0);
        assert_eq!(ids_of(copy), vec![20, 30]);
        assert_attribute(copy, "route", &[Some("forked"), Some("forked")]);
        assert_attribute(copy, "tag", &[Some("branch"), Some("branch")]);
        assert_attribute(copy, "stage", &[Some("outer"), Some("outer")]);
        let original = records_at(&results, 1);
        assert_eq!(ids_of(original), vec![10]);
        assert_attribute(original, "route", &[Some("low")]);
        assert_attribute(original, "stage", &[Some("outer")]);
        assert!(original.column_by_name("tag").is_none());
    }

    /// Scenario: A local variable is defined before a fork, the first fork branch overwrites
    /// it, and both branches and the expressions after the fork read it.
    /// Guarantees: Copies see variables defined before the fork, writes in one fork branch
    /// are invisible to other branches, and they end with the branch scope.
    #[test]
    fn test_fork_variables_are_private_to_each_branch() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(set_label("outer"));
        pipeline.push_expression(copy_branches(vec![
            (None, vec![set_label("first"), copy_label("route")]),
            (None, vec![copy_label("route")]),
        ]));
        pipeline.push_expression(copy_label("stage"));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[10]);

        assert_eq!(results.included_batches.len(), 2);
        assert_attribute(records_at(&results, 0), "route", &[Some("first")]);
        assert_attribute(records_at(&results, 0), "stage", &[Some("outer")]);
        assert_attribute(records_at(&results, 1), "route", &[Some("outer")]);
        assert_attribute(records_at(&results, 1), "stage", &[Some("outer")]);
    }
}
