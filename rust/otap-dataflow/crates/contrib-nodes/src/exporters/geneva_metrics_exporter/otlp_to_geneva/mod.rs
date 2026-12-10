// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! OTLP metrics to Geneva protocol model mapping.

mod attributes;
mod config;
mod exemplars;
mod histograms;
mod memory;
mod normalization;

use std::rc::Rc;
use std::str::{self, Utf8Error};

use otel_arrow_dfe_pdata::arrays::sanitize::CooperativeBudget;
#[cfg(test)]
use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
    Exemplar as OtlpExemplar, ExponentialHistogramDataPoint, HistogramDataPoint, NumberDataPoint,
    ScopeMetrics, exemplar, metric, number_data_point,
};
use otel_arrow_dfe_pdata::views::otlp::bytes::metrics::RawMetricsData;
use otel_arrow_dfe_pdata_views::views::common::{AttributeView, InstrumentationScopeView};
use otel_arrow_dfe_pdata_views::views::metrics::{
    AggregationTemporality, BucketsView, DataType, DataView, ExemplarView,
    ExponentialHistogramDataPointView, ExponentialHistogramView, GaugeView, HistogramDataPointView,
    HistogramView, MetricView, MetricsView, NumberDataPointView, ResourceMetricsView,
    ScopeMetricsView, SumView, SummaryView, Value,
};
use otel_arrow_dfe_pdata_views::views::resource::ResourceView;
use thiserror::Error;

#[cfg(test)]
use super::encoder::IS_RAW_DATA;
use super::encoder::{
    COUNT, EXEMPLAR, HISTOGRAM, MAX, METRIC_ORIGIN_OPEN_TELEMETRY, METRIC_TYPE_CUMULATIVE_COUNTER,
    METRIC_TYPE_CUMULATIVE_EXPONENTIAL_HISTOGRAM, METRIC_TYPE_CUMULATIVE_HISTOGRAM,
    METRIC_TYPE_CUMULATIVE_UP_DOWN_COUNTER, METRIC_TYPE_DELTA_COUNTER,
    METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM, METRIC_TYPE_DELTA_HISTOGRAM, METRIC_TYPE_GAUGE, MIN,
    Metric, MetricExemplar, MetricHistogram, MetricValues, NumericValues, Packet, SUM,
    metric_work_bytes,
};
#[cfg(test)]
use attributes::{MAX_DIMENSION_NAME_UTF16_UNITS, MAX_DIMENSION_VALUE_UTF16_UNITS};
use attributes::{
    NAMESPACE_ATTRIBUTE, apply_scope_resource_overrides, attribute_string,
    default_resource_context, point_context, resource_context, selected_scope_dimensions,
};
use exemplars::map_exemplars;
use histograms::{
    ExplicitHistogram, MAX_EXPONENTIAL_SCALE, MIN_EXPONENTIAL_SCALE, bucket_sum,
    downscale_if_required, explicit_histogram, sparse_buckets,
};
pub(crate) use memory::DEFAULT_MAX_MAPPING_BYTES;
use memory::MappingMemory;

pub(crate) use config::default_max_mapping_bytes;
pub use config::{Config, ScopeAttributes};

const DOTNET_UNIX_EPOCH_OFFSET_SECONDS: u64 = 62_135_596_800;
const NANOS_PER_SECOND: u64 = 1_000_000_000;
const NANOS_PER_DOTNET_TICK: u64 = 100;
const DOTNET_TICKS_PER_SECOND: u64 = NANOS_PER_SECOND / NANOS_PER_DOTNET_TICK;
const MAX_METRIC_NAME_UTF16_UNITS: usize = 512;
const BANNED_METRIC_NAMESPACES: &[&str] = &["_azure_managed_prometheus"];

/// Result of mapping one OTLP export request.
#[derive(Clone, Debug, PartialEq)]
pub struct MappingOutcome {
    /// Geneva protocol packet for the configured monitoring account.
    pub packet: Packet,
    /// Number of unsupported or invalid data points that were not mapped.
    pub rejected_data_points: usize,
    /// Cardinality-overflow diagnostics generated from reserved OTLP metadata.
    pub cardinality_overflows: Vec<CardinalityOverflow>,
}

/// Diagnostic context for an OTLP data point marked as a cardinality overflow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardinalityOverflow {
    /// Monitoring account configured for the mapping.
    pub monitoring_account: String,
    /// Namespace selected for the faulting metric.
    pub namespace: Rc<str>,
    /// Name of the faulting metric.
    pub metric_name: String,
}

/// Request-level mapping failure.
#[derive(Debug, Error)]
pub enum MappingError {
    /// Mapping would exceed the configured conservative allocation budget.
    #[error("Geneva metrics mapping exceeds max_mapping_bytes ({maximum} bytes)")]
    MemoryLimit {
        /// Maximum accounted mapping allocation bytes per input.
        maximum: usize,
    },
    /// A string field contains invalid UTF-8.
    #[error("invalid UTF-8 in OTLP metrics request: {0}")]
    InvalidUtf8(#[from] Utf8Error),
    /// The mapping configuration is invalid.
    #[error("invalid Geneva metrics mapping configuration: {0}")]
    InvalidConfig(String),
    /// The packet timestamp exceeds the protocol time representation.
    #[error("OTLP receive timestamp exceeds the protocol time representation")]
    ReceiveTimeOverflow,
}

#[derive(Clone, Debug)]
struct ResourceContext {
    namespace: Rc<str>,
    dimensions: Vec<super::encoder::Dimension>,
    original_dimensions: Vec<super::encoder::Dimension>,
}

#[derive(Clone, Debug)]
struct PointContext {
    namespace: Rc<str>,
    dimensions: Vec<super::encoder::Dimension>,
}

struct MapPointResult {
    metric: Option<Metric>,
    overflow: Option<CardinalityOverflow>,
    /// Input bytes scanned while mapping, charged even if the point is rejected or compacted.
    input_bytes: usize,
}

impl MapPointResult {
    fn rejected(overflow: Option<CardinalityOverflow>) -> Self {
        Self {
            metric: None,
            overflow,
            input_bytes: 0,
        }
    }

    fn mapped(metric: Metric, overflow: Option<CardinalityOverflow>) -> Self {
        Self {
            metric: Some(metric),
            overflow,
            input_bytes: 0,
        }
    }

    fn add_input_bytes(mut self, input_bytes: usize) -> Self {
        self.input_bytes = self.input_bytes.saturating_add(input_bytes);
        self
    }
}

/// Maps any OTLP or OTAP metrics view into a single packet for the configured monitoring account.
pub async fn map_metrics<M>(
    metrics: &M,
    config: &Config,
    receive_time_unix_nano: u64,
) -> Result<MappingOutcome, MappingError>
where
    M: MetricsView,
{
    config.validate().map_err(MappingError::InvalidConfig)?;
    let memory = MappingMemory::new(config.max_mapping_bytes);
    map_metrics_with_memory(metrics, config, receive_time_unix_nano, &memory).await
}

pub(super) async fn map_otlp_bytes(
    bytes: &[u8],
    config: &Config,
    receive_time_unix_nano: u64,
) -> Result<MappingOutcome, MappingError> {
    config.validate().map_err(MappingError::InvalidConfig)?;
    let memory = MappingMemory::new(config.max_mapping_bytes);
    let normalized = normalization::normalize(bytes, &memory)?;
    let metrics = RawMetricsData::new(&normalized);
    map_metrics_with_memory(&metrics, config, receive_time_unix_nano, &memory).await
}

async fn map_metrics_with_memory<M>(
    metrics: &M,
    config: &Config,
    receive_time_unix_nano: u64,
    memory: &MappingMemory,
) -> Result<MappingOutcome, MappingError>
where
    M: MetricsView,
{
    let mut budget = CooperativeBudget::default();
    let current_time_bucket = unix_nanos_to_dotnet_seconds_floor(receive_time_unix_nano)
        .ok_or(MappingError::ReceiveTimeOverflow)?;
    let mut outcome = MappingOutcome {
        packet: Packet {
            current_time_bucket,
            metrics: Vec::new(),
        },
        rejected_data_points: 0,
        cardinality_overflows: Vec::new(),
    };

    for resource_metrics in metrics.resources() {
        budget.consume(1, 0).await;
        let mut resource = match resource_metrics.resource() {
            Some(resource) => resource_context(resource.attributes(), config, memory)?,
            None => default_resource_context(config, memory)?,
        };

        for scope_metrics in resource_metrics.scopes() {
            budget.consume(1, 0).await;
            map_scope(
                &scope_metrics,
                &mut resource,
                config,
                memory,
                &mut outcome,
                &mut budget,
            )
            .await?;
        }
    }

    Ok(outcome)
}

/// The parts of a scope's mapping context shared by every data point within it, grouped to
/// keep point-mapping function signatures short.
struct ScopeContext<'a> {
    resource: &'a ResourceContext,
    namespace: &'a Rc<str>,
    dimensions: &'a [super::encoder::Dimension],
    config: &'a Config,
    memory: &'a MappingMemory,
}

