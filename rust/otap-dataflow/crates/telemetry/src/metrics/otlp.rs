// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Projects registry-backed metric sets into standard OTLP metrics.
//!
//! # Why this bridge exists
//!
//! The internal telemetry system records a *metric set*: one multivariate value
//! containing several metric fields that share an entity, attributes, and a
//! collection time. The current OTLP and OTAP export paths operate on standard
//! univariate metrics instead. This module is the boundary that expands each
//! field of a metric set into one OTLP [`Metric`], allowing the resulting pdata
//! to flow through either:
//!
//! - an OTLP exporter, which forwards the encoded request; or
//! - an OTAP exporter, which converts the same OTLP request into OTAP Arrow
//!   records before export.
//!
//! The registry first drains its export accumulator into an owned
//! [`MetricExportBatch`]. Consequently, this module never holds the registry
//! mutex while allocating protobuf values, encoding bytes, or waiting for a
//! downstream pipeline.
//!
//! # Input contract
//!
//! [`MetricExportBatch`] is produced only by the registry's atomic export
//! drain. Each [`MetricSetExport`] contains a static descriptor, an owned view
//! of its entity attributes, and a value vector with exactly the same length
//! and ordering as the descriptor's field vector. The metric-set macro and
//! registry maintain the value-kind/instrument pairing. Sum-like descriptors
//! must also declare a [`Temporality`]; a missing temporality is reported as
//! [`Error::MissingTemporality`] instead of emitting an ambiguous OTLP sum.
//! The encoder validates these invariants as well, so malformed batches fail
//! explicitly instead of silently truncating or substituting values.
//!
//! # Output hierarchy
//!
//! Each batch is projected into the following protobuf hierarchy:
//!
//! ```text
//! ExportMetricsServiceRequest
//! `-- ResourceMetrics                         process resource
//!     `-- ScopeMetrics                        one per entity
//!         |-- InstrumentationScope
//!         |   |-- name                        entity type
//!         |   `-- attributes                  entity attributes
//!         `-- Metric                          one per metric of the entity (<metric_set>.<field>)
//!             `-- NumberDataPoint or HistogramDataPoint
//! ```
//!
//! Metric sets are grouped by [`EntityKey`], so all metric sets of an entity
//! share one scope and two entities never do, even with equal attributes.
//!
//! A [`MetricSetExport`] keeps values in the same order as
//! [`MetricsDescriptor::metrics`](crate::descriptor::MetricsDescriptor::metrics).
//! The descriptor supplies each OTLP metric's default `<metric_set>.<field>`
//! name, description, unit, instrument kind, and temporality, while the
//! corresponding [`MetricValue`] supplies its data-point value.
//!
//! Entity attributes are placed on `InstrumentationScope` rather than repeated
//! on every data point. Measurement and registration attributes identify a
//! metric-set bucket and are attached to its data points. Resource attributes
//! come from the process-level pre-encoded resource field retained by
//! [`MetricsOtlpEncoder`].
//!
//! # Instrument mapping
//!
//! | Internal instrument | OTLP representation | Start time and semantics |
//! | --- | --- | --- |
//! | `Counter` | monotonic `Sum` | Descriptor temporality; delta-window or registration start |
//! | `UpDownCounter` | non-monotonic `Sum` | Descriptor temporality; delta-window or registration start |
//! | `Gauge` | `Gauge` | Start time is zero, as required for an instantaneous value |
//! | `Mmsc` | delta, bucketless `Histogram` | Delta-window start; preserves exact min, max, sum, and count |
//! | `ExponentialHistogram` | delta `ExponentialHistogram` | Delta-window start; preserves exact exponential bucket counts |
//!
//! Every point uses [`MetricExportBatch::time_unix_nano`] as its end time. A
//! dirty scalar field is emitted even when its value is zero, because zero may
//! be a meaningful gauge or cumulative transition. An empty `Mmsc` is omitted
//! because its min and max are internal sentinel values, not observations. An
//! otherwise empty batch produces no pdata.
//!
//! Aggregation and reset policy intentionally remain in the registry rather
//! than in this encoder. During an atomic drain, delta sums and histograms are
//! reset, cumulative sums and gauges retain their latest values, and the next
//! delta window begins. Values are never merged here: a metric set that was
//! registered twice for one entity is exported as separate data points.
//!
//! OTLP integer data points are signed `i64`, whereas internal counters can be
//! `u64`. Values above `i64::MAX` are saturated instead of wrapping. Attribute
//! values retain their native OTLP type; unsigned attribute values follow the
//! same saturation rule, and map attributes become OTLP key-value lists.
//!
//! # Encoding strategy
//!
//! Semantic preparation resolves views, collisions, and effective OTLP streams
//! into a lightweight borrowed representation. The encoder then writes the
//! complete request directly into a `ProtoBuffer`. Nested messages use
//! `BoundedBuf::encode_len_delimited`, and the trusted pre-encoded resource
//! field shared with internal logs is copied directly into `ResourceMetrics`.
//!
//! Protobuf field order is semantically insignificant. The encoder nevertheless
//! writes scalar aggregation metadata before repeated data points to keep the
//! wire layout stable and place context before potentially long repeated fields.
//!
//! Production encoding does not construct generated OTLP messages or traverse
//! a Prost object tree. Tests decode the emitted bytes with Prost as an
//! independent compatibility oracle.
//!
//! # Transitional design
//!
//! This univariate projection is a compatibility bridge, not the intended
//! long-term representation of internal metric sets. We plan to investigate
//! native multivariate metric-set support in OTAP so the shared structure does
//! not need to be expanded at this boundary. We may also investigate a native
//! metric-set representation in OTLP if the protocol gains suitable standard
//! support, or if an interoperable extension can be defined. Keeping the
//! projection isolated in this module makes either future path replaceable
//! without changing the hot-path metric-set API or registry aggregation model.
//!
//! [`Metric`]: otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::Metric

use crate::attributes::{AttributeSetHandler, AttributeValue};
use crate::descriptor::{Instrument, MetricsDescriptor, MetricsField, Temporality};
use crate::entity::EntityAttributeSet;
use crate::instrument::DistributionValue;
use crate::metrics::{MetricExportBatch, MetricSetExport, MetricValue};
use crate::registry::EntityKey;
use bytes::Bytes;
use otel_arrow_dfe_config::pipeline::telemetry::AttributeValue as ConfigAttributeValue;
use otel_arrow_dfe_expohisto::HistogramView;
use otel_arrow_dfe_pdata::OtlpProtoBytes;
use otel_arrow_dfe_pdata::otlp::{BoundedBuf, EncodeFailure, MAX_OTLP_SIZE_LIMIT, ProtoBuffer};
use otel_arrow_dfe_pdata::proto::consts::field_num::common::{
    ANY_VALUE_BOOL_VALUE, ANY_VALUE_DOUBLE_VALUE, ANY_VALUE_INT_VALUE, ANY_VALUE_KVLIST_VALUE,
    ANY_VALUE_STRING_VALUE, INSTRUMENTATION_SCOPE_ATTRIBUTES, INSTRUMENTATION_SCOPE_NAME,
    KEY_VALUE_KEY, KEY_VALUE_LIST_VALUES, KEY_VALUE_VALUE,
};
use otel_arrow_dfe_pdata::proto::consts::field_num::metrics::{
    EXP_HISTOGRAM_BUCKET_BUCKET_COUNTS, EXP_HISTOGRAM_BUCKET_OFFSET, EXP_HISTOGRAM_DP_ATTRIBUTES,
    EXP_HISTOGRAM_DP_COUNT, EXP_HISTOGRAM_DP_MAX, EXP_HISTOGRAM_DP_MIN, EXP_HISTOGRAM_DP_POSITIVE,
    EXP_HISTOGRAM_DP_SCALE, EXP_HISTOGRAM_DP_START_TIME_UNIX_NANO, EXP_HISTOGRAM_DP_SUM,
    EXP_HISTOGRAM_DP_TIME_UNIX_NANO, EXP_HISTOGRAM_DP_ZERO_COUNT,
    EXPONENTIAL_HISTOGRAM_AGGREGATION_TEMPORALITY, EXPONENTIAL_HISTOGRAM_DATA_POINTS,
    GAUGE_DATA_POINTS, HISTOGRAM_AGGREGATION_TEMPORALITY, HISTOGRAM_DATA_POINTS,
    HISTOGRAM_DP_ATTRIBUTES, HISTOGRAM_DP_COUNT, HISTOGRAM_DP_MAX, HISTOGRAM_DP_MIN,
    HISTOGRAM_DP_START_TIME_UNIX_NANO, HISTOGRAM_DP_SUM, HISTOGRAM_DP_TIME_UNIX_NANO,
    METRIC_DESCRIPTION, METRIC_EXPONENTIAL_HISTOGRAM, METRIC_GAUGE, METRIC_HISTOGRAM, METRIC_NAME,
    METRIC_SUM, METRIC_UNIT, METRICS_DATA_RESOURCE_METRICS, NUMBER_DP_AS_DOUBLE, NUMBER_DP_AS_INT,
    NUMBER_DP_ATTRIBUTES, NUMBER_DP_START_TIME_UNIX_NANO, NUMBER_DP_TIME_UNIX_NANO,
    RESOURCE_METRICS_SCOPE_METRICS, SCOPE_METRICS_METRICS, SCOPE_METRICS_SCOPE,
    SUM_AGGREGATION_TEMPORALITY, SUM_DATA_POINTS, SUM_IS_MONOTONIC,
};
use otel_arrow_dfe_pdata::proto::consts::wire_types;
use smallvec::SmallVec;
use std::collections::HashMap;
use std::ops::Range;

/// Errors produced while encoding registry metrics as OTLP.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A sum-like metric did not declare its aggregation temporality.
    #[error("sum metric '{metric}' is missing aggregation temporality")]
    MissingTemporality {
        /// Metric name from the descriptor.
        metric: &'static str,
    },

    /// A metric set's value vector did not match its descriptor's field count.
    #[error(
        "metric set '{metric_set}' contains {actual} values, but its descriptor defines {expected} fields"
    )]
    ValueCountMismatch {
        /// Metric-set descriptor name.
        metric_set: &'static str,
        /// Number of fields declared by the descriptor.
        expected: usize,
        /// Number of values supplied by the export batch.
        actual: usize,
    },

    /// A metric value did not match the kind declared by its descriptor.
    #[error("metric '{metric}' expected a {expected} value, but received {actual}")]
    ValueKindMismatch {
        /// Metric name from the descriptor.
        metric: &'static str,
        /// Value kind required by the descriptor and instrument.
        expected: &'static str,
        /// Value kind found in the export batch.
        actual: &'static str,
    },

    /// Views gave two metrics of one entity the same OTLP metric name.
    #[error(
        "views give the metrics '{first_metric}' ('{first_name}') and '{second_metric}' ('{second_name}') of one '{scope_name}' entity case-insensitively conflicting OTLP metric names"
    )]
    MetricNameCollision {
        /// Type of the entity that has both metrics.
        scope_name: String,
        /// Full name of the metric that first claimed the output name.
        first_metric: String,
        /// Output name produced for the first metric.
        first_name: String,
        /// Full name of the metric that produced the collision.
        second_metric: String,
        /// Output name produced for the second metric.
        second_name: String,
    },

    /// The encoded request exceeded the protobuf buffer limit.
    #[error("internal telemetry metrics request exceeded the OTLP size limit of {limit} bytes")]
    RequestTooLarge {
        /// Maximum encoded request size accepted by the protobuf buffer.
        limit: usize,
    },
}

impl From<EncodeFailure> for Error {
    fn from(_: EncodeFailure) -> Self {
        Self::RequestTooLarge {
            limit: MAX_OTLP_SIZE_LIMIT,
        }
    }
}

/// A supported subset of metric view behavior.
///
/// A metric field can match more than one view. Each matching view produces an
/// OTLP metric stream, while a field that matches no views retains its
/// descriptor-defined stream. Identical results for one source field are
/// deduplicated using a case-insensitive name, retaining the longest
/// description because descriptions are not identifying OTLP properties.
/// Mapping two metrics of one entity to the same case-insensitive name is
/// rejected when at least one stream was produced by a view, because their
/// already-aggregated data cannot be merged safely.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetricView {
    /// Selects the metric fields to which the stream overrides apply.
    pub selector: MetricViewSelector,
    /// Overrides stream metadata for matching metric fields.
    pub stream: MetricViewStream,
}

/// Exact-match selectors supported by [`MetricView`].
///
/// An omitted selector matches every value for that dimension. `scope_name`
/// matches the entity type, `scope_attributes` requires the entity to have
/// every configured scalar key-value pair, and `instrument_name` matches the
/// full metric name. A full name identifies one metric, so `scope_name` is not
/// needed together with it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetricViewSelector {
    /// Exact entity type to match, which is the instrumentation scope name.
    pub scope_name: Option<String>,
    /// Exact scalar entity attributes that must all be present.
    pub scope_attributes: HashMap<String, ConfigAttributeValue>,
    /// Exact full metric name to match, e.g. `receiver.received.messages`.
    pub instrument_name: Option<String>,
}

/// Stream metadata overrides supported by [`MetricView`].
///
/// Omitted values fall back to the corresponding metric field descriptor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetricViewStream {
    /// OTLP metric name override.
    pub name: Option<String>,
    /// OTLP metric description override.
    pub description: Option<String>,
}

/// Reusable OTLP encoder holding the trusted pre-encoded process resource.
///
/// Constructor resource fragments must come from the internal telemetry
/// resource encoder rather than external input.
///
/// TODO: Consider an opaque resource-fragment type if this API gains external
/// producers that cannot uphold this invariant.
#[derive(Debug, Clone)]
pub struct MetricsOtlpEncoder {
    resource_fragment: Bytes,
    views: Vec<MetricView>,
}

/// Borrowed OTLP metric stream name, either a literal string from a view
/// override or empty-side descriptor, or a qualified `<metric_set>.<field>`
/// pair encoded directly to protobuf without intermediate heap allocation.
#[derive(Clone, Copy, Debug)]
pub(super) enum StreamName<'a> {
    Single(&'a str),
    Qualified { metric_set: &'a str, field: &'a str },
}

