// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Prepared OPL predicate selection over OTAP metric and datapoint batches.
//!
//! Compiles optional metric-level and datapoint-level OPL [`LogicalExpression`]s
//! once during initialization and evaluates them natively against incoming
//! [`OtapArrowRecords`] batches to produce Arrow [`BooleanArray`] selection
//! masks without rebuilding physical plans on every batch.

use arrow::array::{Array, BooleanArray, UInt8Array};
use arrow::buffer::BooleanBuffer;
use arrow::compute::kernels::boolean::and_kleene;
use datafusion::execution::context::SessionContext;
use datafusion::logical_expr::ColumnarValue;
use otel_arrow_contrib_data_engine_expressions::{LogicalExpression, PipelineFunction};
use otel_arrow_dfe_engine::pdata_context::NodeBindings;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::otlp::metrics::MetricType;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::consts;

use crate::error::Result;
use crate::pipeline::Pipeline;
use crate::pipeline::expr::eval::{EvalContext, align_value_to_record};
use crate::pipeline::expr::planner::ExprPlanner;
use crate::pipeline::expr::types::MetricDataPointType;
use crate::pipeline::expr::{ChildRecordKind, DataScope, RecordScope, ScopedExpr};
use crate::pipeline::filter::{align_selection_to_root, scoped_value_to_boolean_array};
use crate::pipeline::planner::{
    AttributesIdentifier, DataPointContext, MetricTypeContext, RecordType, SignalContext,
    SignalKind,
};
use crate::pipeline::state::ExecutionState;

/// Pre-evaluated boolean masks for a matching `UnivariateMetrics` + `NumberDataPoints` batch.
#[derive(Debug)]
pub struct MetricSelectionMasks {
    /// Optional mask over `UnivariateMetrics` rows (`None` means all rows match).
    pub metric_mask: Option<BooleanArray>,
    /// Optional mask over `NumberDataPoints` rows (`None` means all rows match).
    pub dp_mask: Option<BooleanArray>,
}

/// Compiled OPL metric and datapoint predicates reused across OTAP batches.
pub struct PreparedMetricSelection {
    metric_type: Option<MetricType>,
    metric_predicate: Option<ScopedExpr>,
    datapoint_predicate: Option<ScopedExpr>,
    session_ctx: SessionContext,
}

impl PreparedMetricSelection {
    /// Compile optional metric-level and datapoint-level OPL predicates.
    pub fn try_new(
        metric_type: Option<MetricType>,
        metric_predicate: Option<(LogicalExpression, Vec<PipelineFunction>)>,
        datapoint_predicate: Option<(LogicalExpression, Vec<PipelineFunction>)>,
        node_bindings: &NodeBindings,
    ) -> Result<Self> {
        let metric_ctx = match metric_type {
            Some(mt) => MetricTypeContext::Single(mt),
            None => MetricTypeContext::All,
        };
        let planned_metric = metric_predicate
            .map(|(expr, funcs)| {
                let planner = ExprPlanner::new(
                    true,
                    RecordType::Signal(SignalContext::Single(SignalKind::Metrics(metric_ctx))),
                    node_bindings,
                );
                planner.plan_logical(&expr, &funcs)
            })
            .transpose()?;

        let planned_dp = datapoint_predicate
            .map(|(expr, funcs)| {
                let planner = ExprPlanner::new(
                    true,
                    RecordType::DataPoint(DataPointContext::Single(
                        MetricDataPointType::NumberDataPoint,
                    )),
                    node_bindings,
                );
                planner.plan_logical(&expr, &funcs)
            })
            .transpose()?;

        Ok(Self {
            metric_type,
            metric_predicate: planned_metric,
            datapoint_predicate: planned_dp,
            session_ctx: Pipeline::create_session_context(),
        })
    }

    /// Evaluate the compiled predicates against `records`.
    ///
    /// Callers must ensure transport-optimized IDs have been decoded if predicates
    /// reference resource, scope, or datapoint attributes.
    ///
    /// Returns `Ok(None)` when no rows can match (fast passthrough exit), or
    /// `Ok(Some(masks))` with the non-empty metric and datapoint row masks.
    pub fn evaluate(&mut self, records: &OtapArrowRecords) -> Result<Option<MetricSelectionMasks>> {
        let Some(metrics_rb) = records.get(ArrowPayloadType::UnivariateMetrics) else {
            return Ok(None);
        };
        let metric_rows = metrics_rb.num_rows();
        if metric_rows == 0 {
            return Ok(None);
        }
        let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
            return Ok(None);
        };
        let dp_rows = dp_rb.num_rows();
        if dp_rows == 0 {
            return Ok(None);
        }