async fn map_scope<S>(
    scope_metrics: &S,
    resource: &mut ResourceContext,
    config: &Config,
    memory: &MappingMemory,
    outcome: &mut MappingOutcome,
    budget: &mut CooperativeBudget,
) -> Result<(), MappingError>
where
    S: ScopeMetricsView,
{
    let scope_namespace = if let Some(scope) = scope_metrics
        .scope()
        .filter(|scope| scope.name().is_some_and(|name| !name.is_empty()))
    {
        attribute_string(scope.attributes(), NAMESPACE_ATTRIBUTE, memory)?
            .unwrap_or_else(|| resource.namespace.clone())
    } else {
        resource.namespace.clone()
    };
    let scope_dimensions = selected_scope_dimensions(scope_metrics, config, memory)?;
    memory.charge_items::<((&str, usize), u8)>(resource.original_dimensions.len())?;
    apply_scope_resource_overrides(
        &mut resource.dimensions,
        &resource.original_dimensions,
        &scope_dimensions,
        config.honor_resource_attributes,
        config.honor_scope_attributes,
    );
    let scope = ScopeContext {
        resource: &*resource,
        namespace: &scope_namespace,
        dimensions: &scope_dimensions,
        config,
        memory,
    };

    for otlp_metric in scope_metrics.metrics() {
        budget.consume(1, 0).await;
        let name = str::from_utf8(otlp_metric.name())?;
        let Some(data) = otlp_metric.data() else {
            outcome.rejected_data_points += 1;
            continue;
        };

        match data.value_type() {
            DataType::Gauge => {
                let Some(gauge) = data.as_gauge() else {
                    outcome.rejected_data_points += 1;
                    continue;
                };
                for point in gauge.data_points() {
                    let result = map_number_point(name, &point, &scope, METRIC_TYPE_GAUGE)?;
                    record_mapped_metric(outcome, budget, result).await;
                }
            }
            DataType::Sum => {
                let Some(sum) = data.as_sum() else {
                    outcome.rejected_data_points += 1;
                    continue;
                };
                let metric_type =
                    sum_metric_type(sum.is_monotonic(), sum.aggregation_temporality());
                let Some(metric_type) = metric_type else {
                    reject_points(outcome, budget, sum.data_points()).await;
                    continue;
                };
                for point in sum.data_points() {
                    let result = map_number_point(name, &point, &scope, metric_type)?;
                    record_mapped_metric(outcome, budget, result).await;
                }
            }
            DataType::Histogram => {
                let Some(histogram) = data.as_histogram() else {
                    outcome.rejected_data_points += 1;
                    continue;
                };
                let metric_type =
                    explicit_histogram_metric_type(histogram.aggregation_temporality());
                for point in histogram.data_points() {
                    let result = map_histogram_point(name, &point, &scope, metric_type)?;
                    record_mapped_metric(outcome, budget, result).await;
                }
            }
            DataType::ExponentialHistogram => {
                let Some(histogram) = data.as_exponential_histogram() else {
                    outcome.rejected_data_points += 1;
                    continue;
                };
                let metric_type =
                    exponential_histogram_metric_type(histogram.aggregation_temporality());
                for point in histogram.data_points() {
                    let result =
                        map_exponential_histogram_point(name, &point, &scope, metric_type)?;
                    record_mapped_metric(outcome, budget, result).await;
                }
            }
            DataType::Summary => {
                let Some(summary) = data.as_summary() else {
                    outcome.rejected_data_points += 1;
                    continue;
                };
                reject_points(outcome, budget, summary.data_points()).await;
            }
        }
    }
    Ok(())
}

/// Counts unsupported points one at a time so a large rejected metric still yields.
async fn reject_points(
    outcome: &mut MappingOutcome,
    budget: &mut CooperativeBudget,
    points: impl IntoIterator,
) {
    for _ in points {
        budget.consume(1, 0).await;
        outcome.rejected_data_points += 1;
    }
}

fn map_number_point<P>(
    name: &str,
    point: &P,
    scope: &ScopeContext<'_>,
    metric_type: u32,
) -> Result<MapPointResult, MappingError>
where
    P: NumberDataPointView,
{
    if point.flags().no_recorded_value() {
        return Ok(MapPointResult::rejected(None));
    }
    let Some(value) = point.value() else {
        return Ok(MapPointResult::rejected(None));
    };
    // Negative integers can't be represented as unsigned; fall back to `Double` instead of rejecting.
    let values = match value {
        Value::Double(value) => MetricValues::Double(NumericValues {
            min: None,
            max: None,
            sum: Some(value),
            count: Some(1),
            milliseconds: None,
            histogram: None,
        }),
        Value::Integer(value) => match u64::try_from(value) {
            Ok(value) => MetricValues::Unsigned(NumericValues {
                min: None,
                max: None,
                sum: Some(value),
                count: Some(1),
                milliseconds: None,
                histogram: None,
            }),
            Err(_) => MetricValues::Double(NumericValues {
                min: None,
                max: None,
                sum: Some(value as f64),
                count: Some(1),
                milliseconds: None,
                histogram: None,
            }),
        },
    };
    let sampling_type = SUM | COUNT | metric_type | METRIC_ORIGIN_OPEN_TELEMETRY;
    map_point(
        name,
        point.attributes(),
        point.exemplars(),
        point.time_unix_nano(),
        scope,
        sampling_type,
        values,
    )
}

/// Builds the sampling-type flags shared by explicit and exponential histograms, adding MIN/MAX
/// when the point reports those optional aggregates.
fn histogram_sampling_type(metric_type: u32, min: Option<f64>, max: Option<f64>) -> u32 {
    let mut sampling_type = SUM | COUNT | HISTOGRAM | metric_type | METRIC_ORIGIN_OPEN_TELEMETRY;
    if min.is_some() {
        sampling_type |= MIN;
    }
    if max.is_some() {
        sampling_type |= MAX;
    }
    sampling_type
}

fn map_histogram_point<P>(
    name: &str,
    point: &P,
    scope: &ScopeContext<'_>,
    metric_type: u32,
) -> Result<MapPointResult, MappingError>
where
    P: HistogramDataPointView,
{
    if point.flags().no_recorded_value() {
        return Ok(MapPointResult::rejected(None));
    }
    scope.memory.charge_items::<(f64, u32)>(1)?;
    // Each bound, its count, and the overflow count are scanned.
    let mut input_bytes = size_of::<u64>();
    for _ in point.explicit_bounds() {
        scope.memory.charge_items::<(f64, u32)>(1)?;
        input_bytes += 2 * size_of::<u64>();
    }
    let histogram = match explicit_histogram(point) {
        ExplicitHistogram::Invalid => {
            return Ok(MapPointResult::rejected(None).add_input_bytes(input_bytes));
        }
        ExplicitHistogram::Empty => None,
        ExplicitHistogram::Buckets(histogram) => Some(histogram),
    };
    // Matches existing behavior for absent optional sums.
    let sum = point.sum().unwrap_or(0.0);
    let min = point.min();
    let max = point.max();
    let sampling_type = histogram_sampling_type(metric_type, min, max);
    map_point(
        name,
        point.attributes(),
        point.exemplars(),
        point.time_unix_nano(),
        scope,
        sampling_type,
        MetricValues::Double(NumericValues {
            min,
            max,
            sum: Some(sum),
            count: Some(point.count()),
            milliseconds: None,
            histogram,
        }),
    )
    .map(|result| result.add_input_bytes(input_bytes))
}

fn map_exponential_histogram_point<P>(
    name: &str,
    point: &P,
    scope: &ScopeContext<'_>,
    metric_type: u32,
) -> Result<MapPointResult, MappingError>
where
    P: ExponentialHistogramDataPointView,
{
    if point.flags().no_recorded_value()
        || !(MIN_EXPONENTIAL_SCALE..=MAX_EXPONENTIAL_SCALE).contains(&point.scale())
    {
        return Ok(MapPointResult::rejected(None));
    }
    // Matches existing behavior of ignoring zero_threshold and using only zero_count.
    // Matches existing behavior for absent optional sums.
    let mut input_bytes = 0;
    for buckets in [point.positive(), point.negative()].into_iter().flatten() {
        for count in buckets.bucket_counts() {
            input_bytes += size_of::<u64>();
            if count != 0 {
                scope.memory.charge_items::<(i32, u64)>(1)?;
            }
        }
    }
    let rejected = || Ok(MapPointResult::rejected(None).add_input_bytes(input_bytes));
    let sum = point.sum().unwrap_or(0.0);
    let min = point.min();
    let max = point.max();
    let Some(mut positive) = sparse_buckets(point.positive()) else {
        return rejected();
    };
    let Some(mut negative) = sparse_buckets(point.negative()) else {
        return rejected();
    };
    let Some(positive_total) = bucket_sum(&positive) else {
        return rejected();
    };
    let Some(negative_total) = bucket_sum(&negative) else {
        return rejected();
    };
    let Some(bucket_total) = point
        .zero_count()
        .checked_add(positive_total)
        .and_then(|total| total.checked_add(negative_total))
    else {
        return rejected();
    };
    if bucket_total != point.count() {
        return rejected();
    }
    let mut scale = point.scale();
    downscale_if_required(&mut scale, &mut positive, &mut negative);
    let Some(scale) = i8::try_from(scale).ok() else {
        return rejected();
    };
    let sampling_type = histogram_sampling_type(metric_type, min, max);
    map_point(
        name,
        point.attributes(),
        point.exemplars(),
        point.time_unix_nano(),
        scope,
        sampling_type,
        MetricValues::Double(NumericValues {
            min,
            max,
            sum: Some(sum),
            count: Some(point.count()),
            milliseconds: None,
            histogram: Some(MetricHistogram::Exponential(
                super::encoder::ExponentialHistogram {
                    scale,
                    zero_count: point.zero_count(),
                    negative,
                    positive,
                },
            )),
        }),
    )
    .map(|result| result.add_input_bytes(input_bytes))
}

