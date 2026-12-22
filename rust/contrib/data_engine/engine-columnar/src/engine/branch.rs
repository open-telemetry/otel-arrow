// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Branch handling for [`ColumnarEngineBatch`].
//!
//! Branches run in the caller's execution context. Each branch narrows the context key
//! filter to the rows it claims, so source writes only touch those rows, and runs in its
//! own variable scope, so variable writes shadow outer variables until the branch ends.
//! Rows discarded inside a branch are collected and returned instead of being filtered
//! immediately, which keeps row indexes stable until the caller physically filters the
//! batch.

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

impl<'a, const BATCH_SIZE: usize> ColumnarEngineBatch<'a, BATCH_SIZE> {
    /// Routes the selected rows (or every row when the context has no key filter) to the
    /// first branch whose condition they satisfy. Rows matching no branch pass through
    /// unchanged. Returns the rows discarded inside the branches; the context key filter is
    /// restored to its previous selection minus those rows.
    pub(super) fn execute_branch<TRecords: ColumnarRecords<'a>>(
        execution_context: &mut ExecutionContext<'_, 'a, TRecords>,
        receiver: &ColumnarEngineDiagnosticReceiverImpl<'_, 'a>,
        branch_expression: &'a BranchDataExpression,
    ) -> RoaringBitmap {
        if !branch_expression.branches_consume_records() {
            todo!("branches which receive a copy of the records")
        }

        let row_count = execution_context.get_records().expect("has records").len();
        let parent_selection = execution_context.replace_key_filter(None);
        let mut remaining = parent_selection.clone().unwrap_or_else(|| {
            let mut all = RoaringBitmap::new();
            all.insert_range(0..row_count as u32);
            all
        });
        let mut dropped_rows = RoaringBitmap::new();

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
            Self::execute_branch_expressions(
                execution_context,
                receiver,
                branch.get_expressions(),
                &mut dropped_rows,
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

        execution_context.replace_key_filter(parent_selection.map(|s| s - &dropped_rows));

        dropped_rows
    }

    /// Runs the expressions of one branch over the context key filter. Discards remove rows
    /// from the key filter and record them in `dropped_rows`.
    fn execute_branch_expressions<TRecords: ColumnarRecords<'a>>(
        execution_context: &mut ExecutionContext<'_, 'a, TRecords>,
        receiver: &ColumnarEngineDiagnosticReceiverImpl<'_, 'a>,
        expressions: &'a [DataExpression],
        dropped_rows: &mut RoaringBitmap,
    ) {
        for expression in expressions {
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

                    *dropped_rows |= dropped;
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
                    *dropped_rows |= Self::execute_branch(execution_context, receiver, b);
                    // Consuming branches route every row they match, so later expressions
                    // in this branch never run.
                    return;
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
    /// Guarantees: The unmatched branch writes nothing, and top-level expressions after a
    /// consuming branch expression do not run.
    #[test]
    fn test_branch_stops_top_level_expressions() {
        let mut pipeline = PipelineExpressionBuilder::new("");
        pipeline.push_expression(branches(vec![
            (Some(ids_greater_than(100)), vec![set_route("never")]),
            (None, vec![set_route("default")]),
        ]));
        pipeline.push_expression(set_route("after"));
        let engine = ColumnarEngine::new(pipeline.build().unwrap());
        let results = run(&engine, &[10, 20]);

        assert_eq!(results.included_record_count, 2);
        assert_attribute(
            only_records(&results),
            "route",
            &[Some("default"), Some("default")],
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
    /// Scenario: A branch contains a nested branch expression with its own discard and default.
    /// Guarantees: Nested branches only see their parent's rows, nested discard predicates
    /// drop the rows they match, and the outer default claims the rest.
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
                    set_route("never"),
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
    }
}