        let exec_state = ExecutionState::default();

        // 1. Metric-type mask (if scoped to e.g. Sum or Gauge).
        let type_mask = self.metric_type.map(|want| {
            let want_code = want as u8;
            match metrics_rb
                .column_by_name(consts::METRIC_TYPE)
                .and_then(|c| c.as_any().downcast_ref::<UInt8Array>())
            {
                Some(col) => BooleanArray::from_iter(
                    (0..metric_rows).map(|r| Some(col.is_valid(r) && col.value(r) == want_code)),
                ),
                None => BooleanArray::new(BooleanBuffer::new_unset(metric_rows), None),
            }
        });
        if type_mask.as_ref().is_some_and(|m| m.true_count() == 0) {
            return Ok(None);
        }

        // 2. Compiled OPL metric predicate.
        let pred_metric_mask = if let Some(pred) = self.metric_predicate.as_mut() {
            let eval_ctx = EvalContext::new(&self.session_ctx, &exec_state);
            let mask = match pred.execute_as_value(records, &eval_ctx)? {
                None => BooleanArray::new(BooleanBuffer::new_unset(metric_rows), None),
                Some(sv) => {
                    if sv.scope != DataScope::Record(RecordScope::Signal)
                        && !matches!(sv.scope, DataScope::RootParent(_))
                        && sv.scope != DataScope::StaticScalar
                    {
                        align_selection_to_root(Some(sv), records, &eval_ctx)?
                    } else {
                        scoped_value_to_boolean_array(sv.values, metric_rows)?
                    }
                }
            };
            if mask.true_count() == 0 {
                return Ok(None);
            }
            Some(mask)
        } else {
            None
        };

        let metric_mask = match (type_mask, pred_metric_mask) {
            (Some(a), Some(b)) => {
                let combined = and_kleene(&a, &b)?;
                if combined.true_count() == 0 {
                    return Ok(None);
                }
                Some(combined)
            }
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        // 3. Compiled OPL datapoint predicate.
        let dp_mask = if let Some(pred) = self.datapoint_predicate.as_mut() {
            let eval_ctx = EvalContext::new_for_metrics_data_points(
                MetricDataPointType::NumberDataPoint,
                &self.session_ctx,
                &exec_state,
            );
            let mask = match pred.execute_as_value(records, &eval_ctx)? {
                None => BooleanArray::new(BooleanBuffer::new_unset(dp_rows), None),
                Some(mut sv) => {
                    if matches!(sv.values, ColumnarValue::Array(_))
                        && !matches!(
                            sv.scope,
                            DataScope::Record(RecordScope::Child(ChildRecordKind::DataPoint))
                        )
                    {
                        if matches!(
                            sv.scope,
                            DataScope::AttributesAll(AttributesIdentifier::NonRecord(_))
                        ) && let Some(root_rb) = records.root_record_batch()
                        {
                            sv = align_value_to_record(sv, RecordScope::Signal, root_rb, records)?;
                        }
                        sv = align_value_to_record(
                            sv,
                            RecordScope::Child(ChildRecordKind::DataPoint),
                            dp_rb,
                            records,
                        )?;
                    }
                    scoped_value_to_boolean_array(sv.values, dp_rows)?
                }
            };
            if mask.true_count() == 0 {
                return Ok(None);
            }
            Some(mask)
        } else {
            None
        };

        Ok(Some(MetricSelectionMasks {
            metric_mask,
            dp_mask,
        }))
    }

