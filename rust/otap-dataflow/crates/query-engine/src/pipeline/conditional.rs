// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This module contains implementation of a pipeline stage that can optionally apply pipeline
//! stages to rows that match some predicate conditions.

use std::sync::Arc;

use arrow::array::{BooleanArray, BooleanBuilder, RecordBatch, UInt16Array};
use arrow::compute::filter_record_batch;
use arrow::datatypes::UInt16Type;
use async_trait::async_trait;
use datafusion::config::ConfigOptions;
use datafusion::execution::TaskContext;
use datafusion::prelude::SessionContext;
use otel_arrow_dfe_pdata::OtapArrowRecords;

use otel_arrow_dfe_pdata::otap::filter::{
    ChildBatchFilterIdHelper, IdBitmap, IdBitmapPool, otap_batch_selections,
};
use otel_arrow_dfe_pdata::otap::transform::concatenate::ConcatOptions;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::consts;

use crate::error::Result;
use crate::pipeline::concat::{
    concatenate_attrs_record_batches, concatenate_metrics, concatenate_selected,
};
use crate::pipeline::expr::eval::{EvalContext, align_attrs_to_record, align_value_to_record};
use crate::pipeline::expr::types::MetricDataPointType;
use crate::pipeline::expr::{ChildRecordKind, DataScope, RecordScope, ScopedExpr};
use crate::pipeline::filter::data_points::{
    filter_metric_data_points, remove_all_metric_data_points,
};
use crate::pipeline::filter::{RowSelection, align_selection_to_root};
use crate::pipeline::planner::RecordType;
use crate::pipeline::state::ExecutionState;
use crate::pipeline::{BoxedPipelineStage, ParentBehavior, PipelineStage};

/// This [`PipelineStage`] implementation will conditionally apply child pipeline stages on rows
/// which match some condition. This can be used to implement `if/else if/else` type control flow
/// for items in a telemetry batch.
///
/// When executed, this will evaluate the pipeline in each branch on a disjoint set of rows that are
/// selected by the branches' conditions. The output will be the results of each branch & default
/// branch concatenated together.
///
/// Note: the order of the rows in the incoming [`RecordBatch`](arrow::array::RecordBatch)s may not
/// be preserved.
pub struct ConditionalPipelineStage {
    /// The data in the batches will be checked against the conditions for each branch, and the
    /// stages in each branch will be executed for the rows that pass the condition and didn't
    /// pass the condition for previous branches.
    ///
    /// These branches are analogous to `if`/`else if` control flow statements
    branches: Vec<ConditionalPipelineStageBranch>,

    /// The "default branch", if not `None`, will be executed for rows that did not pass a
    /// condition in any of the branches. If this branch is `None`, the remaining rows will be
    /// appended to the result batch with no transformation.
    ///
    /// This is analogous to the `else` branch of an if/else control flow statement.
    default_branch: Option<Vec<BoxedPipelineStage>>,

    /// Pool of reusable bitmaps for attribute filter execution and child batch filtering.
    id_bitmap_pool: IdBitmapPool,
}

impl ConditionalPipelineStage {
    pub fn new(
        branches: Vec<ConditionalPipelineStageBranch>,
        default_branch: Option<Vec<BoxedPipelineStage>>,
    ) -> Self {
        Self {
            branches,
            default_branch,
            id_bitmap_pool: IdBitmapPool::new(),
        }
    }
}

/// A branch within a conditional pipeline stage
pub struct ConditionalPipelineStageBranch {
    /// This condition will be evaluated to determine for which rows to execute the pipeline
    /// stages. The semantics are such that rows will be selected that pass this condition and
    /// did not pass the condition for previous branches.
    condition: ScopedExpr,

    /// These pipeline stages will be executed for rows selected for this branch, producing a new
    /// OTAP Batch for the branch which will be concatenated with batches from the other branches
    /// to produce the final result.
    pipeline_stages: Vec<BoxedPipelineStage>,
}

impl ConditionalPipelineStageBranch {
    pub fn new(predicate: ScopedExpr, pipeline_stages: Vec<BoxedPipelineStage>) -> Self {
        Self {
            condition: predicate,
            pipeline_stages,
        }
    }
}

fn stages_require_parent_reindex(stages: &[BoxedPipelineStage]) -> bool {
    stages
        .iter()
        .any(|stage| stage.parent_behavior().requires_reindex())
}

fn remove_payload_from_branches(
    branch_results: &mut [OtapArrowRecords],
    payload_type: ArrowPayloadType,
) {
    for branch_result in branch_results {
        _ = branch_result.remove(payload_type);
    }
}

/// Returns the rows that are considered already selected before any branch is evaluated. If
/// there are no rows, there are none left for the branches to select.
fn initial_selection(num_rows: usize) -> RowSelection {
    if num_rows == 0 {
        RowSelection::All
    } else {
        RowSelection::None
    }
}

fn build_parent_selection(
    parent_ids: &UInt16Array,
    referenced_ids: &IdBitmap,
) -> Option<BooleanArray> {
    let mut selection: Option<BooleanBuilder> = None;

    for (index, parent_id) in parent_ids.iter().enumerate() {
        let selected = parent_id.is_some_and(|id| referenced_ids.contains(u32::from(id)));
        if let Some(builder) = selection.as_mut() {
            builder.append_value(selected);
        } else if !selected {
            let mut builder = BooleanBuilder::with_capacity(parent_ids.len());
            builder.append_n(index, true);
            builder.append_value(false);
            selection = Some(builder);
        }
    }

    selection.map(|mut builder| builder.finish())
}

fn restore_original_parent_payload(
    original: &OtapArrowRecords,
    result: &mut OtapArrowRecords,
    payload_type: ArrowPayloadType,
    pool: &mut IdBitmapPool,
) -> Result<()> {
    let Some(attrs_batch) = original.get(payload_type) else {
        return Ok(());
    };
    let Some(root_batch) = result.root_record_batch() else {
        return Ok(());
    };
    let Some(id_column) = UInt16Type::get_id_col_from_parent(root_batch, payload_type)? else {
        return Ok(());
    };

    let mut referenced_ids = pool.acquire();
    let selection_result: Result<Option<BooleanArray>> = (|| {
        referenced_ids.populate(id_column.iter().flatten().map(u32::from));
        let parent_ids = attrs_batch
            .column_by_name(consts::PARENT_ID)
            .ok_or_else(|| crate::error::Error::ExecutionError {
                cause: "attribute batch is missing parent_id".into(),
            })?;
        let parent_ids = parent_ids
            .as_any()
            .downcast_ref::<UInt16Array>()
            .ok_or_else(|| crate::error::Error::ExecutionError {
                cause: format!(
                    "unexpected type for parent_id column: expected u16, found {}",
                    parent_ids.data_type()
                ),
            })?;
        Ok(build_parent_selection(parent_ids, &referenced_ids))
    })();
    pool.release(referenced_ids);
    let selection = selection_result?;

    if let Some(selection) = selection {
        if selection.true_count() > 0 {
            result.set(payload_type, filter_record_batch(attrs_batch, &selection)?)?;
        }
    } else {
        result.set(payload_type, attrs_batch.clone())?;
    }

    Ok(())
}

/// Payload types in a Metrics OTAP batch that are parents of data-point sub-batches: the root
/// metric record batch, resource/scope attributes, and metric-level attributes.
///
/// Data-point-level conditional branching does not split or modify these parent payloads, so
/// they are removed from branch results before concatenation and preserved from the original.
const DATA_POINT_PARENT_PAYLOAD_TYPES: [ArrowPayloadType; 5] = [
    ArrowPayloadType::ResourceAttrs,
    ArrowPayloadType::ScopeAttrs,
    ArrowPayloadType::UnivariateMetrics,
    ArrowPayloadType::MultivariateMetrics,
    ArrowPayloadType::MetricAttrs,
];

/// Remove parent-level payload types from each branch result, leaving only data-point
/// sub-batches (data points, dp attrs, exemplars, exemplar attrs).
fn remove_data_point_parent_payloads(branch_results: &mut [OtapArrowRecords]) {
    for branch_result in branch_results.iter_mut() {
        for payload_type in DATA_POINT_PARENT_PAYLOAD_TYPES {
            _ = branch_result.remove(payload_type);
        }
    }
}

