// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use crate::error::{Error, Result};
use crate::pipeline::expr::eval::{EvalContext, align_value_to_record};
use crate::pipeline::expr::types::MetricDataPointType;
use crate::pipeline::expr::{ChildRecordKind, RecordScope};
use crate::pipeline::expr::{DataScope, ScopedExpr, ScopedValue, eval::resolve_attrs_payload_type};
use crate::pipeline::planner::{AttributesIdentifier, RecordType};
use crate::pipeline::state::ExecutionState;
use crate::pipeline::{ParentBehavior, PipelineStage};

use arrow::array::{
    Array, ArrayRef, BooleanArray, BooleanBufferBuilder, RecordBatch, UInt16Array, UInt32Array,
};
use arrow::buffer::BooleanBuffer;
use arrow::compute::kernels::boolean;
use arrow::compute::{filter_record_batch, take};
use arrow::datatypes::UInt16Type;
use async_trait::async_trait;
use datafusion::common::cast::as_boolean_array;
use datafusion::config::ConfigOptions;
use datafusion::execution::TaskContext;
use datafusion::execution::context::SessionContext;
use datafusion::logical_expr::ColumnarValue;
use datafusion::scalar::ScalarValue;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_pdata::arrays::MaybeDictArrayAccessor;
use otel_arrow_dfe_pdata::otap::filter::{
    ChildBatchFilterIdHelper, IdBitmapPool, filter_otap_batch,
};
use otel_arrow_dfe_pdata::otap::{Logs, Metrics, Traces};
use otel_arrow_dfe_pdata::{OtapArrowRecords, OtapPayloadHelpers};

pub(crate) mod compare;
pub(crate) mod data_points;

/// This stage evaluates a `ScopedExpr` tree to produce a root-aligned boolean selection
/// vector, then filters the OTAP batch using that vector.
pub struct FilterPipelineStage {
    predicate: ScopedExpr,
    id_bitmap_pool: IdBitmapPool,
}

impl FilterPipelineStage {
    pub fn new(scoped_op: ScopedExpr) -> Self {
        Self {
            predicate: scoped_op,
            id_bitmap_pool: IdBitmapPool::new(),
        }
    }
}

#[async_trait(?Send)]
impl PipelineStage for FilterPipelineStage {
    async fn execute(
        &mut self,
        otap_batch: OtapArrowRecords,
        session_context: &SessionContext,
        _config_options: &ConfigOptions,
        _task_context: Arc<TaskContext>,
        exec_state: &mut ExecutionState,
    ) -> Result<OtapArrowRecords> {
        let root_rb = match otap_batch.root_record_batch() {
            Some(rb) => rb,
            None => return Ok(otap_batch), // empty batch, nothing to filter
        };

        let num_rows = root_rb.num_rows();

        // Evaluate the ScopedExpr tree to produce a boolean result, then align to root.
        let eval_context = EvalContext::new(session_context, exec_state);
        let result = self
            .predicate
            .execute_as_value(&otap_batch, &eval_context)?;

        // Determine which root rows pass the filter.
        let selection = match result {
            None => {
                // expression data was absent -- no rows pass the filter
                RowSelection::None
            }
            Some(scoped_value) => {
                // if not root-scoped, align to root
                if scoped_value.scope != DataScope::Record(RecordScope::Signal)
                    && !(matches!(scoped_value.scope, DataScope::RootParent(_)))
                    && scoped_value.scope != DataScope::StaticScalar
                {
                    align_selection_to_root(Some(scoped_value), &otap_batch, &eval_context)?
                } else {
                    RowSelection::from_values(scoped_value.values)?
                }
            }
        };

        // Record the number of root records removed by this filter so callers
        // can observe genuine drops without inferring them from batch sizes.
        match selection {
            RowSelection::All => Ok(otap_batch),
            RowSelection::None => {
                exec_state.add_filtered(num_rows);
                Ok(empty_otap_batch(otap_batch.signal_type()))
            }
            RowSelection::Rows(selection_vec) => {
                // Rows whose predicate result is null are treated as not passing (see
                // `RowSelection::from_values`), so `true_count` is exactly the rows
                // kept.
                exec_state.add_filtered(num_rows.saturating_sub(selection_vec.true_count()));

                let otap_batch =
                    filter_otap_batch(&selection_vec, &otap_batch, &mut self.id_bitmap_pool)?;

                Ok(otap_batch)
            }
        }
    }

    async fn execute_on_attributes(
        &mut self,
        attrs_record_batch: RecordBatch,
        session_context: &SessionContext,
        _config_options: &ConfigOptions,
        _task_context: Arc<TaskContext>,
        exec_state: &mut ExecutionState,
    ) -> Result<RecordBatch> {
        if attrs_record_batch.num_rows() == 0 {
            // nothing to do
            return Ok(attrs_record_batch);
        }

        let result = self.predicate.evaluate_on_attrs_batch(
            &attrs_record_batch,
            &EvalContext::new(session_context, exec_state),
        )?;

        RowSelection::from_values(result)?.filter_record_batch(&attrs_record_batch)
    }

    async fn execute_on_metric_data_points(
        &mut self,
        mut otap_batch: OtapArrowRecords,
        session_ctx: &SessionContext,
        _config_options: &ConfigOptions,
        _task_context: Arc<TaskContext>,
        exec_state: &mut ExecutionState,
    ) -> Result<OtapArrowRecords> {
        for metric_data_point_type in MetricDataPointType::all() {
            let dp_payload_type = metric_data_point_type.payload_type();
            if otap_batch.get(dp_payload_type).is_some() {
                let predicate_eval_value = self.predicate.execute_as_value(
                    &otap_batch,
                    &EvalContext::new_for_metrics_data_points(
                        metric_data_point_type,
                        session_ctx,
                        exec_state,
                    ),
                )?;
                match predicate_eval_value {
                    Some(value) => {
                        self.filter_metric_data_points(
                            value,
                            &metric_data_point_type,
                            &mut otap_batch,
                        )?;
                    }
                    None => {
                        // the expression evaluated to None, which we will treat as false.
                        // this may happen in the case of a predicate involving a field that
                        // does not exist, in which case the predicate should fail (unless the
                        // planner specifically planned it to pass, in which case null wouldn't
                        // have been returned here).
                        data_points::remove_all_metric_data_points(
                            &mut otap_batch,
                            &metric_data_point_type,
                        );
                    }
                }
            }
        }

        Ok(otap_batch)
    }

    fn supports_exec_on(&self, record_type: &RecordType) -> bool {
        match record_type {
            RecordType::Signal(_) => true,
            RecordType::Attributes => true,
            RecordType::DataPoint(_) => true,
        }
    }

    // Filtering removes records but does not change or duplicate their parent identities.
    fn parent_behavior(&self) -> ParentBehavior {
        ParentBehavior::Preserves
    }
}

impl FilterPipelineStage {
    fn filter_metric_data_points(
        &mut self,
        mut predicate_eval_value: ScopedValue,
        metric_data_point_type: &MetricDataPointType,
        otap_batch: &mut OtapArrowRecords,
    ) -> Result<()> {
        // if necessary, align the result of the predicate eval to the row order of the data point
        // record batch
        if matches!(predicate_eval_value.values, ColumnarValue::Array(_)) {
            let is_aligned = matches!(
                predicate_eval_value.scope,
                DataScope::Record(RecordScope::Child(ChildRecordKind::DataPoint)),
            );
            if !is_aligned {
                let Some(metrics_dp_record_batch) =
                    otap_batch.get(metric_data_point_type.payload_type())
                else {
                    // nothing to filter
                    return Ok(());
                };
                // AttributesAll from non-record (resource/scope) attrs cannot be joined
                // directly to data points because the AttributesAllSelectionVecJoin needs
                // resource/scope ID columns which data-point batches lack. Align to root
                // first, then from root to data points.
                if matches!(
                    predicate_eval_value.scope,
                    DataScope::AttributesAll(AttributesIdentifier::NonRecord(_))
                ) && let Some(root_rb) = otap_batch.root_record_batch()
                {
                    predicate_eval_value = align_value_to_record(
                        predicate_eval_value,
                        RecordScope::Signal,
                        root_rb,
                        otap_batch,
                    )?;
                }
                predicate_eval_value = align_value_to_record(
                    predicate_eval_value,
                    RecordScope::Child(ChildRecordKind::DataPoint),
                    metrics_dp_record_batch,
                    otap_batch,
                )?;
            }
        }

        match RowSelection::from_values(predicate_eval_value.values)? {
            RowSelection::All => {
                // all rows pass, nothing to be filtered
                Ok(())
            }
            RowSelection::None => {
                // no rows pass, data points must be removed
                data_points::remove_all_metric_data_points(otap_batch, metric_data_point_type);
                Ok(())
            }
            RowSelection::Rows(selection_vec) => {
                let mut id_bitmap = self.id_bitmap_pool.acquire();
                let result = data_points::filter_metric_data_points(
                    otap_batch,
                    metric_data_point_type,
                    &selection_vec,
                    &mut id_bitmap,
                );
                self.id_bitmap_pool.release(id_bitmap);
                result
            }
        }
    }
}

/// The rows of a batch that are selected by a predicate.
#[derive(Debug)]
pub(crate) enum RowSelection {
    /// Every row is selected.
    All,
    /// No row is selected.
    None,
    /// The rows for which the selection vector is `true` are selected.
    Rows(BooleanArray),
}

impl RowSelection {
    /// Determine which rows are selected by the result of evaluating a predicate. Rows for which
    /// the result is null are not selected.
    pub(crate) fn from_values(values: ColumnarValue) -> Result<Self> {
        match values {
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(true))) => Ok(Self::All),
            ColumnarValue::Scalar(ScalarValue::Boolean(_) | ScalarValue::Null) => Ok(Self::None),
            ColumnarValue::Scalar(other) => Err(Error::ExecutionError {
                cause: format!(
                    "expected boolean scalar for filter selection, found {:?}",
                    other.data_type()
                ),
            }),
            ColumnarValue::Array(arr) => {
                let boolean_arr = as_boolean_array(&arr).map_err(|_| Error::ExecutionError {
                    cause: format!(
                        "expected boolean array for filter selection, found {}",
                        arr.data_type()
                    ),
                })?;

                Ok(Self::Rows(match arr.nulls() {
                    // treat "nulls" as false
                    Some(nulls) => BooleanArray::new(boolean_arr.values() & nulls.inner(), None),
                    None => boolean_arr.clone(),
                }))
            }
        }
    }

    /// Select the rows for which `selection_vec`, which must not contain nulls, is `true`.
    fn from_selection_vec(selection_vec: BooleanArray) -> Self {
        match selection_vec.true_count() {
            0 => Self::None,
            selected if selected == selection_vec.len() => Self::All,
            _ => Self::Rows(selection_vec),
        }
    }

    /// Returns the rows that are not selected by `self`.
    pub(crate) fn not(&self) -> Result<Self> {
        Ok(match self {
            Self::All => Self::None,
            Self::None => Self::All,
            Self::Rows(selection_vec) => Self::Rows(boolean::not(selection_vec)?),
        })
    }

    /// Returns the rows that are selected by `self` and not by `other`.
    pub(crate) fn and_not(&self, other: &Self) -> Result<Self> {
        Ok(match (self, other) {
            (Self::None, _) | (_, Self::All) => Self::None,
            (Self::All, Self::None) => Self::All,
            (Self::All, Self::Rows(other_vec)) => {
                Self::from_selection_vec(boolean::not(other_vec)?)
            }
            (Self::Rows(selection_vec), Self::None) => {
                Self::from_selection_vec(selection_vec.clone())
            }
            (Self::Rows(selection_vec), Self::Rows(other_vec)) => {
                Self::from_selection_vec(boolean::and_not(selection_vec, other_vec)?)
            }
        })
    }

    /// Returns the rows that are selected by `self`, `other`, or both.
    pub(crate) fn or(&self, other: &Self) -> Result<Self> {
        Ok(match (self, other) {
            (Self::All, _) | (_, Self::All) => Self::All,
            (Self::None, Self::None) => Self::None,
            (Self::None, Self::Rows(selection_vec)) | (Self::Rows(selection_vec), Self::None) => {
                Self::from_selection_vec(selection_vec.clone())
            }
            (Self::Rows(left_vec), Self::Rows(right_vec)) => {
                Self::from_selection_vec(boolean::or(left_vec, right_vec)?)
            }
        })
    }

    /// Returns the selected rows of `record_batch`.
    pub(crate) fn filter_record_batch(&self, record_batch: &RecordBatch) -> Result<RecordBatch> {
        Ok(match self {
            Self::All => record_batch.clone(),
            Self::None => RecordBatch::new_empty(record_batch.schema()),
            Self::Rows(selection_vec) => filter_record_batch(record_batch, selection_vec)?,
        })
    }

    /// Returns the selected rows of `otap_batch`, along with their child records.
    pub(crate) fn filter_otap_batch(
        &self,
        otap_batch: &OtapArrowRecords,
        id_bitmap_pool: &mut IdBitmapPool,
    ) -> Result<OtapArrowRecords> {
        Ok(match self {
            Self::All => otap_batch.clone(),
            Self::None => empty_otap_batch(otap_batch.signal_type()),
            Self::Rows(selection_vec) => {
                filter_otap_batch(selection_vec, otap_batch, id_bitmap_pool)?
            }
        })
    }
}

/// Returns an OTAP batch of the given signal type that contains no records.
fn empty_otap_batch(signal_type: SignalType) -> OtapArrowRecords {
    match signal_type {
        SignalType::Logs => OtapArrowRecords::Logs(Logs::default()),
        SignalType::Metrics => OtapArrowRecords::Metrics(Metrics::default()),
        SignalType::Traces => OtapArrowRecords::Traces(Traces::default()),
    }
}

/// Align a predicate evaluation result to the root signal batch and determine which root rows
/// it selects
///
/// This is the standard way for filter and conditional consumers to convert a `ScopedValue`
/// (which may be in any scope) into a root-aligned [`RowSelection`]:
///
/// - If the result is already root-scoped or scalar, extracts the selection directly
/// - If the result is child-scoped (attributes), aligns to root using the `align` function
///   which maps child parent_ids to root ids via `IdBitmap`
/// - If the result is `None` (missing data), selects no rows
pub(crate) fn align_selection_to_root(
    result: Option<ScopedValue>,
    otap_batch: &OtapArrowRecords,
    eval_context: &EvalContext<'_>,
) -> Result<RowSelection> {
    match result {
        None => Ok(RowSelection::None),
        Some(scoped_value) => {
            let aligned = if !matches!(scoped_value.scope, DataScope::Record(RecordScope::Signal))
                && scoped_value.scope != DataScope::StaticScalar
            {
                // copy out the attrs_id before moving value, since AttributesIdentifier is Copy
                let maybe_attrs_id = match &scoped_value.scope {
                    DataScope::Attribute(attrs_id, _, _) | DataScope::AttributesAll(attrs_id) => {
                        Some(*attrs_id)
                    }
                    _ => None,
                };

                match maybe_attrs_id {
                    Some(attrs_id) => align_selection_vec_from_attrs(
                        scoped_value,
                        &attrs_id,
                        otap_batch,
                        eval_context,
                    ),
                    _ => Err(Error::NotYetSupportedError {
                        message: format!(
                            "alignment from {:?} to root is not yet supported",
                            scoped_value.scope
                        ),
                    }),
                }?
            } else {
                scoped_value
            };
            RowSelection::from_values(aligned.values)
        }
    }
}

/// Align a child-scoped (attribute) `ScopedValue` to the root scope.
///
/// Uses the parent_id column from the child result and the id column on the root batch
/// to map each child row to its corresponding root row. Root rows with no matching child
/// row get null values.
fn align_selection_vec_from_attrs(
    value: ScopedValue,
    attrs_id: &AttributesIdentifier,
    otap_batch: &OtapArrowRecords,
    eval_context: &EvalContext<'_>,
) -> Result<ScopedValue> {
    let root_rb = otap_batch
        .root_record_batch()
        .ok_or_else(|| Error::ExecutionError {
            cause: "root batch not present for alignment".into(),
        })?;

    let num_rows = root_rb.num_rows();

    // get the parent_id column from the child result
    let parent_ids = value
        .parent_ids
        .as_ref()
        .ok_or_else(|| Error::ExecutionError {
            cause: "child-scoped result missing parent_id column for alignment".into(),
        })?;
    let parent_id_col = parent_ids
        .as_any()
        .downcast_ref::<UInt16Array>()
        .ok_or_else(|| Error::ExecutionError {
            cause: format!(
                "expected parent_id to be UInt16, found {:?}",
                parent_ids.data_type()
            ),
        })?;

    // get the id column from the root batch for this attribute type
    let attrs_payload_type = resolve_attrs_payload_type(attrs_id, otap_batch, eval_context)?;
    let id_col = match UInt16Type::get_id_col_from_parent(root_rb, attrs_payload_type)? {
        Some(MaybeDictArrayAccessor::Native(id_col)) => id_col,
        Some(_) => {
            return Err(Error::ExecutionError {
                cause: "invalid type for ID column on root batch".into(),
            });
        }
        None => {
            // no ID column means no attributes exist -- return all-null for the root
            return Ok(ScopedValue::new(
                null_columnar_value_for_rows(&value.values, num_rows)?,
                DataScope::Record(RecordScope::Signal),
                root_rb,
            ));
        }
    };

    // materialize the child values into an array
    let child_values = value.values.into_array(parent_id_col.len())?;

    // For boolean arrays,
    let is_boolean = child_values.data_type() == &arrow::datatypes::DataType::Boolean;

    if is_boolean {
        // Build a boolean result using OR logic for duplicate parent_ids.
        //
        // Use OR semantics when multiple child rows map to the same parent. This handles the
        // case-insensitive key matching scenario where a single parent has multiple attribute
        // rows that match the key filter. If ANY matching row's predicate
        // is true, the parent should be true.

        let child_bools = child_values
            .as_any()
            .downcast_ref::<BooleanArray>()
            .expect("checked data type above");

        // If no rows passed, short-circuit to all-false
        if child_bools.true_count() == 0 {
            let all_false = BooleanArray::new(BooleanBuffer::new_unset(num_rows), None);
            return Ok(ScopedValue::new(
                ColumnarValue::Array(Arc::new(all_false)),
                DataScope::Record(RecordScope::Signal),
                root_rb,
            ));
        }

        // Populate an IdBitmap with the parent_ids of rows that passed the predicate
        let mut pool = IdBitmapPool::new();
        let mut id_bitmap = pool.acquire();
        id_bitmap.populate(
            parent_id_col
                .iter()
                .enumerate()
                .filter_map(|(idx, pid_opt)| {
                    if child_bools.value(idx) {
                        pid_opt.map(|pid| pid as u32)
                    } else {
                        None
                    }
                }),
        );

        // Map the bitmap to a root-aligned BooleanArray
        let mut builder = BooleanBufferBuilder::new(id_col.len());
        let mut segment_val = false;
        let mut segment_len = 0usize;

        for idx in 0..id_col.len() {
            let row_val = if id_col.is_valid(idx) {
                id_bitmap.contains(id_col.value(idx) as u32)
            } else {
                false
            };

            if segment_val != row_val {
                if segment_len > 0 {
                    builder.append_n(segment_len, segment_val);
                }
                segment_val = row_val;
                segment_len = 0;
            }
            segment_len += 1;
        }
        if segment_len > 0 {
            builder.append_n(segment_len, segment_val);
        }

        pool.release(id_bitmap);

        let aligned_values: ArrayRef = Arc::new(BooleanArray::new(builder.finish(), None));

        return Ok(ScopedValue::new(
            ColumnarValue::Array(aligned_values),
            DataScope::Record(RecordScope::Signal),
            root_rb,
        ));
    }

    // Non-boolean case: use take-based alignment (assumes at most one child per parent)
    let mut pid_to_child_idx: Vec<Option<u32>> = vec![None; 65536];
    for i in 0..parent_id_col.len() {
        if parent_id_col.is_valid(i) {
            let pid = parent_id_col.value(i) as usize;
            pid_to_child_idx[pid] = Some(i as u32);
        }
    }

    // build take indices: for each root row, find the child index via the id column
    let take_indices: Vec<Option<u32>> = (0..id_col.len())
        .map(|idx| {
            if id_col.is_valid(idx) {
                let id = id_col.value(idx) as usize;
                pid_to_child_idx[id]
            } else {
                None
            }
        })
        .collect();

    let take_indices_arr = UInt32Array::from(take_indices);
    let aligned_values = take(&child_values, &take_indices_arr, None)?;

    Ok(ScopedValue::new(
        ColumnarValue::Array(aligned_values),
        DataScope::Record(RecordScope::Signal),
        root_rb,
    ))
}

/// Create a null `ColumnarValue` matching the type of the given value, with the specified
/// number of rows.
fn null_columnar_value_for_rows(values: &ColumnarValue, num_rows: usize) -> Result<ColumnarValue> {
    let data_type = match values {
        ColumnarValue::Scalar(scalar) => scalar.data_type(),
        ColumnarValue::Array(arr) => arr.data_type().clone(),
    };

    let null_scalar = ScalarValue::try_from(&data_type)?;
    let null_arr = null_scalar.to_array_of_size(num_rows)?;
    Ok(ColumnarValue::Array(null_arr))
}

#[cfg(test)]
mod test {
    use crate::pipeline::id_mask::IdMask;
    use crate::pipeline::{Pipeline, PipelineOptions};

    use super::*;
    use otel_arrow_dfe_pdata::OtapPayloadHelpers;
    use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
    use otel_arrow_dfe_pdata::schema::consts;