/// Resolves the point's namespace/dimension context, exemplars, and Geneva time bucket, then
/// builds the mapped-point result shared by every data-point kind. Rejects the point early
/// (still reporting any cardinality-overflow diagnostic) when the context or time bucket
/// cannot be resolved.
fn map_point<A, I, E>(
    name: &str,
    attributes: impl IntoIterator<Item = A>,
    exemplars: I,
    time_unix_nano: u64,
    scope: &ScopeContext<'_>,
    mut sampling_type: u32,
    values: MetricValues,
) -> Result<MapPointResult, MappingError>
where
    A: AttributeView,
    I: IntoIterator<Item = E>,
    E: ExemplarView,
{
    let valid_name = valid_metric_name(name);
    let (context, overflow, attribute_bytes) =
        point_context(attributes, scope, valid_name.then_some(name))?;
    let Some(context) = context else {
        return Ok(MapPointResult::rejected(overflow).add_input_bytes(attribute_bytes));
    };
    let exemplars = map_point_exemplars(
        scope.config,
        exemplars,
        time_unix_nano,
        &mut sampling_type,
        scope.memory,
    )?;
    let Some(time_bucket) = unix_nanos_to_dotnet_seconds_ceil(time_unix_nano) else {
        return Ok(MapPointResult::rejected(overflow).add_input_bytes(attribute_bytes));
    };
    scope.memory.charge_items::<Metric>(1)?;
    scope.memory.charge(name.len())?;
    Ok(MapPointResult::mapped(
        Metric {
            time_bucket: time_bucket as i64,
            namespace: context.namespace,
            name: name.to_string(),
            dimensions: context.dimensions,
            sampling_type,
            values,
            exemplars,
        },
        overflow,
    )
    .add_input_bytes(attribute_bytes))
}

/// Charges the point's scanned input plus the retained metric's string and bucket bytes, which
/// validation scans again, so rejected and compacted points still advance the yield budget.
async fn record_mapped_metric(
    outcome: &mut MappingOutcome,
    budget: &mut CooperativeBudget,
    result: MapPointResult,
) {
    let output_bytes = result.metric.as_ref().map_or(0, metric_work_bytes);
    budget
        .consume(1, result.input_bytes.saturating_add(output_bytes))
        .await;
    if let Some(overflow) = result.overflow {
        outcome.cardinality_overflows.push(overflow);
    }
    let Some(metric) = result.metric else {
        outcome.rejected_data_points += 1;
        return;
    };
    if !add_metric(outcome, metric) {
        outcome.rejected_data_points += 1;
    }
}

fn add_metric(outcome: &mut MappingOutcome, metric: Metric) -> bool {
    if is_banned_metric_namespace(&metric.namespace) {
        return false;
    }
    if super::encoder::validate_metric(&metric, outcome.packet.current_time_bucket).is_err() {
        return false;
    }
    outcome.packet.metrics.push(metric);
    true
}

fn valid_metric_name(name: &str) -> bool {
    name.encode_utf16().count() <= MAX_METRIC_NAME_UTF16_UNITS
}

fn is_banned_metric_namespace(namespace: &str) -> bool {
    BANNED_METRIC_NAMESPACES.contains(&namespace)
}

// Non-Delta maps to Cumulative; non-monotonic Delta sums are rejected.
fn sum_metric_type(is_monotonic: bool, temporality: AggregationTemporality) -> Option<u32> {
    let is_delta = temporality == AggregationTemporality::Delta;
    match (is_monotonic, is_delta) {
        (true, true) => Some(METRIC_TYPE_DELTA_COUNTER),
        (true, false) => Some(METRIC_TYPE_CUMULATIVE_COUNTER),
        (false, true) => None,
        (false, false) => Some(METRIC_TYPE_CUMULATIVE_UP_DOWN_COUNTER),
    }
}

fn explicit_histogram_metric_type(temporality: AggregationTemporality) -> u32 {
    if temporality == AggregationTemporality::Delta {
        METRIC_TYPE_DELTA_HISTOGRAM
    } else {
        METRIC_TYPE_CUMULATIVE_HISTOGRAM
    }
}

fn exponential_histogram_metric_type(temporality: AggregationTemporality) -> u32 {
    if temporality == AggregationTemporality::Delta {
        METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM
    } else {
        METRIC_TYPE_CUMULATIVE_EXPONENTIAL_HISTOGRAM
    }
}

fn map_point_exemplars<I, E>(
    config: &Config,
    exemplars: I,
    data_point_time: u64,
    sampling_type: &mut u32,
    memory: &MappingMemory,
) -> Result<Vec<MetricExemplar>, MappingError>
where
    I: IntoIterator<Item = E>,
    E: ExemplarView,
{
    if config.disable_exemplars {
        return Ok(Vec::new());
    }
    let exemplars = map_exemplars(exemplars, data_point_time, memory)?;
    if !exemplars.is_empty() {
        *sampling_type |= EXEMPLAR;
    }
    Ok(exemplars)
}

fn unix_nanos_to_dotnet_seconds_floor(value: u64) -> Option<u64> {
    let ticks = unix_nanos_to_dotnet_ticks(value);
    let seconds = ticks / DOTNET_TICKS_PER_SECOND;
    DOTNET_UNIX_EPOCH_OFFSET_SECONDS.checked_add(seconds)
}

fn unix_nanos_to_dotnet_seconds_ceil(value: u64) -> Option<u64> {
    let ticks = unix_nanos_to_dotnet_ticks(value);
    let seconds = ticks / DOTNET_TICKS_PER_SECOND;
    let round_up = u64::from(!ticks.is_multiple_of(DOTNET_TICKS_PER_SECOND));
    DOTNET_UNIX_EPOCH_OFFSET_SECONDS
        .checked_add(seconds)?
        .checked_add(round_up)
}

fn unix_nanos_to_dotnet_ticks(value: u64) -> u64 {
    value / NANOS_PER_DOTNET_TICK
}

#[cfg(test)]
mod tests {