/// Remove all data-point sub-batches from `otap_batch`, leaving only the parent payloads.
fn remove_data_point_payloads(otap_batch: &mut OtapArrowRecords) {
    for dp_type in MetricDataPointType::all() {
        remove_all_metric_data_points(otap_batch, &dp_type);
    }
}

#[async_trait(?Send)]
impl PipelineStage for ConditionalPipelineStage {
    async fn execute(
        &mut self,
        otap_batch: OtapArrowRecords,
        session_ctx: &SessionContext,
        config_options: &ConfigOptions,
        task_context: Arc<TaskContext>,
        exec_state: &mut ExecutionState,
    ) -> Result<OtapArrowRecords> {
        // give the pipeline stages within each branch the opportunity to initialize any
        // necessary state:
        for branch in &mut self.branches {
            for stage in &mut branch.pipeline_stages {
                stage.init_state_for_conditional_branch(&otap_batch, exec_state)?;
            }
        }
        if let Some(branch) = self.default_branch.as_mut() {
            for stage in branch {
                stage.init_state_for_conditional_branch(&otap_batch, exec_state)?;
            }
        }

        let root_batch = match otap_batch.root_record_batch() {
            Some(root_batch) => root_batch,
            None => {
                // empty batch, nothing to do
                return Ok(otap_batch);
            }
        };

        // keep track of the rows that were selected by previous branches
        let mut already_selected = initial_selection(root_batch.num_rows());

        let mut branch_results = Vec::with_capacity(
            self.branches.len() + if self.default_branch.is_some() { 1 } else { 0 },
        );
        let mut reindex_branch_results = false;
        for branch in &mut self.branches {
            if matches!(already_selected, RowSelection::All) {
                // all rows have been selected by previous branches, so there is no need to continue
                // executing the next branches with empty batches
                break;
            }

            // determine which rows are selected by this branch
            //
            // TODO: here we're evaluating the filter against all rows in the incoming batch for
            // each branch. There's probably some optimization we can make here if this becomes
            // a bottleneck. for example:
            // if previous branches have been very selective, we might consider materializing a
            // batch specifically containing the rows that have not already been selected and
            // feeding that into next iterations. This is extra overhead, but the resulting batch
            // would have less rows which could make filter faster.
            let eval_ctx = EvalContext::new(session_ctx, exec_state);
            let predicate_result = branch.condition.execute_as_value(&otap_batch, &eval_ctx)?;

            let predicate_selection = match predicate_result {
                None => RowSelection::None,
                Some(scoped_value) => {
                    if !(matches!(
                        scoped_value.scope,
                        DataScope::Record(_) | DataScope::RootParent(_)
                    )) && scoped_value.scope != DataScope::StaticScalar
                    {
                        align_selection_to_root(Some(scoped_value), &otap_batch, &eval_ctx)?
                    } else {
                        RowSelection::from_values(scoped_value.values)?
                    }
                }
            };

            let branch_selection = predicate_selection.and_not(&already_selected)?;

            // update the list of rows that were already selected by branches
            already_selected = already_selected.or(&predicate_selection)?;

            if matches!(branch_selection, RowSelection::None) {
                // no rows selected - no sense executing the branch on zero rows
                continue;
            }

            // create a batch with only the rows that match the condition
            //
            // TODO: the function we're calling here will materialize all the child record batches
            // with parent_ids of rows associated with the selected parent rows. If this becomes a
            // bottleneck, there might be an optimization to here where we don't do this for every
            // branch for every batch. For example, if the branch doesn't read or write some child
            // batch, we could avoid materializing it and sync up the rows once all branches have
            // been evaluated.
            let mut branch_otap_batch =
                branch_selection.filter_otap_batch(&otap_batch, &mut self.id_bitmap_pool)?;

            for stage in &mut branch.pipeline_stages {
                branch_otap_batch = stage
                    .execute(
                        branch_otap_batch,
                        session_ctx,
                        config_options,
                        task_context.clone(),
                        exec_state,
                    )
                    .await?;
            }

            reindex_branch_results |= stages_require_parent_reindex(&branch.pipeline_stages);
            branch_results.push(branch_otap_batch);
        }

        // handle the default branch - e.g. the rows that did not match the condition from any of
        // the previous branches
        let mut branch_selections = None;
        match already_selected.not()? {
            RowSelection::None => {
                // all rows were selected by previous branches
            }
            RowSelection::All if self.default_branch.is_none() => {
                branch_results.push(otap_batch.clone());
            }
            RowSelection::Rows(default_selection_vec)
                if self.default_branch.is_none() && !reindex_branch_results =>
            {
                let mut default_input = otap_batch.clone();
                let _ = default_input.remove(ArrowPayloadType::ScopeAttrs);
                let _ = default_input.remove(ArrowPayloadType::ResourceAttrs);
                let default_masks = otap_batch_selections(
                    &default_selection_vec,
                    &default_input,
                    &mut self.id_bitmap_pool,
                )?;
                let mut masks = vec![None; branch_results.len()];
                masks.push(Some(default_masks));
                branch_selections = Some(masks);
                branch_results.push(default_input);
            }
            default_selection => {
                let mut default_branch_batch =
                    default_selection.filter_otap_batch(&otap_batch, &mut self.id_bitmap_pool)?;
                if let Some(default_branch) = self.default_branch.as_mut() {
                    for stage in default_branch.iter_mut() {
                        default_branch_batch = stage
                            .execute(
                                default_branch_batch,
                                session_ctx,
                                config_options,
                                task_context.clone(),
                                exec_state,
                            )
                            .await?;
                    }
                    reindex_branch_results |= stages_require_parent_reindex(default_branch);
                }
                branch_results.push(default_branch_batch);
            }
        }

        if !reindex_branch_results {
            for payload_type in [
                ArrowPayloadType::ScopeAttrs,
                ArrowPayloadType::ResourceAttrs,
            ] {
                remove_payload_from_branches(&mut branch_results, payload_type);
            }
        }

        // give the pipeline stages within each branch the opportunity to clear any
        // state that was initialized for this batch.
        for branch in &mut self.branches {
            for stage in &mut branch.pipeline_stages {
                stage.clear_state_for_conditional_branch(exec_state)?;
            }
        }
        if let Some(branch) = self.default_branch.as_mut() {
            for stage in branch {
                stage.clear_state_for_conditional_branch(exec_state)?;
            }
        }

        // reconstruct the result with the results of each branch
        let concat_options = if reindex_branch_results {
            ConcatOptions::reindex()
        } else {
            ConcatOptions::preserve_ids()
        };
        let mut result = concatenate_selected(
            &mut branch_results,
            otap_batch.root_payload_type(),
            concat_options,
            branch_selections,
        )?;

        if !reindex_branch_results {
            for payload_type in [
                ArrowPayloadType::ScopeAttrs,
                ArrowPayloadType::ResourceAttrs,
            ] {
                restore_original_parent_payload(
                    &otap_batch,
                    &mut result,
                    payload_type,
                    &mut self.id_bitmap_pool,
                )?;
            }
        }

        Ok(result)
    }