impl<'a> StreamName<'a> {
    /// Builds the default OTLP metric name for a descriptor field.
    ///
    /// Qualifying `<metric_set>.<field>` avoids global OTLP `Metric.name`
    /// collisions when distinct metric sets define short field names such as
    /// `messages` or `failures` with different units or attribute sets, while
    /// keeping fields like `bytes` and `queue.bytes` distinct within a set.
    pub(super) fn from_descriptor(metric_set: &'a str, field: &'a str) -> Self {
        if metric_set.is_empty() || field.is_empty() {
            Self::Single(field)
        } else {
            Self::Qualified { metric_set, field }
        }
    }

    fn len(self) -> usize {
        match self {
            Self::Single(name) => name.len(),
            Self::Qualified { metric_set, field } => metric_set.len() + 1 + field.len(),
        }
    }

    fn bytes(self) -> impl Iterator<Item = u8> + 'a {
        let (first, sep, second): (&[u8], &[u8], &[u8]) = match self {
            Self::Single(name) => (name.as_bytes(), &[], &[]),
            Self::Qualified { metric_set, field } => {
                (metric_set.as_bytes(), b".", field.as_bytes())
            }
        };
        first.iter().chain(sep).chain(second).copied()
    }

    pub(super) fn eq_ignore_ascii_case(self, other: Self) -> bool {
        match (self, other) {
            (Self::Single(left), Self::Single(right)) => left.eq_ignore_ascii_case(right),
            _ => {
                self.len() == other.len()
                    && self
                        .bytes()
                        .zip(other.bytes())
                        .all(|(left, right)| left.eq_ignore_ascii_case(&right))
            }
        }
    }
}

impl PartialEq for StreamName<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Single(left), Self::Single(right)) => left == right,
            (
                Self::Qualified {
                    metric_set: left_set,
                    field: left_field,
                },
                Self::Qualified {
                    metric_set: right_set,
                    field: right_field,
                },
            ) if left_set.len() == right_set.len() => {
                left_set == right_set && left_field == right_field
            }
            (Self::Single(name), Self::Qualified { metric_set, field })
            | (Self::Qualified { metric_set, field }, Self::Single(name)) => {
                name.len() == metric_set.len() + 1 + field.len()
                    && name
                        .strip_prefix(metric_set)
                        .and_then(|rest| rest.strip_prefix('.'))
                        == Some(field)
            }
            _ => self.len() == other.len() && self.bytes().eq(other.bytes()),
        }
    }
}

impl Eq for StreamName<'_> {}

impl std::fmt::Display for StreamName<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Single(name) => f.write_str(name),
            Self::Qualified { metric_set, field } => write!(f, "{metric_set}.{field}"),
        }
    }
}

/// Lightweight output metadata resolved before protobuf construction.
#[derive(Clone, Copy)]
struct ResolvedStream<'a> {
    name: StreamName<'a>,
    description: &'a str,
    view_applied: bool,
}

impl ResolvedStream<'_> {
    fn from_descriptor(name: StreamName<'static>, field: &'static MetricsField) -> Self {
        Self {
            name,
            description: field.brief,
            view_applied: false,
        }
    }
}

/// One resolved OTLP metric stream and its data points.
struct PreparedMetric<'a> {
    field: &'static MetricsField,
    metric_set_name: &'static str,
    name: StreamName<'a>,
    description: &'a str,
    view_applied: bool,
    /// Empty when the entity only has empty distributions for this metric. Such
    /// a metric is not encoded.
    points: SmallVec<[PreparedPoint<'a>; 1]>,
}

impl PreparedMetric<'_> {
    /// Returns the full name of the metric before views.
    fn source_name(&self) -> StreamName<'static> {
        StreamName::from_descriptor(self.metric_set_name, self.field.name)
    }
}

/// One data point and the source timing/attribute context needed to encode it.
#[derive(Clone, Copy)]
struct PreparedPoint<'a> {
    value: &'a MetricValue,
    metric_set: &'a MetricSetExport,
}

/// The OTLP instrumentation scope of one entity.
struct PreparedScope<'a> {
    attributes: &'a EntityAttributeSet,
    /// The views whose scope selectors match this entity.
    views: SmallVec<[&'a MetricView; 4]>,
    metrics: Vec<PreparedMetric<'a>>,
    has_points: bool,
    /// The layout added last, which starts the list of layouts of this entity.
    last_layout: Option<usize>,
}

/// Where the values of one metric set schema go in the scope of one entity.
struct MetricSetLayout {
    descriptor: &'static MetricsDescriptor,
    /// Range of this schema in [`ScopeBuilder::streams`].
    streams: Range<usize>,
    /// The layout that was added before this one for the same entity.
    next: Option<usize>,
}

/// Assigns the value of one field to one metric of its scope.
#[derive(Clone, Copy)]
struct StreamSlot {
    field: usize,
    metric: usize,
}

/// Groups the metric sets of a batch into one scope per entity.
///
/// Names, views and collisions are resolved once per entity and metric set
/// schema. Each further item bucket of that metric set only appends its points.
struct ScopeBuilder<'a> {
    views: &'a [MetricView],
    scopes: Vec<PreparedScope<'a>>,
    scope_index: HashMap<EntityKey, usize>,
    layouts: Vec<MetricSetLayout>,
    streams: Vec<StreamSlot>,
}

impl<'a> ScopeBuilder<'a> {
    fn new(views: &'a [MetricView], metric_sets: &[MetricSetExport]) -> Self {
        let metric_set_count = metric_sets.len();
        Self {
            views,
            scopes: Vec::with_capacity(metric_set_count),
            scope_index: HashMap::with_capacity(metric_set_count),
            layouts: Vec::with_capacity(metric_set_count),
            streams: Vec::with_capacity(metric_sets.iter().map(|set| set.values.len()).sum()),
        }
    }

    fn add(&mut self, metric_set: &'a MetricSetExport) -> Result<(), Error> {
        validate_metric_set(metric_set)?;
        let scope = self.scope(metric_set);
        let layout = self.layout(scope, metric_set.descriptor)?;
        let layout = &self.layouts[layout];
        let scope = &mut self.scopes[scope];
        for slot in &self.streams[layout.streams.clone()] {
            let value = &metric_set.values[slot.field];
            if !is_empty_distribution(value) {
                scope.metrics[slot.metric]
                    .points
                    .push(PreparedPoint { value, metric_set });
                scope.has_points = true;
            }
        }
        Ok(())
    }

    /// Returns the layout of a metric set schema in a scope, resolving it on first use.
    fn layout(
        &mut self,
        scope: usize,
        descriptor: &'static MetricsDescriptor,
    ) -> Result<usize, Error> {
        let last = self.scopes[scope].last_layout;
        let mut candidate = last;
        while let Some(index) = candidate {
            let layout = &self.layouts[index];
            if std::ptr::eq(layout.descriptor, descriptor) {
                return Ok(index);
            }
            candidate = layout.next;
        }

        let start = self.streams.len();
        for (index, field) in descriptor.metrics.iter().enumerate() {
            validate_temporality(field)?;
            if !self.reuse_streams(last, descriptor.name, index, field) {
                self.resolve_streams(scope, descriptor.name, index, field)?;
            }
        }
        let index = self.layouts.len();
        self.layouts.push(MetricSetLayout {
            descriptor,
            streams: start..self.streams.len(),
            next: last,
        });
        self.scopes[scope].last_layout = Some(index);
        Ok(index)
    }

    fn scope(&mut self, metric_set: &'a MetricSetExport) -> usize {
        *self
            .scope_index
            .entry(metric_set.entity_key)
            .or_insert_with(|| {
                self.scopes.push(PreparedScope {
                    attributes: &metric_set.attributes,
                    views: self
                        .views
                        .iter()
                        .filter(|view| view_matches_scope(view, &metric_set.attributes))
                        .collect(),
                    metrics: Vec::with_capacity(metric_set.values.len()),
                    has_points: false,
                    last_layout: None,
                });
                self.scopes.len() - 1
            })
    }

    /// Uses the metrics of another schema that declares the same metric, starting at
    /// `candidate`. Returns false when there is none. Several Rust types can declare
    /// the same metric set.
    fn reuse_streams(
        &mut self,
        mut candidate: Option<usize>,
        metric_set_name: &'static str,
        index: usize,
        field: &'static MetricsField,
    ) -> bool {
        while let Some(layout) = candidate {
            let layout = &self.layouts[layout];
            if layout.descriptor.name == metric_set_name
                && let Some(other) = layout
                    .descriptor
                    .metrics
                    .iter()
                    .position(|other| is_same_metric(other, field))
            {
                for slot in layout.streams.clone() {
                    let StreamSlot { field, metric } = self.streams[slot];
                    if field == other {
                        self.streams.push(StreamSlot {
                            field: index,
                            metric,
                        });
                    }
                }
                return true;
            }
            candidate = layout.next;
        }
        false
    }

    /// Adds the metrics that one field is exported as.
    fn resolve_streams(
        &mut self,
        scope: usize,
        metric_set_name: &'static str,
        index: usize,
        field: &'static MetricsField,
    ) -> Result<(), Error> {
        let source_name = StreamName::from_descriptor(metric_set_name, field.name);
        if self.views.is_empty() {
            let stream = ResolvedStream::from_descriptor(source_name, field);
            self.push_stream(scope, metric_set_name, index, field, stream);
            return Ok(());
        }
        for stream in resolve_views(source_name, field, &self.scopes[scope].views) {
            self.check_output_name(scope, source_name, stream)?;
            self.push_stream(scope, metric_set_name, index, field, stream);
        }
        Ok(())
    }

    fn push_stream(
        &mut self,
        scope: usize,
        metric_set_name: &'static str,
        index: usize,
        field: &'static MetricsField,
        stream: ResolvedStream<'a>,
    ) {
        let metrics = &mut self.scopes[scope].metrics;
        self.streams.push(StreamSlot {
            field: index,
            metric: metrics.len(),
        });
        metrics.push(PreparedMetric {
            field,
            metric_set_name,
            name: stream.name,
            description: stream.description,
            view_applied: stream.view_applied,
            points: SmallVec::new(),
        });
    }

    /// Checks that a view does not give two metrics of one entity the same name. Full
    /// metric names cannot collide on their own.
    fn check_output_name(
        &self,
        scope: usize,
        source_name: StreamName<'static>,
        stream: ResolvedStream<'a>,
    ) -> Result<(), Error> {
        let scope = &self.scopes[scope];
        match scope.metrics.iter().find(|previous| {
            (previous.view_applied || stream.view_applied)
                && previous.name.eq_ignore_ascii_case(stream.name)
                && previous.source_name() != source_name
        }) {
            Some(previous) => Err(Error::MetricNameCollision {
                scope_name: scope.attributes.schema_name().to_owned(),
                first_metric: previous.source_name().to_string(),
                first_name: previous.name.to_string(),
                second_metric: source_name.to_string(),
                second_name: stream.name.to_string(),
            }),
            None => Ok(()),
        }
    }
}

/// Returns whether two fields with the same metric set name declare the same metric.
fn is_same_metric(left: &MetricsField, right: &MetricsField) -> bool {
    left.name == right.name
        && left.brief == right.brief
        && left.unit == right.unit
        && left.instrument == right.instrument
        && left.temporality == right.temporality
}

fn is_empty_distribution(value: &MetricValue) -> bool {
    matches!(value, MetricValue::Distribution(distribution) if distribution.is_empty())
}

impl MetricsOtlpEncoder {
    /// Creates an encoder from the resource fragment shared with internal logs.
    ///
    /// `ResourceLogs` and `ResourceMetrics` use the same field numbers for
    /// `resource` and `schema_url`, so the pre-encoded fragment is valid for
    /// either message type.
    #[must_use]
    pub fn new(resource_fragment: &[u8]) -> Self {
        Self::new_with_views(resource_fragment, Vec::new())
    }

    /// Creates an encoder with metric views applied during OTLP projection.
    ///
    /// Matching follows view semantics for the supported subset: optional
    /// selectors are exact matches, all matching views produce streams, and
    /// the descriptor-defined stream is emitted only when no view matches.
    /// Views must not map two metrics of one entity to the same
    /// case-insensitive output name; [`Self::encode`] reports an
    /// [`Error::MetricNameCollision`] when that occurs.
    #[must_use]
    pub fn new_with_views(resource_fragment: &[u8], views: Vec<MetricView>) -> Self {
        Self {
            resource_fragment: Bytes::copy_from_slice(resource_fragment),
            views,
        }
    }

    /// Encodes a registry export batch. Empty batches produce no pdata.
    pub fn encode(&self, batch: &MetricExportBatch) -> Result<Option<OtlpProtoBytes>, Error> {
        let mut builder = ScopeBuilder::new(&self.views, &batch.metric_sets);
        for metric_set in &batch.metric_sets {
            builder.add(metric_set)?;
        }
        if !builder.scopes.iter().any(|scope| scope.has_points) {
            return Ok(None);
        }

        let mut buffer = ProtoBuffer::with_capacity(1024);
        encode_request(
            &mut buffer,
            &self.resource_fragment,
            &builder.scopes,
            batch.time_unix_nano,
        )?;
        Ok(Some(OtlpProtoBytes::ExportMetricsRequest(
            buffer.into_bytes(),
        )))
    }
}

fn validate_metric_set(metric_set: &MetricSetExport) -> Result<(), Error> {
    validate_value_count(metric_set)?;
    for (field, value) in metric_set.descriptor.metrics.iter().zip(&metric_set.values) {
        validate_value_kind(field, value)?;
    }
    Ok(())
}

fn validate_temporality(field: &MetricsField) -> Result<(), Error> {
    match field.instrument {
        Instrument::Counter | Instrument::UpDownCounter if field.temporality.is_none() => {
            Err(Error::MissingTemporality { metric: field.name })
        }
        _ => Ok(()),
    }
}

/// Matches the selectors that are common to every metric of an entity.
fn view_matches_scope(view: &MetricView, attributes: &EntityAttributeSet) -> bool {
    view.selector
        .scope_name
        .as_deref()
        .is_none_or(|selector| selector == attributes.schema_name())
        && view
            .selector
            .scope_attributes
            .iter()
            .all(|(expected_key, expected_value)| {
                attributes
                    .iter_attributes()
                    .any(|(actual_key, actual_value)| {
                        actual_key == expected_key
                            && scope_attribute_value_matches(expected_value, &actual_value)
                    })
            })
}