    use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsServiceRequest;
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{
        AnyValue, InstrumentationScope, KeyValue, any_value,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
        ExponentialHistogram, Gauge, Histogram, Metric as OtlpMetric, MetricsData, ResourceMetrics,
        Sum, Summary, SummaryDataPoint, exponential_histogram_data_point,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;
    use otel_arrow_dfe_pdata::testing::round_trip::otlp_to_otap;
    use otel_arrow_dfe_pdata::views::otap::OtapMetricsView;
    use otel_arrow_dfe_pdata::views::otlp::bytes::metrics::RawMetricsData;
    use otel_arrow_dfe_pdata::views::otlp::proto::metrics::ExemplarIter;

    use super::*;
    use crate::exporters::geneva_metrics_exporter::encoder::{
        METRIC_TYPE_DELTA_COUNTER, METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM,
    };
    use crate::exporters::geneva_metrics_exporter::test_support::{
        assert_yields_for_many, count_polls,
    };

    const TEST_TIME_NANOS: u64 = 1_700_000_000 * NANOS_PER_SECOND;

    fn config() -> Config {
        Config {
            monitoring_account: "default-account".to_string(),
            metric_namespace: "default-namespace".to_string(),
            resource_attributes: Vec::new(),
            honor_resource_attributes: false,
            scope_attributes: Vec::new(),
            honor_scope_attributes: false,
            disable_exemplars: false,
            max_mapping_bytes: DEFAULT_MAX_MAPPING_BYTES,
        }
    }

    fn serialize(request: &ExportMetricsServiceRequest) -> Vec<u8> {
        let mut bytes = Vec::new();
        OtlpProtoMessage::Metrics(MetricsData::from(request.clone()))
            .encode(&mut bytes)
            .expect("OTLP request should serialize");
        bytes
    }

    // Maps through the raw OTLP byte view used by the exporter runtime.
    async fn map_request(
        request: &ExportMetricsServiceRequest,
        config: &Config,
        receive_time_unix_nano: u64,
    ) -> Result<MappingOutcome, MappingError> {
        let bytes = serialize(request);
        let metrics =
            RawMetricsData::try_new(&bytes).expect("serialized OTLP request should be framed");
        map_metrics(&metrics, config, receive_time_unix_nano).await
    }

    fn map_point_exemplars(
        config: &Config,
        exemplars: &[OtlpExemplar],
        data_point_time: u64,
        sampling_type: &mut u32,
    ) -> Vec<MetricExemplar> {
        super::map_point_exemplars(
            config,
            ExemplarIter::new(exemplars.iter()),
            data_point_time,
            sampling_type,
            &MappingMemory::default(),
        )
        .expect("test exemplars should contain valid UTF-8")
    }

    fn string_attribute(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(value.to_string())),
            }),
        }
    }

    fn int_attribute(key: &str, value: i64) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(any_value::Value::IntValue(value)),
            }),
        }
    }

    fn bool_attribute(key: &str, value: bool) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(any_value::Value::BoolValue(value)),
            }),
        }
    }

    fn request(
        resource_attributes: Vec<KeyValue>,
        scope: ScopeMetrics,
    ) -> ExportMetricsServiceRequest {
        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(Resource {
                    attributes: resource_attributes,
                    dropped_attributes_count: 0,
                    entity_refs: Vec::new(),
                }),
                scope_metrics: vec![scope],
                schema_url: String::new(),
            }],
        }
    }

    fn scope_with_metrics(metrics: Vec<OtlpMetric>) -> ScopeMetrics {
        ScopeMetrics {
            metrics,
            ..Default::default()
        }
    }

    fn otlp_metric(name: impl Into<String>, data: metric::Data) -> OtlpMetric {
        OtlpMetric {
            name: name.into(),
            data: Some(data),
            ..Default::default()
        }
    }

    fn gauge_metric(name: impl Into<String>, point: NumberDataPoint) -> OtlpMetric {
        otlp_metric(
            name,
            metric::Data::Gauge(Gauge {
                data_points: vec![point],
            }),
        )
    }

    fn gauge_point(attributes: Vec<KeyValue>) -> NumberDataPoint {
        NumberDataPoint {
            attributes,
            time_unix_nano: TEST_TIME_NANOS,
            value: Some(number_data_point::Value::AsDouble(1.0)),
            ..Default::default()
        }
    }

    /// Scenario: A caller passes whitespace-only required destinations to a public mapping entry point.
    /// Guarantees: Mapping enforces configuration validation instead of producing a packet from invalid defaults.
    #[tokio::test]
    async fn rejects_invalid_config_at_mapping_boundary() {
        let mut invalid_account = config();
        invalid_account.monitoring_account = " ".to_string();
        let mut invalid_namespace = config();
        invalid_namespace.metric_namespace = " ".to_string();

        for mapping_config in [invalid_account, invalid_namespace] {
            assert!(matches!(
                map_request(
                    &ExportMetricsServiceRequest::default(),
                    &mapping_config,
                    TEST_TIME_NANOS,
                )
                .await,
                Err(MappingError::InvalidConfig(_))
            ));
        }
    }

    /// Scenario: A delta OTLP integer sum contains routing attributes and the SDK cardinality-overflow marker.
    /// Guarantees: Point routing wins, overflow metadata produces a diagnostic instead of a dimension, and the expected counter flags are selected.
    #[tokio::test]
    async fn maps_delta_sum_with_attribute_precedence() {
        let point = NumberDataPoint {
            attributes: vec![
                int_attribute("z-dimension", 7),
                string_attribute(NAMESPACE_ATTRIBUTE, "point-namespace"),
                string_attribute("a-dimension", "first"),
                string_attribute("shared", "point"),
                bool_attribute("otel.metric.overflow", true),
            ],
            start_time_unix_nano: TEST_TIME_NANOS - NANOS_PER_SECOND,
            time_unix_nano: TEST_TIME_NANOS,
            exemplars: Vec::new(),
            flags: 0,
            value: Some(number_data_point::Value::AsInt(42)),
        };
        let scope = ScopeMetrics {
            scope: Some(InstrumentationScope {
                name: "meter".to_string(),
                version: String::new(),
                attributes: vec![
                    string_attribute(NAMESPACE_ATTRIBUTE, "scope-namespace"),
                    string_attribute("shared", "scope"),
                ],
                dropped_attributes_count: 0,
            }),
            metrics: vec![OtlpMetric {
                name: "requests".to_string(),
                description: String::new(),
                unit: String::new(),
                metadata: Vec::new(),
                data: Some(metric::Data::Sum(Sum {
                    data_points: vec![point],
                    aggregation_temporality: AggregationTemporality::Delta as i32,
                    is_monotonic: true,
                })),
            }],
            schema_url: String::new(),
        };
        let request = request(
            vec![
                string_attribute(NAMESPACE_ATTRIBUTE, "resource-namespace"),
                string_attribute("shared", "resource"),
            ],
            scope,
        );
        let mut mapping_config = config();
        mapping_config.resource_attributes = vec!["shared".to_string()];
        mapping_config.scope_attributes = vec![ScopeAttributes {
            name: "meter".to_string(),
            keys: vec!["shared".to_string()],
        }];
        let mapped = map_request(&request, &mapping_config, TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 0);
        let metric = &mapped.packet.metrics[0];
        assert_eq!(&*metric.namespace, "point-namespace");
        assert_eq!(metric.name, "requests");
        assert_eq!(
            metric.sampling_type,
            SUM | COUNT | METRIC_TYPE_DELTA_COUNTER | METRIC_ORIGIN_OPEN_TELEMETRY
        );
        assert_eq!(
            metric.dimensions,
            vec![
                super::super::encoder::Dimension {
                    name: "a-dimension".into(),
                    value: "first".into(),
                },
                super::super::encoder::Dimension {
                    name: "shared".into(),
                    value: "point".into(),
                },
                super::super::encoder::Dimension {
                    name: "z-dimension".into(),
                    value: "7".into(),
                },
            ]
        );
        assert_eq!(
            mapped.cardinality_overflows,
            vec![CardinalityOverflow {
                monitoring_account: "default-account".to_string(),
                namespace: "point-namespace".into(),
                metric_name: "requests".to_string(),
            }]
        );

        mapping_config.honor_resource_attributes = true;
        mapping_config.honor_scope_attributes = true;
        let honored = map_request(&request, &mapping_config, TEST_TIME_NANOS)
            .await
            .expect("request should map with honored attributes");
        assert_eq!(
            honored.packet.metrics[0]
                .dimensions
                .iter()
                .find(|dimension| dimension.name.as_ref() == "shared")
                .map(|dimension| dimension.value.as_ref()),
            Some("scope")
        );
    }

    /// Scenario: Many points inherit a resource namespace and large resource and scope dimension strings.
    /// Guarantees: Mapping shares the inherited namespace, dimension names, and dimension values across points instead of duplicating their storage.
    #[tokio::test]
    async fn shares_inherited_dimension_strings() {
        let value = "x".repeat(MAX_DIMENSION_VALUE_UTF16_UNITS);
        let mut scope = scope_with_metrics(vec![otlp_metric(
            "temperature",
            metric::Data::Gauge(Gauge {
                data_points: vec![gauge_point(Vec::new()); 128],
            }),
        )]);
        scope.scope = Some(InstrumentationScope {
            name: "meter".to_string(),
            attributes: vec![string_attribute("scope", &value)],
            ..Default::default()
        });
        let request = request(
            vec![
                string_attribute(NAMESPACE_ATTRIBUTE, "resource-namespace"),
                string_attribute("resource", &value),
            ],
            scope,
        );
        let mut mapping_config = config();
        mapping_config.resource_attributes = vec!["*".to_string()];
        mapping_config.scope_attributes = vec![ScopeAttributes {
            name: "meter".to_string(),
            keys: vec!["*".to_string()],
        }];
        let mapped = map_request(&request, &mapping_config, TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 0);
        assert_eq!(mapped.packet.metrics.len(), 128);
        let first = &mapped.packet.metrics[0];
        assert_eq!(&*first.namespace, "resource-namespace");
        assert_eq!(first.dimensions.len(), 2);
        for dimension in &first.dimensions {
            assert_eq!(dimension.value.as_ref(), value.as_str());
        }
        for metric in &mapped.packet.metrics[1..] {
            assert!(Rc::ptr_eq(&first.namespace, &metric.namespace));
            assert_eq!(metric.dimensions.len(), first.dimensions.len());
            for (inherited, dimension) in first.dimensions.iter().zip(&metric.dimensions) {
                assert!(Rc::ptr_eq(&inherited.name, &dimension.name));
                assert!(Rc::ptr_eq(&inherited.value, &dimension.value));
            }
        }
    }

    /// Scenario: Many points each set the same point-level namespace attribute.
    /// Guarantees: Mapping allocates each distinct namespace once per request instead of once per point.
    #[tokio::test]
    async fn shares_repeated_point_namespaces() {
        let point = gauge_point(vec![string_attribute(
            NAMESPACE_ATTRIBUTE,
            "point-namespace",
        )]);
        let scope = scope_with_metrics(vec![otlp_metric(
            "temperature",
            metric::Data::Gauge(Gauge {
                data_points: vec![point; 128],
            }),
        )]);
        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.packet.metrics.len(), 128);
        let first = &mapped.packet.metrics[0].namespace;
        assert_eq!(&**first, "point-namespace");
        assert!(
            mapped
                .packet
                .metrics
                .iter()
                .all(|metric| Rc::ptr_eq(first, &metric.namespace))
        );
    }

    /// Scenario: Dictionary-encoded OTAP points repeatedly reference the same large dimension.
    /// Guarantees: Mapping preserves every point while sharing dimension names and values across the whole input.
    #[tokio::test]
    async fn shares_dictionary_encoded_point_dimensions() {
        use arrow::datatypes::DataType;
        use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;

        let value = "v".repeat(MAX_DIMENSION_VALUE_UTF16_UNITS);
        let point = gauge_point(vec![string_attribute("dimension", &value)]);
        let request = request(
            Vec::new(),
            scope_with_metrics(vec![otlp_metric(
                "temperature",
                metric::Data::Gauge(Gauge {
                    data_points: vec![point; 256],
                }),
            )]),
        );
        let records = otlp_to_otap(&OtlpProtoMessage::Metrics(request.into()));
        let attributes = records
            .get(ArrowPayloadType::NumberDpAttrs)
            .expect("point attributes");
        for field in ["key", "str"] {
            assert!(
                matches!(
                    attributes
                        .column_by_name(field)
                        .expect("attribute column")
                        .data_type(),
                    DataType::Dictionary(_, _)
                ),
                "{field} fixture must be dictionary encoded"
            );
        }
        let view = OtapMetricsView::try_from(&records).expect("valid OTAP metrics");
        let mapped = map_metrics(&view, &config(), TEST_TIME_NANOS)
            .await
            .expect("mapping should fit");
        assert_eq!(mapped.rejected_data_points, 0);
        assert_eq!(mapped.packet.metrics.len(), 256);
        let first = &mapped.packet.metrics[0].dimensions[0];
        assert_eq!(&*first.value, value);
        for metric in &mapped.packet.metrics {
            assert_eq!(metric.dimensions.len(), 1);
            assert!(Rc::ptr_eq(&first.name, &metric.dimensions[0].name));
            assert!(Rc::ptr_eq(&first.value, &metric.dimensions[0].value));
        }
    }

    /// Scenario: A single histogram or a point's exemplar candidates exceed a small mapping budget.
    /// Guarantees: Mapping refuses these intermediate collections instead of allocating them outside the input budget.
    #[tokio::test]
    async fn bounds_histogram_and_exemplar_mapping_memory() {
        let histogram = metric::Data::Histogram(Histogram {
            data_points: vec![HistogramDataPoint {
                explicit_bounds: (0..4096).map(f64::from).collect(),
                bucket_counts: vec![1; 4097],
                count: 4097,
                time_unix_nano: TEST_TIME_NANOS,
                ..Default::default()
            }],
            ..Default::default()
        });
        let mut point = gauge_point(Vec::new());
        point.exemplars = vec![
            OtlpExemplar {
                time_unix_nano: TEST_TIME_NANOS,
                value: Some(exemplar::Value::AsDouble(1.0)),
                ..Default::default()
            };
            4096
        ];
        for data in [
            histogram,
            metric::Data::Gauge(Gauge {
                data_points: vec![point],
            }),
        ] {
            let request = request(
                Vec::new(),
                scope_with_metrics(vec![otlp_metric("metric", data)]),
            );
            let mut config = config();
            config.max_mapping_bytes = 4096;
            assert!(matches!(
                map_request(&request, &config, TEST_TIME_NANOS).await,
                Err(MappingError::MemoryLimit { maximum: 4096 })
            ));
        }
    }

    /// Scenario: Successive scopes override, omit, and clear one exact-case resource dimension.
    /// Guarantees: A sticky resource override survives omitted and case-variant scope keys until an exact empty value restores the resource value.
    #[tokio::test]
    async fn preserves_resource_overrides_across_scopes() {
        let scope =
            |attribute_name: Option<&str>, attribute_value: &str, metric_name: &str| ScopeMetrics {
                scope: Some(InstrumentationScope {
                    name: "meter".to_string(),
                    attributes: attribute_name
                        .map(|name| vec![string_attribute(name, attribute_value)])
                        .unwrap_or_default(),
                    ..Default::default()
                }),
                metrics: vec![gauge_metric(metric_name, gauge_point(Vec::new()))],
                ..Default::default()
            };
        let request = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(Resource {
                    attributes: vec![string_attribute("region", "resource")],
                    ..Default::default()
                }),
                scope_metrics: vec![
                    scope(Some("region"), "scope-one", "first"),
                    scope(None, "", "second"),
                    scope(Some("REGION"), "scope-three", "third"),
                    scope(Some("region"), "", "fourth"),
                ],
                ..Default::default()
            }],
        };
        let mut mapping_config = config();
        mapping_config.resource_attributes = vec!["region".to_string()];
        mapping_config.scope_attributes = vec![ScopeAttributes {
            name: "meter".to_string(),
            keys: vec!["region".to_string(), "REGION".to_string()],
        }];

        let mapped = map_request(&request, &mapping_config, TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 0);
        assert_eq!(
            mapped
                .packet
                .metrics
                .iter()
                .map(|metric| metric.dimensions[0].clone())
                .collect::<Vec<_>>(),
            vec![
                super::super::encoder::Dimension {
                    name: "region".into(),
                    value: "scope-one".into(),
                },
                super::super::encoder::Dimension {
                    name: "region".into(),
                    value: "scope-one".into(),
                },
                super::super::encoder::Dimension {
                    name: "region".into(),
                    value: "scope-one".into(),
                },
                super::super::encoder::Dimension {
                    name: "region".into(),
                    value: "resource".into(),
                },
            ]
        );
    }

    /// Scenario: Monotonic and non-monotonic sums use an unrecognized aggregation temporality.
    /// Guarantees: Every non-delta value follows the expected cumulative counter and up-down-counter paths.
    #[tokio::test]
    async fn maps_unknown_sum_temporalities_as_cumulative() {
        let unknown_temporality = i32::MAX;
        let sum = |is_monotonic| {
            metric::Data::Sum(Sum {
                data_points: vec![gauge_point(Vec::new())],
                aggregation_temporality: unknown_temporality,
                is_monotonic,
            })
        };
        let scope = scope_with_metrics(vec![
            otlp_metric("counter", sum(true)),
            otlp_metric("up-down-counter", sum(false)),
        ]);

        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 0);
        let metrics = &mapped.packet.metrics;
        assert_eq!(metrics.len(), 2);
        assert_eq!(
            metrics[0].sampling_type & super::super::encoder::METRIC_TYPE_MASK,
            METRIC_TYPE_CUMULATIVE_COUNTER
        );
        assert_eq!(
            metrics[1].sampling_type & super::super::encoder::METRIC_TYPE_MASK,
            METRIC_TYPE_CUMULATIVE_UP_DOWN_COUNTER
        );
    }

    /// Scenario: OTLP number points omit their value, or contain a negative integer that the Geneva
    /// unsigned integer representation cannot hold.
    /// Guarantees: Points with no value are rejected; negative integers fall back to the `Double`
    /// representation instead of being dropped.
    #[tokio::test]
    async fn rejects_missing_and_maps_negative_integer_number_values() {
        let scope = scope_with_metrics(vec![
            gauge_metric("valid", gauge_point(Vec::new())),
            gauge_metric(
                "missing",
                NumberDataPoint {
                    time_unix_nano: TEST_TIME_NANOS,
                    value: None,
                    ..Default::default()
                },
            ),
            gauge_metric(
                "negative",
                NumberDataPoint {
                    time_unix_nano: TEST_TIME_NANOS,
                    value: Some(number_data_point::Value::AsInt(-1)),
                    ..Default::default()
                },
            ),
        ]);

        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 1);
        assert_eq!(mapped.packet.metrics.len(), 2);
        assert_eq!(mapped.packet.metrics[0].name, "valid");
        assert_eq!(mapped.packet.metrics[1].name, "negative");
        assert_eq!(
            mapped.packet.metrics[1].values,
            MetricValues::Double(NumericValues {
                min: None,
                max: None,
                sum: Some(-1.0),
                count: Some(1),
                milliseconds: None,
                histogram: None,
            })
        );
    }

    /// Scenario: OTLP explicit and exponential histograms contain valid distributions.
    /// Guarantees: Dense OTLP buckets become the expected histogram models, and absent optional extrema remain absent.
    #[tokio::test]
    async fn maps_histogram_distributions() {
        let explicit_point = HistogramDataPoint {
            attributes: Vec::new(),
            start_time_unix_nano: 0,
            time_unix_nano: TEST_TIME_NANOS,
            count: 6,
            sum: Some(9.0),
            bucket_counts: vec![1, 2, 3],
            explicit_bounds: vec![1.0, 2.0],
            exemplars: Vec::new(),
            flags: 0,
            min: Some(0.5),
            max: Some(3.0),
        };
        let exponential_point = ExponentialHistogramDataPoint {
            attributes: Vec::new(),
            start_time_unix_nano: 0,
            time_unix_nano: TEST_TIME_NANOS,
            count: 6,
            sum: Some(9.0),
            scale: 2,
            zero_count: 1,
            positive: Some(exponential_histogram_data_point::Buckets {
                offset: 3,
                bucket_counts: vec![2, 0, 1],
            }),
            negative: Some(exponential_histogram_data_point::Buckets {
                offset: -2,
                bucket_counts: vec![0, 2],
            }),
            flags: 0,
            exemplars: Vec::new(),
            min: None,
            max: None,
            zero_threshold: 0.0,
        };
        let scope = ScopeMetrics {
            scope: None,
            metrics: vec![
                OtlpMetric {
                    name: "explicit".to_string(),
                    description: String::new(),
                    unit: String::new(),
                    metadata: Vec::new(),
                    data: Some(metric::Data::Histogram(Histogram {
                        data_points: vec![explicit_point],
                        aggregation_temporality: AggregationTemporality::Cumulative as i32,
                    })),
                },
                OtlpMetric {
                    name: "exponential".to_string(),
                    description: String::new(),
                    unit: String::new(),
                    metadata: Vec::new(),
                    data: Some(metric::Data::ExponentialHistogram(ExponentialHistogram {
                        data_points: vec![exponential_point],
                        aggregation_temporality: AggregationTemporality::Delta as i32,
                    })),
                },
            ],
            schema_url: String::new(),
        };
        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        let metrics = &mapped.packet.metrics;
        assert_eq!(
            metrics[0].values,
            MetricValues::Double(NumericValues {
                min: Some(0.5),
                max: Some(3.0),
                sum: Some(9.0),
                count: Some(6),
                milliseconds: None,
                histogram: Some(MetricHistogram::Explicit(vec![
                    (1.0, 1),
                    (2.0, 2),
                    (3.0, 3),
                ])),
            })
        );
        assert_eq!(
            metrics[1].sampling_type & super::super::encoder::METRIC_TYPE_MASK,
            METRIC_TYPE_DELTA_EXPONENTIAL_HISTOGRAM
        );
        assert_eq!(
            metrics[1].values,
            MetricValues::Double(NumericValues {
                min: None,
                max: None,
                sum: Some(9.0),
                count: Some(6),
                milliseconds: None,
                histogram: Some(MetricHistogram::Exponential(
                    super::super::encoder::ExponentialHistogram {
                        scale: 2,
                        zero_count: 1,
                        negative: vec![(-1, 2)],
                        positive: vec![(3, 2), (5, 1)],
                    },
                )),
            })
        );
        assert_eq!(metrics[0].sampling_type & (MIN | MAX), MIN | MAX);
        assert_eq!(metrics[1].sampling_type & (MIN | MAX), 0);
        assert_eq!(metrics[0].sampling_type & IS_RAW_DATA, 0);
        assert_eq!(metrics[1].sampling_type & IS_RAW_DATA, 0);
    }

    /// Scenario: Explicit and exponential OTLP histograms omit their optional sums.
    /// Guarantees: Both histogram types are published with a zero sum when no sum is supplied.
    #[tokio::test]
    async fn defaults_missing_histogram_sums_to_zero() {
        let scope = scope_with_metrics(vec![
            gauge_metric("valid", gauge_point(Vec::new())),
            otlp_metric(
                "explicit",
                metric::Data::Histogram(Histogram {
                    data_points: vec![HistogramDataPoint {
                        time_unix_nano: TEST_TIME_NANOS,
                        count: 1,
                        bucket_counts: vec![1],
                        sum: None,
                        ..Default::default()
                    }],
                    aggregation_temporality: AggregationTemporality::Cumulative as i32,
                }),
            ),
            otlp_metric(
                "exponential",
                metric::Data::ExponentialHistogram(ExponentialHistogram {
                    data_points: vec![ExponentialHistogramDataPoint {
                        time_unix_nano: TEST_TIME_NANOS,
                        count: 1,
                        zero_count: 1,
                        sum: None,
                        ..Default::default()
                    }],
                    aggregation_temporality: AggregationTemporality::Cumulative as i32,
                }),
            ),
        ]);

        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 0);
        assert_eq!(mapped.packet.metrics.len(), 3);
        for metric in &mapped.packet.metrics[1..] {
            let MetricValues::Double(values) = &metric.values else {
                panic!("histogram should map to double values");
            };
            assert_eq!(values.sum, Some(0.0));
        }
    }

    /// Scenario: An exponential histogram data point sets a nonzero `zero_threshold`.
    /// Guarantees: The point is mapped using only `zero_count`, matching existing behavior of
    /// ignoring the zero threshold.
    #[tokio::test]
    async fn ignores_nonzero_zero_threshold() {
        let scope = scope_with_metrics(vec![otlp_metric(
            "exponential",
            metric::Data::ExponentialHistogram(ExponentialHistogram {
                data_points: vec![ExponentialHistogramDataPoint {
                    time_unix_nano: TEST_TIME_NANOS,
                    count: 1,
                    sum: Some(1.0),
                    zero_count: 1,
                    zero_threshold: 0.5,
                    ..Default::default()
                }],
                aggregation_temporality: AggregationTemporality::Cumulative as i32,
            }),
        )]);

        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 0);
        assert_eq!(mapped.packet.metrics.len(), 1);
        let MetricValues::Double(values) = &mapped.packet.metrics[0].values else {
            panic!("histogram should use double values");
        };
        let Some(MetricHistogram::Exponential(histogram)) = &values.histogram else {
            panic!("exponential histogram should be present");
        };
        assert_eq!(histogram.zero_count, 1);
    }
    /// Scenario: Explicit and exponential histograms report scalar counts above the Geneva `u32` wire limit.
    /// Guarantees: Oversized counts are rejected instead of wrapping while other valid metrics remain publishable.
    #[tokio::test]
    async fn rejects_large_histogram_scalar_counts() {
        let count = u64::from(u32::MAX) + 1;
        let scope = scope_with_metrics(vec![
            gauge_metric("valid", gauge_point(Vec::new())),
            otlp_metric(
                "explicit",
                metric::Data::Histogram(Histogram {
                    data_points: vec![HistogramDataPoint {
                        time_unix_nano: TEST_TIME_NANOS,
                        count,
                        sum: Some(1.0),
                        bucket_counts: vec![count],
                        ..Default::default()
                    }],
                    aggregation_temporality: AggregationTemporality::Cumulative as i32,
                }),
            ),
            otlp_metric(
                "exponential",
                metric::Data::ExponentialHistogram(ExponentialHistogram {
                    data_points: vec![ExponentialHistogramDataPoint {
                        time_unix_nano: TEST_TIME_NANOS,
                        count,
                        sum: Some(1.0),
                        zero_count: count,
                        ..Default::default()
                    }],
                    aggregation_temporality: AggregationTemporality::Cumulative as i32,
                }),
            ),
        ]);
        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 2);
        assert_eq!(mapped.packet.metrics.len(), 1);
        assert_eq!(mapped.packet.metrics[0].name, "valid");
        let _ = super::super::encoder::encode(&mapped.packet)
            .await
            .expect("remaining mapped metrics should encode");
    }

    /// Scenario: Receive and datapoint timestamps share a fractional whole-second boundary.
    /// Guarantees: Protocol serialization time floors while datapoint bucketing rounds up at the same boundary.
    #[tokio::test]
    async fn uses_distinct_receive_and_datapoint_timestamp_bucketing() {
        let exact = 45 * NANOS_PER_SECOND;
        let fractional = exact + 120_000_000;

        for (nanos, expected) in [
            (99, DOTNET_UNIX_EPOCH_OFFSET_SECONDS),
            (100, DOTNET_UNIX_EPOCH_OFFSET_SECONDS + 1),
            (exact, DOTNET_UNIX_EPOCH_OFFSET_SECONDS + 45),
            (fractional, DOTNET_UNIX_EPOCH_OFFSET_SECONDS + 46),
        ] {
            assert_eq!(unix_nanos_to_dotnet_seconds_ceil(nanos), Some(expected));
        }
        assert_eq!(
            unix_nanos_to_dotnet_seconds_floor(fractional),
            Some(DOTNET_UNIX_EPOCH_OFFSET_SECONDS + 45)
        );
        let scope = scope_with_metrics(vec![gauge_metric(
            "fractional",
            NumberDataPoint {
                time_unix_nano: fractional,
                ..gauge_point(Vec::new())
            },
        )]);
        let mapped = map_request(&request(Vec::new(), scope), &config(), fractional)
            .await
            .expect("request should map");

        assert_eq!(
            mapped.packet.current_time_bucket,
            DOTNET_UNIX_EPOCH_OFFSET_SECONDS + 45
        );
        assert_eq!(
            mapped.packet.metrics[0].time_bucket,
            (DOTNET_UNIX_EPOCH_OFFSET_SECONDS + 46) as i64
        );
    }

    /// Scenario: A data point reports a timestamp beyond `i64::MAX` nanoseconds, which OTLP's
    /// unsigned wire format allows but OTAP's signed internal representation cannot hold.
    /// Guarantees: The point is still mapped to the correct bucket instead of being rejected,
    /// since converting to 100ns ticks keeps every value in range far below `u64::MAX`.
    #[tokio::test]
    async fn maps_timestamps_beyond_signed_nanosecond_range() {
        assert_eq!(
            unix_nanos_to_dotnet_seconds_floor(u64::MAX),
            Some(80_582_340_873)
        );
        assert_eq!(
            unix_nanos_to_dotnet_seconds_ceil(u64::MAX),
            Some(80_582_340_874)
        );

        let scope = scope_with_metrics(vec![gauge_metric(
            "far-future",
            NumberDataPoint {
                time_unix_nano: i64::MAX as u64 + 1,
                ..gauge_point(Vec::new())
            },
        )]);
        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 0);
        assert_eq!(mapped.packet.metrics.len(), 1);
    }

    /// Scenario: An explicit histogram reports only scalar count and sum without a bucket distribution.
    /// Guarantees: The mapped metric retains supplied scalar fields without inventing extrema and remains encodable.
    #[tokio::test]
    async fn maps_distributionless_explicit_histogram_as_scalar_only() {
        let point = HistogramDataPoint {
            time_unix_nano: TEST_TIME_NANOS,
            count: 17,
            sum: Some(12.5),
            ..Default::default()
        };
        let scope = scope_with_metrics(vec![otlp_metric(
            "scalar-histogram",
            metric::Data::Histogram(Histogram {
                data_points: vec![point],
                aggregation_temporality: AggregationTemporality::Cumulative as i32,
            }),
        )]);

        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");
        let metric = &mapped.packet.metrics[0];

        assert_eq!(
            metric.sampling_type & (MIN | MAX | HISTOGRAM | IS_RAW_DATA),
            HISTOGRAM
        );
        assert_eq!(
            metric.values,
            MetricValues::Double(NumericValues {
                min: None,
                max: None,
                sum: Some(12.5),
                count: Some(17),
                milliseconds: None,
                histogram: None,
            })
        );
        let encoded = super::super::encoder::encode(&mapped.packet)
            .await
            .expect("empty histogram should encode");
        assert!(!encoded.is_empty());
    }

    /// Scenario: Overflow-marked points fail dimension and oversized metric-name validation after label processing.
    /// Guarantees: Both metrics are rejected, and an oversized name produces an unset diagnostic name.
    #[tokio::test]
    async fn retains_overflow_diagnostics_for_rejected_metrics() {
        let overflow_attribute = bool_attribute("otel.metric.overflow", true);
        let oversized_name = "x".repeat(513);
        let mut excessive_dimensions = (0..75)
            .map(|index| string_attribute(&format!("dimension-{index}"), "value"))
            .collect::<Vec<_>>();
        excessive_dimensions.extend([
            string_attribute(NAMESPACE_ATTRIBUTE, "late-namespace"),
            overflow_attribute.clone(),
        ]);
        let scope = scope_with_metrics(vec![
            gauge_metric("invalid-dimension", gauge_point(excessive_dimensions)),
            gauge_metric(
                oversized_name.clone(),
                gauge_point(vec![overflow_attribute]),
            ),
        ]);

        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 2);
        assert!(mapped.packet.metrics.is_empty());
        assert_eq!(mapped.cardinality_overflows.len(), 2);
        assert_eq!(
            mapped.cardinality_overflows[0].metric_name,
            "invalid-dimension"
        );
        assert_eq!(
            &*mapped.cardinality_overflows[0].namespace,
            "late-namespace"
        );
        assert!(mapped.cardinality_overflows[1].metric_name.is_empty());
    }

    /// Scenario: Overflow-marked gauges encounter invalid resource dimensions, invalid scope dimensions, and an empty metric name.
    /// Guarantees: Parent validation rejects invalid dimensions while an empty metric name remains accepted and diagnosed.
    #[tokio::test]
    async fn retains_overflow_diagnostics_across_parent_validation() {
        let overflow_point = || gauge_point(vec![bool_attribute("otel.metric.overflow", true)]);

        let mut resource_config = config();
        resource_config.resource_attributes = vec!["invalid-resource".to_string()];
        let resource_scope =
            scope_with_metrics(vec![gauge_metric("resource-invalid", overflow_point())]);
        let resource_mapped = map_request(
            &request(
                vec![string_attribute(
                    "invalid-resource",
                    &"x".repeat(MAX_DIMENSION_VALUE_UTF16_UNITS + 1),
                )],
                resource_scope,
            ),
            &resource_config,
            TEST_TIME_NANOS,
        )
        .await
        .expect("request should map");

        let mut scope_config = config();
        scope_config.scope_attributes = vec![ScopeAttributes {
            name: "meter".to_string(),
            keys: vec!["invalid-scope".to_string()],
        }];
        let scope = ScopeMetrics {
            scope: Some(InstrumentationScope {
                name: "meter".to_string(),
                attributes: vec![string_attribute(
                    "invalid-scope",
                    &"x".repeat(MAX_DIMENSION_VALUE_UTF16_UNITS + 1),
                )],
                ..Default::default()
            }),
            metrics: vec![gauge_metric("scope-invalid", overflow_point())],
            ..Default::default()
        };
        let scope_mapped = map_request(
            &request(
                vec![string_attribute(NAMESPACE_ATTRIBUTE, "resource-namespace")],
                scope,
            ),
            &scope_config,
            TEST_TIME_NANOS,
        )
        .await
        .expect("request should map");

        let empty_name_scope = scope_with_metrics(vec![gauge_metric("", overflow_point())]);
        let empty_name_mapped = map_request(
            &request(Vec::new(), empty_name_scope),
            &config(),
            TEST_TIME_NANOS,
        )
        .await
        .expect("request should map");

        assert_eq!(resource_mapped.rejected_data_points, 1);
        assert_eq!(scope_mapped.rejected_data_points, 1);
        assert_eq!(
            &*scope_mapped.cardinality_overflows[0].namespace,
            "resource-namespace"
        );
        assert_eq!(empty_name_mapped.rejected_data_points, 0);
        assert_eq!(empty_name_mapped.packet.metrics[0].name, "");
        assert_eq!(empty_name_mapped.cardinality_overflows[0].metric_name, "");
    }

    /// Scenario: Metric names are empty, exactly 512 UTF-16 units, or exceed the protocol limit.
    /// Guarantees: Empty and boundary names map while oversized names are rejected before publication.
    #[tokio::test]
    async fn applies_metric_name_limits() {
        let supplementary = "\u{1f600}";
        let accepted = supplementary.repeat(MAX_METRIC_NAME_UTF16_UNITS / 2);
        let rejected = supplementary.repeat(MAX_METRIC_NAME_UTF16_UNITS / 2 + 1);
        let scope = scope_with_metrics(vec![
            gauge_metric("", gauge_point(Vec::new())),
            gauge_metric(accepted.clone(), gauge_point(Vec::new())),
            gauge_metric(rejected, gauge_point(Vec::new())),
        ]);

        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 1);
        assert_eq!(mapped.packet.metrics.len(), 2);
        assert_eq!(mapped.packet.metrics[0].name, "");
        assert_eq!(mapped.packet.metrics[1].name, accepted);
    }

    /// Scenario: Destination namespaces cover every banned namespace plus case-only variants.
    /// Guarantees: The mapper uses an exact case-sensitive namespace deny list.
    #[test]
    fn matches_banned_namespace_destination_list() {
        for namespace in BANNED_METRIC_NAMESPACES {
            assert!(is_banned_metric_namespace(namespace));
        }
        for namespace in ["_AZURE_MANAGED_PROMETHEUS", "custom.namespace"] {
            assert!(!is_banned_metric_namespace(namespace));
        }
    }

    /// Scenario: Overflow-marked points target the banned Azure namespace and its case-only variant.
    /// Guarantees: A banned namespace is rejected after diagnostics are recorded while case-only variants remain publishable.
    #[tokio::test]
    async fn rejects_banned_namespace_after_overflow_diagnostics() {
        let point = |namespace: &str| {
            gauge_point(vec![
                string_attribute(NAMESPACE_ATTRIBUTE, namespace),
                bool_attribute("otel.metric.overflow", true),
            ])
        };
        let scope = scope_with_metrics(vec![
            gauge_metric("banned-namespace", point("_azure_managed_prometheus")),
            gauge_metric("case-variant", point("_AZURE_MANAGED_PROMETHEUS")),
        ]);

        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 1);
        assert_eq!(
            &*mapped.packet.metrics[0].namespace,
            "_AZURE_MANAGED_PROMETHEUS"
        );
        assert_eq!(
            mapped
                .cardinality_overflows
                .iter()
                .map(|overflow| (&*overflow.namespace, overflow.metric_name.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("_azure_managed_prometheus", "banned-namespace"),
                ("_AZURE_MANAGED_PROMETHEUS", "case-variant"),
            ]
        );
    }

    /// Scenario: A stale overflow-marked point is rejected before label processing.
    /// Guarantees: No cardinality-overflow diagnostic is emitted for intrinsically invalid datapoints.
    #[tokio::test]
    async fn omits_overflow_diagnostic_for_stale_point() {
        let scope = scope_with_metrics(vec![gauge_metric(
            "stale",
            NumberDataPoint {
                flags: 1,
                ..gauge_point(vec![bool_attribute("otel.metric.overflow", true)])
            },
        )]);

        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 1);
        assert!(mapped.cardinality_overflows.is_empty());
    }

    /// Scenario: A minimum-scale exponential histogram exceeds the mapping bucket limit.
    /// Guarantees: Downscaling below the accepted OTLP input scale remains serializable by the Geneva encoder.
    #[tokio::test]
    async fn encodes_exponential_histogram_after_downscaling_below_input_scale_limit() {
        let bucket_counts = vec![1; 503];
        let point = ExponentialHistogramDataPoint {
            time_unix_nano: TEST_TIME_NANOS,
            count: bucket_counts.len() as u64,
            sum: Some(1.0),
            scale: MIN_EXPONENTIAL_SCALE,
            zero_count: 0,
            positive: Some(exponential_histogram_data_point::Buckets {
                offset: 0,
                bucket_counts,
            }),
            ..Default::default()
        };
        let scope = scope_with_metrics(vec![otlp_metric(
            "downscaled",
            metric::Data::ExponentialHistogram(ExponentialHistogram {
                data_points: vec![point],
                aggregation_temporality: AggregationTemporality::Delta as i32,
            }),
        )]);

        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");
        let metric = &mapped.packet.metrics[0];
        let MetricValues::Double(values) = &metric.values else {
            panic!("histogram should use double values");
        };
        let Some(MetricHistogram::Exponential(histogram)) = &values.histogram else {
            panic!("exponential histogram should be present");
        };

        assert_eq!(histogram.scale, -12);
        let _ = super::super::encoder::encode(&mapped.packet)
            .await
            .expect("downscaled histogram should encode");
    }

    /// Scenario: A point contains one oversized exemplar and enough valid exemplars to exceed 512 bytes.
    /// Guarantees: Oversized exemplars are discarded and sampling retains the maximum fitting valid payload.
    #[tokio::test]
    async fn bounds_exemplars_without_rejecting_the_metric() {
        let minimal_exemplar = OtlpExemplar {
            filtered_attributes: Vec::new(),
            time_unix_nano: TEST_TIME_NANOS,
            span_id: Vec::new(),
            trace_id: Vec::new(),
            value: Some(exemplar::Value::AsInt(1)),
        };
        let oversized_exemplar = OtlpExemplar {
            filtered_attributes: vec![string_attribute(&"k".repeat(190), "value")],
            ..minimal_exemplar.clone()
        };
        let mut exemplars = vec![oversized_exemplar];
        exemplars.extend(vec![minimal_exemplar; 45]);
        let scope = ScopeMetrics {
            scope: None,
            metrics: vec![OtlpMetric {
                name: "with-exemplars".to_string(),
                description: String::new(),
                unit: String::new(),
                metadata: Vec::new(),
                data: Some(metric::Data::Gauge(Gauge {
                    data_points: vec![NumberDataPoint {
                        attributes: Vec::new(),
                        start_time_unix_nano: 0,
                        time_unix_nano: TEST_TIME_NANOS,
                        exemplars,
                        flags: 0,
                        value: Some(number_data_point::Value::AsDouble(1.0)),
                    }],
                })),
            }],
            schema_url: String::new(),
        };
        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");
        let metric = &mapped.packet.metrics[0];

        assert_eq!(mapped.rejected_data_points, 0);
        let exemplar_size =
            super::super::encoder::exemplar::encoded_exemplar_size(&metric.exemplars[0])
                .expect("retained exemplar should be valid");
        assert_eq!(
            metric.exemplars.len(),
            super::super::encoder::exemplar::MAX_EXEMPLAR_PAYLOAD_SIZE / exemplar_size
        );
        assert_ne!(metric.sampling_type & EXEMPLAR, 0);
        let _ = super::super::encoder::encode(&mapped.packet)
            .await
            .expect("bounded exemplars should encode");
    }

    /// Scenario: Exemplar mapping is disabled while an OTLP point carries a valid exemplar.
    /// Guarantees: The exemplar is omitted and the Geneva exemplar sampling flag remains unset.
    #[test]
    fn omits_exemplars_when_disabled() {
        let exemplar = OtlpExemplar {
            filtered_attributes: Vec::new(),
            time_unix_nano: TEST_TIME_NANOS,
            span_id: Vec::new(),
            trace_id: Vec::new(),
            value: Some(exemplar::Value::AsInt(1)),
        };
        let mut mapping_config = config();
        mapping_config.disable_exemplars = true;
        let mut sampling_type = SUM | COUNT;

        let exemplars = map_point_exemplars(
            &mapping_config,
            &[exemplar],
            TEST_TIME_NANOS,
            &mut sampling_type,
        );

        assert!(exemplars.is_empty());
        assert_eq!(sampling_type & EXEMPLAR, 0);
    }

    /// Scenario: A request contains stale, over-limit, and unsupported-temporality data points.
    /// Guarantees: Invalid data points are counted and omitted without producing malformed metrics.
    #[tokio::test]
    async fn rejects_invalid_points_individually() {
        let stale_point = NumberDataPoint {
            attributes: Vec::new(),
            start_time_unix_nano: 0,
            time_unix_nano: TEST_TIME_NANOS,
            exemplars: Vec::new(),
            flags: 1,
            value: Some(number_data_point::Value::AsDouble(1.0)),
        };
        let over_limit_point = NumberDataPoint {
            attributes: vec![string_attribute(
                &"x".repeat(MAX_DIMENSION_NAME_UTF16_UNITS + 1),
                "value",
            )],
            start_time_unix_nano: 0,
            time_unix_nano: TEST_TIME_NANOS,
            exemplars: Vec::new(),
            flags: 0,
            value: Some(number_data_point::Value::AsDouble(1.0)),
        };
        let scope = ScopeMetrics {
            scope: None,
            metrics: vec![
                OtlpMetric {
                    name: "stale".to_string(),
                    description: String::new(),
                    unit: String::new(),
                    metadata: Vec::new(),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: vec![stale_point],
                    })),
                },
                OtlpMetric {
                    name: "over-limit".to_string(),
                    description: String::new(),
                    unit: String::new(),
                    metadata: Vec::new(),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: vec![over_limit_point],
                    })),
                },
                OtlpMetric {
                    name: "invalid-sum".to_string(),
                    description: String::new(),
                    unit: String::new(),
                    metadata: Vec::new(),
                    data: Some(metric::Data::Sum(Sum {
                        data_points: vec![NumberDataPoint {
                            attributes: Vec::new(),
                            start_time_unix_nano: 0,
                            time_unix_nano: TEST_TIME_NANOS,
                            exemplars: Vec::new(),
                            flags: 0,
                            value: Some(number_data_point::Value::AsDouble(2.0)),
                        }],
                        aggregation_temporality: AggregationTemporality::Delta as i32,
                        is_monotonic: false,
                    })),
                },
            ],
            schema_url: String::new(),
        };
        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");

        assert_eq!(mapped.rejected_data_points, 3);
        assert!(mapped.packet.metrics.is_empty());
    }

    /// Scenario: A serialized OTLP gauge request is read through the raw byte view, mapped, and serialized as protocol v6.
    /// Guarantees: The complete local OTLP-to-packet path produces a non-empty packet with one metric.
    #[tokio::test]
    async fn decodes_and_encodes_otlp_request() {
        let scope = ScopeMetrics {
            scope: None,
            metrics: vec![OtlpMetric {
                name: "temperature".to_string(),
                description: String::new(),
                unit: String::new(),
                metadata: Vec::new(),
                data: Some(metric::Data::Gauge(Gauge {
                    data_points: vec![NumberDataPoint {
                        attributes: vec![string_attribute("region", "eastus")],
                        start_time_unix_nano: 0,
                        time_unix_nano: TEST_TIME_NANOS,
                        exemplars: Vec::new(),
                        flags: 0,
                        value: Some(number_data_point::Value::AsDouble(12.5)),
                    }],
                })),
            }],
            schema_url: String::new(),
        };
        let mapped = map_request(&request(Vec::new(), scope), &config(), TEST_TIME_NANOS)
            .await
            .expect("request should map");
        let encoded = super::super::encoder::encode(&mapped.packet)
            .await
            .expect("packet should encode");

        assert_eq!(mapped.packet.metrics.len(), 1);
        assert!(!encoded.is_empty());
    }

    /// Scenario: Equivalent metrics with all-zero exemplar IDs are mapped from owned OTLP, raw OTLP bytes, and OTAP records.
    /// Guarantees: All supported pdata views produce the same outcome while invalid zero identifiers are omitted.
    #[tokio::test]
    async fn maps_all_metrics_view_representations_consistently() {
        let mut point = gauge_point(vec![string_attribute("region", "eastus")]);
        point.exemplars.push(OtlpExemplar {
            time_unix_nano: TEST_TIME_NANOS,
            trace_id: vec![0; 16],
            span_id: vec![0; 8],
            value: Some(exemplar::Value::AsDouble(1.0)),
            ..Default::default()
        });
        let request = request(
            vec![string_attribute("resource", "value")],
            scope_with_metrics(vec![gauge_metric("temperature", point)]),
        );
        let raw = map_request(&request, &config(), TEST_TIME_NANOS)
            .await
            .expect("raw OTLP request should map");

        let metrics = MetricsData::from(request);
        let owned = map_metrics(&metrics, &config(), TEST_TIME_NANOS)
            .await
            .expect("owned OTLP metrics should map");
        let records = otlp_to_otap(&OtlpProtoMessage::Metrics(metrics));
        let view = OtapMetricsView::try_from(&records).expect("OTAP metrics view should build");
        let otap = map_metrics(&view, &config(), TEST_TIME_NANOS)
            .await
            .expect("OTAP metrics view should map");

        assert_eq!(raw, owned);
        assert_eq!(otap, owned);
        assert_eq!(owned.packet.metrics[0].exemplars[0].trace_id, None);
        assert_eq!(owned.packet.metrics[0].exemplars[0].span_id, None);
    }

    /// Scenario: A gauge holds 1 or 3 points, each with 74 maximum-length string dimensions.
    /// Guarantees: Mapping yields once mapped string bytes exceed the cooperative byte quantum, well before the item quantum.
    #[tokio::test]
    async fn cooperative_mapping_yields_on_string_bytes() {
        let attributes: Vec<_> = (0..74)
            .map(|index| {
                string_attribute(
                    &format!(
                        "{index:02}{}",
                        "k".repeat(MAX_DIMENSION_NAME_UTF16_UNITS - 2)
                    ),
                    &"v".repeat(MAX_DIMENSION_VALUE_UTF16_UNITS),
                )
            })
            .collect();
        for points in [1, 3] {
            let request = request(
                Vec::new(),
                scope_with_metrics(vec![otlp_metric(
                    "temperature",
                    metric::Data::Gauge(Gauge {
                        data_points: vec![gauge_point(attributes.clone()); points],
                    }),
                )]),
            );
            let (mapped, polls) =
                count_polls(map_request(&request, &config(), TEST_TIME_NANOS)).await;

            assert_eq!(
                mapped
                    .expect("maximal dimensions should map")
                    .packet
                    .metrics
                    .len(),
                points
            );
            assert_yields_for_many(points, polls, "mapping", "on string bytes");
        }
    }

    /// Scenario: A batch holds 1 or 3 explicit histograms that are rejected for a missing overflow
    /// count, or 1 or 3 exponential histograms whose 16,384 zero buckets compact away.
    /// Guarantees: Scanned bucket input advances the cooperative byte quantum even when the point
    /// is rejected or its mapped output is far smaller, so mapping yields well before the item quantum.
    #[tokio::test]
    async fn cooperative_mapping_yields_on_rejected_or_compacted_bucket_input() {
        let rejected_explicit = HistogramDataPoint {
            explicit_bounds: (0..8192).map(f64::from).collect(),
            bucket_counts: vec![0; 8192],
            time_unix_nano: TEST_TIME_NANOS,
            ..Default::default()
        };
        let compacted_exponential = ExponentialHistogramDataPoint {
            time_unix_nano: TEST_TIME_NANOS,
            count: 1,
            zero_count: 1,
            positive: Some(exponential_histogram_data_point::Buckets {
                offset: 0,
                bucket_counts: vec![0; 16_384],
            }),
            ..Default::default()
        };
        for points in [1, 3] {
            let explicit = metric::Data::Histogram(Histogram {
                data_points: vec![rejected_explicit.clone(); points],
                aggregation_temporality: AggregationTemporality::Delta as i32,
            });
            let exponential = metric::Data::ExponentialHistogram(ExponentialHistogram {
                data_points: vec![compacted_exponential.clone(); points],
                aggregation_temporality: AggregationTemporality::Delta as i32,
            });
            for (data, retained) in [(explicit, 0), (exponential, points)] {
                let request = request(
                    Vec::new(),
                    scope_with_metrics(vec![otlp_metric("buckets", data)]),
                );
                let (mapped, polls) =
                    count_polls(map_request(&request, &config(), TEST_TIME_NANOS)).await;

                let mapped = mapped.expect("bucket input should map");
                assert_eq!(mapped.packet.metrics.len(), retained);
                assert_eq!(mapped.rejected_data_points, points - retained);
                assert_yields_for_many(points, polls, "mapping", "on scanned bucket bytes");
            }
        }
    }

    /// Scenario: A batch holds 1 or 256 points of an unsupported summary or non-monotonic delta sum.
    /// Guarantees: Unsupported points are rejected one budget item at a time, so a large
    /// unsupported metric yields instead of being counted in a single poll.
    #[tokio::test]
    async fn cooperative_mapping_yields_on_unsupported_points() {
        for points in [1, 256] {
            let summary = metric::Data::Summary(Summary {
                data_points: vec![
                    SummaryDataPoint {
                        time_unix_nano: TEST_TIME_NANOS,
                        ..Default::default()
                    };
                    points
                ],
            });
            let delta_up_down = metric::Data::Sum(Sum {
                data_points: vec![gauge_point(Vec::new()); points],
                aggregation_temporality: AggregationTemporality::Delta as i32,
                is_monotonic: false,
            });
            for data in [summary, delta_up_down] {
                let request = request(
                    Vec::new(),
                    scope_with_metrics(vec![otlp_metric("unsupported", data)]),
                );
                let (mapped, polls) =
                    count_polls(map_request(&request, &config(), TEST_TIME_NANOS)).await;

                let mapped = mapped.expect("unsupported points should be rejected individually");
                assert!(mapped.packet.metrics.is_empty());
                assert_eq!(mapped.rejected_data_points, points);
                assert_yields_for_many(points, polls, "mapping", "on rejected points");
            }
        }
    }

    /// Scenario: A gauge holds 1 or 3 points, each with one 200 KiB attribute value that exceeds
    /// the dimension value limit.
    /// Guarantees: Scanned attribute bytes advance the cooperative byte quantum even though the
    /// point is rejected, so mapping yields well before the item quantum.
    #[tokio::test]
    async fn cooperative_mapping_yields_on_rejected_attribute_input() {
        let attributes = vec![string_attribute("dimension", &"v".repeat(200 * 1024))];
        for points in [1, 3] {
            let request = request(
                Vec::new(),
                scope_with_metrics(vec![otlp_metric(
                    "temperature",
                    metric::Data::Gauge(Gauge {
                        data_points: vec![gauge_point(attributes.clone()); points],
                    }),
                )]),
            );
            let (mapped, polls) =
                count_polls(map_request(&request, &config(), TEST_TIME_NANOS)).await;

            let mapped = mapped.expect("oversized dimensions should reject only the point");
            assert!(mapped.packet.metrics.is_empty());
            assert_eq!(mapped.rejected_data_points, points);
            assert_yields_for_many(points, polls, "mapping", "on rejected attribute bytes");
        }
    }
}