    async fn execute_on_attributes(
        &mut self,
        attrs_record_batch: RecordBatch,
        session_ctx: &SessionContext,
        config_options: &ConfigOptions,
        task_context: Arc<TaskContext>,
        exec_state: &mut ExecutionState,
    ) -> Result<RecordBatch> {
        if attrs_record_batch.num_rows() == 0 {
            // no branches would handle any rows, so nothing to do
            return Ok(attrs_record_batch);
        }

        // keep track of the rows that were selected by previous branches
        let mut already_selected = RowSelection::None;

        let mut branch_results = Vec::with_capacity(
            self.branches.len() + if self.default_branch.is_some() { 1 } else { 0 },
        );

        for branch in &mut self.branches {
            if matches!(already_selected, RowSelection::All) {
                // all rows have been selected by previous branches, so there is no need to continue
                // executing the next branches with empty batches
                break;
            }

            // evaluate the branch condition directly on the attributes record batch
            let predicate = branch.condition.evaluate_on_attrs_batch(
                &attrs_record_batch,
                &EvalContext::new(session_ctx, exec_state),
            )?;
            let predicate_selection = RowSelection::from_values(predicate)?;

            // select only the rows that match this branch AND were not already selected
            // by a previous branch
            let branch_selection = predicate_selection.and_not(&already_selected)?;

            // update the list of rows that were already selected by branches
            already_selected = already_selected.or(&predicate_selection)?;

            // create a record batch with only the rows that match the condition and execute
            // the branch's pipeline stages on it
            let mut branch_record_batch =
                branch_selection.filter_record_batch(&attrs_record_batch)?;
            for stage in &mut branch.pipeline_stages {
                branch_record_batch = stage
                    .execute_on_attributes(
                        branch_record_batch,
                        session_ctx,
                        config_options,
                        task_context.clone(),
                        exec_state,
                    )
                    .await?;
            }

            branch_results.push(branch_record_batch)
        }

        // handle the default branch - e.g. the rows that did not match the condition from any of
        // the previous branches
        let default_selection = already_selected.not()?;
        if !matches!(default_selection, RowSelection::None) {
            let mut default_branch_batch =
                default_selection.filter_record_batch(&attrs_record_batch)?;

            if let Some(default_branch) = self.default_branch.as_mut() {
                for stage in default_branch {
                    default_branch_batch = stage
                        .execute_on_attributes(
                            default_branch_batch,
                            session_ctx,
                            config_options,
                            task_context.clone(),
                            exec_state,
                        )
                        .await?;
                }
            }
            branch_results.push(default_branch_batch);
        }

        // reconstruct the result by concatenating the record batches from all branches
        let final_result = concatenate_attrs_record_batches(&mut branch_results)?;

        Ok(final_result)
    }

    async fn execute_on_metric_data_points(
        &mut self,
        mut otap_batch: OtapArrowRecords,
        session_ctx: &SessionContext,
        config_options: &ConfigOptions,
        task_context: Arc<TaskContext>,
        exec_state: &mut ExecutionState,
    ) -> Result<OtapArrowRecords> {
        // Track which data point rows been selected by previous branches, per data point type
        // None means the dp type is absent
        let mut already_selected: [Option<RowSelection>; 4] = [const { None }; 4];
        let mut any_present = false;
        for dp_type in MetricDataPointType::all() {
            if let Some(rb) = otap_batch.get(dp_type.payload_type()) {
                already_selected[dp_type as usize] = Some(initial_selection(rb.num_rows()));
                any_present = true;
            }
        }

        if !any_present {
            return Ok(otap_batch);
        }

        let mut branch_results =
            Vec::with_capacity(self.branches.len() + usize::from(self.default_branch.is_some()));

        for branch in &mut self.branches {
            // Check if all present data point types have already been selected by previous
            // branches. If so, we can skip processing current and subsequent branches
            let all_selected = already_selected
                .iter()
                .all(|sel| sel.as_ref().is_none_or(|s| matches!(s, RowSelection::All)));
            if all_selected {
                break;
            }

            // build the OTAP batch that will be the input to the branch pipeline by applying the
            // condition predicate to data points not selected by previous branches:
            let mut branch_otap_batch = otap_batch.clone();
            let mut any_selected = false;
            for dp_type in MetricDataPointType::all() {
                let Some(already_sel) = &mut already_selected[dp_type as usize] else {
                    // dp type not present in the batch
                    continue;
                };

                if matches!(already_sel, RowSelection::All) {
                    // all rows already claimed by previous branches
                    remove_all_metric_data_points(&mut branch_otap_batch, &dp_type);
                    continue;
                }

                let eval_ctx =
                    EvalContext::new_for_metrics_data_points(dp_type, session_ctx, exec_state);
                let predicate_result = branch.condition.execute_as_value(&otap_batch, &eval_ctx)?;

                match predicate_result {
                    None => {
                        // expression evaluated to None (e.g. missing field) -- treat as
                        // all-false: no rows selected for this dp type in this branch
                        remove_all_metric_data_points(&mut branch_otap_batch, &dp_type);
                    }
                    Some(mut scoped_value) => {
                        match scoped_value.scope {
                            DataScope::Attribute(attrs_id, _, _)
                            | DataScope::AttributesAll(attrs_id) => {
                                scoped_value = align_attrs_to_record(
                                    scoped_value,
                                    attrs_id,
                                    &otap_batch,
                                    &eval_ctx,
                                )?
                            }

                            DataScope::Record(RecordScope::Signal) | DataScope::RootParent(_) => {
                                if let Some(dp_rb) = otap_batch.get(dp_type.payload_type()) {
                                    scoped_value = align_value_to_record(
                                        scoped_value,
                                        RecordScope::Child(ChildRecordKind::DataPoint),
                                        dp_rb,
                                        &otap_batch,
                                    )?
                                }
                            }
                            DataScope::Record(RecordScope::Child(ChildRecordKind::DataPoint))
                            | DataScope::StaticScalar => {
                                // no alignment needed
                            }
                        };

                        let predicate_selection = RowSelection::from_values(scoped_value.values)?;
                        let branch_selection = predicate_selection.and_not(already_sel)?;

                        // update already-selected tracking for this dp type
                        *already_sel = already_sel.or(&predicate_selection)?;

                        match branch_selection {
                            RowSelection::None => {
                                remove_all_metric_data_points(&mut branch_otap_batch, &dp_type);
                            }
                            RowSelection::All => {
                                // every data point of this type is selected, so none are removed
                                any_selected = true;
                            }
                            RowSelection::Rows(branch_selection_vec) => {
                                let mut id_bitmap = self.id_bitmap_pool.acquire();
                                let result = filter_metric_data_points(
                                    &mut branch_otap_batch,
                                    &dp_type,
                                    &branch_selection_vec,
                                    &mut id_bitmap,
                                );
                                self.id_bitmap_pool.release(id_bitmap);
                                result?;
                                any_selected = true;
                            }
                        }
                    }
                }
            }

            if any_selected {
                for stage in &mut branch.pipeline_stages {
                    branch_otap_batch = stage
                        .execute_on_metric_data_points(
                            branch_otap_batch,
                            session_ctx,
                            config_options,
                            task_context.clone(),
                            exec_state,
                        )
                        .await?;
                }
                branch_results.push(branch_otap_batch);
            }
        }

        // handle the default (else) branch for any data points that were not selected by
        // some previous if/else if branch:
        let has_remaining = MetricDataPointType::all().any(|dp_type| {
            already_selected[dp_type as usize]
                .as_ref()
                .is_some_and(|sel| !matches!(sel, RowSelection::All))
        });

        if has_remaining {
            let mut default_otap_batch = otap_batch.clone();
            let mut default_has_data = false;

            for dp_type in MetricDataPointType::all() {
                let Some(already_sel) = &already_selected[dp_type as usize] else {
                    continue;
                };

                match already_sel.not()? {
                    RowSelection::None => {
                        // all rows were claimed by conditional branches
                        remove_all_metric_data_points(&mut default_otap_batch, &dp_type);
                    }
                    RowSelection::All => {
                        // no rows were claimed -- all rows go to default, no filtering needed
                        default_has_data = true;
                    }
                    RowSelection::Rows(remaining_selection) => {
                        let mut id_bitmap = self.id_bitmap_pool.acquire();
                        let result = filter_metric_data_points(
                            &mut default_otap_batch,
                            &dp_type,
                            &remaining_selection,
                            &mut id_bitmap,
                        );
                        self.id_bitmap_pool.release(id_bitmap);
                        result?;
                        default_has_data = true;
                    }
                }
            }

            if default_has_data {
                if let Some(default_branch) = self.default_branch.as_mut() {
                    for stage in default_branch.iter_mut() {
                        default_otap_batch = stage
                            .execute_on_metric_data_points(
                                default_otap_batch,
                                session_ctx,
                                config_options,
                                task_context.clone(),
                                exec_state,
                            )
                            .await?;
                    }
                }
                branch_results.push(default_otap_batch);
            }
        }

        if branch_results.is_empty() {
            return Ok(otap_batch);
        }

        // concatenate the data-point batches from all branches back into the original OTAP batch
        // while preserving all non-dp batches from original (e.g. preserving dp parents: metrics,
        // resource/scope attrs and metric attrs).
        remove_data_point_parent_payloads(&mut branch_results);
        let concatenated = concatenate_metrics(&mut branch_results, ConcatOptions::preserve_ids())?;
        remove_data_point_payloads(&mut otap_batch);
        otap_batch.replace_batches_from(concatenated)?;

        Ok(otap_batch)
    }