/// Compares one configured scalar value with its internal metric-set value.
fn scope_attribute_value_matches(expected: &ConfigAttributeValue, actual: &AttributeValue) -> bool {
    match (expected, actual) {
        (ConfigAttributeValue::String(expected), AttributeValue::String(actual)) => {
            expected == actual
        }
        (ConfigAttributeValue::Bool(expected), AttributeValue::Boolean(actual)) => {
            expected == actual
        }
        (ConfigAttributeValue::I64(expected), AttributeValue::Int(actual)) => expected == actual,
        (ConfigAttributeValue::I64(expected), AttributeValue::UInt(actual)) => {
            u64::try_from(*expected).is_ok_and(|expected| expected == *actual)
        }
        (ConfigAttributeValue::F64(expected), AttributeValue::Double(actual)) => expected == actual,
        // Array selectors are rejected by the receiver configuration. Maps
        // also have no scalar configuration representation.
        _ => false,
    }
}

fn validate_value_count(metric_set: &MetricSetExport) -> Result<(), Error> {
    let expected = metric_set.descriptor.metrics.len();
    let actual = metric_set.values.len();
    if expected == actual {
        Ok(())
    } else {
        Err(Error::ValueCountMismatch {
            metric_set: metric_set.descriptor.name,
            expected,
            actual,
        })
    }
}