    /// Test helper to build an IdBitmap from a slice of u32 values.
    fn id_bitmap_from(ids: &[u32]) -> IdBitmap {
        let mut bm = IdBitmap::new();
        for &id in ids {
            bm.insert(id);
        }
        bm
    }
    use otel_arrow_contrib_data_engine_kql_parser::{KqlParser, Parser};
    use otel_arrow_dfe_pdata::otap::filter::IdBitmap;
    use otel_arrow_dfe_pdata::otap::{Logs, Traces};
    use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{
        AnyValue, InstrumentationScope, KeyValue,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::{
        LogRecord, LogsData, ResourceLogs, ScopeLogs,
    };

    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::exponential_histogram_data_point::Buckets;
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
        AggregationTemporality, Exemplar, ExponentialHistogram, ExponentialHistogramDataPoint,
        Gauge, Histogram, HistogramDataPoint, Metric, MetricsData, NumberDataPoint, Sum, Summary,
        SummaryDataPoint,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;
    use otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::span::{Event, Link};
    use otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::{Span, Status};
    use otel_arrow_dfe_pdata::testing::round_trip::{
        otap_to_otlp, otlp_to_otap, to_logs_data, to_metrics_data, to_otap_logs, to_otap_metrics,
        to_otap_traces, to_traces_data,
    };
    use otel_arrow_dfe_query_engine_languages::opl::parser::OplParser;

    use crate::pipeline::test::{
        exec_logs_pipeline, exec_metrics_pipeline, otap_to_logs_data, otap_to_metrics_data,
        otap_to_traces_data,
    };

    async fn test_simple_filter<P: Parser, F: Fn(&str) -> String>(date_time_formatter: F) {
        let ns_per_second: u64 = 1000 * 1000 * 1000;
        let log_records = vec![
            LogRecord::build()
                .severity_text("TRACE")
                .severity_number(1)
                .time_unix_nano(ns_per_second)
                .event_name("1")
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .severity_number(9)
                .event_name("2")
                .time_unix_nano(2 * ns_per_second)
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .severity_number(17)
                .time_unix_nano(3 * ns_per_second)
                .event_name("3")
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(
            "logs | where severity_text == \"ERROR\"",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[2].clone()]
        );

        // test same filter where the literal is on the left and column name on the right
        let result = exec_logs_pipeline::<P>(
            "logs | where \"ERROR\" == severity_text",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[2].clone()]
        );

        // test filtering by some other field types (u32, int32, timestamp)
        let result = exec_logs_pipeline::<P>(
            "logs | where severity_number == 17",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[2].clone()]
        );
        let result = exec_logs_pipeline::<P>(
            "logs | where severity_number == 17",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[2].clone()]
        );

        let result = exec_logs_pipeline::<P>(
            &format!(
                "logs | where time_unix_nano > {} ",
                date_time_formatter("1970-01-01T00:00:01.1")
            ),
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone(), log_records[2].clone()]
        );

        let result = exec_logs_pipeline::<P>(
            &format!(
                "logs | where {} > time_unix_nano",
                date_time_formatter("1970-01-01T00:00:01.1")
            ),
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()]
        );

        let result =
            exec_logs_pipeline::<P>("logs | where true", to_logs_data(log_records.clone())).await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &log_records
        );

        // assert everything filtered out:
        let result =
            exec_logs_pipeline::<P>("logs | where false", to_logs_data(log_records.clone())).await;
        assert_eq!(result.resource_logs.len(), 0);
    }

    #[tokio::test]
    async fn test_simple_filter_kql_parser() {
        test_simple_filter::<KqlParser, _>(|dt| format!("datetime({dt})")).await;
    }

    #[tokio::test]
    async fn test_simple_filter_opl_parser() {
        test_simple_filter::<OplParser, _>(|dt| format!("timestamp\"{dt}\"")).await
    }

    /// Tests the `drop` operator, which unconditionally discards all data (equivalent to
    /// `where false`).
    #[tokio::test]
    async fn test_drop_operator_opl_parser() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .event_name("1")
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .event_name("2")
                .finish(),
        ];

        // `drop` should discard all records, same as `where false`
        let result =
            exec_logs_pipeline::<OplParser>("logs | drop", to_logs_data(log_records.clone())).await;
        assert_eq!(result.resource_logs.len(), 0);

        // verify equivalence: `where false` should produce the same result
        let result_where_false =
            exec_logs_pipeline::<OplParser>("logs | where false", to_logs_data(log_records)).await;
        assert_eq!(result_where_false.resource_logs.len(), 0);
    }

    /// The engine must report the exact number of root records removed by a
    /// filter predicate via `ExecutionState`, so callers can observe genuine
    /// drops without inferring them from batch sizes.
    #[tokio::test]
    async fn test_filter_reports_dropped_count_in_exec_state() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("TRACE")
                .event_name("1")
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .event_name("2")
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .event_name("3")
                .finish(),
        ];

        async fn dropped_count(query: &str, records: &[LogRecord]) -> usize {
            let parser_result = KqlParser::parse(query).unwrap();
            let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
            let mut exec_state = ExecutionState::new();
            let _ = pipeline
                .execute_with_state(to_otap_logs(records.to_vec()), &mut exec_state)
                .await
                .unwrap();
            exec_state.counters().filtered
        }

        // 2 of 3 records removed.
        assert_eq!(
            dropped_count("logs | where severity_text == \"ERROR\"", &log_records).await,
            2
        );
        // All records removed.
        assert_eq!(dropped_count("logs | where false", &log_records).await, 3);
        // No records removed.
        assert_eq!(dropped_count("logs | where true", &log_records).await, 0);
        // A non-filtering transform drops nothing.
        assert_eq!(
            dropped_count("logs | extend attributes[\"x\"] = 1", &log_records).await,
            0
        );

        // Counters accumulate across stages and reset on demand.
        let parser_result = KqlParser::parse("logs | where severity_text == \"ERROR\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let mut exec_state = ExecutionState::new();
        let _ = pipeline
            .execute_with_state(to_otap_logs(log_records.clone()), &mut exec_state)
            .await
            .unwrap();
        assert_eq!(exec_state.counters().filtered, 2);
        exec_state.reset_counters();
        assert_eq!(exec_state.counters().filtered, 0);
    }

    /// Scenario: A filter predicate evaluates to the same scalar for every record of logs,
    /// traces, and metrics batches that have child attribute batches.
    /// Guarantees: `true` returns the input batch unchanged without counting dropped records,
    /// and `false` returns an empty batch of the input's signal type while counting every root
    /// record as dropped.
    #[tokio::test]
    async fn test_filter_scalar_predicate_keeps_or_drops_whole_batch() {
        let attrs = || vec![KeyValue::new("key", AnyValue::new_string("val"))];
        let inputs = [
            (
                otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(vec![
                    LogRecord::build()
                        .event_name("1")
                        .attributes(attrs())
                        .finish(),
                    LogRecord::build()
                        .event_name("2")
                        .attributes(attrs())
                        .finish(),
                ]))),
                OtapArrowRecords::Logs(Logs::default()),
            ),
            (
                otlp_to_otap(&OtlpProtoMessage::Traces(to_traces_data(vec![
                    Span::build().name("1").attributes(attrs()).finish(),
                    Span::build().name("2").attributes(attrs()).finish(),
                ]))),
                OtapArrowRecords::Traces(Traces::default()),
            ),
            (
                otlp_to_otap(&OtlpProtoMessage::Metrics(to_metrics_data(vec![
                    Metric::build()
                        .name("1")
                        .data_gauge(Gauge {
                            data_points: vec![
                                NumberDataPoint::build().attributes(attrs()).finish(),
                            ],
                        })
                        .finish(),
                    Metric::build()
                        .name("2")
                        .data_gauge(Gauge {
                            data_points: vec![
                                NumberDataPoint::build().attributes(attrs()).finish(),
                            ],
                        })
                        .finish(),
                ]))),
                OtapArrowRecords::Metrics(Metrics::default()),
            ),
        ];

        for (input, empty) in inputs {
            let num_records = input.root_record_batch().unwrap().num_rows();
            for (query, expected, expected_dropped) in [
                ("signals | where true", &input, 0),
                ("signals | where false", &empty, num_records),
            ] {
                let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
                let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
                let mut exec_state = ExecutionState::new();
                let result = pipeline
                    .execute_with_state(input.clone(), &mut exec_state)
                    .await
                    .unwrap();

                assert_eq!(&result, expected, "{query}");
                assert_eq!(exec_state.counters().filtered, expected_dropped, "{query}");
            }
        }
    }

    /// Scenario: A predicate result is a boolean, typed null, or untyped null scalar.
    /// Guarantees: `true` selects every row and `false` or null selects no rows.
    #[test]
    fn test_row_selection_from_scalar_predicate_result() {
        let selection =
            RowSelection::from_values(ColumnarValue::Scalar(ScalarValue::Boolean(Some(true))))
                .unwrap();
        assert!(matches!(selection, RowSelection::All), "{selection:?}");

        for scalar in [
            ScalarValue::Boolean(Some(false)),
            ScalarValue::Boolean(None),
            ScalarValue::Null,
        ] {
            let selection = RowSelection::from_values(ColumnarValue::Scalar(scalar)).unwrap();
            assert!(matches!(selection, RowSelection::None), "{selection:?}");
        }
    }

    /// Scenario: A predicate result is a non-boolean scalar.
    /// Guarantees: Determining the selected rows fails with an execution error instead of
    /// selecting all or no rows.
    #[test]
    fn test_row_selection_rejects_non_boolean_scalar_predicate_result() {
        let result = RowSelection::from_values(ColumnarValue::Scalar(ScalarValue::Int64(Some(1))));
        assert!(
            matches!(result, Err(Error::ExecutionError { .. })),
            "{result:?}"
        );
    }

    /// Scenario: A predicate result is a boolean array containing true, false, and null values.
    /// Guarantees: The selection vector selects exactly the rows whose result is true, treating
    /// null as not passing.
    #[test]
    fn test_row_selection_from_array_predicate_result() {
        let values = ColumnarValue::Array(Arc::new(BooleanArray::from(vec![
            Some(true),
            Some(false),
            None,
        ])));
        let selection = RowSelection::from_values(values).unwrap();
        let expected = BooleanArray::from(vec![true, false, false]);
        assert!(
            matches!(&selection, RowSelection::Rows(selection_vec) if *selection_vec == expected),
            "{selection:?}"
        );
    }

    /// Scenario: Selections of all, none, and some of three rows are combined with `not`,
    /// `and_not`, and `or`.
    /// Guarantees: Each result selects exactly the expected rows, and a result that selects
    /// every row or no row is `All` or `None` rather than a selection vector.
    #[test]
    fn test_row_selection_combinators() {
        let first_vec = BooleanArray::from(vec![true, false, false]);
        let rest_vec = BooleanArray::from(vec![false, true, true]);
        let first = || RowSelection::Rows(first_vec.clone());
        let rest = || RowSelection::Rows(rest_vec.clone());
        let selects_rows = |selection: &RowSelection, expected: &BooleanArray| match selection {
            RowSelection::Rows(selection_vec) => selection_vec == expected,
            RowSelection::All | RowSelection::None => false,
        };

        let selection = first().not().unwrap();
        assert!(selects_rows(&selection, &rest_vec), "{selection:?}");
        let selection = RowSelection::All.not().unwrap();
        assert!(matches!(selection, RowSelection::None), "{selection:?}");
        let selection = RowSelection::None.not().unwrap();
        assert!(matches!(selection, RowSelection::All), "{selection:?}");

        let selection = RowSelection::All.and_not(&first()).unwrap();
        assert!(selects_rows(&selection, &rest_vec), "{selection:?}");
        let selection = first().and_not(&RowSelection::None).unwrap();
        assert!(selects_rows(&selection, &first_vec), "{selection:?}");
        let selection = RowSelection::All.and_not(&RowSelection::None).unwrap();
        assert!(matches!(selection, RowSelection::All), "{selection:?}");
        let selection = first().and_not(&RowSelection::All).unwrap();
        assert!(matches!(selection, RowSelection::None), "{selection:?}");
        let selection = first().and_not(&first()).unwrap();
        assert!(matches!(selection, RowSelection::None), "{selection:?}");

        let selection = RowSelection::None.or(&first()).unwrap();
        assert!(selects_rows(&selection, &first_vec), "{selection:?}");
        let selection = RowSelection::None.or(&RowSelection::None).unwrap();
        assert!(matches!(selection, RowSelection::None), "{selection:?}");
        let selection = first().or(&RowSelection::All).unwrap();
        assert!(matches!(selection, RowSelection::All), "{selection:?}");
        let selection = first().or(&rest()).unwrap();
        assert!(matches!(selection, RowSelection::All), "{selection:?}");
    }

    /// Scenario: A record batch is filtered with selections of all, none, and some of its rows.
    /// Guarantees: Each result equals filtering the batch with the equivalent selection vector,
    /// including keeping the schema when no rows are selected.
    #[test]
    fn test_row_selection_filter_record_batch() {
        let record_batch = RecordBatch::try_from_iter([(
            "value",
            Arc::new(UInt32Array::from(vec![1, 2, 3])) as ArrayRef,
        )])
        .unwrap();
        for (selection, selection_vec) in [
            (RowSelection::All, vec![true, true, true]),
            (RowSelection::None, vec![false, false, false]),
            (
                RowSelection::Rows(BooleanArray::from(vec![true, false, true])),
                vec![true, false, true],
            ),
        ] {
            let expected =
                filter_record_batch(&record_batch, &BooleanArray::from(selection_vec)).unwrap();
            assert_eq!(
                selection.filter_record_batch(&record_batch).unwrap(),
                expected,
                "{selection:?}"
            );
        }
    }

    async fn test_simple_attrs_filter<P: Parser>() {
        let otap_batch = to_otap_logs(vec![
            LogRecord::build()
                .event_name("1")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("b"))])
                .event_name("2")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("c"))])
                .event_name("3")
                .finish(),
        ]);

        let expected = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("b"))])
                .event_name("2")
                .finish(),
        ];

        let parser_result = P::parse("logs | where attributes[\"x\"] == \"b\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(otap_batch.clone()).await.unwrap();
        let result_otlp = otap_to_logs_data(result);
        pretty_assertions::assert_eq!(
            &result_otlp.resource_logs[0].scope_logs[0].log_records,
            &expected,
        );

        // test same filter where the literal is on the left and the attribute is on the right
        let parser_result = P::parse("logs | where \"b\" == attributes[\"x\"]").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(otap_batch.clone()).await.unwrap();
        let result_otlp = otap_to_logs_data(result);
        pretty_assertions::assert_eq!(
            &result_otlp.resource_logs[0].scope_logs[0].log_records,
            &expected,
        )
    }

    #[tokio::test]
    async fn test_simple_attrs_filter_kql_parser() {
        test_simple_attrs_filter::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_simple_attrs_filter_opl_parser() {
        test_simple_attrs_filter::<OplParser>().await;
    }

    #[tokio::test]
    async fn test_simple_filter_logs_body() {
        let input = vec![
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .event_name("1")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .event_name("2")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("world"))
                .event_name("3")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_int(418))
                .event_name("4")
                .finish(),
            LogRecord::build().event_name("5").finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .event_name("6")
                .finish(),
        ];

        let query = "logs | where body == \"hello\"";
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone(), input[1].clone(), input[5].clone()]
        );

        // ensure same result when body column ref on the right
        let query = "logs | where \"hello\" == body";
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone(), input[1].clone(), input[5].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_logs_body_is_null() {
        let input = vec![
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .event_name("1")
                .finish(),
            LogRecord::build().event_name("2").finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .event_name("3")
                .finish(),
            LogRecord::build().event_name("4").finish(),
        ];

        let query = "logs | where body == null";
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[1].clone(), input[3].clone()]
        );

        // ensure same result when body column ref on the right
        let query = "logs | where null == body";
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[1].clone(), input[3].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_logs_body_using_matches() {
        let input = vec![
            LogRecord::build()
                .body(AnyValue::new_string("hello world"))
                .event_name("1")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello arrow"))
                .event_name("2")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("world"))
                .event_name("3")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_int(418))
                .event_name("4")
                .finish(),
            LogRecord::build().event_name("5").finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .event_name("6")
                .finish(),
        ];

        let query = "logs | where matches(body, \"hello .*\")";
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone(), input[1].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_logs_body_using_matches_with_escape_sequences() {
        let input = vec![
            LogRecord::build()
                .body(AnyValue::new_string("hello 1"))
                .event_name("1")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello 12"))
                .event_name("2")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello world"))
                .event_name("3")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .event_name("6")
                .finish(),
        ];

        let query = r#"logs | where matches(body, "hello \\d$")"#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone()]
        );

        let query = r#"logs | where matches(body, "hello \\d+")"#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone(), input[1].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_logs_body_using_contains() {
        let input = vec![
            LogRecord::build()
                .body(AnyValue::new_string("hello world"))
                .event_name("1")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello arrow"))
                .event_name("2")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("world"))
                .event_name("3")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_int(418))
                .event_name("4")
                .finish(),
            LogRecord::build().event_name("5").finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .event_name("6")
                .finish(),
        ];

        let query = "logs | where contains(body, \"hello \")";
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone(), input[1].clone()]
        );

        // check it works w/ body on the right
        let query = "logs | where contains(\"hello world\", body)";
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone(), input[2].clone(), input[5].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_logs_by_body_using_expression() {
        let input = vec![
            LogRecord::build()
                .body(AnyValue::new_string("hello world"))
                .event_name("1")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello arrow"))
                .event_name("2")
                .finish(),
        ];

        let query = r#"logs | where replace(body, "hello", "bonjour") == "bonjour world""#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone()]
        );

        // check it works when the expressions on either side of predicate are flipped
        let query = r#"logs | where "bonjour world" == replace(body, "hello", "bonjour")"#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone()]
        );
    }

    async fn test_filter_text_contains<P: Parser>(
        q_event_name_contains_error: &str,
        q_1234_contains_event_name: &str,
        q_attrs_username_contains_y: &str,
        q_albert_contains_attrs_username: &str,
    ) {
        let log_records = vec![
            LogRecord::build()
                .event_name("error happen")
                .attributes(vec![KeyValue::new(
                    "username",
                    AnyValue::new_string("bert"),
                )])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("username", AnyValue::new_string("tim"))])
                .event_name("the error was caught")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "username",
                    AnyValue::new_string("terry"),
                )])
                .event_name("3")
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(
            q_event_name_contains_error,
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()]
        );

        // check we could specify the column on the right
        let result = exec_logs_pipeline::<P>(
            q_1234_contains_event_name,
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[2].clone()]
        );

        // also check we can filter by attributes using contains
        let result = exec_logs_pipeline::<P>(
            q_attrs_username_contains_y,
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[2].clone()],
        );

        // check that we could also specify the column on the right for attributes
        let result = exec_logs_pipeline::<P>(
            q_albert_contains_attrs_username,
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()],
        );
    }

    #[tokio::test]
    async fn test_filter_text_contains_kql() {
        test_filter_text_contains::<KqlParser>(
            r#"logs | where event_name contains "error""#,
            r#"logs | where "1234" contains event_name"#,
            r#"logs | where attributes["username"] contains "y""#,
            r#"logs | where "albert" contains attributes["username"]"#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_filter_text_contains_opl() {
        test_filter_text_contains::<OplParser>(
            r#"logs | where contains(event_name, "error")"#,
            r#"logs | where contains("1234", event_name)"#,
            r#"logs | where contains(attributes["username"], "y")"#,
            r#"logs | where contains("albert", attributes["username"])"#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_filter_contains_args_from_func_call_expr() {
        let log_records = vec![
            LogRecord::build()
                .event_name("error happen")
                .attributes(vec![
                    KeyValue::new("username", AnyValue::new_string("bort")),
                    KeyValue::new("email", AnyValue::new_string("foo@bar.co")),
                ])
                .finish(),
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("username", AnyValue::new_string("tim")),
                    KeyValue::new("email", AnyValue::new_string("hello@foo.com")),
                ])
                .event_name("the error was caught")
                .finish(),
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("username", AnyValue::new_string("terry")),
                    KeyValue::new("email", AnyValue::new_string("mail@foo.com")),
                ])
                .event_name("3")
                .finish(),
        ];

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where contains(concat(attributes[\"username\"], attributes[\"email\"]), \"e\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone(), log_records[2].clone()]
        );

        // test w/ scalar on the left too
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where contains(\"t\", substring(concat(attributes[\"username\"], attributes[\"email\"]), 0, 1))",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone(), log_records[2].clone()]
        );
    }

    async fn test_filter_text_contains_struct_cols<P: Parser>(q1: &str, q2: &str) {
        let input = LogsData {
            resource_logs: vec![
                ResourceLogs {
                    schema_url: "version1".into(),
                    resource: Some(Resource {
                        attributes: vec![KeyValue::new("x", AnyValue::new_string("a"))],
                        ..Default::default()
                    }),
                    scope_logs: vec![ScopeLogs {
                        scope: Some(InstrumentationScope::default()),
                        log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                        ..Default::default()
                    }],
                },
                ResourceLogs {
                    schema_url: "experimental".into(),
                    resource: Some(Resource {
                        attributes: vec![KeyValue::new("x", AnyValue::new_string("b"))],
                        ..Default::default()
                    }),
                    scope_logs: vec![ScopeLogs {
                        scope: Some(InstrumentationScope::default()),
                        log_records: vec![LogRecord::build().event_name("r2.e1").finish()],
                        ..Default::default()
                    }],
                },
            ],
        };

        let result = exec_logs_pipeline::<P>(q1, input.clone()).await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![input.resource_logs[0].clone()],
            }
        );

        // test same as above, but with literal contains the column value
        let result = exec_logs_pipeline::<P>(q2, input.clone()).await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![input.resource_logs[1].clone()],
            }
        );
    }

    #[tokio::test]
    async fn test_filter_text_contains_struct_cols_kql() {
        test_filter_text_contains_struct_cols::<KqlParser>(
            r#"logs | where resource.schema_url contains "version""#,
            r#"logs | where "experimental version" contains resource.schema_url"#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_filter_text_contains_struct_cols_opl() {
        test_filter_text_contains_struct_cols::<OplParser>(
            r#"logs | where contains(resource.schema_url, "version")"#,
            r#"logs | where contains("experimental version", resource.schema_url)"#,
        )
        .await;
    }

    #[tokio::test]
    async fn filter_contains_where_haystack_is_expression() {
        let log_records = vec![
            LogRecord::build()
                .event_name("hello")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("hello"))])
                .finish(),
            LogRecord::build()
                .event_name("bonjour")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("bonjour"))])
                .finish(),
            LogRecord::build()
                .event_name("HI")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("HI"))])
                .finish(),
        ];
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where contains(lower_case(attributes[\"x\"]), \"h\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where contains(lower_case(event_name), \"h\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_event_name_using_starts_with_opl() {
        let input = vec![
            LogRecord::build().event_name("hello world").finish(),
            LogRecord::build().event_name("hello arrow").finish(),
            LogRecord::build().event_name("world hello").finish(),
            LogRecord::build().finish(),
            LogRecord::build().event_name("hello").finish(),
        ];

        let query = r#"logs | where starts_with(event_name, "hello")"#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone(), input[1].clone(), input[4].clone()]
        );

        // column on the right
        let query = r#"logs | where starts_with("hello world", event_name)"#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone(), input[4].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_event_name_using_ends_with_opl() {
        let input = vec![
            LogRecord::build().event_name("hello world").finish(),
            LogRecord::build().event_name("goodbye world").finish(),
            LogRecord::build().event_name("hello arrow").finish(),
            LogRecord::build().finish(),
            LogRecord::build().event_name("world").finish(),
        ];

        let query = r#"logs | where ends_with(event_name, "world")"#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone(), input[1].clone(), input[4].clone()]
        );

        // column on the right
        let query = r#"logs | where ends_with("hello world", event_name)"#;
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(input.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[input[0].clone(), input[4].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_attrs_using_starts_with_opl() {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "username",
                    AnyValue::new_string("albert"),
                )])
                .event_name("1")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "username",
                    AnyValue::new_string("alice"),
                )])
                .event_name("2")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("username", AnyValue::new_string("bob"))])
                .event_name("3")
                .finish(),
        ];

        let query = r#"logs | where starts_with(attributes["username"], "al")"#;
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_attrs_using_ends_with_opl() {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "filename",
                    AnyValue::new_string("report.pdf"),
                )])
                .event_name("1")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "filename",
                    AnyValue::new_string("notes.pdf"),
                )])
                .event_name("2")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "filename",
                    AnyValue::new_string("README.md"),
                )])
                .event_name("3")
                .finish(),
        ];

        let query = r#"logs | where ends_with(attributes["filename"], ".pdf")"#;
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()]
        );
    }

    async fn test_filter_matches_regex<P: Parser>(q1: &str, q2: &str) {
        let log_records = vec![
            LogRecord::build()
                .event_name("error happen")
                .attributes(vec![KeyValue::new(
                    "username",
                    AnyValue::new_string("bert"),
                )])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("username", AnyValue::new_string("tim"))])
                .event_name("the error was caught")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "username",
                    AnyValue::new_string("terry"),
                )])
                .event_name("3")
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(q1, to_logs_data(log_records.clone())).await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()]
        );

        // also check we can filter by attributes using matches/regex
        let result = exec_logs_pipeline::<P>(q2, to_logs_data(log_records.clone())).await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone(), log_records[2].clone()],
        );
    }

    #[tokio::test]
    async fn test_filter_matches_regex_kql() {
        test_filter_matches_regex::<KqlParser>(
            r#"logs | where event_name matches regex "^err.*""#,
            r#"logs | where attributes["username"] matches regex "^t.*""#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_filter_matches_regex_opl() {
        test_filter_matches_regex::<OplParser>(
            r#"logs | where matches(event_name, "^err.*")"#,
            r#"logs | where matches(attributes["username"], "^t.*")"#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_filter_matches_regex_opl_regex_literal() {
        test_filter_matches_regex::<OplParser>(
            r#"logs | where matches(event_name, r"^err.*")"#,
            r#"logs | where matches(attributes["username"], r"^t.*")"#,
        )
        .await;
    }

    #[tokio::test]
    async fn filter_matches_where_haystack_is_expression() {
        let log_records = vec![
            LogRecord::build()
                .event_name("hello")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("hello"))])
                .finish(),
            LogRecord::build()
                .event_name("bonjour")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("bonjour"))])
                .finish(),
            LogRecord::build()
                .event_name("HI")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("HI"))])
                .finish(),
        ];
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where matches(lower_case(attributes[\"x\"]), \"h.*\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where matches(lower_case(event_name), \"h.*\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );
    }

    async fn test_filter_text_matches_regex_struct_cols<P: Parser>(q1: &str) {
        let input = LogsData {
            resource_logs: vec![
                ResourceLogs {
                    schema_url: "version1".into(),
                    resource: Some(Resource {
                        attributes: vec![KeyValue::new("x", AnyValue::new_string("a"))],
                        ..Default::default()
                    }),
                    scope_logs: vec![ScopeLogs {
                        scope: Some(InstrumentationScope::default()),
                        log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                        ..Default::default()
                    }],
                },
                ResourceLogs {
                    schema_url: "experimental".into(),
                    resource: Some(Resource {
                        attributes: vec![KeyValue::new("x", AnyValue::new_string("b"))],
                        ..Default::default()
                    }),
                    scope_logs: vec![ScopeLogs {
                        scope: Some(InstrumentationScope::default()),
                        log_records: vec![LogRecord::build().event_name("r2.e1").finish()],
                        ..Default::default()
                    }],
                },
            ],
        };

        let result = exec_logs_pipeline::<P>(q1, input.clone()).await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![input.resource_logs[0].clone()],
            }
        );
    }

    #[tokio::test]
    async fn test_filter_text_matches_regex_struct_cols_kql() {
        test_filter_text_matches_regex_struct_cols::<KqlParser>(
            r#"logs | where resource.schema_url matches regex "v.*1""#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_filter_text_matches_regex_struct_cols_opl() {
        test_filter_text_matches_regex_struct_cols::<OplParser>(
            r#"logs | where matches(resource.schema_url, "v.*1")"#,
        )
        .await;
    }

    async fn test_filter_by_resources<P: Parser>() {
        let input = LogsData {
            resource_logs: vec![
                ResourceLogs {
                    schema_url: "schema1".into(),
                    resource: Some(Resource {
                        attributes: vec![KeyValue::new("x", AnyValue::new_string("a"))],
                        ..Default::default()
                    }),
                    scope_logs: vec![ScopeLogs {
                        scope: Some(InstrumentationScope::default()),
                        log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                        ..Default::default()
                    }],
                },
                ResourceLogs {
                    schema_url: "schema2".into(),
                    resource: Some(Resource {
                        attributes: vec![KeyValue::new("x", AnyValue::new_string("b"))],
                        ..Default::default()
                    }),
                    scope_logs: vec![ScopeLogs {
                        scope: Some(InstrumentationScope::default()),
                        log_records: vec![LogRecord::build().event_name("r2.e1").finish()],
                        ..Default::default()
                    }],
                },
            ],
        };

        // test filter by resource properties
        let result = exec_logs_pipeline::<P>(
            "logs | where resource.schema_url == \"schema1\"",
            input.clone(),
        )
        .await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![input.resource_logs[0].clone()],
            }
        );

        // test same as above, but with the literal on the right
        let result = exec_logs_pipeline::<P>(
            "logs | where \"schema2\" == resource.schema_url",
            input.clone(),
        )
        .await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![input.resource_logs[1].clone()],
            }
        );

        // test filter by resource attributes
        let result = exec_logs_pipeline::<P>(
            "logs | where resource.attributes[\"x\"] == \"a\"",
            input.clone(),
        )
        .await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![input.resource_logs[0].clone()],
            }
        );
    }

    #[tokio::test]
    async fn test_filter_by_resources_kql_parser() {
        test_filter_by_resources::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_by_resources_opl_parser() {
        test_filter_by_resources::<OplParser>().await;
    }

    async fn test_simple_filter_traces<P: Parser>() {
        let spans = vec![
            Span::build()
                .name("span1")
                .attributes(vec![KeyValue::new("key", AnyValue::new_string("val1"))])
                .events(vec![
                    Event::build()
                        .name("event1.1")
                        .attributes(vec![KeyValue::new("key2", AnyValue::new_string("val2"))])
                        .finish(),
                ])
                .links(vec![
                    Link::build()
                        .trace_id(vec![11; 16])
                        .span_id(vec![11; 8])
                        .attributes(vec![KeyValue::new("key2", AnyValue::new_string("val2"))])
                        .finish(),
                ])
                .finish(),
            Span::build()
                .name("span2")
                .trace_id(vec![2; 16])
                .span_id(vec![2; 8])
                .status(Status::default())
                .attributes(vec![KeyValue::new("key", AnyValue::new_string("val2"))])
                .events(vec![
                    Event::build()
                        .name("event2.1")
                        .attributes(vec![
                            KeyValue::new("key2", AnyValue::new_string("val2")),
                            KeyValue::new("key3", AnyValue::new_string("val2")),
                        ])
                        .finish(),
                    Event::build()
                        .attributes(vec![KeyValue::new("key2", AnyValue::new_string("val2"))])
                        .name("event2.2")
                        .finish(),
                ])
                .links(vec![
                    Link::build()
                        .trace_id(vec![21; 16])
                        .span_id(vec![21; 8])
                        .attributes(vec![
                            KeyValue::new("key2", AnyValue::new_string("val2")),
                            KeyValue::new("key3", AnyValue::new_string("val2")),
                        ])
                        .finish(),
                    Link::build()
                        .trace_id(vec![22; 16])
                        .span_id(vec![22; 8])
                        .attributes(vec![KeyValue::new("key2", AnyValue::new_string("val2"))])
                        .finish(),
                ])
                .finish(),
            Span::build()
                .name("span3")
                .attributes(vec![KeyValue::new("key", AnyValue::new_string("val3"))])
                .events(vec![
                    Event::build()
                        .name("event3.1")
                        .attributes(vec![
                            KeyValue::new("key2", AnyValue::new_string("val2")),
                            KeyValue::new("key3", AnyValue::new_string("val2")),
                            KeyValue::new("key2", AnyValue::new_string("val2")),
                            KeyValue::new("key3", AnyValue::new_string("val2")),
                        ])
                        .finish(),
                    Event::build().name("event3.2").finish(),
                    Event::build().name("event3.2").finish(),
                ])
                .links(vec![
                    Link::build()
                        .trace_id(vec![31; 16])
                        .span_id(vec![31; 8])
                        .finish(),
                    Link::build()
                        .trace_id(vec![32; 16])
                        .span_id(vec![32; 8])
                        .attributes(vec![
                            KeyValue::new("key2", AnyValue::new_string("val2")),
                            KeyValue::new("key3", AnyValue::new_string("val2")),
                            KeyValue::new("key2", AnyValue::new_string("val2")),
                            KeyValue::new("key3", AnyValue::new_string("val2")),
                        ])
                        .finish(),
                    Link::build()
                        .trace_id(vec![33; 16])
                        .span_id(vec![33; 8])
                        .finish(),
                ])
                .finish(),
        ];

        let input = to_otap_traces(spans.clone());
        let parser_result = P::parse("traces | where name == \"span2\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(input).await.unwrap();

        // assert everything got filtered to the right size
        let result_spans = result.get(ArrowPayloadType::Spans).unwrap();
        assert_eq!(result_spans.num_rows(), 1);

        let span_attrs = result.get(ArrowPayloadType::SpanAttrs).unwrap();
        assert_eq!(span_attrs.num_rows(), 1);

        let span_events = result.get(ArrowPayloadType::SpanEvents).unwrap();
        assert_eq!(span_events.num_rows(), 2);

        let span_links = result.get(ArrowPayloadType::SpanLinks).unwrap();
        assert_eq!(span_links.num_rows(), 2);

        let span_link_attrs = result.get(ArrowPayloadType::SpanLinkAttrs).unwrap();
        assert_eq!(span_link_attrs.num_rows(), 3);

        let span_event_attrs = result.get(ArrowPayloadType::SpanEventAttrs).unwrap();
        assert_eq!(span_event_attrs.num_rows(), 3);

        let traces_data = otap_to_traces_data(result);
        assert_eq!(traces_data.resource_spans.len(), 1);
        assert_eq!(traces_data.resource_spans[0].scope_spans.len(), 1);
        pretty_assertions::assert_eq!(
            &traces_data.resource_spans[0].scope_spans[0].spans,
            &[spans[1].clone()]
        )
    }

    #[tokio::test]
    async fn test_simple_filter_traces_kql_parser() {
        test_simple_filter_traces::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_simple_filter_traces_opl_parser() {
        test_simple_filter_traces::<OplParser>().await;
    }

    async fn test_filter_traces_by_attrs<P: Parser>() {
        let spans = vec![
            Span::build()
                .name("span1")
                .trace_id(vec![1; 16])
                .span_id(vec![1; 8])
                .attributes(vec![KeyValue::new("key", AnyValue::new_string("val1"))])
                .status(Status::default())
                .finish(),
            Span::build()
                .name("span2")
                .trace_id(vec![2; 16])
                .span_id(vec![2; 8])
                .status(Status::default())
                .attributes(vec![KeyValue::new("key", AnyValue::new_string("val2"))])
                .finish(),
        ];

        let input = to_otap_traces(spans.clone());
        let parser_result = P::parse("traces | where attributes[\"key\"] == \"val2\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(input).await.unwrap();

        let traces_data = otap_to_traces_data(result);
        assert_eq!(traces_data.resource_spans.len(), 1);
        assert_eq!(traces_data.resource_spans[0].scope_spans.len(), 1);
        pretty_assertions::assert_eq!(
            &traces_data.resource_spans[0].scope_spans[0].spans,
            &[spans[1].clone()]
        )
    }

    #[tokio::test]
    async fn test_filter_traces_by_attrs_kql_parser() {
        test_filter_traces_by_attrs::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_traces_by_attrs_opl_parser() {
        test_filter_traces_by_attrs::<OplParser>().await;
    }

    async fn test_simple_filter_metrics<P: Parser>() {
        let metrics = vec![
            Metric::build()
                .name("metric1")
                .data_gauge(Gauge {
                    data_points: vec![
                        NumberDataPoint::build()
                            .time_unix_nano(1000u64)
                            .attributes(vec![KeyValue::new("key", AnyValue::new_string("val1"))])
                            .exemplars(vec![
                                Exemplar::build()
                                    .time_unix_nano(100u64)
                                    .trace_id(vec![1; 16])
                                    .filtered_attributes(vec![KeyValue::new(
                                        "key",
                                        AnyValue::new_string("val2"),
                                    )])
                                    .finish(),
                            ])
                            .finish(),
                    ],
                })
                .metadata(vec![KeyValue::new("key", AnyValue::new_string("val"))])
                .finish(),
            Metric::build()
                .name("metric2")
                .data_gauge(Gauge {
                    data_points: vec![
                        NumberDataPoint::build()
                            .time_unix_nano(2000u64)
                            .attributes(vec![KeyValue::new("key", AnyValue::new_string("val2"))])
                            .exemplars(vec![
                                Exemplar::build()
                                    .time_unix_nano(200u64)
                                    .trace_id(vec![2; 16])
                                    .filtered_attributes(vec![KeyValue::new(
                                        "key",
                                        AnyValue::new_string("val2"),
                                    )])
                                    .finish(),
                            ])
                            .finish(),
                    ],
                })
                .metadata(vec![KeyValue::new("key", AnyValue::new_string("val"))])
                .finish(),
            Metric::build()
                .name("metric1")
                .data_histogram(Histogram {
                    data_points: vec![
                        HistogramDataPoint::build()
                            .time_unix_nano(3000u64)
                            .attributes(vec![KeyValue::new("key", AnyValue::new_string("val1"))])
                            .exemplars(vec![
                                Exemplar::build()
                                    .time_unix_nano(300u64)
                                    .trace_id(vec![1; 16])
                                    .filtered_attributes(vec![KeyValue::new(
                                        "key",
                                        AnyValue::new_string("val2"),
                                    )])
                                    .finish(),
                            ])
                            .finish(),
                    ],
                    aggregation_temporality: 0,
                })
                .metadata(vec![KeyValue::new("key", AnyValue::new_string("val"))])
                .finish(),
            Metric::build()
                .name("metric2")
                .data_histogram(Histogram {
                    data_points: vec![
                        HistogramDataPoint::build()
                            .time_unix_nano(4000u64)
                            .attributes(vec![KeyValue::new("key", AnyValue::new_string("val2"))])
                            .exemplars(vec![
                                Exemplar::build()
                                    .time_unix_nano(400u64)
                                    .trace_id(vec![2; 16])
                                    .filtered_attributes(vec![KeyValue::new(
                                        "key",
                                        AnyValue::new_string("val2"),
                                    )])
                                    .finish(),
                            ])
                            .finish(),
                    ],
                    aggregation_temporality: 0,
                })
                .metadata(vec![KeyValue::new("key", AnyValue::new_string("val"))])
                .finish(),
            Metric::build()
                .name("metric1")
                .data_exponential_histogram(ExponentialHistogram {
                    data_points: vec![
                        ExponentialHistogramDataPoint::build()
                            .time_unix_nano(5000u64)
                            .attributes(vec![KeyValue::new("key", AnyValue::new_string("val1"))])
                            .exemplars(vec![
                                Exemplar::build()
                                    .time_unix_nano(500u64)
                                    .trace_id(vec![1; 16])
                                    .filtered_attributes(vec![KeyValue::new(
                                        "key",
                                        AnyValue::new_string("val1"),
                                    )])
                                    .finish(),
                            ])
                            .positive(Buckets::default())
                            .negative(Buckets::default())
                            .finish(),
                    ],
                    aggregation_temporality: 0,
                })
                .metadata(vec![KeyValue::new("key", AnyValue::new_string("val"))])
                .finish(),
            Metric::build()
                .name("metric2")
                .data_exponential_histogram(ExponentialHistogram {
                    data_points: vec![
                        ExponentialHistogramDataPoint::build()
                            .time_unix_nano(6000u64)
                            .attributes(vec![KeyValue::new("key", AnyValue::new_string("val2"))])
                            .exemplars(vec![
                                Exemplar::build()
                                    .time_unix_nano(600u64)
                                    .trace_id(vec![2; 16])
                                    .filtered_attributes(vec![KeyValue::new(
                                        "key",
                                        AnyValue::new_string("val2"),
                                    )])
                                    .finish(),
                            ])
                            .finish(),
                    ],
                    aggregation_temporality: 0,
                })
                .metadata(vec![KeyValue::new("key", AnyValue::new_string("val"))])
                .finish(),
            Metric::build()
                .name("metric1")
                .data_summary(Summary {
                    data_points: vec![
                        SummaryDataPoint::build()
                            .time_unix_nano(7000u64)
                            .attributes(vec![KeyValue::new("key", AnyValue::new_string("val1"))])
                            .finish(),
                    ],
                })
                .metadata(vec![KeyValue::new("key", AnyValue::new_string("val"))])
                .finish(),
            Metric::build()
                .name("metric2")
                .data_summary(Summary {
                    data_points: vec![
                        SummaryDataPoint::build()
                            .time_unix_nano(8000u64)
                            .attributes(vec![KeyValue::new("key", AnyValue::new_string("val2"))])
                            .finish(),
                    ],
                })
                .metadata(vec![KeyValue::new("key", AnyValue::new_string("val"))])
                .finish(),
        ];

        let input = to_otap_metrics(metrics.clone());
        let parser_result = P::parse("metrics | where name == \"metric1\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(input).await.unwrap();

        // assert everything got filtered to the right size
        let result_metrics = result.get(ArrowPayloadType::UnivariateMetrics).unwrap();
        assert_eq!(result_metrics.num_rows(), 4);

        let attrs = result.get(ArrowPayloadType::MetricAttrs).unwrap();
        assert_eq!(attrs.num_rows(), 4);

        let number_dps = result.get(ArrowPayloadType::NumberDataPoints).unwrap();
        assert_eq!(number_dps.num_rows(), 1);

        let number_dp_attrs = result.get(ArrowPayloadType::NumberDpAttrs).unwrap();
        assert_eq!(number_dp_attrs.num_rows(), 1);

        let number_dp_exemplars = result.get(ArrowPayloadType::NumberDpExemplars).unwrap();
        assert_eq!(number_dp_exemplars.num_rows(), 1);

        let number_dp_exemplar_attrs = result.get(ArrowPayloadType::NumberDpExemplarAttrs).unwrap();
        assert_eq!(number_dp_exemplar_attrs.num_rows(), 1);

        let hist_dps = result.get(ArrowPayloadType::HistogramDataPoints).unwrap();
        assert_eq!(hist_dps.num_rows(), 1);

        let hist_dp_attrs = result.get(ArrowPayloadType::HistogramDpAttrs).unwrap();
        assert_eq!(hist_dp_attrs.num_rows(), 1);

        let hist_dp_exemplars = result.get(ArrowPayloadType::HistogramDpExemplars).unwrap();
        assert_eq!(hist_dp_exemplars.num_rows(), 1);

        let hist_dp_exemplar_attrs = result
            .get(ArrowPayloadType::HistogramDpExemplarAttrs)
            .unwrap();
        assert_eq!(hist_dp_exemplar_attrs.num_rows(), 1);

        let exp_hist_dps = result
            .get(ArrowPayloadType::ExpHistogramDataPoints)
            .unwrap();
        assert_eq!(exp_hist_dps.num_rows(), 1);

        let exp_hist_dp_attrs = result.get(ArrowPayloadType::ExpHistogramDpAttrs).unwrap();
        assert_eq!(exp_hist_dp_attrs.num_rows(), 1);

        let exp_hist_dp_exemplars = result
            .get(ArrowPayloadType::ExpHistogramDpExemplars)
            .unwrap();
        assert_eq!(exp_hist_dp_exemplars.num_rows(), 1);

        let exp_hist_dp_exemplar_attrs = result
            .get(ArrowPayloadType::ExpHistogramDpExemplarAttrs)
            .unwrap();
        assert_eq!(exp_hist_dp_exemplar_attrs.num_rows(), 1);

        let summary_dps = result.get(ArrowPayloadType::SummaryDataPoints).unwrap();
        assert_eq!(summary_dps.num_rows(), 1);

        let summary_dp_attrs = result.get(ArrowPayloadType::SummaryDpAttrs).unwrap();
        assert_eq!(summary_dp_attrs.num_rows(), 1);

        let metrics_data = otap_to_metrics_data(result);
        assert_eq!(metrics_data.resource_metrics.len(), 1);
        assert_eq!(metrics_data.resource_metrics[0].scope_metrics.len(), 1);
        pretty_assertions::assert_eq!(
            &metrics_data.resource_metrics[0].scope_metrics[0].metrics,
            &[
                metrics[0].clone(),
                metrics[2].clone(),
                metrics[4].clone(),
                metrics[6].clone()
            ]
        )
    }

    #[tokio::test]
    async fn test_simple_filter_metrics_kql_parser() {
        test_simple_filter_metrics::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_simple_filter_metrics_opl_parser() {
        test_simple_filter_metrics::<OplParser>().await;
    }

    async fn test_filter_metrics_by_attrs<P: Parser>() {
        let metrics = vec![
            Metric::build()
                .name("metric1")
                .data_gauge(Gauge {
                    data_points: Vec::default(),
                })
                .metadata(vec![KeyValue::new("key", AnyValue::new_string("val1"))])
                .finish(),
            Metric::build()
                .name("metric2")
                .data_gauge(Gauge {
                    data_points: Vec::default(),
                })
                .metadata(vec![KeyValue::new("key", AnyValue::new_string("val2"))])
                .finish(),
        ];

        let input = to_otap_metrics(metrics.clone());
        let parser_result = P::parse("metrics | where attributes[\"key\"] == \"val1\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(input).await.unwrap();

        let metrics_data = otap_to_metrics_data(result);
        assert_eq!(metrics_data.resource_metrics.len(), 1);
        assert_eq!(metrics_data.resource_metrics[0].scope_metrics.len(), 1);
        pretty_assertions::assert_eq!(
            &metrics_data.resource_metrics[0].scope_metrics[0].metrics,
            &[metrics[0].clone(),]
        )
    }

    #[tokio::test]
    async fn test_filter_metrics_by_attrs_kql_parser() {
        test_filter_metrics_by_attrs::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_metrics_by_attrs_opl_parser() {
        test_filter_metrics_by_attrs::<OplParser>().await;
    }

    async fn test_removes_child_record_batch_if_parent_fully_filtered_out<P: Parser>() {
        let spans = vec![
            Span::build()
                .name("span1")
                .attributes(vec![KeyValue::new("key", AnyValue::new_string("val1"))])
                .finish(),
            Span::build()
                .name("span2")
                .trace_id(vec![2; 16])
                .span_id(vec![2; 8])
                .status(Status::default())
                .attributes(vec![KeyValue::new("key", AnyValue::new_string("val2"))])
                .events(vec![
                    Event::build()
                        .name("event2.1")
                        .attributes(vec![
                            KeyValue::new("key2", AnyValue::new_string("val2")),
                            KeyValue::new("key3", AnyValue::new_string("val2")),
                        ])
                        .finish(),
                    Event::build()
                        .attributes(vec![KeyValue::new("key2", AnyValue::new_string("val2"))])
                        .name("event2.2")
                        .finish(),
                ])
                .finish(),
        ];

        let input = to_otap_traces(spans.clone());
        let parser_result = P::parse("traces | where name == \"span1\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(input).await.unwrap();

        // since we've filtered for span1, which has no events, the event and event attrs batches
        // should no longer be present
        assert!(result.get(ArrowPayloadType::SpanEvents).is_none());
        assert!(result.get(ArrowPayloadType::SpanEventAttrs).is_none())
    }

    #[tokio::test]
    async fn test_removes_child_record_batch_if_parent_fully_filtered_out_kql_parser() {
        test_removes_child_record_batch_if_parent_fully_filtered_out::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_removes_child_record_batch_if_parent_fully_filtered_out_opl_parser() {
        test_removes_child_record_batch_if_parent_fully_filtered_out::<OplParser>().await;
    }

    async fn test_filter_by_scope<P: Parser>() {
        let scope_logs = vec![
            ScopeLogs {
                scope: Some(
                    InstrumentationScope::build()
                        .name("name1")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                        .finish(),
                ),
                log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                ..Default::default()
            },
            ScopeLogs {
                scope: Some(
                    InstrumentationScope::build()
                        .name("name2")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("b"))])
                        .finish(),
                ),
                log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                ..Default::default()
            },
        ];

        let input = LogsData {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource::default()),
                scope_logs: scope_logs.clone(),
                ..Default::default()
            }],
        };

        // test filter by resource properties
        let result = exec_logs_pipeline::<P>(
            "logs | where instrumentation_scope.name == \"name1\"",
            input.clone(),
        )
        .await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![ResourceLogs {
                    resource: Some(Resource::default()),
                    scope_logs: vec![scope_logs[0].clone()],
                    ..Default::default()
                }],
            }
        );

        // test same as above, but with the literal on the right
        let result = exec_logs_pipeline::<P>(
            "logs | where \"name2\" == instrumentation_scope.name",
            input.clone(),
        )
        .await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![ResourceLogs {
                    resource: Some(Resource::default()),
                    scope_logs: vec![scope_logs[1].clone()],
                    ..Default::default()
                }],
            }
        );

        // test filter by resource attributes
        let result = exec_logs_pipeline::<P>(
            "logs | where instrumentation_scope.attributes[\"x\"] == \"a\"",
            input.clone(),
        )
        .await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![ResourceLogs {
                    resource: Some(Resource::default()),
                    scope_logs: vec![scope_logs[0].clone()],
                    ..Default::default()
                }],
            }
        );
    }

    #[tokio::test]
    async fn test_filter_by_scope_kql_parser() {
        test_filter_by_scope::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_by_scope_opl_parser() {
        test_filter_by_scope::<OplParser>().await;
    }

    async fn test_filter_with_and<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("d")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .severity_text("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("e")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .severity_text("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("c")),
                    KeyValue::new("y", AnyValue::new_string("f")),
                ])
                .finish(),
        ];
        let otap_batch = to_otap_logs(log_records.clone());

        // check simple filter "and" properties
        let parser_result =
            P::parse("logs | where severity_text == \"ERROR\" and event_name == \"2\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(otap_batch.clone()).await.unwrap();
        let result_otlp = otap_to_logs_data(result);
        pretty_assertions::assert_eq!(
            &result_otlp.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone()],
        );

        // check simple filter "and" with mixed attributes and properties
        let parser_result =
            P::parse("logs | where severity_text == \"ERROR\" and attributes[\"x\"] == \"c\"")
                .unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(otap_batch.clone()).await.unwrap();
        let result_otlp = otap_to_logs_data(result);
        pretty_assertions::assert_eq!(
            &result_otlp.resource_logs[0].scope_logs[0].log_records,
            &[log_records[2].clone()],
        );

        // check simple filter "and" two attributes
        let parser_result =
            P::parse("logs | where attributes[\"y\"] == \"d\" and attributes[\"x\"] == \"a\"")
                .unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(otap_batch.clone()).await.unwrap();
        let result_otlp = otap_to_logs_data(result);
        pretty_assertions::assert_eq!(
            &result_otlp.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()],
        );
    }

    #[tokio::test]
    async fn test_filter_with_and_kql_parser() {
        test_filter_with_and::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_with_and_opl_parser() {
        test_filter_with_and::<OplParser>().await;
    }

    async fn test_filter_with_or<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("INFO")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("d")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .severity_text("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("e")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .severity_text("DEBUG")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("c")),
                    KeyValue::new("y", AnyValue::new_string("f")),
                ])
                .finish(),
        ];
        let otap_batch = to_otap_logs(log_records.clone());

        // check simple filter "or" with properties predicates
        let parser_result =
            P::parse("logs | where severity_text == \"INFO\" or severity_text == \"ERROR\"")
                .unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(otap_batch.clone()).await.unwrap();
        let result_otlp = otap_to_logs_data(result);
        pretty_assertions::assert_eq!(
            &result_otlp.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()],
        );

        // check simple filter "or" with mixed attributes/properties predicates
        let parser_result =
            P::parse("logs | where severity_text == \"ERROR\" or attributes[\"x\"] == \"c\"")
                .unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(otap_batch.clone()).await.unwrap();
        let result_otlp = otap_to_logs_data(result);
        pretty_assertions::assert_eq!(
            &result_otlp.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone(), log_records[2].clone()],
        );

        // check simple filter "or" two attributes predicates
        let parser_result =
            P::parse("logs | where attributes[\"x\"] == \"a\" or attributes[\"y\"] == \"e\"")
                .unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(otap_batch.clone()).await.unwrap();
        let result_otlp = otap_to_logs_data(result);
        pretty_assertions::assert_eq!(
            &result_otlp.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()],
        );
    }

    #[tokio::test]
    async fn test_filter_with_or_kql_parser() {
        test_filter_with_or::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_with_or_opl_parser() {
        test_filter_with_or::<OplParser>().await;
    }

    /// Scenario: when left-side of OR expression will execute with data scope of attributes
    /// and some rows that pass the predicate on right-side do not have such attributes
    /// Guarantees: we correctly return rows on the RHS that pass this predicate (or the inverse
    /// of the expected results in the case where the case where the overall predicate is inverted)
    #[tokio::test]
    async fn test_filter_attr_or_record_some_rows_no_attrs() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("INFO")
                .attributes(vec![])
                .finish(),
            LogRecord::build()
                .event_name("1")
                .severity_text("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("z", AnyValue::new_int(4)),
                ])
                .finish(),
        ];

        let result = exec_logs_pipeline::<OplParser>(
            r#"logs | where attributes["z"] + 1 > 0 or severity_text == "INFO""#,
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()],
        );

        let result = exec_logs_pipeline::<OplParser>(
            r#"logs | where not(attributes["z"] + 1 > 0 or severity_text == "ERROR")"#,
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()],
        );
    }

    async fn test_filter_with_not<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("INFO")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("d")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .severity_text("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("e")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .severity_text("DEBUG")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("c")),
                    KeyValue::new("y", AnyValue::new_string("f")),
                ])
                .finish(),
        ];

        // check simple filter "not" with properties predicate
        let result = exec_logs_pipeline::<P>(
            "logs | where not(severity_text == \"INFO\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone(), log_records[2].clone()],
        );

        // check simple filter "not" with attributes predicate
        let result = exec_logs_pipeline::<P>(
            "logs | where not(attributes[\"x\"] == \"b\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()],
        );
    }

    #[tokio::test]
    async fn test_filter_with_not_kql_parser() {
        test_filter_with_not::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_with_not_opl_parser() {
        test_filter_with_not::<OplParser>().await;
    }

    async fn test_filter_not_and<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("INFO")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("d")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .severity_text("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("e")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .severity_text("DEBUG")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("c")),
                    KeyValue::new("y", AnyValue::new_string("f")),
                ])
                .finish(),
        ];

        // check simple inverted "and" filter with properties predicates
        let result = exec_logs_pipeline::<P>(
            "logs | where not(severity_text == \"INFO\" and event_name == \"1\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone(), log_records[2].clone()],
        );

        // check simple inverted "and" filter with attributes predicates
        let result = exec_logs_pipeline::<P>(
            "logs | where not(attributes[\"x\"] == \"b\" and attributes[\"y\"] == \"e\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()],
        );

        // check simple inverted "and" filter with mixed attributes & properties predicates
        let result = exec_logs_pipeline::<P>(
            "logs | where not(attributes[\"x\"] == \"c\" and severity_text == \"DEBUG\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()],
        );

        // check that the inverted "and" produces all matches when one side has no matches and each
        // side of the "and" is from different data sources. This will be planned with a short
        // circuit strategy and we want to ensure the value produced by is properly inverted
        let result = exec_logs_pipeline::<P>(
            "logs | where not(severity_text == \"TRACE\" and attributes[\"x\"] == \"a\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[
                log_records[0].clone(),
                log_records[1].clone(),
                log_records[2].clone()
            ],
        );

        // same test case as above - but now with double not, so no records should pass filter
        let result = exec_logs_pipeline::<P>(
            "logs | where not(not(severity_text == \"TRACE\" and attributes[\"x\"] == \"a\"))",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(result.resource_logs.len(), 0);
    }

    #[tokio::test]
    async fn test_filter_not_and_kql_parser() {
        test_filter_not_and::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_not_and_opl_parser() {
        test_filter_not_and::<OplParser>().await;
    }

    async fn test_filter_not_or<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("INFO")
                .severity_number(9i32)
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("d")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .severity_text("ERROR")
                .severity_number(17i32)
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("e")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .severity_text("DEBUG")
                .severity_number(5i32)
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("c")),
                    KeyValue::new("y", AnyValue::new_string("f")),
                ])
                .finish(),
        ];

        // check simple inverted "or" filter with properties predicates
        let result = exec_logs_pipeline::<P>(
            "logs | where not(severity_text == \"INFO\" or event_name == \"2\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[2].clone()],
        );

        // check simple inverted "or" filter with attributes predicates
        let result = exec_logs_pipeline::<P>(
            "logs | where not(attributes[\"x\"] == \"b\" or attributes[\"y\"] == \"f\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()],
        );

        // check simple inverted "or" filter with mixed attributes & properties predicates
        let result = exec_logs_pipeline::<P>(
            "logs | where not(attributes[\"x\"] == \"c\" or severity_text == \"INFO\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone()],
        );

        // check that the inverted "or" produces all matches when one side has is all true and each
        // side of the "or" is from different data sources. This will be planned with a short
        // circuit strategy and we want to ensure the value produced by is properly inverted
        let result = exec_logs_pipeline::<P>(
            "logs | where not(severity_number > 0 or attributes[\"x\"] == \"a\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(result.resource_logs.len(), 0);

        // same test case as above but now with double not - so all rows should be returned
        let result = exec_logs_pipeline::<P>(
            "logs | where not(not(severity_number > 0 or attributes[\"x\"] == \"a\"))",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[
                log_records[0].clone(),
                log_records[1].clone(),
                log_records[2].clone()
            ],
        );
    }

    #[tokio::test]
    async fn test_filter_not_or_kql_parser() {
        test_filter_not_or::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_not_or_opl_parser() {
        test_filter_not_or::<OplParser>().await;
    }

    async fn test_filter_with_nulls<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("INFO")
                .finish(),
            LogRecord::build()
                .event_name("2")
                .severity_text("ERROR")
                .finish(),
            LogRecord::build()
                .event_name("3")
                // severity_text == null
                .finish(),
        ];

        // check simple filter to ensure we filter out the value with null in the column
        let result = exec_logs_pipeline::<P>(
            "logs | where severity_text == \"ERROR\"",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone()],
        );

        // test a few scenarios where if we had null in the selection vector (which we
        // shouldn't have), they would not pass:
        let result = exec_logs_pipeline::<P>(
            "logs | where not(severity_text == \"ERROR\")",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()],
        );
        let result = exec_logs_pipeline::<P>(
            "logs | where severity_text == \"ERROR\" or event_name == \"3\"",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone(), log_records[2].clone()],
        );
    }

    #[tokio::test]
    async fn test_filter_with_nulls_kql_parser() {
        test_filter_with_nulls::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_with_nulls_opl_parser() {
        test_filter_with_nulls::<OplParser>().await;
    }

    async fn run_filter_numeric_comparison_binary_operators_test<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("INFO")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("z", AnyValue::new_int(1)),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .severity_text("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("z", AnyValue::new_int(2)),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .severity_text("DEBUG")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("c")),
                    KeyValue::new("z", AnyValue::new_int(3)),
                ])
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(
            "logs | where attributes[\"z\"] > 2",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[2].clone()],
        );

        let result = exec_logs_pipeline::<P>(
            "logs | where attributes[\"z\"] >= 2",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone(), log_records[2].clone()],
        );

        let result = exec_logs_pipeline::<P>(
            "logs | where attributes[\"z\"] < 2",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()],
        );

        let result = exec_logs_pipeline::<P>(
            "logs | where attributes[\"z\"] <= 2",
            to_logs_data(log_records.clone()),
        )
        .await;
        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()],
        );
    }

    #[tokio::test]
    async fn test_filter_numeric_comparison_binary_operators_kql_parser() {
        run_filter_numeric_comparison_binary_operators_test::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_numeric_comparison_binary_operators_opl_parser() {
        run_filter_numeric_comparison_binary_operators_test::<OplParser>().await;
    }

    async fn test_filter_nomatch<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("INFO")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("d")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .severity_text("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("e")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .severity_text("DEBUG")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("c")),
                    KeyValue::new("y", AnyValue::new_string("f")),
                ])
                .finish(),
        ];

        let parser_result = P::parse("logs | where event_name == \"5\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline
            .execute(to_otap_logs(log_records.clone()))
            .await
            .unwrap();
        // assert it's equal to empty batch because there were no matches
        assert_eq!(result, OtapArrowRecords::Logs(Logs::default()));

        // assert we have the correct behaviour when filtering by attributes as well
        let parser_result = KqlParser::parse("logs | where attributes[\"a\"] == \"1234\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline
            .execute(to_otap_logs(log_records.clone()))
            .await
            .unwrap();
        assert_eq!(result, OtapArrowRecords::Logs(Logs::default()))
    }

    #[tokio::test]
    async fn test_filter_nomatch_kql_parser() {
        test_filter_nomatch::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_nomatch_opl_parser() {
        test_filter_nomatch::<OplParser>().await;
    }

    async fn test_empty_batch<P: Parser>() {
        let input = OtapArrowRecords::Logs(Logs::default());
        let parser_result = P::parse("logs | where event_name == \"5\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(input.clone()).await.unwrap();
        assert_eq!(result, input);
    }

    #[tokio::test]
    async fn test_empty_batch_kql_parser() {
        test_empty_batch::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_empty_batch_opl_parser() {
        test_empty_batch::<OplParser>().await;
    }

    async fn test_filter_no_attrs<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("INFO")
                .finish(),
            LogRecord::build()
                .event_name("2")
                .severity_text("INFO")
                .finish(),
            LogRecord::build()
                .event_name("3")
                .severity_text("INFO")
                .finish(),
        ];

        // check that if there are no attributes to filter by then, we get the empty batch
        let parser_result = P::parse("logs | where attributes[\"a\"] == \"1234\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline
            .execute(to_otap_logs(log_records.clone()))
            .await
            .unwrap();
        assert_eq!(result, OtapArrowRecords::Logs(Logs::default()));

        // check that the same result happens when filtering by resource and scope attrs
        let parser_result =
            P::parse("logs | where resource.attributes[\"a\"] == \"1234\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline
            .execute(to_otap_logs(log_records.clone()))
            .await
            .unwrap();
        assert_eq!(result, OtapArrowRecords::Logs(Logs::default()));

        // check that the same result happens when filtering by resource and scope attrs
        let parser_result =
            P::parse("logs | where instrumentation_scope.attributes[\"a\"] == \"1234\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline
            .execute(to_otap_logs(log_records.clone()))
            .await
            .unwrap();
        assert_eq!(result, OtapArrowRecords::Logs(Logs::default()));

        // check that inverting the filters above basically just return the original record batch
        for inverted_attrs_filter in [
            "logs | where not(attributes[\"a\"] == \"1234\")",
            "logs | where not(resource.attributes[\"a\"] == \"1234\")",
            "logs | where not(instrumentation_scope.attributes[\"a\"] == \"1234\")",
        ] {
            let parser_result = P::parse(inverted_attrs_filter).unwrap();
            let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
            let input = to_otap_logs(log_records.clone());
            let result = pipeline.execute(input.clone()).await.unwrap();
            assert_eq!(result, input);
        }
    }

    #[tokio::test]
    async fn test_filter_no_attrs_kql_parser() {
        test_filter_no_attrs::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_no_attrs_opl_parser() {
        test_filter_no_attrs::<OplParser>().await;
    }

    /// Helper: build 3 log records with no attributes for OR-with-absent-attrs tests.
    /// severity_text values: ["WARN", "ERROR", "WARN"].
    fn logs_no_attrs() -> Vec<LogRecord> {
        vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("WARN")
                .finish(),
            LogRecord::build()
                .event_name("2")
                .severity_text("ERROR")
                .finish(),
            LogRecord::build()
                .event_name("3")
                .severity_text("WARN")
                .finish(),
        ]
    }

    /// Scenario: OR expression where the left side references an absent attributes
    /// payload and the right side matches root-scoped fields.
    /// Guarantees: when evaluating `attributes["x"] == 10 or severity_text == "WARN"`
    /// on a batch with no attributes payload at all, rows matching the right side of
    /// the OR are still returned -- the absent left side does not suppress them.
    async fn test_filter_or_with_absent_attrs_payload<P: Parser>() {
        let log_records = logs_no_attrs();

        // attributes["x"] == 10 or severity_text == "WARN"
        //
        // No log records have attributes, so the left side of the OR references an
        // entirely absent attributes payload. The right side matches rows 0 and 2.
        // The OR should still return rows 0 and 2.
        let result = exec_logs_pipeline::<P>(
            "logs | where attributes[\"x\"] == 10 or severity_text == \"WARN\"",
            to_logs_data(log_records),
        )
        .await;
        let result_records = &result.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(result_records.len(), 2);
        assert_eq!(result_records[0].event_name, "1");
        assert_eq!(result_records[1].event_name, "3");
    }

    /// Scenario: Evaluate an OR-with-absent-attrs predicate using the OPL parser.
    /// Guarantees: OPL planning/evaluation returns the same rows as the shared test expects.
    #[tokio::test]
    async fn test_filter_or_with_absent_attrs_payload_opl_parser() {
        test_filter_or_with_absent_attrs_payload::<OplParser>().await;
    }

    /// Scenario: Evaluate an OR-with-absent-attrs predicate using the KQL parser.
    /// Guarantees: KQL planning/evaluation returns the same rows as the shared test expects.
    #[tokio::test]
    async fn test_filter_or_with_absent_attrs_payload_kql_parser() {
        test_filter_or_with_absent_attrs_payload::<KqlParser>().await;
    }

    /// Scenario: equality and inequality between two absent operands, on a batch where no
    /// attributes payload exists: a record attribute against a resource attribute, and a
    /// record attribute against itself (both operands in the same, absent, data scope).
    /// Guarantees: the filter does not fail; both operands are null for every row, so `==`
    /// keeps every row and `!=` keeps none, as for rows where both values are null.
    async fn test_filter_compare_both_operands_absent<P: Parser>() {
        let result = exec_logs_pipeline::<P>(
            "logs | where attributes[\"x\"] == attributes[\"x\"]",
            to_logs_data(logs_no_attrs()),
        )
        .await;
        let result_records = &result.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(result_records.len(), 3);

        let result = exec_logs_pipeline::<P>(
            "logs | where attributes[\"x\"] == resource.attributes[\"y\"]",
            to_logs_data(logs_no_attrs()),
        )
        .await;
        let result_records = &result.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(result_records.len(), 3);

        let result = exec_logs_pipeline::<P>(
            "logs | where attributes[\"x\"] != resource.attributes[\"y\"]",
            to_logs_data(logs_no_attrs()),
        )
        .await;
        let result_record_count: usize = result
            .resource_logs
            .iter()
            .flat_map(|r| &r.scope_logs)
            .map(|s| s.log_records.len())
            .sum();
        assert_eq!(result_record_count, 0);
    }

    /// Scenario: Evaluate comparisons between two absent operands using the OPL parser.
    /// Guarantees: OPL planning/evaluation returns the same rows as the shared test expects.
    #[tokio::test]
    async fn test_filter_compare_both_operands_absent_opl_parser() {
        test_filter_compare_both_operands_absent::<OplParser>().await;
    }

    /// Scenario: Evaluate comparisons between two absent operands using the KQL parser.
    /// Guarantees: KQL planning/evaluation returns the same rows as the shared test expects.
    #[tokio::test]
    async fn test_filter_compare_both_operands_absent_kql_parser() {
        test_filter_compare_both_operands_absent::<KqlParser>().await;
    }

    /// Scenario: a dynamic type check on `coalesce` of an attribute and a literal, where every
    /// record has the attribute with a string value.
    /// Guarantees: the type check plans and keeps every record, since `coalesce` of arguments
    /// that share the attribute's scope stays a single evaluation that the type check can use.
    #[tokio::test]
    async fn test_filter_type_check_on_coalesce_of_attr_and_literal() {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("key", AnyValue::new_string("v"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("key", AnyValue::new_string("w"))])
                .finish(),
        ];
        let result = exec_logs_pipeline::<OplParser>(
            r#"logs | where coalesce(attributes["key"], "foo") is String"#,
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &log_records
        );
    }

    /// Scenario: OR expression where the right side references an absent attributes
    /// payload and the left side matches root-scoped fields.
    /// Guarantees: same correctness as the left-absent case, but exercises the code
    /// path where the first child has already been evaluated when the second child
    /// is found to be absent.
    async fn test_filter_or_with_absent_attrs_payload_reversed<P: Parser>() {
        let log_records = logs_no_attrs();

        // severity_text == "WARN" or attributes["x"] == 10
        let result = exec_logs_pipeline::<P>(
            "logs | where severity_text == \"WARN\" or attributes[\"x\"] == 10",
            to_logs_data(log_records),
        )
        .await;
        let result_records = &result.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(result_records.len(), 2);
        assert_eq!(result_records[0].event_name, "1");
        assert_eq!(result_records[1].event_name, "3");
    }

    /// Scenario: Evaluate a reversed OR-with-absent-attrs predicate using the OPL parser.
    /// Guarantees: OPL planning/evaluation returns the same rows as the shared test expects.
    #[tokio::test]
    async fn test_filter_or_with_absent_attrs_payload_reversed_opl_parser() {
        test_filter_or_with_absent_attrs_payload_reversed::<OplParser>().await;
    }

    /// Scenario: Evaluate a reversed OR-with-absent-attrs predicate using the KQL parser.
    /// Guarantees: KQL planning/evaluation returns the same rows as the shared test expects.
    #[tokio::test]
    async fn test_filter_or_with_absent_attrs_payload_reversed_kql_parser() {
        test_filter_or_with_absent_attrs_payload_reversed::<KqlParser>().await;
    }

    /// Scenario: NOT(OR) expression where one side references an absent attributes
    /// payload.
    /// Guarantees: NOT(false OR severity_text == "WARN") correctly inverts to return
    /// only the rows where severity_text != "WARN".
    async fn test_filter_not_or_with_absent_attrs_payload<P: Parser>() {
        let log_records = logs_no_attrs();

        // not(attributes["x"] == 10 or severity_text == "WARN")
        //
        // With absent attrs: NOT(false OR severity_text == "WARN") = NOT(severity_text == "WARN")
        // Only row 1 (ERROR) should pass.
        let result = exec_logs_pipeline::<P>(
            "logs | where not(attributes[\"x\"] == 10 or severity_text == \"WARN\")",
            to_logs_data(log_records),
        )
        .await;
        let result_records = &result.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(result_records.len(), 1);
        assert_eq!(result_records[0].event_name, "2");
    }

    /// Scenario: Evaluate a NOT(OR)-with-absent-attrs predicate using the OPL parser.
    /// Guarantees: OPL planning/evaluation returns the same rows as the shared test expects.
    #[tokio::test]
    async fn test_filter_not_or_with_absent_attrs_payload_opl_parser() {
        test_filter_not_or_with_absent_attrs_payload::<OplParser>().await;
    }

    /// Scenario: Evaluate a NOT(OR)-with-absent-attrs predicate using the KQL parser.
    /// Guarantees: KQL planning/evaluation returns the same rows as the shared test expects.
    #[tokio::test]
    async fn test_filter_not_or_with_absent_attrs_payload_kql_parser() {
        test_filter_not_or_with_absent_attrs_payload::<KqlParser>().await;
    }

    async fn test_filter_property_is_null<P: Parser>(null_lit: &str) {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("INFO")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("d")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("e")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .severity_text("DEBUG")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("c")),
                    KeyValue::new("y", AnyValue::new_string("f")),
                ])
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(
            &format!("logs | where severity_text == {null_lit}"),
            to_logs_data(log_records.clone()),
        )
        .await;

        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone()],
        );

        // check it's supported if null literal on the left and column on the right
        let result = exec_logs_pipeline::<P>(
            &format!("logs | where {null_lit} == severity_text"),
            to_logs_data(log_records.clone()),
        )
        .await;

        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone()],
        );
    }

    #[tokio::test]
    async fn test_filter_property_is_null_kql_parser() {
        test_filter_property_is_null::<KqlParser>("string(null)").await;
    }

    #[tokio::test]
    async fn test_filter_property_is_null_opl_parser() {
        test_filter_property_is_null::<OplParser>("null").await;
    }

    async fn run_filter_property_is_not_null<P: Parser>(null_lit: &str) {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("INFO")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("d")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("e")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .severity_text("DEBUG")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("c")),
                    KeyValue::new("y", AnyValue::new_string("f")),
                ])
                .finish(),
        ];

        // severity_text != <null>
        let result = exec_logs_pipeline::<P>(
            &format!("logs | where severity_text != {null_lit}"),
            to_logs_data(log_records.clone()),
        )
        .await;

        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()],
        );

        // <null> != severity_text
        let result = exec_logs_pipeline::<P>(
            &format!("logs | where {null_lit} != severity_text"),
            to_logs_data(log_records.clone()),
        )
        .await;

        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()],
        );
    }

    #[tokio::test]
    async fn test_filter_property_is_not_null_kql_parser() {
        run_filter_property_is_not_null::<KqlParser>("string(null)").await;
    }

    #[tokio::test]
    async fn test_filter_property_is_not_null_opl_parser() {
        run_filter_property_is_not_null::<OplParser>("null").await;
    }

    async fn run_filter_property_is_null_missing_column<P: Parser>(null_lit: &str) {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("d")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("e")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("c")),
                    KeyValue::new("y", AnyValue::new_string("f")),
                ])
                .finish(),
        ];

        // just double check this gets encoded as something w/out the column we're using
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records.clone())));
        let logs_rb = otap_batch.get(ArrowPayloadType::Logs).unwrap();
        assert!(logs_rb.column_by_name(consts::SEVERITY_TEXT).is_none());

        let result = exec_logs_pipeline::<P>(
            &format!("logs | where severity_text == {null_lit}"),
            to_logs_data(log_records.clone()),
        )
        .await;

        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[
                log_records[0].clone(),
                log_records[1].clone(),
                log_records[2].clone()
            ],
        );

        // check it's supported if null literal on the left and column on the right
        let result = exec_logs_pipeline::<P>(
            &format!("logs | where {null_lit} == severity_text"),
            to_logs_data(log_records.clone()),
        )
        .await;

        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[
                log_records[0].clone(),
                log_records[1].clone(),
                log_records[2].clone()
            ],
        );
    }

    #[tokio::test]
    async fn test_filter_property_is_null_missing_column_kql_parser() {
        run_filter_property_is_null_missing_column::<KqlParser>("string(null)").await;
    }

    #[tokio::test]
    async fn test_filter_property_is_null_missing_column_opl_parser() {
        run_filter_property_is_null_missing_column::<OplParser>("null").await;
    }

    async fn run_filter_property_is_not_null_missing_column<P: Parser>(null_lit: &str) {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("d")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("e")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("c")),
                    KeyValue::new("y", AnyValue::new_string("f")),
                ])
                .finish(),
        ];

        // just double check this gets encoded as something w/out the column we're using
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records.clone())));
        let logs_rb = otap_batch.get(ArrowPayloadType::Logs).unwrap();
        assert!(logs_rb.column_by_name(consts::SEVERITY_TEXT).is_none());

        let parser_result = P::parse(&format!("logs | where severity_text != {null_lit}")).unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline
            .execute(to_otap_logs(log_records.clone()))
            .await
            .unwrap();
        // assert it's equal to empty batch because there were no matches
        assert_eq!(result, OtapArrowRecords::Logs(Logs::default()));

        // assert we do the right thing where the null is on the left and value on the right
        let parser_result = P::parse(&format!("logs | where {null_lit} != severity_text")).unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline
            .execute(to_otap_logs(log_records.clone()))
            .await
            .unwrap();
        assert_eq!(result, OtapArrowRecords::Logs(Logs::default()))
    }

    #[tokio::test]
    async fn test_filter_property_is_not_null_missing_column_kql_parser() {
        run_filter_property_is_not_null_missing_column::<KqlParser>("string(null)").await;
    }

    #[tokio::test]
    async fn test_filter_property_is_not_null_missing_column_opl_parser() {
        run_filter_property_is_not_null_missing_column::<OplParser>("null").await;
    }

    async fn run_filter_struct_property_is_null<P: Parser>(null_lit: &str) {
        let scope_logs = vec![
            ScopeLogs {
                scope: Some(
                    InstrumentationScope::build()
                        .name("name1")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                        .finish(),
                ),
                log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                ..Default::default()
            },
            ScopeLogs {
                scope: Some(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("b"))])
                        .finish(),
                ),
                log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                ..Default::default()
            },
        ];

        let input = LogsData {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource::default()),
                scope_logs: scope_logs.clone(),
                ..Default::default()
            }],
        };

        // test filter by scope properties
        let result = exec_logs_pipeline::<P>(
            &format!("logs | where instrumentation_scope.name == {null_lit}"),
            input.clone(),
        )
        .await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![ResourceLogs {
                    resource: Some(Resource::default()),
                    scope_logs: vec![scope_logs[1].clone()],
                    ..Default::default()
                }],
            }
        );

        // test filter by scope properties, this time the null is on the left
        let result = exec_logs_pipeline::<P>(
            &format!("logs | where {null_lit} == instrumentation_scope.name"),
            input.clone(),
        )
        .await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![ResourceLogs {
                    resource: Some(Resource::default()),
                    scope_logs: vec![scope_logs[1].clone()],
                    ..Default::default()
                }],
            }
        );
    }

    #[tokio::test]
    async fn test_filter_struct_property_is_null_kql_parser() {
        run_filter_struct_property_is_null::<KqlParser>("string(null)").await;
    }

    #[tokio::test]
    async fn test_filter_struct_property_is_null_opl_parser() {
        run_filter_struct_property_is_null::<OplParser>("null").await;
    }

    async fn run_filter_struct_property_is_null_missing_column<P: Parser>(null_lit: &str) {
        let scope_logs = vec![
            ScopeLogs {
                scope: Some(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                        .finish(),
                ),
                log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                ..Default::default()
            },
            ScopeLogs {
                scope: Some(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("b"))])
                        .finish(),
                ),
                log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                ..Default::default()
            },
        ];

        let input = LogsData {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource::default()),
                scope_logs: scope_logs.clone(),
                ..Default::default()
            }],
        };

        // test filter by scope properties
        let result = exec_logs_pipeline::<P>(
            &format!("logs | where instrumentation_scope.name == {null_lit}"),
            input.clone(),
        )
        .await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![ResourceLogs {
                    resource: Some(Resource::default()),
                    scope_logs: vec![scope_logs[0].clone(), scope_logs[1].clone()],
                    ..Default::default()
                }],
            }
        );
    }

    #[tokio::test]
    async fn test_filter_struct_property_is_null_missing_column_kql_parser() {
        run_filter_struct_property_is_null_missing_column::<KqlParser>("string(null)").await;
    }

    #[tokio::test]
    async fn test_filter_struct_property_is_null_missing_column_opl_parser() {
        run_filter_struct_property_is_null_missing_column::<OplParser>("null").await;
    }

    async fn run_struct_property_is_not_null<P: Parser>(null_lit: &str) {
        let scope_logs = vec![
            ScopeLogs {
                scope: Some(
                    InstrumentationScope::build()
                        .name("name1")
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                        .finish(),
                ),
                log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                ..Default::default()
            },
            ScopeLogs {
                scope: Some(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("b"))])
                        .finish(),
                ),
                log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                ..Default::default()
            },
        ];

        let input = LogsData {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource::default()),
                scope_logs: scope_logs.clone(),
                ..Default::default()
            }],
        };

        // test filter by scope properties
        let result = exec_logs_pipeline::<P>(
            &format!("logs | where instrumentation_scope.name != {null_lit}"),
            input.clone(),
        )
        .await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![ResourceLogs {
                    resource: Some(Resource::default()),
                    scope_logs: vec![scope_logs[0].clone()],
                    ..Default::default()
                }],
            }
        );

        // test filter by scope properties, this time the null is on the left
        let result = exec_logs_pipeline::<P>(
            &format!("logs | where {null_lit} != instrumentation_scope.name"),
            input.clone(),
        )
        .await;
        assert_eq!(
            result,
            LogsData {
                resource_logs: vec![ResourceLogs {
                    resource: Some(Resource::default()),
                    scope_logs: vec![scope_logs[0].clone()],
                    ..Default::default()
                }],
            }
        );
    }

    #[tokio::test]
    async fn test_struct_property_is_not_null_kql_parser() {
        run_struct_property_is_not_null::<KqlParser>("string(null)").await;
    }

    #[tokio::test]
    async fn test_struct_property_is_not_null_opl_parser() {
        run_struct_property_is_not_null::<OplParser>("null").await;
    }

    async fn run_filter_struct_property_is_not_null_missing_column<P: Parser>(null_lit: &str) {
        let scope_logs = vec![
            ScopeLogs {
                scope: Some(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                        .finish(),
                ),
                log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                ..Default::default()
            },
            ScopeLogs {
                scope: Some(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("b"))])
                        .finish(),
                ),
                log_records: vec![LogRecord::build().event_name("r1.e1").finish()],
                ..Default::default()
            },
        ];

        let input = LogsData {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource::default()),
                scope_logs: scope_logs.clone(),
                ..Default::default()
            }],
        };

        let parser_result = P::parse(&format!(
            "logs | where instrumentation_scope.name != {null_lit}"
        ))
        .unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline
            .execute(otlp_to_otap(&OtlpProtoMessage::Logs(input)))
            .await
            .unwrap();
        assert_eq!(result, OtapArrowRecords::Logs(Logs::default()))
    }

    #[tokio::test]
    async fn test_filter_struct_property_is_not_null_missing_column_kql_parser() {
        run_filter_struct_property_is_not_null_missing_column::<KqlParser>("string(null)").await;
    }

    #[tokio::test]
    async fn test_filter_struct_property_is_not_null_missing_column_opl_parser() {
        run_filter_struct_property_is_not_null_missing_column::<OplParser>("null").await;
    }

    async fn run_filter_attribute_is_null<P: Parser>(null_lit: &str) {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                .finish(),
            LogRecord::build().event_name("2").finish(),
            LogRecord::build()
                .event_name("3")
                .attributes(vec![KeyValue::new("y", AnyValue::new_string("b"))])
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(
            &format!("logs | where attributes[\"x\"] == {null_lit}"),
            to_logs_data(log_records.clone()),
        )
        .await;

        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone(), log_records[2].clone()],
        );

        // check the same thing works if we put null on the left
        let result = exec_logs_pipeline::<P>(
            &format!("logs | where {null_lit} == attributes[\"x\"]"),
            to_logs_data(log_records.clone()),
        )
        .await;

        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone(), log_records[2].clone()],
        );
    }

    #[tokio::test]
    async fn test_filter_attribute_is_null_kql_parser() {
        run_filter_attribute_is_null::<KqlParser>("string(null)").await;
    }

    #[tokio::test]
    async fn test_filter_attribute_is_null_opl_parser() {
        run_filter_attribute_is_null::<OplParser>("null").await;
    }

    async fn run_filter_attribute_is_null_no_attrs<P: Parser>(null_lit: &str) {
        let log_records = vec![
            LogRecord::build().event_name("1").finish(),
            LogRecord::build().event_name("2").finish(),
            LogRecord::build().event_name("3").finish(),
        ];

        // double check that when we encode this as OTLP that the attributes
        // record batch is not present
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records.clone())));
        assert!(otap_batch.get(ArrowPayloadType::LogAttrs).is_none());

        let result = exec_logs_pipeline::<P>(
            &format!("logs | where attributes[\"x\"] == {null_lit}"),
            to_logs_data(log_records.clone()),
        )
        .await;

        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &log_records.clone()
        );

        let result = exec_logs_pipeline::<P>(
            &format!("logs | where {null_lit} == attributes[\"x\"]"),
            to_logs_data(log_records.clone()),
        )
        .await;

        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &log_records.clone()
        );
    }

    #[tokio::test]
    async fn test_filter_attribute_is_null_no_attrs_kql_parser() {
        run_filter_attribute_is_null_no_attrs::<KqlParser>("string(null)").await;
    }

    #[tokio::test]
    async fn test_filter_attribute_is_null_no_attrs_opl_parser() {
        run_filter_attribute_is_null_no_attrs::<OplParser>("null").await;
    }

    async fn run_filter_attribute_is_not_null<P: Parser>(null_lit: &str) {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .attributes(vec![KeyValue::new("y", AnyValue::new_string("b"))])
                .finish(),
            LogRecord::build().event_name("3").finish(),
        ];

        let result = exec_logs_pipeline::<P>(
            &format!("logs | where attributes[\"x\"] != {null_lit}"),
            to_logs_data(log_records.clone()),
        )
        .await;

        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()],
        );

        // check the same thing works if we put null on the left
        let result = exec_logs_pipeline::<P>(
            &format!("logs | where {null_lit} != attributes[\"x\"]"),
            to_logs_data(log_records.clone()),
        )
        .await;

        pretty_assertions::assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()],
        );
    }

    #[tokio::test]
    async fn test_filter_attribute_is_not_null_kql_parser() {
        run_filter_attribute_is_not_null::<KqlParser>("string(null)").await;
    }

    #[tokio::test]
    async fn test_filter_attribute_is_not_null_opl_parser() {
        run_filter_attribute_is_not_null::<OplParser>("null").await;
    }

    async fn run_filter_attribute_is_not_null_no_attrs<P: Parser>(null_lit: &str) {
        let log_records = vec![
            LogRecord::build().event_name("1").finish(),
            LogRecord::build().event_name("2").finish(),
            LogRecord::build().event_name("3").finish(),
        ];

        // double check that when we encode this as OTLP that the attributes
        // record batch is not present
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records.clone())));
        assert!(otap_batch.get(ArrowPayloadType::LogAttrs).is_none());

        let parser_result =
            P::parse(&format!("logs | where attributes[\"x\"] != {null_lit}")).unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline
            .execute(to_otap_logs(log_records.clone()))
            .await
            .unwrap();
        // assert it's equal to empty batch because there were no matches
        assert_eq!(result, OtapArrowRecords::Logs(Logs::default()));

        // assert we do the right thing where the null is on the left and value on the right
        let parser_result =
            P::parse(&format!("logs | where {null_lit} != attributes[\"x\"]")).unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline
            .execute(to_otap_logs(log_records.clone()))
            .await
            .unwrap();
        assert_eq!(result, OtapArrowRecords::Logs(Logs::default()))
    }

    #[tokio::test]
    async fn test_filter_attribute_is_not_null_no_attrs_kql_parser() {
        run_filter_attribute_is_not_null_no_attrs::<KqlParser>("string(null)").await;
    }

    #[tokio::test]
    async fn test_filter_attribute_is_not_null_no_attrs_opl_parser() {
        run_filter_attribute_is_not_null_no_attrs::<OplParser>("null").await;
    }

    /// Test to ensure that we correctly combine the results of filtering with predicates on
    /// attributes that are kept in different OTAP record batches
    #[tokio::test]
    async fn test_attribute_and_attribute_different_record_batches() {
        let log_record0 = LogRecord::build()
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("1"))])
            .finish();
        let log_record1 = LogRecord::build()
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("2"))])
            .finish();
        let log_record2 = LogRecord::build()
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("3"))])
            .finish();

        let logs_data = LogsData::new(vec![ResourceLogs::new(
            Resource::default(),
            vec![
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("y", AnyValue::new_string("1"))])
                        .finish(),
                    vec![log_record0.clone(), log_record1.clone()],
                ),
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("y", AnyValue::new_string("2"))])
                        .finish(),
                    vec![log_record2.clone()],
                ),
            ],
        )]);

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] == \"3\" and instrumentation_scope.attributes[\"y\"] == \"2\"",
            logs_data.clone()
        ).await;

        assert_eq!(result.resource_logs[0].scope_logs.len(), 1);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record2)
        );

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] == \"2\" and instrumentation_scope.attributes[\"y\"] == \"1\"",
            logs_data.clone()
        ).await;

        assert_eq!(result.resource_logs[0].scope_logs.len(), 1);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record1)
        );

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] == \"1\" and instrumentation_scope.attributes[\"y\"] == \"1\"",
            logs_data.clone()
        ).await;

        assert_eq!(result.resource_logs[0].scope_logs.len(), 1);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record0)
        );

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] == \"1\" and instrumentation_scope.attributes[\"y\"] != \"2\"",
            logs_data.clone()
        ).await;

        assert_eq!(result.resource_logs[0].scope_logs.len(), 1);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record0)
        );

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] != \"3\" and instrumentation_scope.attributes[\"y\"] != \"2\"",
            logs_data.clone()
        ).await;

        assert_eq!(result.resource_logs[0].scope_logs.len(), 1);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_record0.clone(), log_record1.clone()]
        );
    }

    /// Test to ensure that we correctly combine the results of filtering with predicates on
    /// attributes that are kept in different OTAP record batches using or
    #[tokio::test]
    async fn test_attribute_or_attribute_different_record_batches() {
        let log_record0 = LogRecord::build()
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("1"))])
            .finish();
        let log_record1 = LogRecord::build()
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("2"))])
            .finish();
        let log_record2 = LogRecord::build()
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("3"))])
            .finish();

        let logs_data = LogsData::new(vec![ResourceLogs::new(
            Resource::default(),
            vec![
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("y", AnyValue::new_string("1"))])
                        .finish(),
                    vec![log_record0.clone(), log_record1.clone()],
                ),
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("y", AnyValue::new_string("2"))])
                        .finish(),
                    vec![log_record2.clone()],
                ),
            ],
        )]);

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] == \"3\" or instrumentation_scope.attributes[\"y\"] == \"2\"",
            logs_data.clone()
        ).await;

        assert_eq!(result.resource_logs[0].scope_logs.len(), 1);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record2)
        );

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] == \"1\" or instrumentation_scope.attributes[\"y\"] == \"2\"",
            logs_data.clone()
        ).await;

        assert_eq!(result.resource_logs[0].scope_logs.len(), 2);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record0)
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            std::slice::from_ref(&log_record2)
        );

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] == \"2\" or instrumentation_scope.attributes[\"y\"] == \"2\"",
            logs_data.clone()
        ).await;

        assert_eq!(result.resource_logs[0].scope_logs.len(), 2);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record1)
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            std::slice::from_ref(&log_record2)
        );

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] == \"1\" or instrumentation_scope.attributes[\"y\"] == \"1\"",
            logs_data.clone()
        ).await;

        assert_eq!(result.resource_logs[0].scope_logs.len(), 1);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_record0.clone(), log_record1.clone()]
        );

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] == \"1\" or instrumentation_scope.attributes[\"y\"] != \"2\"",
            logs_data.clone()
        ).await;

        assert_eq!(result.resource_logs[0].scope_logs.len(), 1);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_record0.clone(), log_record1.clone()]
        );

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] != \"1\" or instrumentation_scope.attributes[\"y\"] != \"2\"",
            logs_data.clone()
        ).await;

        assert_eq!(result.resource_logs[0].scope_logs.len(), 2);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_record0.clone(), log_record1.clone()]
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            std::slice::from_ref(&log_record2)
        );

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] != \"3\" or instrumentation_scope.attributes[\"y\"] != \"2\"",
            logs_data.clone()
        ).await;

        assert_eq!(result.resource_logs[0].scope_logs.len(), 1);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_record0.clone(), log_record1.clone()]
        );
    }

    /// Tests the behaviour of evaluating a filter where one or both sides evaluate to null, but
    /// the fact that we're comparing with null isn't known at compile time. This should use the
    /// [`compare`](super::compare::compare) function which has proper null comparison semantics
    #[tokio::test]
    async fn test_filter_compare_null_eq_null_evaluated_at_runtime() {
        let log_records = vec![
            LogRecord::build()
                .event_name("ERROR")
                .severity_text("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("ERROR")),
                    KeyValue::new("y", AnyValue::new_string("ERROR")),
                ])
                .finish(),
            LogRecord::build().finish(),
            LogRecord::build()
                .event_name("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("ERROR")),
                    KeyValue::new("z", AnyValue::new_string("test")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("ERROR")
                .severity_text("asdf")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("ERROR")),
                    KeyValue::new("y", AnyValue::new_string("b")),
                ])
                .finish(),
        ];

        // compare col containing null w/ other column also containing nulls
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_text == event_name",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone(), log_records[1].clone()];
        assert_eq!(result_log_records, expected);

        // compare col w/ nulls to all null column
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_text == trace_id",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[1].clone(), log_records[2].clone()];
        assert_eq!(result_log_records, expected);

        // compare col containing nulls w/ all null struct column
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_text == instrumentation_scope.version",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[1].clone(), log_records[2].clone()];
        assert_eq!(result_log_records, expected);

        // two all null columns
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where trace_id == span_id",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[
            log_records[0].clone(),
            log_records[1].clone(),
            log_records[2].clone(),
            log_records[3].clone(),
        ];
        assert_eq!(result_log_records, expected);

        // compare col w/ nulls to all null column
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_text == trace_id",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[1].clone(), log_records[2].clone()];
        assert_eq!(result_log_records, expected);

        // compare col w/ nulls to attr which is sometimes null
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_text == attributes[\"x\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone(), log_records[1].clone()];
        assert_eq!(result_log_records, expected);

        // same as above, but with left/right reversed
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] == severity_text",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone(), log_records[1].clone()];
        assert_eq!(result_log_records, expected);

        // compare all null column to attr which is sometimes null
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where trace_id == attributes[\"x\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[1].clone()];
        assert_eq!(result_log_records, expected);

        // compare all null struct column to attr which is sometimes null
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where instrumentation_scope.name == attributes[\"x\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[1].clone()];
        assert_eq!(result_log_records, expected);

        // compare attributes which are sometimes null
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where  attributes[\"x\"] == attributes[\"y\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone(), log_records[1].clone()];
        assert_eq!(result_log_records, expected);

        // comparisons that get or'd w/ something that will be misaligned, and so we need to do
        // a bitmap OR, except that the left side has a 'true' in a place where there is no ID
        // because null == null evaluated to true.
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where  attributes[\"x\"] == attributes[\"y\"] or attributes[\"z\"] == \"test\"",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[
            log_records[0].clone(),
            log_records[1].clone(),
            log_records[2].clone(),
        ];
        assert_eq!(result_log_records, expected);

        // same as case above but left/right of "or" reversed
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where  attributes[\"z\"] == \"test\" or attributes[\"x\"] == attributes[\"y\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[
            log_records[0].clone(),
            log_records[1].clone(),
            log_records[2].clone(),
        ];
        assert_eq!(result_log_records, expected);

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where  attributes[\"x\"] == attributes[\"y\"] and attributes[\"z\"] == null",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone(), log_records[1].clone()];
        assert_eq!(result_log_records, expected);

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where  attributes[\"z\"] == null and attributes[\"x\"] == attributes[\"y\"] ",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone(), log_records[1].clone()];
        assert_eq!(result_log_records, expected);
    }

    /// This is similar to the test above, but the nulls on either side of the comparison are
    /// coming from either struct columns or non-root attributes (scope attrs).
    #[tokio::test]
    async fn test_filter_compare_null_eq_null_eval_at_runtime_with_parent_data() {
        let log_record0 = LogRecord::build()
            .severity_text("ERROR")
            .attributes(vec![
                KeyValue::new("x", AnyValue::new_string("hello")),
                KeyValue::new("y", AnyValue::new_string("hello")),
            ])
            .event_name("hello")
            .finish();
        let log_record1 = LogRecord::build().finish();
        let log_record2 = LogRecord::build()
            .severity_text("ERROR")
            .event_name("asdf")
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("asdf"))])
            .finish();
        let log_record3 = LogRecord::build().severity_text("ERROR").finish();
        let log_record4 = LogRecord::build()
            .severity_text("ERROR")
            .event_name("hello")
            .attributes(vec![
                KeyValue::new("x", AnyValue::new_string("hello")),
                KeyValue::new("y", AnyValue::new_string("hello")),
            ])
            .finish();

        let logs_data = LogsData::new(vec![ResourceLogs::new(
            Resource::default(),
            vec![
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .name("hello")
                        .attributes(vec![KeyValue::new("z", AnyValue::new_string("hello"))])
                        .finish(),
                    vec![
                        log_record0.clone(),
                        log_record1.clone(),
                        log_record2.clone(),
                    ],
                ),
                ScopeLogs::new(
                    InstrumentationScope::build().finish(),
                    vec![log_record3.clone(), log_record4.clone()],
                ),
            ],
        )]);

        // compare column w/ nulls to null struct column w/ nulls
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where event_name == instrumentation_scope.name",
            logs_data.clone(),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record0)
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            std::slice::from_ref(&log_record3)
        );

        // compare column w/ nulls to all null struct column (where struct column is present)
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where event_name == instrumentation_scope.version",
            logs_data.clone(),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record1)
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            std::slice::from_ref(&log_record3)
        );

        // compare column w/ nulls to all null struct column (where struct column is present)
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where event_name == instrumentation_scope.attributes[\"z\"]",
            logs_data.clone(),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record0)
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            std::slice::from_ref(&log_record3)
        );

        // compare column w/ nulls to all null struct column (where struct column is present)
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] == instrumentation_scope.attributes[\"z\"]",
            logs_data.clone(),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record0)
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            std::slice::from_ref(&log_record3)
        );

        // compare column w/ nulls to all null struct column (where struct column is present)
        let result = exec_logs_pipeline::<OplParser>(
            "logs | 
                where 
                    attributes[\"x\"] == attributes[\"y\"]
                    or instrumentation_scope.attributes[\"z\"] == \"hello\"
            ",
            logs_data.clone(),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[
                log_record0.clone(),
                log_record1.clone(),
                log_record2.clone()
            ]
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            &[log_record3.clone(), log_record4.clone()]
        );

        // compare column w/ nulls to all null struct column (where struct column is present)
        let result = exec_logs_pipeline::<OplParser>(
            "logs | 
                where 
                    attributes[\"x\"] == attributes[\"y\"]
                    and instrumentation_scope.attributes[\"w\"] == null
            ",
            logs_data.clone(),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_record0.clone(), log_record1.clone()]
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            &[log_record3.clone(), log_record4.clone()]
        );
    }

    /// Basically the same as the test above testing null == null but all the predicates are
    /// inverted
    #[tokio::test]
    async fn test_filter_compare_null_neq_null_evaluated_at_runtime() {
        let log_records = vec![
            LogRecord::build()
                .event_name("ERROR")
                .severity_text("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("ERROR")),
                    KeyValue::new("y", AnyValue::new_string("ERROR")),
                ])
                .finish(),
            LogRecord::build().finish(),
            LogRecord::build()
                .event_name("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("ERROR"))])
                .finish(),
            LogRecord::build()
                .event_name("ERROR")
                .severity_text("asdf")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("ERROR")),
                    KeyValue::new("y", AnyValue::new_string("b")),
                ])
                .finish(),
        ];

        // fields containing nulls
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_text != event_name",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[2].clone(), log_records[3].clone()];
        assert_eq!(result_log_records, expected);

        // compare col w/ nulls to all null column
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_text != trace_id",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone(), log_records[3].clone()];
        assert_eq!(result_log_records, expected);

        // compare col w/ nulls to all null struct column
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_text != instrumentation_scope.version",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone(), log_records[3].clone()];
        assert_eq!(result_log_records, expected);

        // two all null columns
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where trace_id != span_id",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(result.resource_logs.len(), 0);

        // compare col w/ nulls to all null column
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_text != trace_id",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone(), log_records[3].clone()];
        assert_eq!(result_log_records, expected);

        // compare col w/ nulls to attr which is sometimes null
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_text != attributes[\"x\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[2].clone(), log_records[3].clone()];
        assert_eq!(result_log_records, expected);

        // same as above, but with left/right reversed
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] != severity_text",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[2].clone(), log_records[3].clone()];
        assert_eq!(result_log_records, expected);

        // compare all null column to attr which is sometimes null
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where trace_id != attributes[\"x\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[
            log_records[0].clone(),
            log_records[2].clone(),
            log_records[3].clone(),
        ];
        assert_eq!(result_log_records, expected);

        // compare all null struct column to attr which is sometimes null
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where instrumentation_scope.version != attributes[\"x\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[
            log_records[0].clone(),
            log_records[2].clone(),
            log_records[3].clone(),
        ];
        assert_eq!(result_log_records, expected);

        // compare attributes which are sometimes null
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where  attributes[\"x\"] != attributes[\"y\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[2].clone(), log_records[3].clone()];
        assert_eq!(result_log_records, expected);

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where  attributes[\"x\"] != attributes[\"y\"] or attributes[\"x\"] == null",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[
            log_records[1].clone(),
            log_records[2].clone(),
            log_records[3].clone(),
        ];
        assert_eq!(result_log_records, expected);

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where  attributes[\"x\"] != null and attributes[\"x\"] != attributes[\"y\"] ",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[2].clone(), log_records[3].clone()];
        assert_eq!(result_log_records, expected);
    }

    /// This is similar to the test above, testing null == null w/ struct columns except
    /// all the predicates are inverted
    #[tokio::test]
    async fn test_filter_compare_null_neq_null_eval_at_runtime_with_parent_data() {
        let log_record0 = LogRecord::build()
            .severity_text("ERROR")
            .attributes(vec![
                KeyValue::new("x", AnyValue::new_string("hello")),
                KeyValue::new("y", AnyValue::new_string("hello")),
            ])
            .event_name("hello")
            .finish();
        let log_record1 = LogRecord::build().finish();
        let log_record2 = LogRecord::build()
            .severity_text("ERROR")
            .event_name("asdf")
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("asdf"))])
            .finish();
        let log_record3 = LogRecord::build().severity_text("ERROR").finish();
        let log_record4 = LogRecord::build()
            .severity_text("ERROR")
            .event_name("hello")
            .attributes(vec![
                KeyValue::new("x", AnyValue::new_string("hello")),
                KeyValue::new("y", AnyValue::new_string("hello")),
            ])
            .finish();

        let logs_data = LogsData::new(vec![ResourceLogs::new(
            Resource::default(),
            vec![
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .name("hello")
                        .attributes(vec![KeyValue::new("z", AnyValue::new_string("hello"))])
                        .finish(),
                    vec![
                        log_record0.clone(),
                        log_record1.clone(),
                        log_record2.clone(),
                    ],
                ),
                ScopeLogs::new(
                    InstrumentationScope::build().finish(),
                    vec![log_record3.clone(), log_record4.clone()],
                ),
            ],
        )]);

        // compare column w/ nulls to null struct column w/ nulls
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where event_name != instrumentation_scope.name",
            logs_data.clone(),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_record1.clone(), log_record2.clone()]
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            std::slice::from_ref(&log_record4)
        );

        // compare column w/ nulls to all null struct column (where struct column is present)
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where event_name != instrumentation_scope.version",
            logs_data.clone(),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_record0.clone(), log_record2.clone()]
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            std::slice::from_ref(&log_record4)
        );

        // compare column w/ nulls to all null struct column (where struct column is present)
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where event_name != instrumentation_scope.attributes[\"z\"]",
            logs_data.clone(),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_record1.clone(), log_record2.clone()]
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            std::slice::from_ref(&log_record4)
        );

        // compare column w/ nulls to all null struct column (where struct column is present)
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] != instrumentation_scope.attributes[\"z\"]",
            logs_data.clone(),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_record1.clone(), log_record2.clone()]
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            std::slice::from_ref(&log_record4)
        );

        // compare column w/ nulls to all null struct column (where struct column is present)
        let result = exec_logs_pipeline::<OplParser>(
            "logs | 
                where 
                    attributes[\"x\"] != attributes[\"y\"]
                    or instrumentation_scope.attributes[\"z\"] != \"hello\"
            ",
            logs_data.clone(),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record2)
        );
        assert_eq!(
            &result.resource_logs[0].scope_logs[1].log_records,
            &[log_record3.clone(), log_record4.clone()]
        );
        // compare column w/ nulls to all null struct column (where struct column is present)
        let result = exec_logs_pipeline::<OplParser>(
            "logs | 
                where 
                    attributes[\"x\"] != attributes[\"y\"]
                    and instrumentation_scope.attributes[\"z\"] != null
            ",
            logs_data.clone(),
        )
        .await;
        assert_eq!(result.resource_logs.len(), 1);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            std::slice::from_ref(&log_record2)
        );
    }

    /// This is similar to the two tests above, except for operations other than equals/not equals
    /// there is no case where `null <op> null` is true. E.g. x > y is always false if either side
    /// is null
    #[tokio::test]
    async fn test_filter_numeric_compare_null_with_null_evaluated_at_runtime() {
        let log_records = vec![
            LogRecord::build()
                .severity_number(5)
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_int(2)),
                    KeyValue::new("y", AnyValue::new_int(5)),
                ])
                .finish(),
            LogRecord::build().finish(),
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_int(5)),
                    KeyValue::new("y", AnyValue::new_int(5)),
                ])
                .finish(),
            LogRecord::build()
                .severity_number(1)
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(2))])
                .finish(),
        ];

        // compare field containing nulls with attributes which are sometimes null
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_number > attributes[\"x\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone()];
        assert_eq!(result_log_records, expected);

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_number >= attributes[\"y\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone()];
        assert_eq!(result_log_records, expected);

        // same as case above, but the left/right are switched
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] < severity_number",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone()];
        assert_eq!(result_log_records, expected);

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"y\"] <= severity_number",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone()];
        assert_eq!(result_log_records, expected);

        // compare field containing nulls with field that is all null (hence not present)
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_number > dropped_attributes_count",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert!(result.resource_logs.is_empty());

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where severity_number < dropped_attributes_count",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert!(result.resource_logs.is_empty());

        // attribute compared with sometimes null attribute:

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] < attributes[\"y\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[0].clone()];
        assert_eq!(result_log_records, expected);

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"y\"] <= attributes[\"x\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[2].clone()];
        assert_eq!(result_log_records, expected);

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] > attributes[\"y\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert!(result.resource_logs.is_empty());

        let result = exec_logs_pipeline::<OplParser>(
            "logs | where attributes[\"x\"] >= attributes[\"y\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[2].clone()];
        assert_eq!(result_log_records, expected);
    }

    #[tokio::test]
    async fn test_filter_by_attributes_where_some_log_has_no_id() {
        let log_records = vec![
            LogRecord::build()
                .event_name("ERROR")
                .severity_text("ERROR")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("ERROR")),
                    KeyValue::new("y", AnyValue::new_string("ERROR")),
                ])
                .finish(),
            // no attributes, so no ID
            LogRecord::build().finish(),
            LogRecord::build()
                .event_name("ERROR")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("ERROR"))])
                .finish(),
            LogRecord::build()
                .event_name("ERROR")
                .severity_text("asdf")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("b")),
                ])
                .finish(),
        ];

        // fields containing nulls
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where not(attributes[\"x\"] == substring(\"ERROR\", 0, 5))",
            to_logs_data(log_records.clone()),
        )
        .await;
        let result_log_records = &result.resource_logs[0].scope_logs[0].log_records;
        let expected = &[log_records[1].clone(), log_records[3].clone()];
        assert_eq!(result_log_records, expected);
    }

    async fn test_optional_attrs_existence_changes<P: Parser>() {
        // what happens if some optional attributes are present one batch, then not present in the
        // next, then present in the next, etc.

        let query = "logs | where attributes[\"a\"] == \"1234\"";
        let parser_result = P::parse(query).unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();

        // no attrs to start
        let batch1 = to_otap_logs(vec![LogRecord::build().event_name("a").finish()]);
        let result = pipeline.execute(batch1).await.unwrap();
        assert_eq!(result, OtapArrowRecords::Logs(Logs::default()));

        // now process a batch with some attrs
        let log_records = vec![
            LogRecord::build().finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("a", AnyValue::new_string("1234"))])
                .finish(),
        ];
        let batch2 = to_otap_logs(log_records.clone());
        let result = pipeline.execute(batch2).await.unwrap();
        let expected = to_otap_logs(log_records[1..2].to_vec());
        assert_eq!(result, expected);

        // handle another record batch with missing attributes
        let batch3 = to_otap_logs(vec![LogRecord::build().event_name("a").finish()]);
        let result = pipeline.execute(batch3).await.unwrap();
        assert_eq!(result, OtapArrowRecords::Logs(Logs::default()));
    }

    #[tokio::test]
    async fn test_filter_all_match() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .severity_text("INFO")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("d")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .severity_text("INFO")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("e")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .severity_text("INFO")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("c")),
                    KeyValue::new("y", AnyValue::new_string("f")),
                ])
                .finish(),
        ];

        // assert the behaviour is correct when nothing is filtered out
        let otap_input = to_otap_logs(log_records);
        let parser_result = KqlParser::parse("logs | where severity_text == \"INFO\"").unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline.execute(otap_input.clone()).await.unwrap();

        assert_eq!(result, otap_input)
    }

    #[tokio::test]
    async fn test_optional_attrs_existence_changes_kql_parser() {
        test_optional_attrs_existence_changes::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_optional_attrs_existence_changes_opl_parser() {
        test_optional_attrs_existence_changes::<OplParser>().await;
    }

    #[test]
    fn test_id_mask_contains() {
        let all = IdMask::All;
        let none = IdMask::None;
        let some = IdMask::Some(id_bitmap_from(&[1, 2, 3]));
        let not_some = IdMask::NotSome(id_bitmap_from(&[1, 2, 3]));

        assert!(all.contains(5));
        assert!(!none.contains(5));
        assert!(some.contains(2));
        assert!(!some.contains(5));
        assert!(!not_some.contains(2));
        assert!(not_some.contains(5));
    }

    #[test]
    fn test_id_mask_bitor_basic() {
        let mut pool = IdBitmapPool::new();
        let some1 = IdMask::Some(id_bitmap_from(&[1, 2]));
        let some2 = IdMask::Some(id_bitmap_from(&[2, 3]));

        match some1.combine_or(some2, &mut pool) {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(1));
                assert!(bitmap.contains(2));
                assert!(bitmap.contains(3));
            }
            _ => panic!("Expected Some variant"),
        }
    }

    #[test]
    fn test_id_mask_bitor_with_all_none() {
        let mut pool = IdBitmapPool::new();

        assert!(matches!(
            IdMask::All.combine_or(IdMask::Some(id_bitmap_from(&[1, 2])), &mut pool),
            IdMask::All
        ));
        assert!(matches!(
            IdMask::Some(id_bitmap_from(&[1, 2])).combine_or(IdMask::All, &mut pool),
            IdMask::All
        ));
        assert!(matches!(
            IdMask::None.combine_or(IdMask::Some(id_bitmap_from(&[1, 2])), &mut pool),
            IdMask::Some(_)
        ));
        assert!(matches!(
            IdMask::Some(id_bitmap_from(&[1, 2])).combine_or(IdMask::None, &mut pool),
            IdMask::Some(_)
        ));
    }

    #[test]
    fn test_id_mask_bitor_some_notsome() {
        let mut pool = IdBitmapPool::new();
        let some = IdMask::Some(id_bitmap_from(&[1, 2, 3]));
        let not_some = IdMask::NotSome(id_bitmap_from(&[2, 3, 4]));

        // Some([1,2,3]) | NotSome([2,3,4]) = NotSome([4])
        // Because we select 1,2,3 plus everything except 2,3,4
        // Result: everything except 4
        match some.combine_or(not_some, &mut pool) {
            IdMask::NotSome(bitmap) => {
                assert!(bitmap.contains(4));
                assert!(!bitmap.contains(1));
                assert!(!bitmap.contains(2));
            }
            _ => panic!("Expected NotSome variant"),
        }
    }

    #[test]
    fn test_bitor_some_notsome_becomes_all() {
        let mut pool = IdBitmapPool::new();
        // For this to become All, we need the NotSome set to be a subset of Some
        let some = IdMask::Some(id_bitmap_from(&[1, 2, 3, 4, 5]));
        let not_some = IdMask::NotSome(id_bitmap_from(&[2, 3]));

        // Some([1,2,3,4,5]) | NotSome([2,3])
        // = [1,2,3,4,5] plus everything except [2,3]
        // = everything (because [2,3] - [1,2,3,4,5] = empty)
        assert!(matches!(some.combine_or(not_some, &mut pool), IdMask::All));
    }

    #[test]
    fn test_id_mask_bitor_notsome_notsome() {
        let mut pool = IdBitmapPool::new();
        let not_some1 = IdMask::NotSome(id_bitmap_from(&[1, 2]));
        let not_some2 = IdMask::NotSome(id_bitmap_from(&[2, 3]));

        // NotSome([1,2]) | NotSome([2,3]) = NotSome([2])
        match not_some1.combine_or(not_some2, &mut pool) {
            IdMask::NotSome(bitmap) => {
                assert!(bitmap.contains(2));
                assert!(!bitmap.contains(1));
                assert!(!bitmap.contains(3));
            }
            _ => panic!("Expected NotSome variant"),
        }
    }

    #[test]
    fn test_id_mask_bitand_basic() {
        let mut pool = IdBitmapPool::new();
        let some1 = IdMask::Some(id_bitmap_from(&[1, 2, 3]));
        let some2 = IdMask::Some(id_bitmap_from(&[2, 3, 4]));

        match some1.combine_and(some2, &mut pool) {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(2));
                assert!(bitmap.contains(3));
                assert!(!bitmap.contains(1));
                assert!(!bitmap.contains(4));
            }
            _ => panic!("Expected Some variant"),
        }
    }

    #[test]
    fn test_id_mask_bitand_with_all_none() {
        let mut pool = IdBitmapPool::new();

        assert!(matches!(
            IdMask::None.combine_and(IdMask::Some(id_bitmap_from(&[1, 2])), &mut pool),
            IdMask::None
        ));
        assert!(matches!(
            IdMask::Some(id_bitmap_from(&[1, 2])).combine_and(IdMask::None, &mut pool),
            IdMask::None
        ));
        assert!(matches!(
            IdMask::All.combine_and(IdMask::Some(id_bitmap_from(&[1, 2])), &mut pool),
            IdMask::Some(_)
        ));
        assert!(matches!(
            IdMask::Some(id_bitmap_from(&[1, 2])).combine_and(IdMask::All, &mut pool),
            IdMask::Some(_)
        ));
    }

    #[test]
    fn test_id_mask_bitand_some_notsome() {
        let mut pool = IdBitmapPool::new();
        let some = IdMask::Some(id_bitmap_from(&[1, 2, 3, 4]));
        let not_some = IdMask::NotSome(id_bitmap_from(&[3, 4, 5]));

        // Some([1,2,3,4]) & NotSome([3,4,5]) = Some([1,2])
        match some.combine_and(not_some, &mut pool) {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(1));
                assert!(bitmap.contains(2));
                assert!(!bitmap.contains(3));
                assert!(!bitmap.contains(4));
            }
            _ => panic!("Expected Some variant"),
        }
    }

    #[test]
    fn test_id_mask_bitand_some_notsome_becomes_none() {
        let mut pool = IdBitmapPool::new();
        let some = IdMask::Some(id_bitmap_from(&[1, 2]));
        let not_some = IdMask::NotSome(id_bitmap_from(&[3, 4]));

        // Some([1,2]) & NotSome([3,4]) = Some([1,2])
        // (since [1,2] are not in [3,4])
        match some.combine_and(not_some, &mut pool) {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(1));
                assert!(bitmap.contains(2));
            }
            _ => panic!("Expected Some variant"),
        }

        // But Some([1,2]) & NotSome([1,2,3]) = None
        let some2 = IdMask::Some(id_bitmap_from(&[1, 2]));
        let not_some2 = IdMask::NotSome(id_bitmap_from(&[1, 2, 3]));
        assert!(matches!(
            some2.combine_and(not_some2, &mut pool),
            IdMask::None
        ));
    }

    #[test]
    fn test_id_mask_bitand_notsome_notsome() {
        let mut pool = IdBitmapPool::new();
        let not_some1 = IdMask::NotSome(id_bitmap_from(&[1, 2]));
        let not_some2 = IdMask::NotSome(id_bitmap_from(&[2, 3]));

        // NotSome([1,2]) & NotSome([2,3]) = NotSome([1,2,3])
        match not_some1.combine_and(not_some2, &mut pool) {
            IdMask::NotSome(bitmap) => {
                assert!(bitmap.contains(1));
                assert!(bitmap.contains(2));
                assert!(bitmap.contains(3));
            }
            _ => panic!("Expected NotSome variant"),
        }
    }
    #[tokio::test]
    async fn test_filter_by_attributes_case_insensitive_key_match() {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("key1", AnyValue::new_string("val1"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("key2", AnyValue::new_string("val1"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("KEY1", AnyValue::new_string("val1"))])
                .finish(),
        ];

        let query = "logs | where attributes[\"key1\"] == \"val1\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::new_with_options(
            pipeline_expr,
            PipelineOptions {
                filter_attribute_keys_case_sensitive: false,
                ..Default::default()
            },
        );
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records.clone())));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
            panic!("invalid variant {:?}", result)
        };

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_by_attributes_case_insensitive_key_match_escape_special_chars() {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("key%1_1", AnyValue::new_string("val1"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "keyabcd1x1",
                    AnyValue::new_string("val1"),
                )])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("KEY%1_1", AnyValue::new_string("val1"))])
                .finish(),
        ];

        let query = "logs | where attributes[\"key%1_1\"] == \"val1\"";
        let pipeline_expr = KqlParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::new_with_options(
            pipeline_expr,
            PipelineOptions {
                filter_attribute_keys_case_sensitive: false,
                ..Default::default()
            },
        );
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records.clone())));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
            panic!("invalid variant {:?}", result)
        };

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_by_attributes_case_insensitive_key_match_record_has_same_key_different_case()
     {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("key1", AnyValue::new_string("val1")),
                    KeyValue::new("KEY1", AnyValue::new_string("val2")),
                ])
                .finish(),
        ];

        let query = "logs | where attributes[\"key1\"] == \"val1\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::new_with_options(
            pipeline_expr,
            PipelineOptions {
                filter_attribute_keys_case_sensitive: false,
                ..Default::default()
            },
        );
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records.clone())));
        let result = pipeline.execute(input.clone()).await.unwrap();

        let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
            panic!("invalid variant {:?}", result)
        };

        // test that since at least one of the attributes passes predicate, we get the result
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()]
        );

        // test the negation as well: since one of the attributes having "key1" is equal to
        // "val1", we filter out the record
        let query = "logs | where attributes[\"key1\"] != \"val2\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::new_with_options(
            pipeline_expr,
            PipelineOptions {
                filter_attribute_keys_case_sensitive: false,
                ..Default::default()
            },
        );
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
            panic!("invalid variant {:?}", result)
        };
        assert!(&result.resource_logs.is_empty());
    }

    async fn test_filter_by_attributes_case_insensitive_equals<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("key1", AnyValue::new_string("val1"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("key1", AnyValue::new_string("VAL1"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("key1", AnyValue::new_string("val2"))])
                .finish(),
        ];

        let query = "logs | where attributes[\"key1\"] =~ \"val1\"";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records.clone())));
        let result = pipeline.execute(input.clone()).await.unwrap();

        let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
            panic!("invalid variant {:?}", result)
        };

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()]
        );

        // check it also works w/ the literal on the left
        let query = "logs | where \"val1\" =~ attributes[\"key1\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(input.clone()).await.unwrap();

        let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
            panic!("invalid variant {:?}", result)
        };

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()]
        );
    }

    /// Scenario: the expressions on either side of the case insensitive equals operator in a
    /// binary expression are not literals
    /// Guarantees: this is evaluated correctly without returning an error
    #[tokio::test]
    async fn test_filter_two_non_literal_fields_case_insensitive_equals() {
        let log_records = vec![
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .event_name("HELLO")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("world"))
                .event_name("HELLO")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("woRlD"))
                .event_name("WOrld")
                .finish(),
        ];

        let query = "logs | where body =~ event_name";
        let result = exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records)).await;

        let expected = vec![
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .event_name("HELLO")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("woRlD"))
                .event_name("WOrld")
                .finish(),
        ];
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &expected
        );
    }

    /// Scenario: a case-insensitive equals (`=~`) compares two string attributes whose values
    /// differ in case outside ASCII (`\u{00C9}v\u{00E9}nement` vs `\u{00E9}v\u{00E9}nement`).
    /// Guarantees: Unicode case folding matches the records with equal case-insensitive values and
    /// drops the one whose non-ASCII letters differ.
    #[tokio::test]
    async fn test_filter_two_attributes_case_insensitive_equals_unicode() {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("a", AnyValue::new_string("\u{00C9}v\u{00E9}nement")),
                    KeyValue::new("b", AnyValue::new_string("\u{00E9}v\u{00E9}nement")),
                ])
                .finish(),
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("a", AnyValue::new_string("CAF\u{00C9}")),
                    KeyValue::new("b", AnyValue::new_string("caf\u{00E9}")),
                ])
                .finish(),
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("a", AnyValue::new_string("\u{00D1}")),
                    KeyValue::new("b", AnyValue::new_string("\u{00F3}")),
                ])
                .finish(),
        ];

        let query = "logs | where attributes[\"a\"] =~ attributes[\"b\"]";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()]
        );
    }

    /// Scenario: a case-insensitive equals (`=~`) compares two binary-valued attributes, a type
    /// the `eq_ignore_ascii_case` kernel does not support.
    /// Guarantees: the comparison falls back to a plain equality check instead of failing the
    /// batch, so equal byte values match and unequal ones do not.
    #[tokio::test]
    async fn test_filter_two_binary_attributes_case_insensitive_equals() {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("a", AnyValue::new_bytes(b"val")),
                    KeyValue::new("b", AnyValue::new_bytes(b"val")),
                ])
                .finish(),
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("a", AnyValue::new_bytes(b"val")),
                    KeyValue::new("b", AnyValue::new_bytes(b"other")),
                ])
                .finish(),
        ];

        let query = "logs | where attributes[\"a\"] =~ attributes[\"b\"]";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()]
        );
    }

    /// Scenario: a case-insensitive equals (`=~`) applies a string function to a field that is
    /// absent from the batch, so the function's argument column cannot be resolved.
    /// Guarantees: the comparison evaluates to no match instead of failing the whole batch with
    /// "Unsupported data type Null for function substring".
    #[tokio::test]
    #[ignore = "pre-existing bug: see #5029 (also affects ==)"]
    async fn test_filter_case_insensitive_equals_function_over_absent_field() {
        let log_records = vec![
            LogRecord::build().severity_text("a").finish(),
            LogRecord::build().severity_text("z").finish(),
        ];

        let query = "logs | where substring(event_name, 0, 1) =~ severity_text";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;

        assert!(result.resource_logs.is_empty());
    }

    /// Scenario: a case-insensitive equals (`=~`) compares `body` against another field when some
    /// records hold a non-string `body`, so the value's type tag must distinguish them.
    /// Guarantees: a record whose integer `body` is not equal to the other field is filtered out
    /// rather than matching because `body` was collapsed to a null string sub-field.
    #[tokio::test]
    #[ignore = "pre-existing bug: see #5030 (also affects ==)"]
    async fn test_filter_case_insensitive_equals_body_preserves_type_tag() {
        let log_records = vec![
            LogRecord::build().body(AnyValue::new_int(42)).finish(),
            LogRecord::build()
                .body(AnyValue::new_string("x"))
                .event_name("x")
                .finish(),
        ];

        let query = "logs | where body =~ event_name";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_by_attributes_case_insensitive_equals_opl_parser() {
        test_filter_by_attributes_case_insensitive_equals::<OplParser>().await
    }

    #[tokio::test]
    async fn test_filter_by_attributes_case_insensitive_equals_kql_parser() {
        test_filter_by_attributes_case_insensitive_equals::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_filter_by_attributes_case_insensitive_equals_escapes_special_chars() {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("key1", AnyValue::new_string("val%1_1"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("key1", AnyValue::new_string("VAL%1_1"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("key1", AnyValue::new_string("valA1B1"))])
                .finish(),
        ];

        let query = "logs | where attributes[\"key1\"] =~ \"val%1_1\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records.clone())));
        let result = pipeline.execute(input.clone()).await.unwrap();

        let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
            panic!("invalid variant {:?}", result)
        };

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()]
        );

        // check it also escapes correctly when the literal is on the left
        let query = "logs | where  \"val%1_1\" =~ attributes[\"key1\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(input.clone()).await.unwrap();

        let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
            panic!("invalid variant {:?}", result)
        };

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_contains_case_insensitive_key_match() {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("key1", AnyValue::new_string("val1"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("KEY1", AnyValue::new_string("val1"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("key1", AnyValue::new_string("val2"))])
                .finish(),
        ];

        let query = "logs | where contains(attributes[\"key1\"], \"1\")";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::new_with_options(
            pipeline_expr,
            PipelineOptions {
                filter_attribute_keys_case_sensitive: false,
                ..Default::default()
            },
        );
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records.clone())));
        let result = pipeline.execute(input.clone()).await.unwrap();

        let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
            panic!("invalid variant {:?}", result)
        };

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_matches_case_insensitive_key_match() {
        let log_records = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("key1", AnyValue::new_string("val1"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("KEY1", AnyValue::new_string("val1"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("key1", AnyValue::new_string("val2"))])
                .finish(),
        ];

        let query = "logs | where matches(attributes[\"key1\"], \".*1\")";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::new_with_options(
            pipeline_expr,
            PipelineOptions {
                filter_attribute_keys_case_sensitive: false,
                ..Default::default()
            },
        );
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records.clone())));
        let result = pipeline.execute(input.clone()).await.unwrap();

        let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
            panic!("invalid variant {:?}", result)
        };

        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()]
        );
    }

    // -----------------------------------------------------------------------
    // Tests for expression-backed filter predicates
    // -----------------------------------------------------------------------

    /// Filter comparing two root columns: severity_text == event_name
    async fn test_filter_column_vs_column<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("match")
                .event_name("match")
                .finish(),
            LogRecord::build()
                .severity_text("a")
                .event_name("b")
                .finish(),
            LogRecord::build()
                .severity_text("other")
                .event_name("other")
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(
            "logs | where severity_text == event_name",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_column_vs_column_kql_parser() {
        test_filter_column_vs_column::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_column_vs_column_opl_parser() {
        test_filter_column_vs_column::<OplParser>().await;
    }

    /// Filter comparing a root column to an attribute: severity_number == attributes["x"]
    async fn test_filter_column_vs_attribute<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .severity_number(10)
                .event_name("1")
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(10))])
                .finish(),
            LogRecord::build()
                .severity_number(10)
                .event_name("2")
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(99))])
                .finish(),
            LogRecord::build()
                .severity_number(5)
                .event_name("3")
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(
            "logs | where severity_number == attributes[\"x\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_column_vs_attribute_kql_parser() {
        test_filter_column_vs_attribute::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_column_vs_attribute_opl_parser() {
        test_filter_column_vs_attribute::<OplParser>().await;
    }

    /// Filter comparing two attributes: attributes["x"] == attributes["y"]
    async fn test_filter_attribute_vs_attribute<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("same")),
                    KeyValue::new("y", AnyValue::new_string("same")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("b")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("match")),
                    KeyValue::new("y", AnyValue::new_string("match")),
                ])
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(
            "logs | where attributes[\"x\"] == attributes[\"y\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_attribute_vs_attribute_kql_parser() {
        test_filter_attribute_vs_attribute::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_attribute_vs_attribute_opl_parser() {
        test_filter_attribute_vs_attribute::<OplParser>().await;
    }

    /// Filter with arithmetic in the predicate: severity_number + 1 > 10
    async fn test_filter_arithmetic_in_predicate<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .severity_number(9)
                .event_name("1")
                .finish(),
            LogRecord::build()
                .severity_number(10)
                .event_name("2")
                .finish(),
            LogRecord::build()
                .severity_number(17)
                .event_name("3")
                .finish(),
        ];

        // severity_number + 1 > 10 means severity_number > 9
        let result = exec_logs_pipeline::<P>(
            "logs | where severity_number + 1 > 10",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[1].clone(), log_records[2].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_arithmetic_in_predicate_kql_parser() {
        test_filter_arithmetic_in_predicate::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_arithmetic_in_predicate_opl_parser() {
        test_filter_arithmetic_in_predicate::<OplParser>().await;
    }

    /// Filter with cross-scope arithmetic: severity_number > attributes["threshold"]
    async fn test_filter_cross_scope_gt<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .severity_number(10)
                .event_name("1")
                .attributes(vec![KeyValue::new("threshold", AnyValue::new_int(5))])
                .finish(),
            LogRecord::build()
                .severity_number(3)
                .event_name("2")
                .attributes(vec![KeyValue::new("threshold", AnyValue::new_int(5))])
                .finish(),
            LogRecord::build()
                .severity_number(20)
                .event_name("3")
                .attributes(vec![KeyValue::new("threshold", AnyValue::new_int(15))])
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(
            "logs | where severity_number > attributes[\"threshold\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_cross_scope_gt_kql_parser() {
        test_filter_cross_scope_gt::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_cross_scope_gt_opl_parser() {
        test_filter_cross_scope_gt::<OplParser>().await;
    }

    /// Filter combining expr-based predicate with traditional fast-path filter via AND
    async fn test_filter_expr_combined_with_fast_path<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .severity_number(17)
                .event_name("match_both")
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(17))])
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .severity_number(10)
                .event_name("match_text_only")
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(99))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .severity_number(5)
                .event_name("match_neither")
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .finish(),
        ];

        // severity_text == "ERROR" uses fast path; severity_number == attributes["x"] uses expr path
        let result = exec_logs_pipeline::<P>(
            "logs | where severity_text == \"ERROR\" and severity_number == attributes[\"x\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_expr_combined_with_fast_path_kql_parser() {
        test_filter_expr_combined_with_fast_path::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_expr_combined_with_fast_path_opl_parser() {
        test_filter_expr_combined_with_fast_path::<OplParser>().await;
    }

    #[tokio::test]
    async fn test_filter_comparing_root_parent_fields_with_attributes() {
        let log_record0 = LogRecord::build()
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
            .finish();
        let log_record1 = LogRecord::build()
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
            .finish();
        let log_record2 = LogRecord::build()
            .attributes(vec![KeyValue::new("x", AnyValue::new_string("0"))])
            .finish();

        let logs_data = LogsData::new(vec![
            ResourceLogs {
                resource: Some(
                    Resource::build()
                        .attributes(vec![KeyValue::new("y", AnyValue::new_string("0"))])
                        .finish(),
                ),
                scope_logs: vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![log_record0.clone(), log_record1.clone()],
                )],
                schema_url: "0".into(),
            },
            ResourceLogs {
                resource: Some(
                    Resource::build()
                        .attributes(vec![KeyValue::new("y", AnyValue::new_string("1"))])
                        .finish(),
                ),
                scope_logs: vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![log_record2.clone()],
                )],
                schema_url: "2".into(),
            },
        ]);

        // severity_text == "ERROR" uses fast path; severity_number == attributes["x"] uses expr path
        let result = exec_logs_pipeline::<OplParser>(
            "logs | where resource.schema_url == resource.attributes[\"y\"]",
            logs_data,
        )
        .await;
        assert_eq!(result.resource_logs.len(), 1);
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_record0.clone(), log_record1.clone()]
        );
    }

    /// Filter where no rows match the expression predicate
    async fn test_filter_expr_no_match<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("a")
                .event_name("x")
                .finish(),
            LogRecord::build()
                .severity_text("b")
                .event_name("y")
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(
            "logs | where severity_text == event_name",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert!(result.resource_logs.is_empty());
    }

    #[tokio::test]
    async fn test_filter_expr_no_match_kql_parser() {
        test_filter_expr_no_match::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_expr_no_match_opl_parser() {
        test_filter_expr_no_match::<OplParser>().await;
    }

    /// Filter with missing attributes -- rows without the attribute should not pass
    async fn test_filter_expr_missing_attribute<P: Parser>() {
        let log_records = vec![
            LogRecord::build()
                .severity_number(10)
                .event_name("has_attr")
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(10))])
                .finish(),
            LogRecord::build()
                .severity_number(10)
                .event_name("no_attr")
                .finish(),
        ];

        // the second record has no attributes so the cross-scope join produces no result
        // for it -- it should not pass the filter
        let result = exec_logs_pipeline::<P>(
            "logs | where severity_number == attributes[\"x\"]",
            to_logs_data(log_records.clone()),
        )
        .await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_expr_missing_attribute_kql_parser() {
        test_filter_expr_missing_attribute::<KqlParser>().await;
    }

    #[tokio::test]
    async fn test_filter_expr_missing_attribute_opl_parser() {
        test_filter_expr_missing_attribute::<OplParser>().await;
    }

    /// Filter using substring function result in the predicate
    async fn test_filter_with_substring<P: Parser>(q: &str) {
        let log_records = vec![
            LogRecord::build()
                .severity_text("ERR_timeout")
                .event_name("1")
                .finish(),
            LogRecord::build()
                .severity_text("INFO_normal")
                .event_name("2")
                .finish(),
            LogRecord::build()
                .severity_text("ERR_connection")
                .event_name("3")
                .finish(),
        ];

        // substring(severity_text, 0, 3) extracts the first 3 chars
        let result = exec_logs_pipeline::<P>(q, to_logs_data(log_records.clone())).await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_with_substring_kql_parser() {
        test_filter_with_substring::<KqlParser>(
            r#"logs | where substring(severity_text, 0, 3) == "ERR""#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_filter_with_substring_opl_parser() {
        test_filter_with_substring::<OplParser>(
            r#"logs | where substring(severity_text, 0, 3) == "ERR""#,
        )
        .await;
    }

    /// Filter using substring on an attribute value
    async fn test_filter_with_substring_on_attribute<P: Parser>(q: &str) {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .attributes(vec![KeyValue::new("code", AnyValue::new_string("ERR-001"))])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .attributes(vec![KeyValue::new("code", AnyValue::new_string("OK-200"))])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .attributes(vec![KeyValue::new("code", AnyValue::new_string("ERR-502"))])
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(q, to_logs_data(log_records.clone())).await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_with_substring_on_attribute_kql_parser() {
        test_filter_with_substring_on_attribute::<KqlParser>(
            r#"logs | where substring(attributes["code"], 0, 3) == "ERR""#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_filter_with_substring_on_attribute_opl_parser() {
        test_filter_with_substring_on_attribute::<OplParser>(
            r#"logs | where substring(attributes["code"], 0, 3) == "ERR""#,
        )
        .await;
    }

    /// Filter using contains where the needle is a column reference (not a literal).
    /// This exercises the `try_from_contains_expr_via_expr_eval` fallback.
    async fn test_filter_contains_column_needle<P: Parser>(q: &str) {
        let log_records = vec![
            LogRecord::build()
                .severity_text("error in module auth")
                .event_name("auth")
                .finish(),
            LogRecord::build()
                .severity_text("warning from module payments")
                .event_name("payments")
                .finish(),
            LogRecord::build()
                .severity_text("error in module auth")
                .event_name("missing")
                .finish(),
        ];

        // contains(severity_text, event_name) -- needle is a column, not a literal
        let result = exec_logs_pipeline::<P>(q, to_logs_data(log_records.clone())).await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[1].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_contains_column_needle_kql_parser() {
        test_filter_contains_column_needle::<KqlParser>(
            r#"logs | where severity_text contains event_name"#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_filter_contains_column_needle_opl_parser() {
        test_filter_contains_column_needle::<OplParser>(
            r#"logs | where contains(severity_text, event_name)"#,
        )
        .await;
    }

    /// Filter using contains where the needle is an attribute (cross-scope contains).
    /// This exercises the expression-eval fallback for contains with cross-scope args.
    async fn test_filter_contains_attribute_needle<P: Parser>(q: &str) {
        let log_records = vec![
            LogRecord::build()
                .severity_text("error: timeout occurred")
                .event_name("1")
                .attributes(vec![KeyValue::new(
                    "keyword",
                    AnyValue::new_string("timeout"),
                )])
                .finish(),
            LogRecord::build()
                .severity_text("info: all good")
                .event_name("2")
                .attributes(vec![KeyValue::new(
                    "keyword",
                    AnyValue::new_string("failure"),
                )])
                .finish(),
            LogRecord::build()
                .severity_text("warn: disk failure detected")
                .event_name("3")
                .attributes(vec![KeyValue::new(
                    "keyword",
                    AnyValue::new_string("failure"),
                )])
                .finish(),
        ];

        // contains(severity_text, attributes["keyword"]) -- cross-scope contains
        let result = exec_logs_pipeline::<P>(q, to_logs_data(log_records.clone())).await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_contains_attribute_needle_kql_parser() {
        test_filter_contains_attribute_needle::<KqlParser>(
            r#"logs | where severity_text contains attributes["keyword"]"#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_filter_contains_attribute_needle_opl_parser() {
        test_filter_contains_attribute_needle::<OplParser>(
            r#"logs | where contains(severity_text, attributes["keyword"])"#,
        )
        .await;
    }

    /// Filter using contains where both haystack and needle are attributes (cross-scope
    /// on both sides). This exercises `build_scoped_contains_expr` with a Join.
    async fn test_filter_contains_attribute_both_sides<P: Parser>(q: &str) {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .attributes(vec![
                    KeyValue::new("haystack", AnyValue::new_string("hello world")),
                    KeyValue::new("needle", AnyValue::new_string("world")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("2")
                .attributes(vec![
                    KeyValue::new("haystack", AnyValue::new_string("foo bar")),
                    KeyValue::new("needle", AnyValue::new_string("baz")),
                ])
                .finish(),
            LogRecord::build()
                .event_name("3")
                .attributes(vec![
                    KeyValue::new("haystack", AnyValue::new_string("quick brown fox")),
                    KeyValue::new("needle", AnyValue::new_string("brown")),
                ])
                .finish(),
        ];

        let result = exec_logs_pipeline::<P>(q, to_logs_data(log_records.clone())).await;
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone(), log_records[2].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_contains_attribute_both_sides_kql_parser() {
        test_filter_contains_attribute_both_sides::<KqlParser>(
            r#"logs | where attributes["haystack"] contains attributes["needle"]"#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_filter_contains_attribute_both_sides_opl_parser() {
        test_filter_contains_attribute_both_sides::<OplParser>(
            r#"logs | where contains(attributes["haystack"], attributes["needle"])"#,
        )
        .await;
    }

    #[tokio::test]
    async fn test_filter_check_signal_types() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .attributes(vec![])
                .finish(),
        ];

        let query = "signals | where is Log";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let logs_input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records)));
        let logs_ouptut = pipeline.execute(logs_input.clone()).await.unwrap();

        assert_eq!(logs_input, logs_ouptut);

        let traces_input = otlp_to_otap(&OtlpProtoMessage::Traces(to_traces_data(vec![
            Span::default(),
        ])));
        let traces_ouptut = pipeline.execute(traces_input).await.unwrap();

        // assert it returns empty traces
        assert_eq!(traces_ouptut, OtapArrowRecords::Traces(Traces::default()));
    }

    #[tokio::test]
    async fn test_filter_check_signal_type_inverted() {
        let log_records = vec![
            LogRecord::build()
                .event_name("1")
                .attributes(vec![])
                .finish(),
        ];

        let query = "signals | where not(is Log)";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let logs_input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records)));
        let logs_ouptut = pipeline.execute(logs_input).await.unwrap();

        // assert it returns empty traces
        assert_eq!(logs_ouptut, OtapArrowRecords::Logs(Logs::default()));

        let traces_input = otlp_to_otap(&OtlpProtoMessage::Traces(to_traces_data(vec![
            Span::default(),
        ])));
        let traces_ouptut = pipeline.execute(traces_input.clone()).await.unwrap();

        assert_eq!(traces_input, traces_ouptut);
    }

    /// Scenario: Filter a metrics stream using `is <MetricType>` predicates.
    /// Guarantees: Only metrics of the requested concrete type remain after filtering.
    #[tokio::test]
    async fn test_filter_check_metric_type() {
        let gauge_metric = Metric::build()
            .name("gauge_metric")
            .data_gauge(Gauge {
                data_points: vec![NumberDataPoint::build().finish()],
            })
            .finish();
        let sum_metric = Metric::build()
            .name("sum_metric")
            .data_sum(Sum {
                data_points: vec![NumberDataPoint::build().finish()],
                ..Default::default()
            })
            .finish();
        let histogram_metric = Metric::build()
            .name("histogram_metric")
            .data_histogram(Histogram {
                data_points: vec![HistogramDataPoint::build().finish()],
                aggregation_temporality: AggregationTemporality::Unspecified as i32,
            })
            .finish();
        let exp_histogram_metric = Metric::build()
            .name("exp_histogram_metric")
            .data_exponential_histogram(ExponentialHistogram {
                data_points: vec![
                    ExponentialHistogramDataPoint::build()
                        .positive(Buckets::default())
                        .negative(Buckets::default())
                        .finish(),
                ],
                aggregation_temporality: AggregationTemporality::Unspecified as i32,
            })
            .finish();
        let summary_metric = Metric::build()
            .name("summary_metric")
            .data_summary(Summary {
                data_points: vec![SummaryDataPoint::build().finish()],
            })
            .finish();

        let input = to_metrics_data(vec![
            gauge_metric.clone(),
            sum_metric.clone(),
            histogram_metric.clone(),
            exp_histogram_metric.clone(),
            summary_metric.clone(),
        ]);

        // helper to assert on which metrics were present after filtering
        let assert_results = |result: MetricsData, expected| {
            assert_eq!(result.resource_metrics.len(), 1);
            assert_eq!(result.resource_metrics[0].scope_metrics.len(), 1);
            pretty_assertions::assert_eq!(
                result.resource_metrics[0].scope_metrics[0].metrics,
                expected
            );
        };

        let query = "metrics | where is Gauge";
        let result = exec_metrics_pipeline::<OplParser>(query, input.clone()).await;
        assert_results(result, vec![gauge_metric.clone()]);

        let query = "metrics | where is Sum";
        let result = exec_metrics_pipeline::<OplParser>(query, input.clone()).await;
        assert_results(result, vec![sum_metric.clone()]);

        let query = "metrics | where is Histogram";
        let result = exec_metrics_pipeline::<OplParser>(query, input.clone()).await;
        assert_results(result, vec![histogram_metric.clone()]);

        let query = "metrics | where is ExponentialHistogram";
        let result = exec_metrics_pipeline::<OplParser>(query, input.clone()).await;
        assert_results(result, vec![exp_histogram_metric.clone()]);

        let query = "metrics | where is Summary";
        let result = exec_metrics_pipeline::<OplParser>(query, input.clone()).await;
        assert_results(result, vec![summary_metric.clone()]);
    }

    /// Scenario: Run selecting some concrete metric type against a mixed stream of batches of
    /// various signal types
    /// Guarantees: Only rows from metrics batches having the selected metric type remain
    #[tokio::test]
    async fn test_filter_check_signal_type_as_concrete_metric_type() {
        let logs_batch = vec![LogRecord::build().finish()];
        let spans_batch = vec![Span::build().finish()];
        let metrics_batch = vec![Metric::build().data_gauge(Gauge::default()).finish()];

        let query = "signals | where is Gauge";
        let parser_result = OplParser::parse(query).unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();

        let logs_result = pipeline.execute(to_otap_logs(logs_batch)).await.unwrap();
        assert!(logs_result.is_empty());

        let spans_result = pipeline.execute(to_otap_traces(spans_batch)).await.unwrap();
        assert!(spans_result.is_empty());

        let metrics_result = pipeline
            .execute(to_otap_metrics(metrics_batch.clone()))
            .await
            .unwrap();
        let OtlpProtoMessage::Metrics(result) = otap_to_otlp(&metrics_result) else {
            panic!("invalid signal type after conversion")
        };
        assert_eq!(result.resource_metrics.len(), 1);
        assert_eq!(result.resource_metrics[0].scope_metrics.len(), 1);
        pretty_assertions::assert_eq!(
            result.resource_metrics[0].scope_metrics[0].metrics,
            metrics_batch
        );
    }

    #[tokio::test]
    async fn test_filter_by_attr_type() {
        let log_records = vec![
            LogRecord::build()
                .attributes([
                    KeyValue::new("attr_always_string", AnyValue::new_string("hello")),
                    KeyValue::new("attr_always_int", AnyValue::new_int(1)),
                    KeyValue::new("mixed_types", AnyValue::new_string("hello")),
                ])
                .finish(),
            LogRecord::build()
                .attributes([
                    KeyValue::new("attr_always_string", AnyValue::new_string("hello")),
                    KeyValue::new("mixed_types", AnyValue::new_bool(false)),
                ])
                .finish(),
        ];

        // check selects correctly all rows when they all have the attribute with the matching type
        let query = "logs | where attributes[\"attr_always_string\"] is String";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;

        let expected = vec![log_records[0].clone(), log_records[1].clone()];
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &expected
        );

        // check we can invert the case above
        let query = "logs | where not(attributes[\"attr_always_string\"] is String)";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
        assert_eq!(result.resource_logs.len(), 0, "expected empty result");

        // check omits correctly all rows when  they all have the attribute with a non-matching type
        let query = "logs | where attributes[\"attr_always_string\"] is Integer";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
        assert_eq!(result.resource_logs.len(), 0, "expected empty result");

        // check we select correctly only some rows have the attribute
        let query = "logs | where attributes[\"attr_always_int\"] is Integer";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
        let expected = vec![log_records[0].clone()];
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &expected
        );

        // check we select correctly only some rows have the attribute
        let query = "logs | where attributes[\"mixed_types\"] is String";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
        let expected = vec![log_records[0].clone()];
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &expected
        );

        // check we select correctly only some rows have the attribute
        let query = "logs | where attributes[\"mixed_types\"] is Boolean";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
        let expected = vec![log_records[1].clone()];
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &expected
        );
    }

    #[tokio::test]
    async fn test_filter_by_attr_array_map_null_type() {
        let log_records = vec![
            LogRecord::build()
                .attributes([KeyValue::new(
                    "complex",
                    AnyValue::new_array(vec![AnyValue::new_int(1), AnyValue::new_int(2)]),
                )])
                .finish(),
            LogRecord::build()
                .attributes([KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new("nested", AnyValue::new_bool(true))]),
                )])
                .finish(),
            LogRecord::build()
                .attributes([KeyValue::new("complex", AnyValue::default())])
                .finish(),
            LogRecord::build()
                .attributes([KeyValue::new("complex", AnyValue::new_string("hello"))])
                .finish(),
        ];

        let cases = [
            ("Array", log_records[0].clone()),
            ("Map", log_records[1].clone()),
            ("Null", log_records[2].clone()),
        ];

        for (value_type, expected_record) in cases {
            let query = format!("logs | where attributes[\"complex\"] is {value_type}");
            let result =
                exec_logs_pipeline::<OplParser>(&query, to_logs_data(log_records.clone())).await;
            assert_eq!(
                &result.resource_logs[0].scope_logs[0].log_records,
                &[expected_record],
                "value_type={value_type}"
            );
        }
    }

    /// Scenario: Filter logs by resolved and null nested serialized attributes.
    /// Guarantees: Nested comparisons and null predicates select the expected logs.
    #[tokio::test]
    async fn test_filter_by_nested_serialized_attribute() {
        let log_records = vec![
            LogRecord::build()
                .attributes([KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![
                        KeyValue::new("name", AnyValue::new_string("a")),
                        KeyValue::new("count", AnyValue::new_int(2)),
                    ]),
                )])
                .finish(),
            LogRecord::build()
                .attributes([KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new("name", AnyValue::new_string("b"))]),
                )])
                .finish(),
            LogRecord::build()
                .attributes([KeyValue::new("complex", AnyValue::new_string("a"))])
                .finish(),
            LogRecord::build().finish(),
            LogRecord::build()
                .attributes([KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new("name", AnyValue::default())]),
                )])
                .finish(),
        ];

        let cases = [
            (
                r#"logs | where attributes["complex"]["name"] == "a""#,
                vec![0],
            ),
            (
                r#"logs | where attributes["complex"]["count"] > 1"#,
                vec![0],
            ),
            (
                r#"logs | where attributes["complex"]["name"] == null"#,
                vec![2, 3, 4],
            ),
            (
                r#"logs | where not(attributes["complex"]["name"] == null)"#,
                vec![0, 1],
            ),
        ];

        for (query, expected_indices) in cases {
            let result =
                exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
            let expected = expected_indices
                .into_iter()
                .map(|index| log_records[index].clone())
                .collect::<Vec<_>>();
            let actual = &result.resource_logs[0].scope_logs[0].log_records;
            assert_eq!(actual.len(), expected.len(), "{query}");
            for expected_record in &expected {
                assert!(actual.contains(expected_record), "{query}");
            }
        }
    }

    /// Scenario: Filter spans by a nested serialized attribute leaf.
    /// Guarantees: Only spans whose nested leaf matches are kept.
    #[tokio::test]
    async fn test_filter_spans_by_nested_serialized_attribute() {
        let span = |name: &str| {
            Span::build()
                .trace_id(vec![1; 16])
                .span_id(vec![1; 8])
                .status(Status::default())
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new("name", AnyValue::new_string(name))]),
                )])
                .finish()
        };
        let spans = vec![span("a"), span("b")];

        let parser_result =
            OplParser::parse(r#"traces | where attributes["complex"]["name"] == "b""#).unwrap();
        let mut pipeline = Pipeline::try_new(parser_result.pipeline).unwrap();
        let result = pipeline
            .execute(to_otap_traces(spans.clone()))
            .await
            .unwrap();

        let traces_data = otap_to_traces_data(result);
        pretty_assertions::assert_eq!(
            &traces_data.resource_spans[0].scope_spans[0].spans,
            &[spans[1].clone()]
        );
    }

    #[tokio::test]
    async fn test_filter_by_attr_bytes_type() {
        let log_records = vec![
            LogRecord::build()
                .attributes([
                    KeyValue::new("attr_bytes", AnyValue::new_bytes(b"hello")),
                    KeyValue::new("mixed_types", AnyValue::new_bytes(b"world")),
                ])
                .finish(),
            LogRecord::build()
                .attributes([
                    KeyValue::new("attr_bytes", AnyValue::new_bytes(b"hello")),
                    KeyValue::new("mixed_types", AnyValue::new_string("text")),
                ])
                .finish(),
        ];

        // all rows match when all have a Bytes attribute
        let query = r#"logs | where attributes["attr_bytes"] is Bytes"#;
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
        let expected = vec![log_records[0].clone(), log_records[1].clone()];
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &expected
        );

        // inverted: no rows
        let query = r#"logs | where not(attributes["attr_bytes"] is Bytes)"#;
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
        assert_eq!(result.resource_logs.len(), 0, "expected empty result");

        // Bytes attribute is not matched by String
        let query = r#"logs | where attributes["attr_bytes"] is String"#;
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
        assert_eq!(result.resource_logs.len(), 0, "expected empty result");

        // only the row whose mixed_types is Bytes is selected
        let query = r#"logs | where attributes["mixed_types"] is Bytes"#;
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
        let expected = vec![log_records[0].clone()];
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &expected
        );
    }

    #[tokio::test]
    async fn test_filter_by_known_type() {
        let log_records = vec![
            LogRecord::build().severity_text("DEBUG").finish(),
            LogRecord::build().severity_text("INFO").finish(),
        ];

        let query = "logs | where severity_text is String";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;

        let expected = vec![log_records[0].clone(), log_records[1].clone()];
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &expected
        );

        let query = "logs | where severity_text is Integer";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;
        assert_eq!(result.resource_logs.len(), 0, "expected empty result");
    }

    #[tokio::test]
    async fn test_filter_by_type_before_predicate_requiring_type() {
        let log_records = vec![
            LogRecord::build()
                .severity_text("DEBUG")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("hi"))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("HELLO"))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("goodbye"))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("x", AnyValue::new_bool(false))])
                .finish(),
        ];

        let query = "logs | where attributes[\"x\"] is String and matches(lower_case(attributes[\"x\"]), r\"h.*\")";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;

        let expected = vec![log_records[0].clone(), log_records[1].clone()];
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &expected
        );

        let query = "logs | where attributes[\"x\"] is String and contains(lower_case(attributes[\"x\"]), \"h\")";
        let result =
            exec_logs_pipeline::<OplParser>(query, to_logs_data(log_records.clone())).await;

        let expected = vec![log_records[0].clone(), log_records[1].clone()];
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &expected
        );
    }

    /// Scenario: A five-attribute traffic-generator-shaped log record joins two attribute predicates.
    /// Guarantees: Scalar false filters the record, while scalar true keeps it without terminating filtering.
    #[tokio::test]
    async fn test_filter_attributes_all_scalar_result() {
        let log_records = vec![
            LogRecord::build()
                .attributes([
                    KeyValue::new("thread.id", AnyValue::new_int(0)),
                    KeyValue::new("thread.name", AnyValue::new_string("worker")),
                    KeyValue::new("code.function", AnyValue::new_string("run")),
                    KeyValue::new("code.namespace", AnyValue::new_string("example")),
                    KeyValue::new("code.filepath", AnyValue::new_string("main.rs")),
                ])
                .finish(),
        ];

        let result = exec_logs_pipeline::<OplParser>(
            r#"logs | where (attributes["code.function"] == "foo") and not(contains(attributes["thread.name"], "bar"))"#,
            to_logs_data(log_records.clone()),
        )
        .await;

        assert!(result.resource_logs.is_empty());

        let result = exec_logs_pipeline::<OplParser>(
            r#"logs | where (attributes["code.function"] == "run") and not(contains(attributes["thread.name"], "bar"))"#,
            to_logs_data(log_records.clone()),
        )
        .await;

        assert!(!result.resource_logs.is_empty());
        assert_eq!(
            &result.resource_logs[0].scope_logs[0].log_records,
            &[log_records[0].clone()]
        );
    }
}