    fn supports_exec_on(&self, record_type: &RecordType) -> bool {
        matches!(
            record_type,
            RecordType::Attributes | RecordType::Signal(_) | RecordType::DataPoint(_)
        )
    }

    // Propagate parent splitting required by any nested conditional branch.
    fn parent_behavior(&self) -> ParentBehavior {
        let requires_reindex = self.branches.iter().any(|branch| {
            branch
                .pipeline_stages
                .iter()
                .any(|stage| stage.parent_behavior().requires_reindex())
        }) || self.default_branch.as_ref().is_some_and(|branch| {
            branch
                .iter()
                .any(|stage| stage.parent_behavior().requires_reindex())
        });

        if requires_reindex {
            ParentBehavior::RequiresReindex
        } else {
            ParentBehavior::Preserves
        }
    }
}

#[cfg(test)]
mod test {
    use crate::pipeline::{
        Pipeline, PipelineOptions,
        test::{
            exec_logs_pipeline, exec_metrics_pipeline, exec_traces_pipeline, otap_to_logs_data,
        },
    };
    use arrow::array::UInt16Array;
    use otel_arrow_contrib_data_engine_parser_abstractions::Parser;
    use otel_arrow_dfe_pdata::{
        otap::{Logs, filter::filter_otap_batch, raw_batch_store::POSITION_LOOKUP},
        proto::opentelemetry::{
            arrow::v1::ArrowPayloadType,
            metrics::v1::Metric,
            trace::v1::{Status, span::SpanKind},
        },
        schema::consts,
        testing::round_trip::{otap_to_otlp, to_logs_data},
    };
    use otel_arrow_dfe_pdata::{
        proto::{
            OtlpProtoMessage,
            opentelemetry::{
                common::v1::{AnyValue, InstrumentationScope, KeyValue},
                logs::v1::{LogRecord, LogsData, ResourceLogs, ScopeLogs},
                metrics::v1::{MetricsData, ResourceMetrics, ScopeMetrics},
                resource::v1::Resource,
                trace::v1::Span,
                trace::v1::{ResourceSpans, ScopeSpans},
            },
        },
        testing::round_trip::{otlp_to_otap, to_metrics_data, to_traces_data},
    };
    use otel_arrow_dfe_query_engine_languages::opl::parser::OplParser;

    use super::*;

    fn resource_with_id(id: &str) -> Resource {
        Resource::build()
            .attributes(vec![
                KeyValue::new("resource.id", AnyValue::new_string(id)),
                KeyValue::new("resource.keep", AnyValue::new_string("yes")),
            ])
            .finish()
    }

    fn shared_resource() -> Resource {
        resource_with_id("r1")
    }

    fn scope_with_pipeline_id(id: &str) -> InstrumentationScope {
        InstrumentationScope::build()
            .attributes(vec![
                KeyValue::new("pipeline.id", AnyValue::new_string(id)),
                KeyValue::new("scope.keep", AnyValue::new_string("yes")),
            ])
            .finish()
    }

    fn shared_scope() -> InstrumentationScope {
        scope_with_pipeline_id("p1")
    }

    fn assert_record_batch_reused(expected: &RecordBatch, actual: &RecordBatch) {
        assert_eq!(expected.schema_ref(), actual.schema_ref());
        assert_eq!(expected.num_rows(), actual.num_rows());
        assert!(
            expected
                .columns()
                .iter()
                .zip(actual.columns())
                .all(|(expected, actual)| Arc::ptr_eq(expected, actual))
        );
    }

    /// Scenario: Selections split log, trace, and metric batches with shared parents.
    /// Guarantees: Selected payload rows agree with materialized OTAP filtering.
    #[test]
    fn test_implicit_default_selections_match_filtering() {
        use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
            Exemplar, Gauge, NumberDataPoint,
        };
        use otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::span::Event;

        let logs = LogsData::new(vec![ResourceLogs::new(
            shared_resource(),
            vec![ScopeLogs::new(
                shared_scope(),
                vec![
                    LogRecord::build()
                        .severity_text("a")
                        .attributes(vec![KeyValue::new("key", AnyValue::new_string("one"))])
                        .finish(),
                    LogRecord::build()
                        .severity_text("b")
                        .attributes(vec![KeyValue::new("key", AnyValue::new_string("two"))])
                        .finish(),
                ],
            )],
        )]);
        let metrics = MetricsData::new(vec![ResourceMetrics::new(
            shared_resource(),
            vec![ScopeMetrics::new(
                shared_scope(),
                vec![
                    Metric::build()
                        .name("a")
                        .data_gauge(Gauge {
                            data_points: vec![
                                NumberDataPoint::build()
                                    .value_int(1)
                                    .attributes(vec![KeyValue::new("dp", AnyValue::new_int(1))])
                                    .exemplars(vec![
                                        Exemplar::build()
                                            .filtered_attributes(vec![KeyValue::new(
                                                "ex",
                                                AnyValue::new_int(1),
                                            )])
                                            .finish(),
                                    ])
                                    .finish(),
                            ],
                        })
                        .finish(),
                    Metric::build()
                        .name("b")
                        .data_gauge(Gauge {
                            data_points: vec![
                                NumberDataPoint::build()
                                    .value_int(2)
                                    .attributes(vec![KeyValue::new("dp", AnyValue::new_int(2))])
                                    .finish(),
                            ],
                        })
                        .finish(),
                ],
            )],
        )]);
        let traces = otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::TracesData::new(vec![
            ResourceSpans::new(
                shared_resource(),
                vec![ScopeSpans::new(
                    shared_scope(),
                    vec![
                        Span::build()
                            .name("a")
                            .span_id([1; 8])
                            .trace_id([1; 16])
                            .events(vec![
                                Event::build()
                                    .name("event")
                                    .attributes(vec![KeyValue::new("event", AnyValue::new_int(1))])
                                    .finish(),
                            ])
                            .finish(),
                        Span::build()
                            .name("b")
                            .span_id([2; 8])
                            .trace_id([2; 16])
                            .finish(),
                    ],
                )],
            ),
        ]);