    /// Returns `true` if at least one metric and datapoint row satisfy the selection.
    pub fn has_matches(&mut self, records: &OtapArrowRecords) -> Result<bool> {
        Ok(self.evaluate(records)?.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::default_parser_options;
    use otel_arrow_dfe_pdata::otap::Logs;
    use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::InstrumentationScope;
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
        AggregationTemporality, Gauge, Metric, MetricsData, NumberDataPoint, ResourceMetrics,
        ScopeMetrics, Sum,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;
    use otel_arrow_dfe_pdata::testing::round_trip::otlp_to_otap;
    use otel_arrow_dfe_query_engine_languages::opl::parser::OplParser;

    fn make_sum_batch(is_monotonic: bool, start_ts: u64, ts: u64) -> OtapArrowRecords {
        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("req_total")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            is_monotonic,
                            vec![
                                NumberDataPoint::build()
                                    .start_time_unix_nano(start_ts)
                                    .time_unix_nano(ts)
                                    .value_int(42)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                ],
            )],
        )]);
        otlp_to_otap(&OtlpProtoMessage::Metrics(md))
    }

    #[test]
    fn prepared_selection_matches_cumulative_monotonic_sum_missing_start() {
        let m_pred = OplParser::parse_logical_expr_with_options(
            "is_monotonic == true and aggregation_temporality == 2",
            default_parser_options(),
        )
        .expect("parse metric predicate");
        let dp_pred = OplParser::parse_logical_expr_with_options(
            r#"start_time_unix_nano == null or start_time_unix_nano == timestamp"1970-01-01T00:00:00Z" or start_time_unix_nano == time_unix_nano"#,
            default_parser_options(),
        )
        .expect("parse datapoint predicate");
        let mut sel = PreparedMetricSelection::try_new(
            Some(MetricType::Sum),
            Some(m_pred),
            Some(dp_pred),
            &NodeBindings::default(),
        )
        .expect("plan selection");

        // Matching: cumulative monotonic Sum with start_time == 0.
        let matching = make_sum_batch(true, 0, 1000);
        let masks = sel
            .evaluate(&matching)
            .expect("eval matching")
            .expect("should match");
        assert_eq!(masks.metric_mask.expect("metric mask").true_count(), 1);
        assert_eq!(masks.dp_mask.expect("dp mask").true_count(), 1);

        // Passthrough: start_time already set (< time_unix_nano).
        let preset = make_sum_batch(true, 500, 1000);
        assert!(!sel.has_matches(&preset).expect("eval preset"));

        // Non-monotonic Sum: rejected by metric predicate.
        let non_mono = make_sum_batch(false, 0, 1000);
        assert!(!sel.has_matches(&non_mono).expect("eval non-monotonic"));

        // Gauge: rejected by metric_type.
        let gauge_md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("temp")
                        .data_gauge(Gauge::new(vec![
                            NumberDataPoint::build()
                                .time_unix_nano(1000u64)
                                .value_int(7)
                                .finish(),
                        ]))
                        .finish(),
                ],
            )],
        )]);
        let gauge = otlp_to_otap(&OtlpProtoMessage::Metrics(gauge_md));
        assert!(!sel.has_matches(&gauge).expect("eval gauge"));

        // Non-metric Logs batch returns None without error.
        let logs = OtapArrowRecords::Logs(Logs::default());
        assert!(!sel.has_matches(&logs).expect("eval logs"));
    }

    #[test]
    fn prepared_selection_intersects_partial_multi_row_masks() {
        let m_pred = OplParser::parse_logical_expr_with_options(
            "is_monotonic == true and aggregation_temporality == 2",
            default_parser_options(),
        )
        .expect("parse metric predicate");
        let dp_pred = OplParser::parse_logical_expr_with_options(
            r#"start_time_unix_nano == null or start_time_unix_nano == timestamp"1970-01-01T00:00:00Z""#,
            default_parser_options(),
        )
        .expect("parse datapoint predicate");
        let mut sel = PreparedMetricSelection::try_new(
            Some(MetricType::Sum),
            Some(m_pred),
            Some(dp_pred),
            &NodeBindings::default(),
        )
        .expect("plan selection");

        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("mono_sum")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .start_time_unix_nano(0u64)
                                    .time_unix_nano(1000u64)
                                    .value_int(1)
                                    .finish(),
                                NumberDataPoint::build()
                                    .start_time_unix_nano(500u64)
                                    .time_unix_nano(1000u64)
                                    .value_int(2)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                    Metric::build()
                        .name("non_mono_sum")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            false,
                            vec![
                                NumberDataPoint::build()
                                    .start_time_unix_nano(0u64)
                                    .time_unix_nano(1000u64)
                                    .value_int(3)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                ],
            )],
        )]);
        let batch = otlp_to_otap(&OtlpProtoMessage::Metrics(md));
        let masks = sel
            .evaluate(&batch)
            .expect("eval mixed")
            .expect("should match partial rows");
        let m_mask = masks.metric_mask.expect("metric mask");
        let d_mask = masks.dp_mask.expect("dp mask");
        assert_eq!(m_mask.len(), 2);
        assert_eq!(m_mask.true_count(), 1);
        assert_eq!(d_mask.len(), 3);
        assert_eq!(d_mask.true_count(), 2);
    }
}