/// Resolves and deduplicates lightweight metadata before protobuf construction.
fn resolve_views<'a>(
    default_name: StreamName<'static>,
    field: &'static MetricsField,
    scope_views: &[&'a MetricView],
) -> SmallVec<[ResolvedStream<'a>; 1]> {
    let mut matched = false;
    let mut streams: SmallVec<[ResolvedStream<'a>; 1]> = SmallVec::new();

    for view in scope_views.iter().copied().filter(|view| {
        view.selector
            .instrument_name
            .as_deref()
            .is_none_or(|selector| default_name == StreamName::Single(selector))
    }) {
        matched = true;
        let stream = ResolvedStream {
            name: view
                .stream
                .name
                .as_deref()
                .map_or(default_name, StreamName::Single),
            description: view.stream.description.as_deref().unwrap_or(field.brief),
            view_applied: true,
        };
        if let Some(existing) = streams
            .iter_mut()
            .find(|existing| existing.name.eq_ignore_ascii_case(stream.name))
        {
            if stream.description.len() > existing.description.len() {
                existing.description = stream.description;
            }
        } else {
            streams.push(stream);
        }
    }

    if !matched {
        streams.push(ResolvedStream::from_descriptor(default_name, field));
    }
    streams
}

fn encode_request(
    buffer: &mut ProtoBuffer,
    resource_fragment: &[u8],
    scopes: &[PreparedScope<'_>],
    time_unix_nano: u64,
) -> Result<(), Error> {
    buffer.encode_len_delimited(METRICS_DATA_RESOURCE_METRICS, |buffer| {
        buffer.extend_from_slice(resource_fragment)?;
        for scope in scopes.iter().filter(|scope| scope.has_points) {
            buffer.encode_len_delimited(RESOURCE_METRICS_SCOPE_METRICS, |buffer| {
                encode_scope(buffer, scope, time_unix_nano)
            })?;
        }
        Ok(())
    })
}

fn encode_scope(
    buffer: &mut ProtoBuffer,
    scope: &PreparedScope<'_>,
    time_unix_nano: u64,
) -> Result<(), Error> {
    buffer.encode_len_delimited(SCOPE_METRICS_SCOPE, |buffer| {
        encode_string(
            buffer,
            INSTRUMENTATION_SCOPE_NAME,
            scope.attributes.schema_name(),
        )?;
        for (key, value) in scope.attributes.iter_attributes() {
            encode_key_value(buffer, INSTRUMENTATION_SCOPE_ATTRIBUTES, key, &value)?;
        }
        Ok::<(), Error>(())
    })?;

    for metric in scope
        .metrics
        .iter()
        .filter(|metric| !metric.points.is_empty())
    {
        buffer.encode_len_delimited(SCOPE_METRICS_METRICS, |buffer| {
            encode_metric(buffer, metric, time_unix_nano)
        })?;
    }
    Ok::<(), Error>(())
}

fn encode_metric(
    buffer: &mut ProtoBuffer,
    metric: &PreparedMetric<'_>,
    time_unix_nano: u64,
) -> Result<(), Error> {
    encode_stream_name(buffer, METRIC_NAME, metric.name)?;
    encode_string(buffer, METRIC_DESCRIPTION, metric.description)?;
    encode_string(buffer, METRIC_UNIT, metric.field.unit)?;

    // Sum and histogram messages intentionally place scalar aggregation metadata
    // before repeated data points; protobuf decoding itself is order-independent.
    match metric.field.instrument {
        Instrument::Gauge => {
            buffer.encode_len_delimited(METRIC_GAUGE, |buffer| {
                for point in &metric.points {
                    buffer.encode_len_delimited(GAUGE_DATA_POINTS, |buffer| {
                        encode_number_data_point(buffer, point, 0, time_unix_nano)
                    })?;
                }
                Ok::<(), Error>(())
            })?;
        }
        Instrument::Counter | Instrument::UpDownCounter => {
            let temporality = metric.field.temporality.ok_or(Error::MissingTemporality {
                metric: metric.field.name,
            })?;
            buffer.encode_len_delimited(METRIC_SUM, |buffer| {
                buffer.encode_field_tag(SUM_AGGREGATION_TEMPORALITY, wire_types::VARINT)?;
                buffer.encode_varint(encode_temporality(temporality))?;
                if matches!(metric.field.instrument, Instrument::Counter) {
                    buffer.encode_field_tag(SUM_IS_MONOTONIC, wire_types::VARINT)?;
                    buffer.encode_varint(1)?;
                }
                for point in &metric.points {
                    let start_time_unix_nano = match temporality {
                        Temporality::Delta => point.metric_set.delta_start_time_unix_nano,
                        Temporality::Cumulative => point.metric_set.cumulative_start_time_unix_nano,
                    };
                    buffer.encode_len_delimited(SUM_DATA_POINTS, |buffer| {
                        encode_number_data_point(
                            buffer,
                            point,
                            start_time_unix_nano,
                            time_unix_nano,
                        )
                    })?;
                }
                Ok::<(), Error>(())
            })?;
        }
        Instrument::Mmsc => {
            buffer.encode_len_delimited(METRIC_HISTOGRAM, |buffer| {
                buffer.encode_field_tag(HISTOGRAM_AGGREGATION_TEMPORALITY, wire_types::VARINT)?;
                buffer.encode_varint(encode_temporality(Temporality::Delta))?;
                for point in &metric.points {
                    buffer.encode_len_delimited(HISTOGRAM_DATA_POINTS, |buffer| {
                        encode_mmsc_data_point(buffer, point, time_unix_nano)
                    })?;
                }
                Ok::<(), Error>(())
            })?;
        }
        Instrument::ExponentialHistogram => {
            buffer.encode_len_delimited(METRIC_EXPONENTIAL_HISTOGRAM, |buffer| {
                buffer.encode_field_tag(
                    EXPONENTIAL_HISTOGRAM_AGGREGATION_TEMPORALITY,
                    wire_types::VARINT,
                )?;
                buffer.encode_varint(encode_temporality(Temporality::Delta))?;
                for point in &metric.points {
                    buffer.encode_len_delimited(EXPONENTIAL_HISTOGRAM_DATA_POINTS, |buffer| {
                        encode_exponential_histogram_data_point(buffer, point, time_unix_nano)
                    })?;
                }
                Ok::<(), Error>(())
            })?;
        }
    }
    Ok(())
}

fn encode_number_data_point(
    buffer: &mut ProtoBuffer,
    point: &PreparedPoint<'_>,
    start_time_unix_nano: u64,
    time_unix_nano: u64,
) -> Result<(), Error> {
    encode_datapoint_attributes(buffer, point, NUMBER_DP_ATTRIBUTES)?;
    encode_fixed64_if_nonzero(buffer, NUMBER_DP_START_TIME_UNIX_NANO, start_time_unix_nano)?;
    encode_fixed64_if_nonzero(buffer, NUMBER_DP_TIME_UNIX_NANO, time_unix_nano)?;
    match point.value {
        MetricValue::U64(value) => {
            encode_fixed64(buffer, NUMBER_DP_AS_INT, saturating_i64(*value) as u64)?
        }
        MetricValue::F64(value) => encode_double(buffer, NUMBER_DP_AS_DOUBLE, *value)?,
        MetricValue::Distribution(_) => {
            unreachable!("metric value kind was validated before encoding")
        }
    }
    Ok(())
}

fn encode_mmsc_data_point(
    buffer: &mut ProtoBuffer,
    point: &PreparedPoint<'_>,
    time_unix_nano: u64,
) -> Result<(), Error> {
    let MetricValue::Distribution(DistributionValue::Basic(mmsc)) = point.value else {
        unreachable!("metric value kind was validated before encoding")
    };
    encode_datapoint_attributes(buffer, point, HISTOGRAM_DP_ATTRIBUTES)?;
    encode_fixed64_if_nonzero(
        buffer,
        HISTOGRAM_DP_START_TIME_UNIX_NANO,
        point.metric_set.delta_start_time_unix_nano,
    )?;
    encode_fixed64_if_nonzero(buffer, HISTOGRAM_DP_TIME_UNIX_NANO, time_unix_nano)?;
    encode_fixed64_if_nonzero(buffer, HISTOGRAM_DP_COUNT, mmsc.count)?;
    if let Some(sum) = super::exphist::otlp_histogram_sum(mmsc.count, mmsc.sum, mmsc.min) {
        encode_double(buffer, HISTOGRAM_DP_SUM, sum)?;
    }
    encode_double(buffer, HISTOGRAM_DP_MIN, mmsc.min)?;
    encode_double(buffer, HISTOGRAM_DP_MAX, mmsc.max)
}

fn encode_exponential_histogram_data_point(
    buffer: &mut ProtoBuffer,
    point: &PreparedPoint<'_>,
    time_unix_nano: u64,
) -> Result<(), Error> {
    let MetricValue::Distribution(distribution) = point.value else {
        unreachable!("metric value kind was validated before encoding")
    };
    match distribution {
        DistributionValue::Basic(_) => {
            unreachable!("basic MMSC distributions use explicit-boundary histograms")
        }
        DistributionValue::Normal(histogram) => {
            encode_exponential_histogram_view(buffer, &histogram.view(), point, time_unix_nano)
        }
        DistributionValue::Detailed(histogram) => {
            encode_exponential_histogram_view(buffer, &histogram.view(), point, time_unix_nano)
        }
    }
}

fn encode_exponential_histogram_view<const N: usize>(
    buffer: &mut ProtoBuffer,
    view: &HistogramView<'_, N>,
    point: &PreparedPoint<'_>,
    time_unix_nano: u64,
) -> Result<(), Error> {
    let stats = view.stats();
    let positive = view.positive();
    encode_datapoint_attributes(buffer, point, EXP_HISTOGRAM_DP_ATTRIBUTES)?;
    encode_fixed64_if_nonzero(
        buffer,
        EXP_HISTOGRAM_DP_START_TIME_UNIX_NANO,
        point.metric_set.delta_start_time_unix_nano,
    )?;
    encode_fixed64_if_nonzero(buffer, EXP_HISTOGRAM_DP_TIME_UNIX_NANO, time_unix_nano)?;
    encode_fixed64_if_nonzero(buffer, EXP_HISTOGRAM_DP_COUNT, stats.count)?;
    if let Some(sum) = super::exphist::otlp_histogram_sum(stats.count, stats.sum, stats.min) {
        encode_double(buffer, EXP_HISTOGRAM_DP_SUM, sum)?;
    }
    if view.scale() != 0 {
        buffer.encode_field_tag(EXP_HISTOGRAM_DP_SCALE, wire_types::VARINT)?;
        buffer.encode_sint32(view.scale())?;
    }
    let mut positive_total = 0_u64;
    if !positive.is_empty() {
        buffer.encode_len_delimited(EXP_HISTOGRAM_DP_POSITIVE, |buffer| {
            if positive.offset() != 0 {
                buffer.encode_field_tag(EXP_HISTOGRAM_BUCKET_OFFSET, wire_types::VARINT)?;
                buffer.encode_sint32(positive.offset())?;
            }
            buffer.encode_len_delimited(EXP_HISTOGRAM_BUCKET_BUCKET_COUNTS, |buffer| {
                for count in positive.iter() {
                    positive_total = positive_total.saturating_add(count);
                    buffer.encode_varint(count)?;
                }
                Ok::<(), Error>(())
            })
        })?;
    }
    let zero_count = stats.count.saturating_sub(positive_total);
    if zero_count != 0 {
        encode_fixed64(buffer, EXP_HISTOGRAM_DP_ZERO_COUNT, zero_count)?;
    }
    encode_double(buffer, EXP_HISTOGRAM_DP_MIN, stats.min)?;
    encode_double(buffer, EXP_HISTOGRAM_DP_MAX, stats.max)
}

fn encode_datapoint_attributes(
    buffer: &mut ProtoBuffer,
    point: &PreparedPoint<'_>,
    field_number: u64,
) -> Result<(), Error> {
    for (key, value) in &point.metric_set.item_attributes {
        buffer.encode_len_delimited(field_number, |buffer| {
            encode_string(buffer, KEY_VALUE_KEY, key)?;
            buffer.encode_len_delimited(KEY_VALUE_VALUE, |buffer| -> Result<(), Error> {
                buffer.encode_string(ANY_VALUE_STRING_VALUE, value)?;
                Ok(())
            })
        })?;
    }
    Ok(())
}

fn encode_key_value(
    buffer: &mut ProtoBuffer,
    outer_field: u64,
    key: &str,
    value: &AttributeValue,
) -> Result<(), Error> {
    buffer.encode_len_delimited(outer_field, |buffer| {
        encode_string(buffer, KEY_VALUE_KEY, key)?;
        buffer.encode_len_delimited(KEY_VALUE_VALUE, |buffer| {
            encode_attribute_value(buffer, value)
        })
    })
}

fn encode_attribute_value(buffer: &mut ProtoBuffer, value: &AttributeValue) -> Result<(), Error> {
    match value {
        AttributeValue::String(value) => {
            buffer.encode_string(ANY_VALUE_STRING_VALUE, value)?;
        }
        AttributeValue::Int(value) => {
            buffer.encode_field_tag(ANY_VALUE_INT_VALUE, wire_types::VARINT)?;
            buffer.encode_varint(*value as u64)?;
        }
        AttributeValue::UInt(value) => {
            buffer.encode_field_tag(ANY_VALUE_INT_VALUE, wire_types::VARINT)?;
            buffer.encode_varint(saturating_i64(*value) as u64)?;
        }
        AttributeValue::Double(value) => {
            encode_double(buffer, ANY_VALUE_DOUBLE_VALUE, *value)?;
        }
        AttributeValue::Boolean(value) => {
            buffer.encode_field_tag(ANY_VALUE_BOOL_VALUE, wire_types::VARINT)?;
            buffer.encode_varint(u64::from(*value))?;
        }
        AttributeValue::Map(values) => {
            buffer.encode_len_delimited(ANY_VALUE_KVLIST_VALUE, |buffer| {
                for (key, value) in values {
                    encode_key_value(buffer, KEY_VALUE_LIST_VALUES, key, value)?;
                }
                Ok::<(), Error>(())
            })?;
        }
    }
    Ok(())
}

fn encode_fixed64(buffer: &mut ProtoBuffer, field_number: u64, value: u64) -> Result<(), Error> {
    buffer.encode_field_tag(field_number, wire_types::FIXED64)?;
    buffer.extend_from_slice(&value.to_le_bytes())?;
    Ok(())
}

fn encode_fixed64_if_nonzero(
    buffer: &mut ProtoBuffer,
    field_number: u64,
    value: u64,
) -> Result<(), Error> {
    if value != 0 {
        encode_fixed64(buffer, field_number, value)?;
    }
    Ok(())
}

fn encode_stream_name(
    buffer: &mut ProtoBuffer,
    field_number: u64,
    value: StreamName<'_>,
) -> Result<(), Error> {
    match value {
        StreamName::Single(value) => encode_string(buffer, field_number, value),
        StreamName::Qualified { metric_set, field } => {
            let len = metric_set.len() + 1 + field.len();
            buffer.encode_field_tag(field_number, wire_types::LEN)?;
            buffer.encode_varint(len as u64)?;
            buffer.extend_from_slice(metric_set.as_bytes())?;
            buffer.extend_from_slice(b".")?;
            buffer.extend_from_slice(field.as_bytes())?;
            Ok(())
        }
    }
}

fn encode_string(buffer: &mut ProtoBuffer, field_number: u64, value: &str) -> Result<(), Error> {
    if !value.is_empty() {
        buffer.encode_string(field_number, value)?;
    }
    Ok(())
}

fn encode_double(buffer: &mut ProtoBuffer, field_number: u64, value: f64) -> Result<(), Error> {
    buffer.encode_field_tag(field_number, wire_types::FIXED64)?;
    buffer.extend_from_slice(&value.to_le_bytes())?;
    Ok(())
}

/// Validates the descriptor/value pairing before any lossy projection occurs.
fn validate_value_kind(field: &MetricsField, value: &MetricValue) -> Result<(), Error> {
    let expected = match field.instrument {
        Instrument::Mmsc => "mmsc",
        Instrument::ExponentialHistogram => "exponential histogram",
        _ => match field.value_type {
            crate::descriptor::MetricValueType::U64 => "u64",
            crate::descriptor::MetricValueType::F64 => "f64",
        },
    };
    let actual = match value {
        MetricValue::U64(_) => "u64",
        MetricValue::F64(_) => "f64",
        MetricValue::Distribution(DistributionValue::Basic(_)) => "mmsc",
        MetricValue::Distribution(
            DistributionValue::Normal(_) | DistributionValue::Detailed(_),
        ) => "exponential histogram",
    };

    if expected == actual {
        Ok(())
    } else {
        Err(Error::ValueKindMismatch {
            metric: field.name,
            expected,
            actual,
        })
    }
}

const fn encode_temporality(temporality: Temporality) -> u64 {
    match temporality {
        Temporality::Delta => 1,
        Temporality::Cumulative => 2,
    }
}

/// Converts an unsigned internal value without wrapping OTLP's signed integer.
const fn saturating_i64(value: u64) -> i64 {
    if value > i64::MAX as u64 {
        i64::MAX
    } else {
        value as i64
    }
}

#[cfg(test)]
mod tests {

    /// Builds a normal-tier snapshot by recording through its instrument,
    /// which is the only way a distribution is populated.
    fn normal_distribution(observations: &[f64]) -> DistributionValue {
        let mut histogram = crate::instrument::HistogramNormal::default();
        for &value in observations {
            histogram.record(value);
        }
        histogram.get()
    }

    use super::*;
    use crate::attributes::AttributeSetHandler;
    use crate::descriptor::{
        AttributeField, AttributeValueType, AttributesDescriptor, MetricValueType,
        MetricsDescriptor,
    };
    use crate::entity::Uid;
    use crate::entity::{EntityAttributeSet, EntityRegistry};
    use crate::registry::EntitySlot;
    use otel_arrow_dfe_pdata::OtapArrowRecords;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsServiceRequest;
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{
        AnyValue, KeyValue, KeyValueList, any_value,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::ResourceLogs;
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
        AggregationTemporality, Metric, NumberDataPoint, ScopeMetrics, Sum, metric,
        number_data_point,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;
    use otel_arrow_dfe_pdata::views::otap::OtapMetricsView;
    use otel_arrow_dfe_pdata_codec::{CodecService, OtapPayload};
    use otel_arrow_dfe_pdata_views::views::common::{
        AnyValueView, AttributeView, InstrumentationScopeView,
    };
    use otel_arrow_dfe_pdata_views::views::metrics::{
        DataView, MetricView as PdataMetricView, MetricsView, NumberDataPointView,
        ResourceMetricsView, ScopeMetricsView, SumView, Value,
    };
    use otel_arrow_dfe_pdata_views::views::resource::ResourceView;
    use prost::Message;
    use slotmap::SlotMap;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    const DELTA_START: u64 = 10;
    const CUMULATIVE_START: u64 = 5;
    const COLLECTION_TIME: u64 = 20;

    /// Scenario: Direct protobuf encoding reports that its buffer limit was exceeded.
    /// Guarantees: The diagnostic includes the exact maximum accepted OTLP request size.
    #[test]
    fn request_too_large_error_reports_the_buffer_limit() {
        assert_eq!(
            Error::from(EncodeFailure::Dropped).to_string(),
            format!(
                "internal telemetry metrics request exceeded the OTLP size limit of \
                 {MAX_OTLP_SIZE_LIMIT} bytes"
            )
        );
    }

    /// Builds a basic-tier distribution value from raw Mmsc fields.
    fn mmsc_value(min: f64, max: f64, sum: f64, count: u64) -> MetricValue {
        MetricValue::from(crate::instrument::Mmsc {
            min,
            max,
            sum,
            count,
        })
    }

    static ALL_METRICS_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "test.scope",
        metrics: &[
            MetricsField {
                name: "counter.delta",
                unit: "{request}",
                brief: "Delta counter",
                instrument: Instrument::Counter,
                temporality: Some(Temporality::Delta),
                value_type: MetricValueType::U64,
            },
            MetricsField {
                name: "counter.cumulative",
                unit: "By",
                brief: "Cumulative counter",
                instrument: Instrument::Counter,
                temporality: Some(Temporality::Cumulative),
                value_type: MetricValueType::U64,
            },
            MetricsField {
                name: "up_down.delta",
                unit: "1",
                brief: "Delta up/down counter",
                instrument: Instrument::UpDownCounter,
                temporality: Some(Temporality::Delta),
                value_type: MetricValueType::F64,
            },
            MetricsField {
                name: "gauge",
                unit: "Cel",
                brief: "Current gauge",
                instrument: Instrument::Gauge,
                temporality: None,
                value_type: MetricValueType::F64,
            },
            MetricsField {
                name: "histogram.mmsc",
                unit: "ms",
                brief: "Pre-aggregated histogram",
                instrument: Instrument::Mmsc,
                temporality: Some(Temporality::Delta),
                value_type: MetricValueType::F64,
            },
        ],
    };

    static MMSC_ONLY_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "test.empty_mmsc",
        metrics: &[MetricsField {
            name: "histogram.empty",
            unit: "ms",
            brief: "Empty pre-aggregated histogram",
            instrument: Instrument::Mmsc,
            temporality: Some(Temporality::Delta),
            value_type: MetricValueType::F64,
        }],
    };

    static DISTRIBUTION_ONLY_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "test.distribution",
        metrics: &[MetricsField {
            name: "histogram.distribution",
            unit: "ms",
            brief: "Exponential-histogram distribution",
            instrument: Instrument::ExponentialHistogram,
            temporality: Some(Temporality::Delta),
            value_type: MetricValueType::F64,
        }],
    };

    static INVALID_SUM_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "test.invalid",
        metrics: &[MetricsField {
            name: "invalid.sum",
            unit: "1",
            brief: "Sum without temporality",
            instrument: Instrument::Counter,
            temporality: None,
            value_type: MetricValueType::U64,
        }],
    };

    static F64_GAUGE_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "test.f64_gauge",
        metrics: &[MetricsField {
            name: "gauge.f64",
            unit: "1",
            brief: "Floating-point gauge",
            instrument: Instrument::Gauge,
            temporality: None,
            value_type: MetricValueType::F64,
        }],
    };

    static TWO_FIELD_VIEW_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "test.view_collision",
        metrics: &[
            MetricsField {
                name: "gauge.first",
                unit: "1",
                brief: "First gauge",
                instrument: Instrument::Gauge,
                temporality: None,
                value_type: MetricValueType::F64,
            },
            MetricsField {
                name: "gauge.second",
                unit: "1",
                brief: "Second gauge",
                instrument: Instrument::Gauge,
                temporality: None,
                value_type: MetricValueType::F64,
            },
        ],
    };

    static NO_VIEW_COLLISION_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "test.no_view_collision",
        metrics: &[
            MetricsField {
                name: "existing.name",
                unit: "1",
                brief: "First pre-existing stream",
                instrument: Instrument::Gauge,
                temporality: None,
                value_type: MetricValueType::F64,
            },
            MetricsField {
                name: "EXISTING.NAME",
                unit: "1",
                brief: "Second pre-existing stream",
                instrument: Instrument::Gauge,
                temporality: None,
                value_type: MetricValueType::F64,
            },
        ],
    };

    static SHARED_SCOPE_FIRST_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "test.shared_view_collision",
        metrics: &[MetricsField {
            name: "gauge.shared_first",
            unit: "1",
            brief: "First shared-scope gauge",
            instrument: Instrument::Gauge,
            temporality: None,
            value_type: MetricValueType::F64,
        }],
    };

    static SHARED_SCOPE_SECOND_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "test.other_view_collision",
        metrics: &[MetricsField {
            name: "gauge.shared_second",
            unit: "1",
            brief: "Second shared-scope gauge",
            instrument: Instrument::Gauge,
            temporality: None,
            value_type: MetricValueType::F64,
        }],
    };

    static EMPTY_ATTRIBUTES_DESCRIPTOR: AttributesDescriptor = AttributesDescriptor {
        name: "test.empty_attributes",
        fields: &[],
    };

    static FULL_ATTRIBUTES_DESCRIPTOR: AttributesDescriptor = AttributesDescriptor {
        name: "test.full_attributes",
        fields: &[
            AttributeField {
                key: "worker.name",
                brief: "Worker name",
                r#type: AttributeValueType::String,
            },
            AttributeField {
                key: "worker.delta",
                brief: "Signed delta",
                r#type: AttributeValueType::Int,
            },
            AttributeField {
                key: "worker.sequence",
                brief: "Unsigned sequence",
                r#type: AttributeValueType::Int,
            },
            AttributeField {
                key: "worker.load",
                brief: "Worker load",
                r#type: AttributeValueType::Double,
            },
            AttributeField {
                key: "worker.ready",
                brief: "Readiness",
                r#type: AttributeValueType::Boolean,
            },
            AttributeField {
                key: "worker.labels",
                brief: "Labels",
                r#type: AttributeValueType::Map,
            },
        ],
    };

    #[derive(Debug)]
    struct TestAttributeSet {
        descriptor: &'static AttributesDescriptor,
        values: Vec<AttributeValue>,
    }

    impl AttributeSetHandler for TestAttributeSet {
        fn descriptor(&self) -> &'static AttributesDescriptor {
            self.descriptor
        }

        fn attribute_values(&self) -> std::borrow::Cow<'_, [AttributeValue]> {
            std::borrow::Cow::Borrowed(&self.values)
        }
    }

    /// An entity of a test batch.
    #[derive(Clone)]
    struct TestEntity {
        key: EntityKey,
        attributes: Arc<EntityAttributeSet>,
    }

    thread_local! {
        static ENTITY_SLOTS: RefCell<SlotMap<EntitySlot, ()>> = RefCell::default();
    }

    /// Creates a new entity on every call, even for equal attributes. Its type is the
    /// name of the descriptor.
    fn entity(
        descriptor: &'static AttributesDescriptor,
        values: Vec<AttributeValue>,
    ) -> TestEntity {
        let mut entities = EntityRegistry::default();
        let key = entities
            .register(TestAttributeSet { descriptor, values })
            .key();
        TestEntity {
            key: EntityKey::new(
                ENTITY_SLOTS.with_borrow_mut(|slots| slots.insert(())),
                Uid::NIL,
            ),
            attributes: entities.get_shared(key).expect("registered entity"),
        }
    }

    fn empty_entity() -> TestEntity {
        entity(&EMPTY_ATTRIBUTES_DESCRIPTOR, Vec::new())
    }

    fn metric_set(
        descriptor: &'static MetricsDescriptor,
        entity: TestEntity,
        values: Vec<MetricValue>,
    ) -> MetricSetExport {
        MetricSetExport {
            descriptor,
            entity_key: entity.key,
            attributes: entity.attributes,
            item_attributes: Vec::new(),
            values,
            delta_start_time_unix_nano: DELTA_START,
            cumulative_start_time_unix_nano: CUMULATIVE_START,
        }
    }

    fn empty_resource_encoder() -> MetricsOtlpEncoder {
        MetricsOtlpEncoder::new(&ResourceLogs::default().encode_to_vec())
    }

    fn decode_request(encoded: OtlpProtoBytes) -> ExportMetricsServiceRequest {
        let OtlpProtoBytes::ExportMetricsRequest(bytes) = encoded else {
            panic!("encoder returned the wrong OTLP signal")
        };
        ExportMetricsServiceRequest::decode(bytes).expect("valid metrics request")
    }

    fn protobuf_fields(mut bytes: &[u8]) -> Vec<(u64, u64, &[u8])> {
        fn varint(bytes: &[u8]) -> (u64, usize) {
            let mut value = 0_u64;
            for (index, byte) in bytes.iter().copied().enumerate() {
                value |= u64::from(byte & 0x7f) << (index * 7);
                if byte & 0x80 == 0 {
                    return (value, index + 1);
                }
            }
            panic!("truncated varint")
        }

        let mut fields = Vec::new();
        while !bytes.is_empty() {
            let (key, key_len) = varint(bytes);
            bytes = &bytes[key_len..];
            let wire_type = key & 7;
            let payload_len = match wire_type {
                wire_types::VARINT => varint(bytes).1,
                wire_types::FIXED64 => 8,
                wire_types::LEN => {
                    let (len, prefix_len) = varint(bytes);
                    let len = usize::try_from(len).expect("field length fits usize");
                    let payload = &bytes[prefix_len..prefix_len + len];
                    fields.push((key >> 3, wire_type, payload));
                    bytes = &bytes[prefix_len + len..];
                    continue;
                }
                wire_types::FIXED32 => 4,
                other => panic!("unsupported wire type {other}"),
            };
            let payload = &bytes[..payload_len];
            fields.push((key >> 3, wire_type, payload));
            bytes = &bytes[payload_len..];
        }
        fields
    }

    fn message_field(bytes: &[u8], field_number: u64) -> &[u8] {
        protobuf_fields(bytes)
            .into_iter()
            .find_map(|(number, wire_type, payload)| {
                (number == field_number && wire_type == wire_types::LEN).then_some(payload)
            })
            .unwrap_or_else(|| panic!("missing message field {field_number}"))
    }

    fn metric_data_field_numbers(
        encoded: &OtlpProtoBytes,
        metric_name: &str,
        data_field: u64,
    ) -> Vec<u64> {
        let resource_metrics = message_field(encoded.as_bytes(), METRICS_DATA_RESOURCE_METRICS);
        let scope_metrics = message_field(resource_metrics, RESOURCE_METRICS_SCOPE_METRICS);
        let metric = protobuf_fields(scope_metrics)
            .into_iter()
            .filter_map(|(number, wire_type, payload)| {
                (number == SCOPE_METRICS_METRICS && wire_type == wire_types::LEN).then_some(payload)
            })
            .find(|metric| message_field(metric, METRIC_NAME) == metric_name.as_bytes())
            .unwrap_or_else(|| panic!("missing metric named {metric_name}"));
        protobuf_fields(message_field(metric, data_field))
            .into_iter()
            .map(|(number, _, _)| number)
            .collect()
    }

    fn only_scope(request: &ExportMetricsServiceRequest) -> &ScopeMetrics {
        let [resource_metrics] = request.resource_metrics.as_slice() else {
            panic!("expected one resource metrics message")
        };
        let [scope_metrics] = resource_metrics.scope_metrics.as_slice() else {
            panic!("expected one scope metrics message")
        };
        scope_metrics
    }

    fn metric_named<'a>(scope: &'a ScopeMetrics, name: &str) -> &'a Metric {
        scope
            .metrics
            .iter()
            .find(|metric| metric.name == name)
            .unwrap_or_else(|| panic!("missing metric {name}"))
    }

    fn gauge_values(metric: &Metric) -> Vec<f64> {
        let Some(metric::Data::Gauge(gauge)) = metric.data.as_ref() else {
            panic!("expected gauge metric")
        };
        gauge
            .data_points
            .iter()
            .map(|point| match point.value {
                Some(number_data_point::Value::AsDouble(value)) => value,
                _ => panic!("expected a floating-point value"),
            })
            .collect()
    }

    fn number_point(metric: &Metric) -> (&NumberDataPoint, &Sum) {
        let Some(metric::Data::Sum(sum)) = metric.data.as_ref() else {
            panic!("expected sum metric")
        };
        let [point] = sum.data_points.as_slice() else {
            panic!("expected one number data point")
        };
        (point, sum)
    }

    /// Scenario: No configured view matches a metric field.
    /// Guarantees: The descriptor-defined name, description, and unit are
    /// preserved in the emitted OTLP stream.
    #[test]
    fn unmatched_views_preserve_the_descriptor_defined_stream() {
        let views = vec![MetricView {
            selector: MetricViewSelector {
                scope_name: Some("another_type".to_owned()),
                scope_attributes: HashMap::new(),
                instrument_name: Some("test.f64_gauge.gauge.f64".to_owned()),
            },
            stream: MetricViewStream {
                name: Some("renamed.gauge".to_owned()),
                description: Some("A renamed gauge".to_owned()),
            },
        }];
        let encoder =
            MetricsOtlpEncoder::new_with_views(&ResourceLogs::default().encode_to_vec(), views);
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![metric_set(
                &F64_GAUGE_DESCRIPTOR,
                empty_entity(),
                vec![MetricValue::F64(3.5)],
            )],
        };

        let request = decode_request(
            encoder
                .encode(&batch)
                .expect("encode succeeds")
                .expect("non-empty request"),
        );
        let scope = only_scope(&request);
        let [metric] = scope.metrics.as_slice() else {
            panic!("expected one default metric stream")
        };
        assert_eq!(metric.name, "test.f64_gauge.gauge.f64");
        assert_eq!(metric.description, "Floating-point gauge");
        assert_eq!(metric.unit, "1");
    }

    /// Scenario: A metric set declares both a short field (`bytes`) and a field
    /// starting with the metric-set name (`queue.bytes`). One view selects a full
    /// metric name that is also the name of a field, and one selects a short name.
    /// Guarantees: Default streams always qualify unconditionally as
    /// `<metric_set>.<field>` (keeping `bytes` and `queue.bytes` distinct as
    /// `queue.bytes` and `queue.queue.bytes`), view selectors match full metric
    /// names only, and explicit `stream.name` overrides replace the full name.
    #[test]
    fn qualifies_default_stream_names_unconditionally_and_matches_full_names_only() {
        static QUEUE_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
            name: "queue",
            metrics: &[
                MetricsField {
                    name: "bytes",
                    unit: "By",
                    brief: "Short field name",
                    instrument: Instrument::Gauge,
                    temporality: None,
                    value_type: MetricValueType::F64,
                },
                MetricsField {
                    name: "queue.bytes",
                    unit: "By",
                    brief: "Field starting with metric-set name",
                    instrument: Instrument::Gauge,
                    temporality: None,
                    value_type: MetricValueType::F64,
                },
            ],
        };

        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![
                metric_set(
                    &F64_GAUGE_DESCRIPTOR,
                    empty_entity(),
                    vec![MetricValue::F64(3.5)],
                ),
                metric_set(
                    &QUEUE_DESCRIPTOR,
                    empty_entity(),
                    vec![MetricValue::F64(10.0), MetricValue::F64(20.0)],
                ),
            ],
        };

        // Without views, both fields in `queue` remain distinct as `<metric_set>.<field>`.
        let default_request = decode_request(
            empty_resource_encoder()
                .encode(&batch)
                .expect("encode succeeds")
                .expect("non-empty request"),
        );
        let [default_resource] = default_request.resource_metrics.as_slice() else {
            panic!("expected one resource metrics message")
        };
        assert_eq!(default_resource.scope_metrics.len(), 2);
        let queue_metrics = &default_resource.scope_metrics[1].metrics;
        assert_eq!(queue_metrics.len(), 2);
        assert_eq!(queue_metrics[0].name, "queue.bytes");
        assert_eq!(queue_metrics[1].name, "queue.queue.bytes");

        // The selector `queue.bytes` is the full name of the first field and the short
        // name of the second one. The selector `gauge.f64` is only a short name.
        let views = vec![
            MetricView {
                selector: MetricViewSelector {
                    scope_name: None,
                    scope_attributes: HashMap::new(),
                    instrument_name: Some("gauge.f64".to_owned()),
                },
                stream: MetricViewStream {
                    name: Some("never.applied".to_owned()),
                    description: None,
                },
            },
            MetricView {
                selector: MetricViewSelector {
                    scope_name: None,
                    scope_attributes: HashMap::new(),
                    instrument_name: Some("queue.bytes".to_owned()),
                },
                stream: MetricViewStream {
                    name: Some("exact.bytes".to_owned()),
                    description: Some("Selected by full name".to_owned()),
                },
            },
        ];
        let encoder =
            MetricsOtlpEncoder::new_with_views(&ResourceLogs::default().encode_to_vec(), views);
        let request = decode_request(
            encoder
                .encode(&batch)
                .expect("encode succeeds")
                .expect("non-empty request"),
        );
        let [resource_metrics] = request.resource_metrics.as_slice() else {
            panic!("expected one resource metrics message")
        };
        assert_eq!(resource_metrics.scope_metrics.len(), 2);
        assert_eq!(
            resource_metrics.scope_metrics[0].metrics[0].name,
            "test.f64_gauge.gauge.f64"
        );
        assert_eq!(
            resource_metrics.scope_metrics[0].metrics[0].description,
            "Floating-point gauge"
        );
        let viewed_queue = &resource_metrics.scope_metrics[1].metrics;
        assert_eq!(viewed_queue.len(), 2);
        assert_eq!(viewed_queue[0].name, "exact.bytes");
        assert_eq!(viewed_queue[0].description, "Selected by full name");
        assert_eq!(viewed_queue[1].name, "queue.queue.bytes");
        assert_eq!(
            viewed_queue[1].description,
            "Field starting with metric-set name"
        );
    }

    /// Scenario: A view selects a scope by several exact scalar attributes.
    /// Guarantees: The view applies only when every configured key, type, and
    /// value matches the metric-set entity.
    #[test]
    fn scope_attribute_selectors_require_all_exact_scalar_matches() {
        let entity = entity(
            &FULL_ATTRIBUTES_DESCRIPTOR,
            vec![
                AttributeValue::String("worker-a".to_owned()),
                AttributeValue::Int(-2),
                AttributeValue::UInt(7),
                AttributeValue::Double(0.75),
                AttributeValue::Boolean(true),
                AttributeValue::Map(BTreeMap::from([(
                    "region".to_owned(),
                    AttributeValue::String("west".to_owned()),
                )])),
            ],
        );
        let matching_scope_attributes = HashMap::from([
            (
                "worker.name".to_owned(),
                ConfigAttributeValue::String("worker-a".to_owned()),
            ),
            ("worker.delta".to_owned(), ConfigAttributeValue::I64(-2)),
            ("worker.sequence".to_owned(), ConfigAttributeValue::I64(7)),
            ("worker.load".to_owned(), ConfigAttributeValue::F64(0.75)),
            ("worker.ready".to_owned(), ConfigAttributeValue::Bool(true)),
        ]);
        let view_for = |scope_attributes| MetricView {
            selector: MetricViewSelector {
                scope_name: Some("test.full_attributes".to_owned()),
                scope_attributes,
                instrument_name: Some("test.f64_gauge.gauge.f64".to_owned()),
            },
            stream: MetricViewStream {
                name: Some("viewed.gauge".to_owned()),
                description: None,
            },
        };
        let encode_with = |scope_attributes| {
            let encoder = MetricsOtlpEncoder::new_with_views(
                &ResourceLogs::default().encode_to_vec(),
                vec![view_for(scope_attributes)],
            );
            let batch = MetricExportBatch {
                time_unix_nano: COLLECTION_TIME,
                metric_sets: vec![metric_set(
                    &F64_GAUGE_DESCRIPTOR,
                    entity.clone(),
                    vec![MetricValue::F64(3.5)],
                )],
            };
            decode_request(
                encoder
                    .encode(&batch)
                    .expect("encode succeeds")
                    .expect("non-empty request"),
            )
        };

        let matching_request = encode_with(matching_scope_attributes.clone());
        assert_eq!(
            only_scope(&matching_request).metrics[0].name,
            "viewed.gauge"
        );

        let mut missing_attribute = matching_scope_attributes.clone();
        let _ = missing_attribute.insert(
            "worker.missing".to_owned(),
            ConfigAttributeValue::String("absent".to_owned()),
        );
        let mut wrong_value = matching_scope_attributes.clone();
        let _ = wrong_value.insert(
            "worker.name".to_owned(),
            ConfigAttributeValue::String("worker-b".to_owned()),
        );
        let mut wrong_type = matching_scope_attributes.clone();
        let _ = wrong_type.insert("worker.sequence".to_owned(), ConfigAttributeValue::F64(7.0));
        let mut negative_unsigned = matching_scope_attributes;
        let _ =
            negative_unsigned.insert("worker.sequence".to_owned(), ConfigAttributeValue::I64(-1));

        for scope_attributes in [
            missing_attribute,
            wrong_value,
            wrong_type,
            negative_unsigned,
        ] {
            let request = encode_with(scope_attributes);
            assert_eq!(
                only_scope(&request).metrics[0].name,
                "test.f64_gauge.gauge.f64"
            );
        }
    }

    /// Scenario: Several matching views produce case variants of one stream.
    /// Guarantees: One stream is emitted and retains the longest description.
    #[test]
    fn matching_views_deduplicate_names_case_insensitively_and_keep_longest_description() {
        let renamed_stream = MetricViewStream {
            name: Some("viewed.gauge".to_owned()),
            description: None,
        };
        let views = vec![
            // A partial selector matches every instrument in this scope.
            MetricView {
                selector: MetricViewSelector {
                    scope_name: Some("test.empty_attributes".to_owned()),
                    scope_attributes: HashMap::new(),
                    instrument_name: None,
                },
                stream: renamed_stream.clone(),
            },
            // A different partial selector produces the same final stream.
            MetricView {
                selector: MetricViewSelector {
                    scope_name: None,
                    scope_attributes: HashMap::new(),
                    instrument_name: Some("test.f64_gauge.gauge.f64".to_owned()),
                },
                stream: MetricViewStream {
                    name: Some("VIEWED.GAUGE".to_owned()),
                    description: None,
                },
            },
            // Omitting both selectors matches every metric, but this duplicate
            // result must still be emitted only once.
            MetricView {
                selector: MetricViewSelector::default(),
                stream: renamed_stream,
            },
            // Description is not part of OTLP stream identity. The longest
            // description is retained when otherwise identical streams differ.
            MetricView {
                selector: MetricViewSelector {
                    scope_name: Some("test.empty_attributes".to_owned()),
                    scope_attributes: HashMap::new(),
                    instrument_name: Some("test.f64_gauge.gauge.f64".to_owned()),
                },
                stream: MetricViewStream {
                    name: Some("Viewed.Gauge".to_owned()),
                    description: Some("Viewed gauge description".to_owned()),
                },
            },
            // A shorter description after the longest one must not replace it.
            MetricView {
                selector: MetricViewSelector {
                    scope_name: Some("test.empty_attributes".to_owned()),
                    scope_attributes: HashMap::new(),
                    instrument_name: Some("test.f64_gauge.gauge.f64".to_owned()),
                },
                stream: MetricViewStream {
                    name: Some("VIEWED.GAUGE".to_owned()),
                    description: Some("Short".to_owned()),
                },
            },
        ];
        let encoder =
            MetricsOtlpEncoder::new_with_views(&ResourceLogs::default().encode_to_vec(), views);
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![metric_set(
                &F64_GAUGE_DESCRIPTOR,
                empty_entity(),
                vec![MetricValue::F64(3.5)],
            )],
        };

        let request = decode_request(
            encoder
                .encode(&batch)
                .expect("encode succeeds")
                .expect("non-empty request"),
        );
        let scope = only_scope(&request);
        assert_eq!(
            scope.scope.as_ref().expect("scope").name,
            "test.empty_attributes"
        );
        assert_eq!(scope.metrics.len(), 1);

        let renamed = metric_named(scope, "viewed.gauge");
        assert_eq!(renamed.description, "Viewed gauge description");
        assert_eq!(renamed.unit, "1");
        assert!(renamed.metadata.is_empty());

        let Some(metric::Data::Gauge(gauge)) = renamed.data.as_ref() else {
            panic!("expected gauge data")
        };
        let [point] = gauge.data_points.as_slice() else {
            panic!("expected one gauge point")
        };
        assert_eq!(point.time_unix_nano, COLLECTION_TIME);
        assert_eq!(point.value, Some(number_data_point::Value::AsDouble(3.5)));
    }

    /// Scenario: Views map two fields in one metric set to the same name.
    /// Guarantees: Encoding rejects the ambiguous case-insensitive collision.
    #[test]
    fn rejects_view_name_collisions_between_fields_in_one_metric_set() {
        let views = vec![
            MetricView {
                selector: MetricViewSelector {
                    scope_name: Some("test.empty_attributes".to_owned()),
                    scope_attributes: HashMap::new(),
                    instrument_name: Some("test.view_collision.gauge.first".to_owned()),
                },
                stream: MetricViewStream {
                    name: Some("Process.Value".to_owned()),
                    description: None,
                },
            },
            MetricView {
                selector: MetricViewSelector {
                    scope_name: Some("test.empty_attributes".to_owned()),
                    scope_attributes: HashMap::new(),
                    instrument_name: Some("test.view_collision.gauge.second".to_owned()),
                },
                stream: MetricViewStream {
                    name: Some("process.value".to_owned()),
                    description: None,
                },
            },
        ];
        let encoder =
            MetricsOtlpEncoder::new_with_views(&ResourceLogs::default().encode_to_vec(), views);
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![metric_set(
                &TWO_FIELD_VIEW_DESCRIPTOR,
                empty_entity(),
                vec![MetricValue::F64(1.0), MetricValue::F64(2.0)],
            )],
        };

        let error = encoder
            .encode(&batch)
            .expect_err("different source fields cannot share a viewed output name");
        assert!(matches!(
            error,
            Error::MetricNameCollision {
                scope_name,
                first_metric,
                first_name,
                second_metric,
                second_name,
            } if scope_name == "test.empty_attributes"
                && first_metric == "test.view_collision.gauge.first"
                && second_metric == "test.view_collision.gauge.second"
                && first_name == "Process.Value"
                && second_name == "process.value"
        ));
    }

    /// Scenario: Views give metrics of two different metric sets the same name. Both
    /// sets belong to one entity, or each to its own entity with equal attributes.
    /// Guarantees: Encoding is rejected for one entity and accepted for two.
    #[test]
    fn rejects_view_name_collisions_across_metric_sets_of_one_entity() {
        let views = vec![
            MetricView {
                selector: MetricViewSelector {
                    scope_name: None,
                    scope_attributes: HashMap::new(),
                    instrument_name: Some(
                        "test.shared_view_collision.gauge.shared_first".to_owned(),
                    ),
                },
                stream: MetricViewStream {
                    name: Some("shared.output".to_owned()),
                    description: None,
                },
            },
            MetricView {
                selector: MetricViewSelector {
                    scope_name: None,
                    scope_attributes: HashMap::new(),
                    instrument_name: Some(
                        "test.other_view_collision.gauge.shared_second".to_owned(),
                    ),
                },
                stream: MetricViewStream {
                    name: Some("SHARED.OUTPUT".to_owned()),
                    description: None,
                },
            },
        ];
        let encoder =
            MetricsOtlpEncoder::new_with_views(&ResourceLogs::default().encode_to_vec(), views);
        let batch = |first: TestEntity, second: TestEntity| MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![
                metric_set(
                    &SHARED_SCOPE_FIRST_DESCRIPTOR,
                    first,
                    vec![MetricValue::F64(1.0)],
                ),
                metric_set(
                    &SHARED_SCOPE_SECOND_DESCRIPTOR,
                    second,
                    vec![MetricValue::F64(2.0)],
                ),
            ],
        };

        let entity = empty_entity();
        let error = encoder
            .encode(&batch(entity.clone(), entity))
            .expect_err("metric names must be unique within one entity");
        assert!(matches!(
            error,
            Error::MetricNameCollision {
                scope_name,
                first_metric,
                second_metric,
                ..
            } if scope_name == "test.empty_attributes"
                && first_metric == "test.shared_view_collision.gauge.shared_first"
                && second_metric == "test.other_view_collision.gauge.shared_second"
        ));

        let request = decode_request(
            encoder
                .encode(&batch(empty_entity(), empty_entity()))
                .expect("two entities can use the same name")
                .expect("non-empty request"),
        );
        assert_eq!(request.resource_metrics[0].scope_metrics.len(), 2);
    }

    /// Scenario: Descriptor-defined fields already differ only by name case.
    /// Guarantees: The no-view path preserves both pre-existing streams.
    #[test]
    fn preserves_preexisting_no_view_name_collision_behavior() {
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![metric_set(
                &NO_VIEW_COLLISION_DESCRIPTOR,
                empty_entity(),
                vec![MetricValue::F64(1.0), MetricValue::F64(2.0)],
            )],
        };
        let request = decode_request(
            empty_resource_encoder()
                .encode(&batch)
                .expect("the no-view fast path must preserve existing streams")
                .expect("non-empty request"),
        );
        assert_eq!(only_scope(&request).metrics.len(), 2);
    }

    /// Scenario: One entity has two metric sets, one of them registered twice.
    /// Guarantees: There is one scope, named after the entity type. The duplicate set
    /// is exported as separate data points of the same metrics, without merging values.
    #[test]
    fn exports_one_scope_per_entity_without_merging_duplicate_metric_sets() {
        let entity = empty_entity();
        let gauge = |value| {
            metric_set(
                &F64_GAUGE_DESCRIPTOR,
                entity.clone(),
                vec![MetricValue::F64(value)],
            )
        };
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![
                gauge(1.0),
                metric_set(
                    &TWO_FIELD_VIEW_DESCRIPTOR,
                    entity.clone(),
                    vec![MetricValue::F64(2.0), MetricValue::F64(3.0)],
                ),
                gauge(4.0),
            ],
        };

        let request = decode_request(
            empty_resource_encoder()
                .encode(&batch)
                .expect("encode succeeds")
                .expect("non-empty request"),
        );
        let scope = only_scope(&request);
        assert_eq!(
            scope.scope.as_ref().expect("scope").name,
            "test.empty_attributes"
        );
        assert_eq!(scope.metrics.len(), 3);
        assert_eq!(
            gauge_values(metric_named(scope, "test.f64_gauge.gauge.f64")),
            [1.0, 4.0]
        );
        assert_eq!(
            gauge_values(metric_named(scope, "test.view_collision.gauge.second")),
            [3.0]
        );
    }

    /// Scenario: Two entities of one type have equal attributes and the same metric set.
    /// Guarantees: Each entity has its own scope with its own values.
    #[test]
    fn exports_two_scopes_for_two_equal_entities() {
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: [1.0, 2.0]
                .map(|value| {
                    metric_set(
                        &F64_GAUGE_DESCRIPTOR,
                        empty_entity(),
                        vec![MetricValue::F64(value)],
                    )
                })
                .into(),
        };

        let request = decode_request(
            empty_resource_encoder()
                .encode(&batch)
                .expect("encode succeeds")
                .expect("non-empty request"),
        );
        let values: Vec<_> = request.resource_metrics[0]
            .scope_metrics
            .iter()
            .map(|scope| gauge_values(metric_named(scope, "test.f64_gauge.gauge.f64")))
            .collect();
        assert_eq!(values, [[1.0], [2.0]]);
    }

    /// Scenario: Two Rust types declare the same metric set for one entity. The second
    /// type has its fields in another order and one field of its own.
    /// Guarantees: Fields that declare the same metric become data points of one metric,
    /// with and without a view.
    #[test]
    fn shares_metrics_between_types_that_declare_one_metric_set() {
        static OTHER_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
            name: "test.view_collision",
            metrics: &[
                MetricsField {
                    name: "gauge.third",
                    unit: "1",
                    brief: "Third gauge",
                    instrument: Instrument::Gauge,
                    temporality: None,
                    value_type: MetricValueType::F64,
                },
                TWO_FIELD_VIEW_DESCRIPTOR.metrics[1],
            ],
        };
        let views = vec![MetricView {
            selector: MetricViewSelector {
                scope_name: None,
                scope_attributes: HashMap::new(),
                instrument_name: Some("test.view_collision.gauge.second".to_owned()),
            },
            stream: MetricViewStream {
                name: Some("renamed".to_owned()),
                description: None,
            },
        }];
        for (views, second) in [
            (Vec::new(), "test.view_collision.gauge.second"),
            (views, "renamed"),
        ] {
            let entity = empty_entity();
            let batch = MetricExportBatch {
                time_unix_nano: COLLECTION_TIME,
                metric_sets: [&TWO_FIELD_VIEW_DESCRIPTOR, &OTHER_DESCRIPTOR]
                    .map(|descriptor| {
                        metric_set(
                            descriptor,
                            entity.clone(),
                            vec![MetricValue::F64(1.0), MetricValue::F64(2.0)],
                        )
                    })
                    .into(),
            };
            let request = decode_request(
                MetricsOtlpEncoder::new_with_views(&ResourceLogs::default().encode_to_vec(), views)
                    .encode(&batch)
                    .expect("encode succeeds")
                    .expect("non-empty request"),
            );
            let scope = only_scope(&request);
            assert_eq!(scope.metrics.len(), 3);
            assert_eq!(gauge_values(metric_named(scope, second)), [2.0, 2.0]);
        }
    }

    /// Scenario: A delta exponential-histogram distribution field is recorded, then
    /// encoded to OTLP.
    /// Guarantees: The distribution exports as a single delta ExponentialHistogram data
    /// point whose count/sum/min/max reflect every recorded observation and whose
    /// delta start time is preserved.
    #[test]
    fn encodes_distribution_as_delta_exponential_histogram_point() {
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![metric_set(
                &DISTRIBUTION_ONLY_DESCRIPTOR,
                empty_entity(),
                vec![MetricValue::from(normal_distribution(&[
                    1.0, 2.0, 4.0, 8.0,
                ]))],
            )],
        };

        let request = decode_request(
            empty_resource_encoder()
                .encode(&batch)
                .expect("distribution batch should encode")
                .expect("distribution batch should produce a request"),
        );
        let scope = only_scope(&request);
        let metric = metric_named(scope, "test.distribution.histogram.distribution");
        let Some(metric::Data::ExponentialHistogram(histogram)) = metric.data.as_ref() else {
            panic!("expected exponential histogram metric")
        };
        assert_eq!(
            histogram.aggregation_temporality,
            AggregationTemporality::Delta as i32
        );
        let [point] = histogram.data_points.as_slice() else {
            panic!("expected one exponential histogram data point")
        };
        assert_eq!(point.count, 4);
        assert_eq!(point.sum, Some(15.0));
        assert_eq!(point.min, Some(1.0));
        assert_eq!(point.max, Some(8.0));
        assert_eq!(point.start_time_unix_nano, DELTA_START);
    }

    /// Scenario: A direct-encoded exponential histogram uses zero timestamps,
    /// packed buckets, a negative integer attribute, and a nested map.
    /// Guarantees: Scalar defaults are absent, recursive values decode, bucket
    /// counts use one packed field, and zero plus positive counts equal count.
    #[test]
    fn direct_wire_encoding_omits_defaults_and_packs_buckets() {
        let nested = BTreeMap::from([(
            "inner".to_owned(),
            AttributeValue::Map(BTreeMap::from([(
                "delta".to_owned(),
                AttributeValue::Int(-9),
            )])),
        )]);
        let entity = entity(
            &FULL_ATTRIBUTES_DESCRIPTOR,
            vec![
                AttributeValue::String("worker-a".to_owned()),
                AttributeValue::Int(-2),
                AttributeValue::UInt(7),
                AttributeValue::Double(0.75),
                AttributeValue::Boolean(false),
                AttributeValue::Map(nested),
            ],
        );
        let mut metric_set = metric_set(
            &DISTRIBUTION_ONLY_DESCRIPTOR,
            entity,
            vec![MetricValue::from(normal_distribution(&[0.0, 1.0, 4.0]))],
        );
        metric_set.delta_start_time_unix_nano = 0;
        let batch = MetricExportBatch {
            time_unix_nano: 0,
            metric_sets: vec![metric_set],
        };

        let encoded = empty_resource_encoder()
            .encode(&batch)
            .expect("direct encoding succeeds")
            .expect("distribution produces a request");
        let direct_bytes = encoded.as_bytes().to_vec();
        let request = decode_request(encoded);

        let scope = only_scope(&request);
        let delta = scope
            .scope
            .as_ref()
            .expect("scope")
            .attributes
            .iter()
            .find(|attribute| attribute.key == "worker.delta")
            .and_then(|attribute| attribute.value.as_ref())
            .and_then(|value| value.value.as_ref());
        assert_eq!(delta, Some(&any_value::Value::IntValue(-2)));
        let nested_delta = scope
            .scope
            .as_ref()
            .expect("scope")
            .attributes
            .iter()
            .find(|attribute| attribute.key == "worker.labels")
            .and_then(|attribute| attribute.value.as_ref())
            .and_then(|value| value.value.as_ref())
            .and_then(|value| match value {
                any_value::Value::KvlistValue(values) => values.values.first(),
                _ => None,
            })
            .and_then(|attribute| attribute.value.as_ref())
            .and_then(|value| value.value.as_ref())
            .and_then(|value| match value {
                any_value::Value::KvlistValue(values) => values.values.first(),
                _ => None,
            })
            .and_then(|attribute| attribute.value.as_ref())
            .and_then(|value| value.value.as_ref());
        assert_eq!(nested_delta, Some(&any_value::Value::IntValue(-9)));

        let Some(metric::Data::ExponentialHistogram(histogram)) =
            metric_named(scope, "test.distribution.histogram.distribution")
                .data
                .as_ref()
        else {
            panic!("expected exponential histogram")
        };
        let positive = histogram.data_points[0]
            .positive
            .as_ref()
            .expect("positive buckets");
        assert!(!positive.bucket_counts.is_empty());
        assert_eq!(histogram.data_points[0].zero_count, 1);
        assert_eq!(
            histogram.data_points[0].count,
            histogram.data_points[0].zero_count + positive.bucket_counts.iter().sum::<u64>()
        );

        let resource_metrics = message_field(&direct_bytes, METRICS_DATA_RESOURCE_METRICS);
        let scope_metrics = message_field(resource_metrics, RESOURCE_METRICS_SCOPE_METRICS);
        let metric = message_field(scope_metrics, SCOPE_METRICS_METRICS);
        let exponential_histogram = message_field(metric, METRIC_EXPONENTIAL_HISTOGRAM);
        let point = message_field(exponential_histogram, EXPONENTIAL_HISTOGRAM_DATA_POINTS);
        let point_fields = protobuf_fields(point);
        assert!(
            point_fields
                .iter()
                .all(|(number, _, _)| !matches!(*number, 2 | 3))
        );
        let positive = message_field(point, EXP_HISTOGRAM_DP_POSITIVE);
        let bucket_fields = protobuf_fields(positive)
            .into_iter()
            .filter(|(number, _, _)| *number == EXP_HISTOGRAM_BUCKET_BUCKET_COUNTS)
            .collect::<Vec<_>>();
        assert_eq!(bucket_fields.len(), 1);
        assert_eq!(bucket_fields[0].1, wire_types::LEN);
    }

    /// Scenario: Two bucket-local gauge values share a scope and stream but
    /// have distinct item attributes.
    /// Guarantees: Direct encoding emits one metric with two attributed data
    /// points instead of merging values or duplicating the metric stream.
    #[test]
    fn merges_distinct_item_attribute_buckets_into_multiple_stream_points() {
        let entity = empty_entity();
        let mut first = metric_set(
            &F64_GAUGE_DESCRIPTOR,
            entity.clone(),
            vec![MetricValue::F64(1.5)],
        );
        first.item_attributes = vec![("bucket".to_owned(), "first".to_owned())];
        let mut second = metric_set(&F64_GAUGE_DESCRIPTOR, entity, vec![MetricValue::F64(2.5)]);
        second.item_attributes = vec![("bucket".to_owned(), "second".to_owned())];
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![first, second],
        };

        let request = decode_request(
            empty_resource_encoder()
                .encode(&batch)
                .expect("bucketed gauges encode")
                .expect("bucketed gauges produce a request"),
        );
        let scope = only_scope(&request);
        let [metric] = scope.metrics.as_slice() else {
            panic!("expected one merged metric stream")
        };
        let Some(metric::Data::Gauge(gauge)) = metric.data.as_ref() else {
            panic!("expected gauge data")
        };
        assert_eq!(gauge.data_points.len(), 2);
        assert_eq!(gauge.data_points[0].attributes[0].key, "bucket");
        assert_eq!(gauge.data_points[1].attributes[0].key, "bucket");
    }

    /// Scenario: Every supported instrument kind is encoded in one batch.
    /// Guarantees: Values, timing, temporality, monotonicity, saturation, and
    /// bucketless MMSC statistics retain their OTLP semantics.
    #[test]
    fn encodes_all_instrument_kinds_with_otlp_semantics() {
        let encoder = empty_resource_encoder();
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![metric_set(
                &ALL_METRICS_DESCRIPTOR,
                empty_entity(),
                vec![
                    MetricValue::U64(7),
                    MetricValue::U64(u64::MAX),
                    MetricValue::F64(-2.5),
                    MetricValue::F64(18.25),
                    mmsc_value(2.0, 9.0, 20.0, 4),
                ],
            )],
        };

        let request = decode_request(
            encoder
                .encode(&batch)
                .expect("encode succeeds")
                .expect("non-empty request"),
        );
        let scope = only_scope(&request);
        assert_eq!(
            scope.scope.as_ref().expect("scope").name,
            "test.empty_attributes"
        );
        assert_eq!(scope.metrics.len(), 5);

        let delta_counter = metric_named(scope, "test.scope.counter.delta");
        assert_eq!(delta_counter.description, "Delta counter");
        assert_eq!(delta_counter.unit, "{request}");
        let (point, sum) = number_point(delta_counter);
        assert_eq!(
            sum.aggregation_temporality,
            AggregationTemporality::Delta as i32
        );
        assert!(sum.is_monotonic);
        assert_eq!(point.start_time_unix_nano, DELTA_START);
        assert_eq!(point.time_unix_nano, COLLECTION_TIME);
        assert_eq!(point.value, Some(number_data_point::Value::AsInt(7)));

        let cumulative_counter = metric_named(scope, "test.scope.counter.cumulative");
        let (point, sum) = number_point(cumulative_counter);
        assert_eq!(
            sum.aggregation_temporality,
            AggregationTemporality::Cumulative as i32
        );
        assert!(sum.is_monotonic);
        assert_eq!(point.start_time_unix_nano, CUMULATIVE_START);
        assert_eq!(point.time_unix_nano, COLLECTION_TIME);
        assert_eq!(point.value, Some(number_data_point::Value::AsInt(i64::MAX)));

        let up_down = metric_named(scope, "test.scope.up_down.delta");
        let (point, sum) = number_point(up_down);
        assert_eq!(
            sum.aggregation_temporality,
            AggregationTemporality::Delta as i32
        );
        assert!(!sum.is_monotonic);
        assert_eq!(point.start_time_unix_nano, DELTA_START);
        assert_eq!(point.time_unix_nano, COLLECTION_TIME);
        assert_eq!(point.value, Some(number_data_point::Value::AsDouble(-2.5)));

        let gauge = metric_named(scope, "test.scope.gauge");
        let Some(metric::Data::Gauge(gauge)) = gauge.data.as_ref() else {
            panic!("expected gauge metric")
        };
        let [point] = gauge.data_points.as_slice() else {
            panic!("expected one gauge point")
        };
        assert_eq!(point.start_time_unix_nano, 0);
        assert_eq!(point.time_unix_nano, COLLECTION_TIME);
        assert_eq!(point.value, Some(number_data_point::Value::AsDouble(18.25)));

        let mmsc = metric_named(scope, "test.scope.histogram.mmsc");
        let Some(metric::Data::Histogram(histogram)) = mmsc.data.as_ref() else {
            panic!("expected MMSC explicit-boundary histogram metric")
        };
        assert_eq!(
            histogram.aggregation_temporality,
            AggregationTemporality::Delta as i32
        );
        let [point] = histogram.data_points.as_slice() else {
            panic!("expected one MMSC histogram point")
        };
        assert_eq!(point.start_time_unix_nano, DELTA_START);
        assert_eq!(point.time_unix_nano, COLLECTION_TIME);
        assert_eq!(point.count, 4);
        assert_eq!(point.sum, Some(20.0));
        assert_eq!(point.min, Some(2.0));
        assert_eq!(point.max, Some(9.0));
        assert!(point.explicit_bounds.is_empty());
        assert!(point.bucket_counts.is_empty());
    }

    /// Scenario: Direct encoding emits aggregation metadata and two ordered data points for sum
    /// and explicit-boundary histogram messages.
    /// Guarantees: Metadata physically precedes repeated data points, false monotonicity remains
    /// omitted, and repeated data-point order is preserved.
    #[test]
    fn encodes_sum_and_histogram_metadata_before_ordered_data_points() {
        let entity = empty_entity();
        let mut first = metric_set(
            &ALL_METRICS_DESCRIPTOR,
            entity.clone(),
            vec![
                MetricValue::U64(1),
                MetricValue::U64(2),
                MetricValue::F64(-1.0),
                MetricValue::F64(3.0),
                mmsc_value(1.0, 2.0, 3.0, 2),
            ],
        );
        first.item_attributes = vec![("bucket".to_owned(), "first".to_owned())];
        let mut second = metric_set(
            &ALL_METRICS_DESCRIPTOR,
            entity.clone(),
            vec![
                MetricValue::U64(4),
                MetricValue::U64(5),
                MetricValue::F64(-2.0),
                MetricValue::F64(6.0),
                mmsc_value(3.0, 4.0, 7.0, 2),
            ],
        );
        second.item_attributes = vec![("bucket".to_owned(), "second".to_owned())];
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![first, second],
        };

        let encoded = empty_resource_encoder()
            .encode(&batch)
            .expect("mixed metrics batch should encode")
            .expect("mixed metrics batch should produce a request");

        assert_eq!(
            metric_data_field_numbers(&encoded, "test.scope.counter.delta", METRIC_SUM),
            vec![
                SUM_AGGREGATION_TEMPORALITY,
                SUM_IS_MONOTONIC,
                SUM_DATA_POINTS,
                SUM_DATA_POINTS,
            ]
        );
        assert_eq!(
            metric_data_field_numbers(&encoded, "test.scope.up_down.delta", METRIC_SUM),
            vec![
                SUM_AGGREGATION_TEMPORALITY,
                SUM_DATA_POINTS,
                SUM_DATA_POINTS,
            ]
        );
        assert_eq!(
            metric_data_field_numbers(&encoded, "test.scope.histogram.mmsc", METRIC_HISTOGRAM),
            vec![
                HISTOGRAM_AGGREGATION_TEMPORALITY,
                HISTOGRAM_DATA_POINTS,
                HISTOGRAM_DATA_POINTS,
            ]
        );

        let request = decode_request(encoded);
        let Some(metric::Data::Sum(sum)) =
            metric_named(only_scope(&request), "test.scope.counter.delta")
                .data
                .as_ref()
        else {
            panic!("expected sum metric")
        };
        assert_eq!(sum.data_points.len(), 2);
        assert_eq!(
            sum.data_points[0].attributes[0].value,
            Some(AnyValue::new_string("first"))
        );
        assert_eq!(
            sum.data_points[1].attributes[0].value,
            Some(AnyValue::new_string("second"))
        );
    }

    /// Scenario: Direct encoding emits aggregation metadata and two data points for an
    /// exponential-histogram message.
    /// Guarantees: Exponential-histogram temporality physically precedes every repeated data
    /// point.
    #[test]
    fn encodes_exponential_histogram_metadata_before_data_points() {
        let entity = empty_entity();
        let mut first = metric_set(
            &DISTRIBUTION_ONLY_DESCRIPTOR,
            entity.clone(),
            vec![MetricValue::from(normal_distribution(&[1.0, 2.0]))],
        );
        first.item_attributes = vec![("bucket".to_owned(), "first".to_owned())];
        let mut second = metric_set(
            &DISTRIBUTION_ONLY_DESCRIPTOR,
            entity,
            vec![MetricValue::from(normal_distribution(&[4.0, 8.0]))],
        );
        second.item_attributes = vec![("bucket".to_owned(), "second".to_owned())];
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![first, second],
        };
        let encoded = empty_resource_encoder()
            .encode(&batch)
            .expect("exponential histogram batch should encode")
            .expect("exponential histogram batch should produce a request");

        assert_eq!(
            metric_data_field_numbers(
                &encoded,
                "test.distribution.histogram.distribution",
                METRIC_EXPONENTIAL_HISTOGRAM,
            ),
            vec![
                EXPONENTIAL_HISTOGRAM_AGGREGATION_TEMPORALITY,
                EXPONENTIAL_HISTOGRAM_DATA_POINTS,
                EXPONENTIAL_HISTOGRAM_DATA_POINTS,
            ]
        );
    }

    /// Scenario: A batch contains populated and empty MMSC fields and sets.
    /// Guarantees: Empty distributions are omitted without suppressing other
    /// metrics or populated scopes.
    #[test]
    fn emits_multiple_scopes_while_omitting_empty_mmsc_fields_and_sets() {
        let empty_mmsc = mmsc_value(0.0, 0.0, 0.0, 0);
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![
                metric_set(
                    &ALL_METRICS_DESCRIPTOR,
                    empty_entity(),
                    vec![
                        MetricValue::U64(1),
                        MetricValue::U64(2),
                        MetricValue::F64(-1.0),
                        MetricValue::F64(3.0),
                        empty_mmsc.clone(),
                    ],
                ),
                metric_set(
                    &MMSC_ONLY_DESCRIPTOR,
                    empty_entity(),
                    vec![empty_mmsc.clone()],
                ),
                metric_set(
                    &MMSC_ONLY_DESCRIPTOR,
                    empty_entity(),
                    vec![mmsc_value(2.0, 8.0, 10.0, 2)],
                ),
            ],
        };

        let request = decode_request(
            empty_resource_encoder()
                .encode(&batch)
                .expect("encode succeeds")
                .expect("non-empty request"),
        );
        let [resource_metrics] = request.resource_metrics.as_slice() else {
            panic!("expected one resource metrics message")
        };
        assert_eq!(resource_metrics.scope_metrics.len(), 2);

        let first = &resource_metrics.scope_metrics[0];
        assert_eq!(
            first.scope.as_ref().expect("scope").name,
            "test.empty_attributes"
        );
        assert_eq!(first.metrics.len(), 4);
        assert!(
            first
                .metrics
                .iter()
                .all(|metric| metric.name != "test.scope.histogram.mmsc")
        );

        let second = &resource_metrics.scope_metrics[1];
        assert_eq!(
            second.scope.as_ref().expect("scope").name,
            "test.empty_attributes"
        );
        assert_eq!(second.metrics.len(), 1);
        assert_eq!(second.metrics[0].name, "test.empty_mmsc.histogram.empty");
    }

    /// Scenario: Dirty scalar instruments contain numeric zero values.
    /// Guarantees: Their oneof values remain present rather than being omitted
    /// as protobuf defaults.
    #[test]
    fn emits_meaningful_zero_scalar_values() {
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![metric_set(
                &ALL_METRICS_DESCRIPTOR,
                empty_entity(),
                vec![
                    MetricValue::U64(0),
                    MetricValue::U64(0),
                    MetricValue::F64(0.0),
                    MetricValue::F64(0.0),
                    mmsc_value(0.0, 0.0, 0.0, 0),
                ],
            )],
        };

        let request = decode_request(
            empty_resource_encoder()
                .encode(&batch)
                .expect("encode succeeds")
                .expect("zero scalar values must still produce a request"),
        );
        let scope = only_scope(&request);
        assert_eq!(scope.metrics.len(), 4);

        for name in [
            "test.scope.counter.delta",
            "test.scope.counter.cumulative",
            "test.scope.up_down.delta",
        ] {
            let (point, _) = number_point(metric_named(scope, name));
            assert!(matches!(
                point.value,
                Some(number_data_point::Value::AsInt(0))
                    | Some(number_data_point::Value::AsDouble(0.0))
            ));
        }

        let gauge = metric_named(scope, "test.scope.gauge");
        let Some(metric::Data::Gauge(gauge)) = gauge.data.as_ref() else {
            panic!("expected gauge metric")
        };
        assert_eq!(
            gauge.data_points[0].value,
            Some(number_data_point::Value::AsDouble(0.0))
        );
    }

    /// Scenario: An MMSC summary contains a negative minimum.
    /// Guarantees: Its explicit-boundary histogram point retains count/min/max
    /// but omits the undefined OTLP histogram sum and invents no buckets.
    #[test]
    fn omits_mmsc_sum_when_the_population_contains_negative_values() {
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![metric_set(
                &MMSC_ONLY_DESCRIPTOR,
                empty_entity(),
                vec![mmsc_value(-2.0, 8.0, 6.0, 2)],
            )],
        };
        let request = decode_request(
            empty_resource_encoder()
                .encode(&batch)
                .expect("negative MMSC values are valid")
                .expect("MMSC produces a request"),
        );
        let metric = metric_named(only_scope(&request), "test.empty_mmsc.histogram.empty");
        let Some(metric::Data::Histogram(histogram)) = metric.data.as_ref() else {
            panic!("expected explicit-boundary histogram metric")
        };
        let [point] = histogram.data_points.as_slice() else {
            panic!("expected one histogram data point")
        };
        assert_eq!(point.sum, None);
        assert_eq!(point.min, Some(-2.0));
        assert_eq!(point.max, Some(8.0));
        assert_eq!(point.count, 2);
        assert!(point.explicit_bounds.is_empty());
        assert!(point.bucket_counts.is_empty());
    }

    /// Scenario: An empty batch or an all-empty MMSC batch is encoded.
    /// Guarantees: Neither case emits an empty OTLP request.
    #[test]
    fn omits_empty_mmsc_and_empty_batches() {
        let encoder = empty_resource_encoder();
        let empty_mmsc = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![metric_set(
                &MMSC_ONLY_DESCRIPTOR,
                empty_entity(),
                vec![mmsc_value(0.0, 0.0, 0.0, 0)],
            )],
        };
        assert!(
            encoder
                .encode(&empty_mmsc)
                .expect("encode succeeds")
                .is_none()
        );

        let empty_batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: Vec::new(),
        };
        assert!(
            encoder
                .encode(&empty_batch)
                .expect("encode succeeds")
                .is_none()
        );
    }

    /// Scenario: Resource and entity attributes include every internal value
    /// type, saturation, and a map.
    /// Guarantees: The trusted resource fragment and native scope attribute
    /// values survive direct wire encoding.
    #[test]
    fn attaches_native_attributes_to_scope_and_preserves_resource() {
        let resource = Resource {
            attributes: vec![KeyValue::new(
                "service.name",
                AnyValue::new_string("telemetry-test"),
            )],
            dropped_attributes_count: 2,
            entity_refs: Vec::new(),
        };
        let fragment = ResourceLogs {
            resource: Some(resource.clone()),
            scope_logs: Vec::new(),
            schema_url: "https://resource.example/schema".to_owned(),
        }
        .encode_to_vec();
        let encoder = MetricsOtlpEncoder::new(&fragment);

        let mut labels = BTreeMap::new();
        let _ = labels.insert("overflow".to_owned(), AttributeValue::UInt(u64::MAX));
        let _ = labels.insert(
            "region".to_owned(),
            AttributeValue::String("west".to_owned()),
        );
        let entity = entity(
            &FULL_ATTRIBUTES_DESCRIPTOR,
            vec![
                AttributeValue::String("worker-a".to_owned()),
                AttributeValue::Int(-4),
                AttributeValue::UInt(u64::MAX),
                AttributeValue::Double(0.75),
                AttributeValue::Boolean(true),
                AttributeValue::Map(labels),
            ],
        );
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![metric_set(
                &MMSC_ONLY_DESCRIPTOR,
                entity,
                vec![mmsc_value(1.0, 1.0, 1.0, 1)],
            )],
        };

        let request = decode_request(
            encoder
                .encode(&batch)
                .expect("encode succeeds")
                .expect("non-empty request"),
        );
        let [resource_metrics] = request.resource_metrics.as_slice() else {
            panic!("expected one resource metrics message")
        };
        assert_eq!(resource_metrics.resource, Some(resource));
        assert_eq!(
            resource_metrics.schema_url,
            "https://resource.example/schema"
        );

        let scope = resource_metrics.scope_metrics[0]
            .scope
            .as_ref()
            .expect("instrumentation scope");
        assert_eq!(scope.name, "test.full_attributes");
        assert_eq!(scope.attributes.len(), 6);
        assert_eq!(
            scope.attributes[0]
                .value
                .as_ref()
                .and_then(|value| value.value.as_ref()),
            Some(&any_value::Value::StringValue("worker-a".to_owned()))
        );
        assert_eq!(
            scope.attributes[1]
                .value
                .as_ref()
                .and_then(|value| value.value.as_ref()),
            Some(&any_value::Value::IntValue(-4))
        );
        assert_eq!(
            scope.attributes[2]
                .value
                .as_ref()
                .and_then(|value| value.value.as_ref()),
            Some(&any_value::Value::IntValue(i64::MAX))
        );
        assert_eq!(
            scope.attributes[3]
                .value
                .as_ref()
                .and_then(|value| value.value.as_ref()),
            Some(&any_value::Value::DoubleValue(0.75))
        );
        assert_eq!(
            scope.attributes[4]
                .value
                .as_ref()
                .and_then(|value| value.value.as_ref()),
            Some(&any_value::Value::BoolValue(true))
        );
        assert_eq!(scope.attributes[5].key, "worker.labels");
        assert_eq!(
            scope.attributes[5]
                .value
                .as_ref()
                .and_then(|value| value.value.as_ref()),
            Some(&any_value::Value::KvlistValue(KeyValueList {
                values: vec![
                    KeyValue::new("overflow", AnyValue::new_int(i64::MAX)),
                    KeyValue::new("region", AnyValue::new_string("west")),
                ],
            }))
        );
    }

    /// Scenario: A metric set supplies too few or too many values.
    /// Guarantees: Encoding rejects the batch instead of truncating the
    /// descriptor/value pairing.
    #[test]
    fn rejects_metric_set_value_count_mismatches() {
        for actual in [0, 2] {
            let batch = MetricExportBatch {
                time_unix_nano: COLLECTION_TIME,
                metric_sets: vec![metric_set(
                    &MMSC_ONLY_DESCRIPTOR,
                    empty_entity(),
                    vec![mmsc_value(1.0, 1.0, 1.0, 1); actual],
                )],
            };

            let error = empty_resource_encoder()
                .encode(&batch)
                .expect_err("descriptor/value count mismatch must fail");
            assert!(matches!(
                error,
                Error::ValueCountMismatch {
                    metric_set: "test.empty_mmsc",
                    expected: 1,
                    actual: found,
                } if found == actual
            ));
        }
    }

    /// Scenario: Metric descriptors are paired with scalar, MMSC, and
    /// exponential-histogram values of the wrong kind or tier.
    /// Guarantees: Encoding rejects every mismatch before selecting an OTLP
    /// point representation.
    #[test]
    fn rejects_metric_value_kind_mismatches() {
        let normal = normal_distribution(&[1.0]);
        let cases = [
            (
                &INVALID_SUM_DESCRIPTOR,
                MetricValue::F64(1.0),
                "invalid.sum",
                "u64",
                "f64",
            ),
            (
                &F64_GAUGE_DESCRIPTOR,
                MetricValue::U64(1),
                "gauge.f64",
                "f64",
                "u64",
            ),
            (
                &MMSC_ONLY_DESCRIPTOR,
                MetricValue::U64(1),
                "histogram.empty",
                "mmsc",
                "u64",
            ),
            (
                &MMSC_ONLY_DESCRIPTOR,
                MetricValue::from(normal),
                "histogram.empty",
                "mmsc",
                "exponential histogram",
            ),
            (
                &DISTRIBUTION_ONLY_DESCRIPTOR,
                mmsc_value(1.0, 1.0, 1.0, 1),
                "histogram.distribution",
                "exponential histogram",
                "mmsc",
            ),
        ];

        for (descriptor, value, metric, expected, actual) in cases {
            let batch = MetricExportBatch {
                time_unix_nano: COLLECTION_TIME,
                metric_sets: vec![metric_set(descriptor, empty_entity(), vec![value])],
            };
            let error = empty_resource_encoder()
                .encode(&batch)
                .expect_err("descriptor/value kind mismatch must fail");
            assert!(matches!(
                error,
                Error::ValueKindMismatch {
                    metric: found_metric,
                    expected: found_expected,
                    actual: found_actual,
                } if found_metric == metric
                    && found_expected == expected
                    && found_actual == actual
            ));
        }
    }

    /// Scenario: A sum-like descriptor omits aggregation temporality.
    /// Guarantees: Encoding reports the missing semantic requirement.
    #[test]
    fn rejects_sum_without_temporality() {
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![metric_set(
                &INVALID_SUM_DESCRIPTOR,
                empty_entity(),
                vec![MetricValue::U64(1)],
            )],
        };
        let error = empty_resource_encoder()
            .encode(&batch)
            .expect_err("missing temporality must fail");
        assert!(matches!(
            error,
            Error::MissingTemporality {
                metric: "invalid.sum"
            }
        ));
    }

    /// Scenario: Directly encoded metrics enter the OTAP conversion path.
    /// Guarantees: Resources, scopes, attributes, and metric data remain
    /// consumable after conversion to Arrow records.
    #[test]
    fn encoded_metrics_are_consumable_by_the_otap_export_path() {
        let resource = Resource {
            attributes: vec![KeyValue::new(
                "service.name",
                AnyValue::new_string("telemetry-test"),
            )],
            dropped_attributes_count: 0,
            entity_refs: Vec::new(),
        };
        let encoder = MetricsOtlpEncoder::new(
            &ResourceLogs {
                resource: Some(resource),
                scope_logs: Vec::new(),
                schema_url: "https://resource.example/schema".to_owned(),
            }
            .encode_to_vec(),
        );
        let mut labels = BTreeMap::new();
        let _ = labels.insert(
            "region".to_owned(),
            AttributeValue::String("west".to_owned()),
        );
        let entity = entity(
            &FULL_ATTRIBUTES_DESCRIPTOR,
            vec![
                AttributeValue::String("worker-a".to_owned()),
                AttributeValue::Int(-4),
                AttributeValue::UInt(9),
                AttributeValue::Double(0.75),
                AttributeValue::Boolean(true),
                AttributeValue::Map(labels),
            ],
        );
        let batch = MetricExportBatch {
            time_unix_nano: COLLECTION_TIME,
            metric_sets: vec![metric_set(
                &ALL_METRICS_DESCRIPTOR,
                entity,
                vec![
                    MetricValue::U64(7),
                    MetricValue::U64(11),
                    MetricValue::F64(-2.5),
                    MetricValue::F64(18.25),
                    mmsc_value(2.0, 9.0, 20.0, 4),
                ],
            )],
        };
        let encoded = encoder
            .encode(&batch)
            .expect("OTLP encoding succeeds")
            .expect("batch is non-empty");
        let payload: OtapPayload = encoded.into();

        let records = payload
            .try_into_otap(&CodecService::new().expect("valid codec registry"))
            .expect("OTAP exporter can convert bridge output to Arrow records");
        assert!(matches!(records, OtapArrowRecords::Metrics(_)));

        let view = OtapMetricsView::try_from(&records).expect("valid OTAP metrics view");
        let mut resources = view.resources();
        let resource_metrics = resources.next().expect("one resource metrics group");
        assert!(resources.next().is_none());
        assert_eq!(
            resource_metrics.schema_url(),
            Some(b"https://resource.example/schema".as_slice())
        );
        {
            let resource = resource_metrics.resource().expect("resource metadata");
            let service_name = resource
                .attributes()
                .find(|attribute| attribute.key() == b"service.name")
                .expect("service.name resource attribute");
            let value = service_name.value().expect("resource attribute value");
            assert_eq!(value.as_string(), Some(b"telemetry-test".as_slice()));
        }

        let mut scopes = resource_metrics.scopes();
        let scope_metrics = scopes.next().expect("one scope metrics group");
        assert!(scopes.next().is_none());
        {
            let scope = scope_metrics.scope().expect("instrumentation scope");
            assert_eq!(scope.name(), Some(b"test.full_attributes".as_slice()));
            let scope_attributes = scope.attributes().collect::<Vec<_>>();
            assert_eq!(scope_attributes.len(), 6);
            let worker_name = scope_attributes
                .iter()
                .find(|attribute| attribute.key() == b"worker.name")
                .expect("worker.name scope attribute");
            let value = worker_name.value().expect("scope attribute value");
            assert_eq!(value.as_string(), Some(b"worker-a".as_slice()));
        }

        let counter = scope_metrics
            .metrics()
            .find(|metric| metric.name() == b"test.scope.counter.delta")
            .expect("delta counter survives OTAP conversion");
        assert_eq!(counter.description(), b"Delta counter");
        assert_eq!(counter.unit(), b"{request}");
        let data = counter.data().expect("counter data");
        let sum = data.as_sum().expect("counter remains a sum");
        assert!(sum.is_monotonic());
        assert_eq!(
            sum.aggregation_temporality(),
            otel_arrow_dfe_pdata_views::views::metrics::AggregationTemporality::Delta
        );
        let mut points = sum.data_points();
        let point = points.next().expect("counter data point");
        assert!(points.next().is_none());
        assert_eq!(point.start_time_unix_nano(), DELTA_START);
        assert_eq!(point.time_unix_nano(), COLLECTION_TIME);
        assert_eq!(point.value(), Some(Value::Integer(7)));
    }
}