        for message in [
            OtlpProtoMessage::Logs(logs),
            OtlpProtoMessage::Metrics(metrics),
            OtlpProtoMessage::Traces(traces),
        ] {
            let input = otlp_to_otap(&message);
            for values in [[true, false], [false, true], [true, true], [false, false]] {
                let selection = BooleanArray::from(values.to_vec());
                let mut pool = IdBitmapPool::new();
                let selections = otap_batch_selections(&selection, &input, &mut pool).unwrap();
                let expected = filter_otap_batch(&selection, &input, &mut pool).unwrap();
                assert_eq!(selections.len(), input.allowed_payload_types().len());
                for &payload_type in input.allowed_payload_types() {
                    let actual = input.get(payload_type).and_then(|batch| {
                        selections[POSITION_LOOKUP[payload_type as usize]]
                            .as_ref()
                            .map(|mask| filter_record_batch(batch, mask).unwrap())
                    });
                    assert_eq!(
                        actual.as_ref(),
                        expected.get(payload_type),
                        "{payload_type:?}"
                    );
                }
            }
        }
    }

    /// Scenario: An implicit default branch receives every log record.
    /// Guarantees: Records and shared parent attributes are preserved unchanged.
    #[tokio::test]
    async fn test_implicit_default_with_no_matching_rows() {
        let input = LogsData::new(vec![ResourceLogs::new(
            shared_resource(),
            vec![ScopeLogs::new(
                shared_scope(),
                vec![
                    LogRecord::build().severity_text("a").finish(),
                    LogRecord::build().severity_text("b").finish(),
                ],
            )],
        )]);
        let result = exec_logs_pipeline::<OplParser>(
            r#"logs | if (severity_text == "missing") { set severity_text = "changed" }"#,
            input.clone(),
        )
        .await;
        assert_eq!(result, input);
    }

    /// Scenario: Every parent attribute row remains referenced after branch merging.
    /// Guarantees: Parent restoration reuses the original batch without allocating a selection.
    #[test]
    fn test_parent_selection_skips_mask_when_all_rows_survive() {
        let parent_ids = UInt16Array::from(vec![Some(1), Some(2), Some(3)]);
        let mut referenced_ids = IdBitmap::new();
        referenced_ids.populate([1, 2, 3].into_iter());

        assert!(build_parent_selection(&parent_ids, &referenced_ids).is_none());
    }

    /// Scenario: Referenced parent rows follow an excluded row and a null parent ID.
    /// Guarantees: Lazy selection backfills prior rows and continues excluding null IDs.
    #[test]
    fn test_parent_selection_allocates_after_first_excluded_row() {
        let parent_ids = UInt16Array::from(vec![Some(1), Some(2), None, Some(3), Some(4)]);
        let mut referenced_ids = IdBitmap::new();
        referenced_ids.populate([1, 3, 4].into_iter());

        let selection =
            build_parent_selection(&parent_ids, &referenced_ids).expect("selection is required");

        assert_eq!(
            selection.iter().collect::<Vec<_>>(),
            vec![Some(true), Some(false), Some(false), Some(true), Some(true)]
        );
    }

    /// Scenario: A record-only conditional branch leaves scope and resource attributes unchanged.
    /// Guarantees: The result reuses the original parent attribute arrays instead of branch copies.
    #[tokio::test]
    async fn test_conditional_reuses_unchanged_parent_attribute_payloads() {
        let input = LogsData::new(vec![ResourceLogs::new(
            shared_resource(),
            vec![ScopeLogs::new(
                shared_scope(),
                vec![
                    LogRecord::build().severity_text("a").finish(),
                    LogRecord::build().severity_text("b").finish(),
                ],
            )],
        )]);
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(input));
        let original_scope_attrs = input.get(ArrowPayloadType::ScopeAttrs).unwrap().clone();
        let original_resource_attrs = input.get(ArrowPayloadType::ResourceAttrs).unwrap().clone();
        let pipeline_expr = OplParser::parse(
            r#"logs | if (severity_text == "a") { set attributes["selected"] = true }"#,
        )
        .unwrap()
        .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let result = pipeline.execute(input).await.unwrap();

        assert_record_batch_reused(
            &original_scope_attrs,
            result.get(ArrowPayloadType::ScopeAttrs).unwrap(),
        );
        assert_record_batch_reused(
            &original_resource_attrs,
            result.get(ArrowPayloadType::ResourceAttrs).unwrap(),
        );
    }

    /// Scenario: A preserving child stage removes every record for one resource and scope.
    /// Guarantees: Reusing parent payloads retains only parents referenced by the final records.
    #[tokio::test]
    async fn test_conditional_filters_unreferenced_reused_parent_payloads() {
        let input = LogsData::new(vec![
            ResourceLogs::new(
                resource_with_id("drop"),
                vec![ScopeLogs::new(
                    scope_with_pipeline_id("drop"),
                    vec![LogRecord::build().severity_text("drop").finish()],
                )],
            ),
            ResourceLogs::new(
                resource_with_id("keep"),
                vec![ScopeLogs::new(
                    scope_with_pipeline_id("keep"),
                    vec![LogRecord::build().severity_text("keep").finish()],
                )],
            ),
        ]);

        let result = exec_logs_pipeline::<OplParser>(
            r#"logs | if (severity_text == "drop") { where severity_text == "keep" }"#,
            input,
        )
        .await;

        assert_eq!(result.resource_logs.len(), 1);
        assert_eq!(
            result.resource_logs[0].resource.as_ref().unwrap(),
            &resource_with_id("keep")
        );
        assert_eq!(
            result.resource_logs[0].scope_logs[0]
                .scope
                .as_ref()
                .unwrap(),
            &scope_with_pipeline_id("keep")
        );
    }

    /// Scenario: Log records sharing scope and resource attributes take different branches.
    /// Guarantees: Shared non-record attributes are emitted once after branch concatenation.
    #[tokio::test]
    async fn test_conditional_deduplicates_shared_log_attributes() {
        let input = LogsData::new(vec![ResourceLogs::new(
            shared_resource(),
            vec![ScopeLogs::new(
                shared_scope(),
                vec![
                    LogRecord::build().severity_text("a").finish(),
                    LogRecord::build().severity_text("b").finish(),
                ],
            )],
        )]);

        let result = exec_logs_pipeline::<OplParser>(
            r#"logs | if (severity_text == "a") { extend attributes["x"] = 1 }"#,
            input,
        )
        .await;

        assert_eq!(
            result.resource_logs[0].resource.as_ref().unwrap(),
            &shared_resource()
        );
        assert_eq!(
            result.resource_logs[0].scope_logs[0]
                .scope
                .as_ref()
                .unwrap(),
            &shared_scope()
        );
    }

    /// Scenario: Conditional branches reference partially overlapping resource and scope parents.
    /// Guarantees: Shared parents are emitted once and later-branch-only parents keep all metadata.
    #[tokio::test]
    async fn test_conditional_deduplicates_partially_overlapping_log_attributes() {
        let input = LogsData::new(vec![
            ResourceLogs::new(
                resource_with_id("r1"),
                vec![
                    ScopeLogs::new(
                        scope_with_pipeline_id("s1"),
                        vec![
                            LogRecord::build().severity_text("selected").finish(),
                            LogRecord::build().severity_text("default").finish(),
                        ],
                    ),
                    ScopeLogs::new(
                        scope_with_pipeline_id("s2"),
                        vec![LogRecord::build().severity_text("default").finish()],
                    ),
                ],
            ),
            ResourceLogs::new(
                resource_with_id("r2"),
                vec![ScopeLogs::new(
                    scope_with_pipeline_id("s3"),
                    vec![LogRecord::build().severity_text("default").finish()],
                )],
            ),
        ]);

        let result = exec_logs_pipeline::<OplParser>(
            r#"logs | if (severity_text == "selected") {
                set attributes["selected"] = true
            }"#,
            input,
        )
        .await;

        let expected = LogsData::new(vec![
            ResourceLogs::new(
                resource_with_id("r1"),
                vec![
                    ScopeLogs::new(
                        scope_with_pipeline_id("s1"),
                        vec![
                            LogRecord::build()
                                .severity_text("selected")
                                .attributes(vec![KeyValue::new(
                                    "selected",
                                    AnyValue::new_bool(true),
                                )])
                                .finish(),
                            LogRecord::build().severity_text("default").finish(),
                        ],
                    ),
                    ScopeLogs::new(
                        scope_with_pipeline_id("s2"),
                        vec![LogRecord::build().severity_text("default").finish()],
                    ),
                ],
            ),
            ResourceLogs::new(
                resource_with_id("r2"),
                vec![ScopeLogs::new(
                    scope_with_pipeline_id("s3"),
                    vec![LogRecord::build().severity_text("default").finish()],
                )],
            ),
        ]);

        pretty_assertions::assert_eq!(result, expected);
    }

    /// Scenario: Metrics sharing scope and resource attributes take different branches.
    /// Guarantees: Shared non-record attributes are emitted once after branch concatenation.
    #[tokio::test]
    async fn test_conditional_deduplicates_shared_metric_attributes() {
        let input = MetricsData::new(vec![ResourceMetrics::new(
            shared_resource(),
            vec![ScopeMetrics::new(
                shared_scope(),
                vec![
                    Metric::build().name("a").finish(),
                    Metric::build().name("b").finish(),
                ],
            )],
        )]);

        let result = exec_metrics_pipeline::<OplParser>(
            r#"metrics | if (name == "a") { set description = "selected" }"#,
            input,
        )
        .await;

        assert_eq!(
            result.resource_metrics[0].resource.as_ref().unwrap(),
            &shared_resource()
        );
        assert_eq!(
            result.resource_metrics[0].scope_metrics[0]
                .scope
                .as_ref()
                .unwrap(),
            &shared_scope()
        );
    }

    /// Scenario: Spans sharing scope and resource attributes take different branches.
    /// Guarantees: Shared non-record attributes are emitted once after branch concatenation.
    #[tokio::test]
    async fn test_conditional_deduplicates_shared_trace_attributes() {
        let input = otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::TracesData::new(vec![
            ResourceSpans::new(
                shared_resource(),
                vec![ScopeSpans::new(
                    shared_scope(),
                    vec![
                        Span::build()
                            .name("a")
                            .span_id([1; 8])
                            .trace_id([1; 16])
                            .status(Status::default())
                            .finish(),
                        Span::build()
                            .name("b")
                            .span_id([2; 8])
                            .trace_id([2; 16])
                            .status(Status::default())
                            .finish(),
                    ],
                )],
            ),
        ]);

        let result = exec_traces_pipeline::<OplParser>(
            r#"traces | if (name == "a") { set kind = 1 }"#,
            input,
        )
        .await;

        assert_eq!(
            result.resource_spans[0].resource.as_ref().unwrap(),
            &shared_resource()
        );
        assert_eq!(
            result.resource_spans[0].scope_spans[0]
                .scope
                .as_ref()
                .unwrap(),
            &shared_scope()
        );
    }

    /// Scenario: A selected branch mutates attributes shared with records in the default branch.
    /// Guarantees: The selected and default records use distinct parent identities and values.
    #[tokio::test]
    async fn test_conditional_preserves_shared_attribute_mutations() {
        let input = LogsData::new(vec![ResourceLogs::new(
            shared_resource(),
            vec![ScopeLogs::new(
                shared_scope(),
                vec![
                    LogRecord::build().severity_text("a").finish(),
                    LogRecord::build().severity_text("b").finish(),
                ],
            )],
        )]);

        let result = exec_logs_pipeline::<OplParser>(
            r#"
            logs | if (severity_text == "a") {
                set instrumentation_scope.attributes["pipeline.id"] = "modified" |
                set resource.attributes["resource.id"] = "modified"
            }"#,
            input,
        )
        .await;

        assert_eq!(result.resource_logs.len(), 2);
        assert_eq!(
            result.resource_logs[0].resource.as_ref().unwrap(),
            &resource_with_id("modified")
        );
        assert_eq!(
            result.resource_logs[0].scope_logs[0]
                .scope
                .as_ref()
                .unwrap(),
            &scope_with_pipeline_id("modified")
        );
        assert_eq!(
            result.resource_logs[0].scope_logs[0].log_records[0].severity_text,
            "a"
        );
        assert_eq!(
            result.resource_logs[1].resource.as_ref().unwrap(),
            &shared_resource()
        );
        assert_eq!(
            result.resource_logs[1].scope_logs[0]
                .scope
                .as_ref()
                .unwrap(),
            &shared_scope()
        );
        assert_eq!(
            result.resource_logs[1].scope_logs[0].log_records[0].severity_text,
            "b"
        );
    }

    /// Scenario: Only the default branch mutates attributes shared with a selected branch.
    /// Guarantees: The default and selected records use distinct parent identities and values.
    #[tokio::test]
    async fn test_conditional_preserves_default_branch_attribute_mutations() {
        let input = LogsData::new(vec![ResourceLogs::new(
            shared_resource(),
            vec![ScopeLogs::new(
                shared_scope(),
                vec![
                    LogRecord::build().severity_text("a").finish(),
                    LogRecord::build().severity_text("b").finish(),
                ],
            )],
        )]);

        let result = exec_logs_pipeline::<OplParser>(
            r#"
            logs | if (severity_text == "a") {
                set severity_number = 1
            } else {
                set instrumentation_scope.attributes["pipeline.id"] = "p2" |
                set resource.attributes["resource.id"] = "r2"
            }"#,
            input,
        )
        .await;

        assert_eq!(result.resource_logs.len(), 2);
        assert_eq!(
            result.resource_logs[0].resource.as_ref().unwrap(),
            &shared_resource()
        );
        assert_eq!(
            result.resource_logs[0].scope_logs[0]
                .scope
                .as_ref()
                .unwrap(),
            &shared_scope()
        );
        assert_eq!(
            result.resource_logs[0].scope_logs[0].log_records[0].severity_text,
            "a"
        );
        assert_eq!(
            result.resource_logs[1].resource.as_ref().unwrap(),
            &resource_with_id("r2")
        );
        assert_eq!(
            result.resource_logs[1].scope_logs[0]
                .scope
                .as_ref()
                .unwrap(),
            &scope_with_pipeline_id("p2")
        );
        assert_eq!(
            result.resource_logs[1].scope_logs[0].log_records[0].severity_text,
            "b"
        );
    }

    /// Scenario: A branch assigns a resource attribute its existing value.
    /// Guarantees: Conservative parent reindexing safely splits unchanged visible metadata.
    #[tokio::test]
    async fn test_conditional_allows_parent_reindex_false_positive() {
        let input = LogsData::new(vec![ResourceLogs::new(
            shared_resource(),
            vec![ScopeLogs::new(
                shared_scope(),
                vec![
                    LogRecord::build().severity_text("a").finish(),
                    LogRecord::build().severity_text("b").finish(),
                ],
            )],
        )]);

        let result = exec_logs_pipeline::<OplParser>(
            r#"
            logs | if (severity_text == "a") {
                set resource.attributes["resource.id"] = "r1"
            }"#,
            input,
        )
        .await;

        assert_eq!(result.resource_logs.len(), 2);
        for resource_logs in &result.resource_logs {
            assert_eq!(resource_logs.resource.as_ref().unwrap(), &shared_resource());
            assert_eq!(
                resource_logs.scope_logs[0].scope.as_ref().unwrap(),
                &shared_scope()
            );
        }
        assert_eq!(
            result.resource_logs[0].scope_logs[0].log_records[0].severity_text,
            "a"
        );
        assert_eq!(
            result.resource_logs[1].scope_logs[0].log_records[0].severity_text,
            "b"
        );
    }

    /// Scenario: A selected branch changes the instrumentation scope name stored in the root batch.
    /// Guarantees: The selected and default records retain distinct scope metadata.
    #[tokio::test]
    async fn test_conditional_reindexes_scope_struct_field_assignment() {
        let input = LogsData::new(vec![ResourceLogs::new(
            shared_resource(),
            vec![ScopeLogs::new(
                shared_scope(),
                vec![
                    LogRecord::build().severity_text("a").finish(),
                    LogRecord::build().severity_text("b").finish(),
                ],
            )],
        )]);

        let result = exec_logs_pipeline::<OplParser>(
            r#"
            logs | if (severity_text == "a") {
                set instrumentation_scope.name = "changed"
            }"#,
            input,
        )
        .await;

        assert_eq!(result.resource_logs.len(), 2);
        assert_eq!(
            result.resource_logs[0].scope_logs[0]
                .scope
                .as_ref()
                .unwrap()
                .name,
            "changed"
        );
        assert_eq!(
            result.resource_logs[1].scope_logs[0]
                .scope
                .as_ref()
                .unwrap()
                .name,
            ""
        );
    }

    /// Scenario: A selected branch changes the resource schema URL stored in a struct field.
    /// Guarantees: The selected and default records retain distinct resource metadata.
    #[tokio::test]
    async fn test_conditional_reindexes_resource_struct_field_assignment() {
        let input = LogsData::new(vec![ResourceLogs::new(
            shared_resource(),
            vec![ScopeLogs::new(
                shared_scope(),
                vec![
                    LogRecord::build().severity_text("a").finish(),
                    LogRecord::build().severity_text("b").finish(),
                ],
            )],
        )]);

        let result = exec_logs_pipeline::<OplParser>(
            r#"
            logs | if (severity_text == "a") {
                set resource.schema_url = "changed"
            }"#,
            input,
        )
        .await;

        assert_eq!(result.resource_logs.len(), 2);
        assert_eq!(result.resource_logs[0].schema_url, "changed");
        assert_eq!(result.resource_logs[1].schema_url, "");
    }

    /// Scenario: A bulk root assignment places scope schema_url after a record-only destination.
    /// Guarantees: Every destination is inspected and the parent metadata remains branch-local.
    #[tokio::test]
    async fn test_conditional_reindexes_later_bulk_schema_url_assignment() {
        let input = LogsData::new(vec![ResourceLogs::new(
            shared_resource(),
            vec![ScopeLogs::new(
                shared_scope(),
                vec![
                    LogRecord::build().severity_text("a").finish(),
                    LogRecord::build().severity_text("b").finish(),
                ],
            )],
        )]);

        let result = exec_logs_pipeline::<OplParser>(
            r#"
            logs | if (severity_text == "a") {
                set severity_number = 1, schema_url = "changed"
            }"#,
            input,
        )
        .await;

        assert_eq!(result.resource_logs.len(), 2);
        assert_eq!(result.resource_logs[0].scope_logs[0].schema_url, "changed");
        assert_eq!(result.resource_logs[1].scope_logs[0].schema_url, "");
    }

    /// Scenario: A conditional branch forks a record into multiple reindexed branch results.
    /// Guarantees: Forked records and the conditional default retain distinct valid parents.
    #[tokio::test]
    async fn test_conditional_reindexes_forked_branch_results() {
        let input = LogsData::new(vec![ResourceLogs::new(
            shared_resource(),
            vec![ScopeLogs::new(
                shared_scope(),
                vec![
                    LogRecord::build().severity_text("a").finish(),
                    LogRecord::build().severity_text("b").finish(),
                ],
            )],
        )]);

        let result = exec_logs_pipeline::<OplParser>(
            r#"
            logs | if (severity_text == "a") {
                fork {
                    set event_name = "left"
                } {
                    set event_name = "right"
                }
            }"#,
            input,
        )
        .await;

        let records = result
            .resource_logs
            .iter()
            .flat_map(|resource| &resource.scope_logs)
            .flat_map(|scope| &scope.log_records)
            .map(|record| (record.severity_text.as_str(), record.event_name.as_str()))
            .collect::<Vec<_>>();

        assert_eq!(records, vec![("a", "left"), ("a", "right"), ("b", "")]);
        assert_eq!(result.resource_logs.len(), 3);
    }

    #[tokio::test]
    async fn test_conditional_no_default_branch() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
        ];

        let result = exec_logs_pipeline::<OplParser>(
            r#"
            logs | if (severity_text == "ERROR") {
                rename attributes "x" as "y"
            }"#,
            to_logs_data(log_records),
        )
        .await;
        let expected = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("y", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
        ];

        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected)
    }

    /// Scenario: Alternating log records with attributes enter a conditional without an else.
    /// Guarantees: Branch updates and default records retain their associated attributes.
    #[tokio::test]
    async fn test_conditional_alternating_default_with_attributes() {
        let make_record = |index: i64, severity: &str| {
            LogRecord::build()
                .severity_text(severity)
                .attributes(vec![KeyValue::new("index", AnyValue::new_int(index))])
                .finish()
        };
        let input = (0..1024)
            .map(|index| make_record(index, if index % 2 == 0 { "a" } else { "b" }))
            .collect();
        let result = exec_logs_pipeline::<OplParser>(
            r#"logs | if (severity_text == "a") { set severity_text = "changed" }"#,
            to_logs_data(input),
        )
        .await;
        let expected: Vec<_> = (0..1024)
            .map(|index| make_record(index, if index % 2 == 0 { "changed" } else { "b" }))
            .collect();
        let actual = &result.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(actual.len(), expected.len());
        for (index, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(actual, expected, "record {index}");
        }
    }

    /// Scenario: Evaluate a conditional branch using a nested serialized attribute leaf.
    /// Guarantees: The branch updates only records whose nested leaf matches.
    #[tokio::test]
    async fn test_conditional_with_nested_serialized_attribute() {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new("name", AnyValue::new_string("a"))]),
                )])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new("name", AnyValue::new_string("b"))]),
                )])
                .finish(),
        ];

        let result = exec_logs_pipeline::<OplParser>(
            r#"
            logs | if (attributes["complex"]["name"] == "a") {
                set severity_text = "MATCHED"
            }"#,
            to_logs_data(log_records.clone()),
        )
        .await;
        let mut expected = log_records;
        expected[0].severity_text = "MATCHED".into();

        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected)
    }

    #[tokio::test]
    async fn test_conditional_with_condition_match_statement() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
        ];

        // internally, try_fold must be called on the match expression here to convert the string
        // argument into a regex scalar expression. This test is to help avoid regressions of
        // cases where try_fold might not be called on the condition statements
        let result = exec_logs_pipeline::<OplParser>(
            r#"
            logs | if (matches(severity_text, ".*E.*")) {
                rename attributes "x" as "y"
            }"#,
            to_logs_data(log_records),
        )
        .await;
        let expected = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("y", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
        ];

        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected)
    }

    #[tokio::test]
    async fn test_conditional_with_default_branch() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
        ];

        let result = exec_logs_pipeline::<OplParser>(
            r#"
            logs | if (severity_text == "ERROR") {
                rename attributes "x" as "y"
            } else {
                rename attributes "x" as "z"
            }"#,
            to_logs_data(log_records),
        )
        .await;

        let expected = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("y", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .attributes(vec![KeyValue::new("z", AnyValue::new_string("test"))])
                .finish(),
        ];

        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected)
    }

    #[tokio::test]
    async fn test_conditional_multiple_branches() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .event_name("test")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .event_name("test")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .event_name("test_2")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("test")),
                    KeyValue::new("a", AnyValue::new_string("test")),
                ])
                .finish(),
        ];

        let query = r#"logs |
            if (severity_text == "ERROR") {
                rename attributes "x" as "y"
            } else if (event_name == "test") {
                rename attributes "x" as "z"
            } else {
                project-away attributes["x"]
            }
        "#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records)).await;

        let expected = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .event_name("test")
                .attributes(vec![KeyValue::new("y", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .event_name("test")
                .attributes(vec![KeyValue::new("z", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .event_name("test_2")
                .attributes(vec![KeyValue::new("a", AnyValue::new_string("test"))])
                .finish(),
        ];

        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected)
    }

    #[tokio::test]
    async fn test_conditional_early_branch_selects_all() {
        // there's a shortcut where we can stop checking the conditions for branches
        // once all rows have been selected and processed. This test ensures we get
        // correct results when we use that code path
        let log_records = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
        ];
        let query = r#"logs |
            if (severity_text == "INFO") {
                rename attributes "x" as "y"
            } else if (severity_text == "ERROR") {
                rename attributes "x" as "z"
            } else if (severity_text == "WARN") {
                rename attributes "x" as "a"
            } else {
                project-away attributes["x"]
            }
        "#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records)).await;

        let expected = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("z", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("z", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("z", AnyValue::new_string("test"))])
                .finish(),
        ];

        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected)
    }

    /// Scenario: An always-false branch is followed by an always-true branch, a branch whose
    /// condition matches some records, and a default branch.
    /// Guarantees: Only the always-true branch applies, and it applies to every record; the
    /// branches after it and the default branch apply to no records.
    #[tokio::test]
    async fn test_conditional_with_scalar_branch_conditions() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
        ];
        let query = r#"logs |
            if (false) {
                rename attributes "x" as "a"
            } else if (true) {
                rename attributes "x" as "b"
            } else if (severity_text == "ERROR") {
                rename attributes "x" as "c"
            } else {
                rename attributes "x" as "d"
            }
        "#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records)).await;

        let expected = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("b", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .attributes(vec![KeyValue::new("b", AnyValue::new_string("test"))])
                .finish(),
        ];

        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected)
    }

    /// Scenario: An always-true branch follows a branch whose condition matches only some
    /// records, and is followed by a default branch.
    /// Guarantees: The always-true branch applies to exactly the records the earlier branch did
    /// not select, and the default branch applies to no records.
    #[tokio::test]
    async fn test_conditional_scalar_true_branch_selects_remaining_rows() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
        ];
        let query = r#"logs |
            if (severity_text == "ERROR") {
                rename attributes "x" as "a"
            } else if (true) {
                rename attributes "x" as "b"
            } else {
                rename attributes "x" as "c"
            }
        "#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records)).await;

        let expected = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("a", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .attributes(vec![KeyValue::new("b", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("b", AnyValue::new_string("test"))])
                .finish(),
        ];

        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected)
    }

    /// Scenario: A logs batch flows through a conditional whose branch conditions check the
    /// signal type, which has the same result for every record in a batch.
    /// Guarantees: The branch for another signal type applies to no records, the branch for
    /// logs applies to every record, and the default branch applies to no records.
    #[tokio::test]
    async fn test_conditional_with_signal_type_branch_conditions() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("test"))])
                .finish(),
        ];
        let query = r#"signals |
            if (is Span) {
                rename attributes "x" as "span"
            } else if (is Log) {
                rename attributes "x" as "log"
            } else {
                rename attributes "x" as "other"
            }
        "#;
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records)));
        let result = otap_to_logs_data(pipeline.execute(input).await.unwrap());

        let expected = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("log", AnyValue::new_string("test"))])
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .attributes(vec![KeyValue::new("log", AnyValue::new_string("test"))])
                .finish(),
        ];

        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected)
    }

    #[tokio::test]
    async fn test_empty_batch() {
        let pipeline_expr = OplParser::parse(
            r#"logs |
            if (severity_text == "ERROR") {
                rename attributes "x" as "y"
            } else if (event_name == "test") {
                rename attributes "x" as "z"
            } else {
                project-away attributes["x"]
            }
        "#,
        )
        .unwrap()
        .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = OtapArrowRecords::Logs(Logs::default());
        let result = pipeline.execute(input.clone()).await.unwrap();
        assert_eq!(result, input);
    }

    #[tokio::test]
    async fn test_conditional_concat_handles_stages_that_modified_logs_batch() {
        let log_records = vec![
            LogRecord::build().severity_text("INFO").finish(),
            LogRecord::build().severity_text("ERROR").finish(),
        ];

        // the logs that take the "if" branch will get the optional severity_number column added
        // whereas the logs that take the "else" branch will get the optional event_name column
        // added. This test ensures we still concatenate them correctly despite the schema mismatch
        let query = r#"logs |
            if (severity_text == "INFO") {
                set severity_number = 10
            } else {
                set event_name = "hello"
            }
        "#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records)).await;

        let expected = vec![
            LogRecord::build()
                .severity_text("INFO")
                .severity_number(10)
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .event_name("hello")
                .finish(),
        ];

        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected)
    }

    #[tokio::test]
    async fn test_conditional_concat_handles_id_remapping() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .finish(),
            LogRecord::build().severity_text("INFO").finish(),
            LogRecord::build().severity_text("ERROR").finish(),
        ];

        // some logs will not have the 'id' column set, because they do not have attributes.
        // when the attribute is assigned, the id column will be set, but since this is happening
        // inside each branch, the assigned ids may conflict. When the batches from each branch are
        // concatenated, the conflicting IDs must be reconciled, and what we're testing here is
        // that this reconciliation actually happens.
        let query = r#"logs |
            if (severity_text == "INFO") {
                set attributes["x"] = "hello"
            } else {
                set attributes["x"] = "world"
            }
        "#;
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let mut execution_state = ExecutionState::new();

        let result = pipeline
            .execute_with_state(
                otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records))),
                &mut execution_state,
            )
            .await
            .unwrap();
        let result = otap_to_logs_data(result);

        let expected = vec![
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("hello"))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("hello"))])
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("world"))])
                .finish(),
        ];

        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected);

        // ensure that if we send in a second batch, the ID tracking state gets reset and we don't
        // end up overwriting IDs somehow. We'll have inserted IDs 1 and 2 for the batch above,
        // so the next ID would be 3. But in the following batch, we have rows 4 rows with
        // attributes, so the next ID should be 4
        let log_records = vec![
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .finish(),
            LogRecord::build().severity_text("INFO").finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .finish(),
        ];

        let result = pipeline
            .execute_with_state(
                otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records))),
                &mut execution_state,
            )
            .await
            .unwrap();

        let id_column = result
            .get(ArrowPayloadType::Logs)
            .unwrap()
            .column_by_name(consts::ID)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt16Array>()
            .unwrap();
        assert_eq!(id_column, &UInt16Array::from_iter_values([0, 4, 2, 1, 3]));

        let result = otap_to_logs_data(result);
        // ensure the attributes are still properly assigned
        let expected = vec![
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("hello"))])
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("world"))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("hello"))])
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("world"))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("hello"))])
                .finish(),
        ];
        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected);
    }

    #[tokio::test]
    async fn test_conditional_concat_handles_stages_that_modified_traces_batch() {
        let spans = vec![
            Span::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                .span_id([0; 8])
                .trace_id([0; 16])
                .status(Status::default())
                .finish(),
            Span::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("b"))])
                .span_id([0; 8])
                .trace_id([0; 16])
                .status(Status::default())
                .finish(),
        ];
        // the spans that take the "if" branch will get the optional kind column added whereas the
        // spans that take the "else" branch wont. This test ensures we still concatenate them
        // correctly despite the schema mismatch
        let query = r#"traces |
            if (attributes["x"] == "a") {
                set kind = 1
            }
        "#;
        let result = exec_traces_pipeline::<OplParser>(query, to_traces_data(spans)).await;

        let expected = vec![
            Span::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                .span_id([0; 8])
                .trace_id([0; 16])
                .kind(SpanKind::Internal)
                .status(Status::default())
                .finish(),
            Span::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("b"))])
                .span_id([0; 8])
                .trace_id([0; 16])
                .status(Status::default())
                .finish(),
        ];

        pretty_assertions::assert_eq!(result.resource_spans[0].scope_spans[0].spans, expected)
    }

    #[tokio::test]
    async fn test_conditional_concat_handles_stages_that_modified_metric_batch() {
        let metrics = vec![
            Metric::build().name("metric1").finish(),
            Metric::build().name("metric2").finish(),
        ];

        // the metrics that take the "if" branch will get the optional description column added
        // whereas the logs that take the "else" branch will get the optional unit column
        // added. This test ensures we still concatenate them correctly despite the schema mismatch
        let query = r#"metrics |
            if (name == "metric1") {
                set description = "description"
            } else {
                set unit = "centimeters"
            }
        "#;
        let result = exec_metrics_pipeline::<OplParser>(query, to_metrics_data(metrics)).await;

        let expected = vec![
            Metric::build()
                .name("metric1")
                .description("description")
                .finish(),
            Metric::build().name("metric2").unit("centimeters").finish(),
        ];

        pretty_assertions::assert_eq!(
            result.resource_metrics[0].scope_metrics[0].metrics,
            expected
        )
    }

    #[tokio::test]
    async fn test_conditional_with_case_insensitive_attribute_key_match_in_condition() {
        let log_records = vec![
            LogRecord::build()
                .event_name("event1")
                .attributes(vec![KeyValue::new("key1", AnyValue::new_string("val1"))])
                .finish(),
            LogRecord::build()
                .event_name("event2")
                .attributes(vec![KeyValue::new("KEY1", AnyValue::new_string("val1"))])
                .finish(),
            LogRecord::build()
                .event_name("event3")
                .attributes(vec![KeyValue::new("KEY1", AnyValue::new_string("val2"))])
                .finish(),
            LogRecord::build()
                .event_name("event4")
                .attributes(vec![KeyValue::new("key2", AnyValue::new_string("val1"))])
                .finish(),
        ];

        let query = r#"
            logs |
            if (attributes["key1"] == "val1") {
                set attributes["modified"] = true
            }
        "#;
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::new_with_options(
            pipeline_expr,
            PipelineOptions {
                filter_attribute_keys_case_sensitive: false,
                ..Default::default()
            },
        );

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records)));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
            panic!("Invalid signal variant {result:?}")
        };

        let expected = vec![
            LogRecord::build()
                .event_name("event1")
                .attributes(vec![
                    KeyValue::new("key1", AnyValue::new_string("val1")),
                    KeyValue::new("modified", AnyValue::new_bool(true)),
                ])
                .finish(),
            LogRecord::build()
                .event_name("event2")
                .attributes(vec![
                    KeyValue::new("KEY1", AnyValue::new_string("val1")),
                    KeyValue::new("modified", AnyValue::new_bool(true)),
                ])
                .finish(),
            LogRecord::build()
                .event_name("event3")
                .attributes(vec![KeyValue::new("KEY1", AnyValue::new_string("val2"))])
                .finish(),
            LogRecord::build()
                .event_name("event4")
                .attributes(vec![KeyValue::new("key2", AnyValue::new_string("val1"))])
                .finish(),
        ];

        pretty_assertions::assert_eq!(result.resource_logs[0].scope_logs[0].log_records, expected)
    }
}
