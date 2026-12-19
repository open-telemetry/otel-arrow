// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! A typed model of OTLP JSON documents and its conversion to protobuf messages.
//!
//! Protobuf messages cannot be read from JSON directly because OTLP JSON has different field
//! names, value formats, and oneofs. The structs here have the shape of the JSON, so that serde
//! can derive how to read them, and each one converts to the protobuf message of the same name.
//!
//! Absent fields take their protobuf default and unknown fields are ignored, as OTLP requires.
//! Members of a oneof are separate optional fields, of which a valid document sets at most one.

use crate::otlp::OtlpProtoBytes;
use crate::proto::OtlpProtoMessage;
use crate::proto::opentelemetry::{
    common::v1 as common, logs::v1 as logs, metrics::v1 as metrics, resource::v1 as resource,
    trace::v1 as trace,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use otel_arrow_dfe_config::SignalType;
use serde::Deserialize;
use std::fmt::Display;
use std::num::ParseFloatError;
use std::str::FromStr;
use thiserror::Error;

/// Error returned while decoding one OTLP JSON document.
#[derive(Debug, Error)]
#[error("could not decode OTLP JSON: {0}")]
pub struct JsonDecodeError(#[from] serde_json::Error);

/// An OTLP JSON document of some signal type.
///
/// This is the JSON counterpart of [`OtlpProtoMessage`] and [`OtlpProtoBytes`], and converts to
/// either one.
#[derive(Debug)]
pub enum OtlpJsonMessage {
    /// Logs data.
    Logs(LogsData),
    /// Metrics data.
    Metrics(MetricsData),
    /// Traces data.
    Traces(TracesData),
}

impl OtlpJsonMessage {
    /// Parses one complete document, which is expected to hold data of type `signal`.
    ///
    /// A document of a different signal yields an empty message rather than an error, because
    /// its top-level field is unknown to the expected one.
    pub fn from_slice(signal: SignalType, document: &[u8]) -> Result<Self, JsonDecodeError> {
        Ok(match signal {
            SignalType::Logs => Self::Logs(serde_json::from_slice(document)?),
            SignalType::Metrics => Self::Metrics(serde_json::from_slice(document)?),
            SignalType::Traces => Self::Traces(serde_json::from_slice(document)?),
        })
    }
}

impl From<OtlpJsonMessage> for OtlpProtoMessage {
    fn from(json: OtlpJsonMessage) -> Self {
        match json {
            OtlpJsonMessage::Logs(logs) => Self::Logs(logs.into()),
            OtlpJsonMessage::Metrics(metrics) => Self::Metrics(metrics.into()),
            OtlpJsonMessage::Traces(traces) => Self::Traces(traces.into()),
        }
    }
}

impl From<OtlpJsonMessage> for OtlpProtoBytes {
    fn from(json: OtlpJsonMessage) -> Self {
        OtlpProtoMessage::from(json).into()
    }
}

/// An OTLP JSON logs document, such as `{"resourceLogs":[...]}`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LogsData {
    resource_logs: Vec<ResourceLogs>,
}

impl From<LogsData> for logs::LogsData {
    fn from(json: LogsData) -> Self {
        Self {
            resource_logs: convert_all(json.resource_logs),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ResourceLogs {
    resource: Option<Resource>,
    scope_logs: Vec<ScopeLogs>,
    schema_url: String,
}

impl From<ResourceLogs> for logs::ResourceLogs {
    fn from(json: ResourceLogs) -> Self {
        Self {
            resource: json.resource.map(Into::into),
            scope_logs: convert_all(json.scope_logs),
            schema_url: json.schema_url,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ScopeLogs {
    scope: Option<InstrumentationScope>,
    log_records: Vec<LogRecord>,
    schema_url: String,
}

impl From<ScopeLogs> for logs::ScopeLogs {
    fn from(json: ScopeLogs) -> Self {
        Self {
            scope: json.scope.map(Into::into),
            log_records: convert_all(json.log_records),
            schema_url: json.schema_url,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct LogRecord {
    time_unix_nano: Integer<u64>,
    observed_time_unix_nano: Integer<u64>,
    severity_number: i32,
    severity_text: String,
    body: Option<AnyValue>,
    attributes: Vec<KeyValue>,
    dropped_attributes_count: u32,
    flags: u32,
    trace_id: Hex,
    span_id: Hex,
    event_name: String,
}

impl From<LogRecord> for logs::LogRecord {
    fn from(json: LogRecord) -> Self {
        Self {
            time_unix_nano: json.time_unix_nano.0,
            observed_time_unix_nano: json.observed_time_unix_nano.0,
            severity_number: json.severity_number,
            severity_text: json.severity_text,
            body: json.body.map(Into::into),
            attributes: convert_all(json.attributes),
            dropped_attributes_count: json.dropped_attributes_count,
            flags: json.flags,
            trace_id: json.trace_id.0,
            span_id: json.span_id.0,
            event_name: json.event_name,
        }
    }
}

/// An OTLP JSON metrics document, such as `{"resourceMetrics":[...]}`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MetricsData {
    resource_metrics: Vec<ResourceMetrics>,
}

impl From<MetricsData> for metrics::MetricsData {
    fn from(json: MetricsData) -> Self {
        Self {
            resource_metrics: convert_all(json.resource_metrics),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ResourceMetrics {
    resource: Option<Resource>,
    scope_metrics: Vec<ScopeMetrics>,
    schema_url: String,
}

impl From<ResourceMetrics> for metrics::ResourceMetrics {
    fn from(json: ResourceMetrics) -> Self {
        Self {
            resource: json.resource.map(Into::into),
            scope_metrics: convert_all(json.scope_metrics),
            schema_url: json.schema_url,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ScopeMetrics {
    scope: Option<InstrumentationScope>,
    metrics: Vec<Metric>,
    schema_url: String,
}

impl From<ScopeMetrics> for metrics::ScopeMetrics {
    fn from(json: ScopeMetrics) -> Self {
        Self {
            scope: json.scope.map(Into::into),
            metrics: convert_all(json.metrics),
            schema_url: json.schema_url,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Metric {
    name: String,
    description: String,
    unit: String,
    metadata: Vec<KeyValue>,
    gauge: Option<Gauge>,
    sum: Option<Sum>,
    histogram: Option<Histogram>,
    exponential_histogram: Option<ExponentialHistogram>,
    summary: Option<Summary>,
}

impl From<Metric> for metrics::Metric {
    fn from(json: Metric) -> Self {
        let data = None
            .or(json
                .gauge
                .map(|value| metrics::metric::Data::Gauge(value.into())))
            .or(json
                .sum
                .map(|value| metrics::metric::Data::Sum(value.into())))
            .or(json
                .histogram
                .map(|value| metrics::metric::Data::Histogram(value.into())))
            .or(json
                .exponential_histogram
                .map(|value| metrics::metric::Data::ExponentialHistogram(value.into())))
            .or(json
                .summary
                .map(|value| metrics::metric::Data::Summary(value.into())));
        Self {
            name: json.name,
            description: json.description,
            unit: json.unit,
            metadata: convert_all(json.metadata),
            data,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Gauge {
    data_points: Vec<NumberDataPoint>,
}

impl From<Gauge> for metrics::Gauge {
    fn from(json: Gauge) -> Self {
        Self {
            data_points: convert_all(json.data_points),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Sum {
    data_points: Vec<NumberDataPoint>,
    aggregation_temporality: i32,
    is_monotonic: bool,
}

impl From<Sum> for metrics::Sum {
    fn from(json: Sum) -> Self {
        Self {
            data_points: convert_all(json.data_points),
            aggregation_temporality: json.aggregation_temporality,
            is_monotonic: json.is_monotonic,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Histogram {
    data_points: Vec<HistogramDataPoint>,
    aggregation_temporality: i32,
}

impl From<Histogram> for metrics::Histogram {
    fn from(json: Histogram) -> Self {
        Self {
            data_points: convert_all(json.data_points),
            aggregation_temporality: json.aggregation_temporality,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ExponentialHistogram {
    data_points: Vec<ExponentialHistogramDataPoint>,
    aggregation_temporality: i32,
}

impl From<ExponentialHistogram> for metrics::ExponentialHistogram {
    fn from(json: ExponentialHistogram) -> Self {
        Self {
            data_points: convert_all(json.data_points),
            aggregation_temporality: json.aggregation_temporality,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Summary {
    data_points: Vec<SummaryDataPoint>,
}

impl From<Summary> for metrics::Summary {
    fn from(json: Summary) -> Self {
        Self {
            data_points: convert_all(json.data_points),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct NumberDataPoint {
    attributes: Vec<KeyValue>,
    start_time_unix_nano: Integer<u64>,
    time_unix_nano: Integer<u64>,
    exemplars: Vec<Exemplar>,
    flags: u32,
    as_double: Option<Double>,
    as_int: Option<Integer<i64>>,
}

impl From<NumberDataPoint> for metrics::NumberDataPoint {
    fn from(json: NumberDataPoint) -> Self {
        let value = None
            .or(json
                .as_double
                .map(|value| metrics::number_data_point::Value::AsDouble(value.0)))
            .or(json
                .as_int
                .map(|value| metrics::number_data_point::Value::AsInt(value.0)));
        Self {
            attributes: convert_all(json.attributes),
            start_time_unix_nano: json.start_time_unix_nano.0,
            time_unix_nano: json.time_unix_nano.0,
            exemplars: convert_all(json.exemplars),
            flags: json.flags,
            value,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct HistogramDataPoint {
    attributes: Vec<KeyValue>,
    start_time_unix_nano: Integer<u64>,
    time_unix_nano: Integer<u64>,
    count: Integer<u64>,
    sum: Option<Double>,
    bucket_counts: Vec<Integer<u64>>,
    explicit_bounds: Vec<Double>,
    exemplars: Vec<Exemplar>,
    flags: u32,
    min: Option<Double>,
    max: Option<Double>,
}

impl From<HistogramDataPoint> for metrics::HistogramDataPoint {
    fn from(json: HistogramDataPoint) -> Self {
        Self {
            attributes: convert_all(json.attributes),
            start_time_unix_nano: json.start_time_unix_nano.0,
            time_unix_nano: json.time_unix_nano.0,
            count: json.count.0,
            sum: json.sum.map(|value| value.0),
            bucket_counts: json
                .bucket_counts
                .into_iter()
                .map(|value| value.0)
                .collect(),
            explicit_bounds: json
                .explicit_bounds
                .into_iter()
                .map(|value| value.0)
                .collect(),
            exemplars: convert_all(json.exemplars),
            flags: json.flags,
            min: json.min.map(|value| value.0),
            max: json.max.map(|value| value.0),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ExponentialHistogramDataPoint {
    attributes: Vec<KeyValue>,
    start_time_unix_nano: Integer<u64>,
    time_unix_nano: Integer<u64>,
    count: Integer<u64>,
    sum: Option<Double>,
    scale: i32,
    zero_count: Integer<u64>,
    positive: Option<Buckets>,
    negative: Option<Buckets>,
    flags: u32,
    exemplars: Vec<Exemplar>,
    min: Option<Double>,
    max: Option<Double>,
    zero_threshold: Double,
}

impl From<ExponentialHistogramDataPoint> for metrics::ExponentialHistogramDataPoint {
    fn from(json: ExponentialHistogramDataPoint) -> Self {
        Self {
            attributes: convert_all(json.attributes),
            start_time_unix_nano: json.start_time_unix_nano.0,
            time_unix_nano: json.time_unix_nano.0,
            count: json.count.0,
            sum: json.sum.map(|value| value.0),
            scale: json.scale,
            zero_count: json.zero_count.0,
            positive: json.positive.map(Into::into),
            negative: json.negative.map(Into::into),
            flags: json.flags,
            exemplars: convert_all(json.exemplars),
            min: json.min.map(|value| value.0),
            max: json.max.map(|value| value.0),
            zero_threshold: json.zero_threshold.0,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Buckets {
    offset: i32,
    bucket_counts: Vec<Integer<u64>>,
}

impl From<Buckets> for metrics::exponential_histogram_data_point::Buckets {
    fn from(json: Buckets) -> Self {
        Self {
            offset: json.offset,
            bucket_counts: json
                .bucket_counts
                .into_iter()
                .map(|value| value.0)
                .collect(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SummaryDataPoint {
    attributes: Vec<KeyValue>,
    start_time_unix_nano: Integer<u64>,
    time_unix_nano: Integer<u64>,
    count: Integer<u64>,
    sum: Double,
    quantile_values: Vec<ValueAtQuantile>,
    flags: u32,
}

impl From<SummaryDataPoint> for metrics::SummaryDataPoint {
    fn from(json: SummaryDataPoint) -> Self {
        Self {
            attributes: convert_all(json.attributes),
            start_time_unix_nano: json.start_time_unix_nano.0,
            time_unix_nano: json.time_unix_nano.0,
            count: json.count.0,
            sum: json.sum.0,
            quantile_values: convert_all(json.quantile_values),
            flags: json.flags,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ValueAtQuantile {
    quantile: Double,
    value: Double,
}

impl From<ValueAtQuantile> for metrics::summary_data_point::ValueAtQuantile {
    fn from(json: ValueAtQuantile) -> Self {
        Self {
            quantile: json.quantile.0,
            value: json.value.0,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Exemplar {
    filtered_attributes: Vec<KeyValue>,
    time_unix_nano: Integer<u64>,
    span_id: Hex,
    trace_id: Hex,
    as_double: Option<Double>,
    as_int: Option<Integer<i64>>,
}

impl From<Exemplar> for metrics::Exemplar {
    fn from(json: Exemplar) -> Self {
        let value = None
            .or(json
                .as_double
                .map(|value| metrics::exemplar::Value::AsDouble(value.0)))
            .or(json
                .as_int
                .map(|value| metrics::exemplar::Value::AsInt(value.0)));
        Self {
            filtered_attributes: convert_all(json.filtered_attributes),
            time_unix_nano: json.time_unix_nano.0,
            span_id: json.span_id.0,
            trace_id: json.trace_id.0,
            value,
        }
    }
}

/// An OTLP JSON traces document, such as `{"resourceSpans":[...]}`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TracesData {
    resource_spans: Vec<ResourceSpans>,
}

impl From<TracesData> for trace::TracesData {
    fn from(json: TracesData) -> Self {
        Self {
            resource_spans: convert_all(json.resource_spans),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ResourceSpans {
    resource: Option<Resource>,
    scope_spans: Vec<ScopeSpans>,
    schema_url: String,
}

impl From<ResourceSpans> for trace::ResourceSpans {
    fn from(json: ResourceSpans) -> Self {
        Self {
            resource: json.resource.map(Into::into),
            scope_spans: convert_all(json.scope_spans),
            schema_url: json.schema_url,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ScopeSpans {
    scope: Option<InstrumentationScope>,
    spans: Vec<Span>,
    schema_url: String,
}

impl From<ScopeSpans> for trace::ScopeSpans {
    fn from(json: ScopeSpans) -> Self {
        Self {
            scope: json.scope.map(Into::into),
            spans: convert_all(json.spans),
            schema_url: json.schema_url,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Span {
    trace_id: Hex,
    span_id: Hex,
    trace_state: String,
    parent_span_id: Hex,
    flags: u32,
    name: String,
    kind: i32,
    start_time_unix_nano: Integer<u64>,
    end_time_unix_nano: Integer<u64>,
    attributes: Vec<KeyValue>,
    dropped_attributes_count: u32,
    events: Vec<Event>,
    dropped_events_count: u32,
    links: Vec<Link>,
    dropped_links_count: u32,
    status: Option<Status>,
}

impl From<Span> for trace::Span {
    fn from(json: Span) -> Self {
        Self {
            trace_id: json.trace_id.0,
            span_id: json.span_id.0,
            trace_state: json.trace_state,
            parent_span_id: json.parent_span_id.0,
            flags: json.flags,
            name: json.name,
            kind: json.kind,
            start_time_unix_nano: json.start_time_unix_nano.0,
            end_time_unix_nano: json.end_time_unix_nano.0,
            attributes: convert_all(json.attributes),
            dropped_attributes_count: json.dropped_attributes_count,
            events: convert_all(json.events),
            dropped_events_count: json.dropped_events_count,
            links: convert_all(json.links),
            dropped_links_count: json.dropped_links_count,
            status: json.status.map(Into::into),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Event {
    time_unix_nano: Integer<u64>,
    name: String,
    attributes: Vec<KeyValue>,
    dropped_attributes_count: u32,
}

impl From<Event> for trace::span::Event {
    fn from(json: Event) -> Self {
        Self {
            time_unix_nano: json.time_unix_nano.0,
            name: json.name,
            attributes: convert_all(json.attributes),
            dropped_attributes_count: json.dropped_attributes_count,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Link {
    trace_id: Hex,
    span_id: Hex,
    trace_state: String,
    attributes: Vec<KeyValue>,
    dropped_attributes_count: u32,
    flags: u32,
}

impl From<Link> for trace::span::Link {
    fn from(json: Link) -> Self {
        Self {
            trace_id: json.trace_id.0,
            span_id: json.span_id.0,
            trace_state: json.trace_state,
            attributes: convert_all(json.attributes),
            dropped_attributes_count: json.dropped_attributes_count,
            flags: json.flags,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Status {
    message: String,
    code: i32,
}

impl From<Status> for trace::Status {
    fn from(json: Status) -> Self {
        Self {
            message: json.message,
            code: json.code,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Resource {
    attributes: Vec<KeyValue>,
    dropped_attributes_count: u32,
    entity_refs: Vec<EntityRef>,
}

impl From<Resource> for resource::Resource {
    fn from(json: Resource) -> Self {
        Self {
            attributes: convert_all(json.attributes),
            dropped_attributes_count: json.dropped_attributes_count,
            entity_refs: convert_all(json.entity_refs),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct EntityRef {
    schema_url: String,
    r#type: String,
    id_keys: Vec<String>,
    description_keys: Vec<String>,
}

impl From<EntityRef> for common::EntityRef {
    fn from(json: EntityRef) -> Self {
        Self {
            schema_url: json.schema_url,
            r#type: json.r#type,
            id_keys: json.id_keys,
            description_keys: json.description_keys,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct InstrumentationScope {
    name: String,
    version: String,
    attributes: Vec<KeyValue>,
    dropped_attributes_count: u32,
}

impl From<InstrumentationScope> for common::InstrumentationScope {
    fn from(json: InstrumentationScope) -> Self {
        Self {
            name: json.name,
            version: json.version,
            attributes: convert_all(json.attributes),
            dropped_attributes_count: json.dropped_attributes_count,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct KeyValue {
    key: String,
    value: Option<AnyValue>,
}

impl From<KeyValue> for common::KeyValue {
    fn from(json: KeyValue) -> Self {
        Self {
            key: json.key,
            value: json.value.map(Into::into),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AnyValue {
    string_value: Option<String>,
    bool_value: Option<bool>,
    int_value: Option<Integer<i64>>,
    double_value: Option<Double>,
    array_value: Option<ArrayValue>,
    kvlist_value: Option<KeyValueList>,
    bytes_value: Option<Base64>,
}

impl From<AnyValue> for common::AnyValue {
    fn from(json: AnyValue) -> Self {
        let value = None
            .or(json.string_value.map(common::any_value::Value::StringValue))
            .or(json.bool_value.map(common::any_value::Value::BoolValue))
            .or(json
                .int_value
                .map(|value| common::any_value::Value::IntValue(value.0)))
            .or(json
                .double_value
                .map(|value| common::any_value::Value::DoubleValue(value.0)))
            .or(json
                .array_value
                .map(|value| common::any_value::Value::ArrayValue(value.into())))
            .or(json
                .kvlist_value
                .map(|value| common::any_value::Value::KvlistValue(value.into())))
            .or(json
                .bytes_value
                .map(|value| common::any_value::Value::BytesValue(value.0)));
        Self { value }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ArrayValue {
    values: Vec<AnyValue>,
}

impl From<ArrayValue> for common::ArrayValue {
    fn from(json: ArrayValue) -> Self {
        Self {
            values: convert_all(json.values),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct KeyValueList {
    values: Vec<KeyValue>,
}

impl From<KeyValueList> for common::KeyValueList {
    fn from(json: KeyValueList) -> Self {
        Self {
            values: convert_all(json.values),
        }
    }
}

fn convert_all<T, U: From<T>>(items: Vec<T>) -> Vec<U> {
    items.into_iter().map(U::from).collect()
}

/// A 64-bit integer, which OTLP writes as a string but may also be a JSON number.
#[derive(Debug, Default, Deserialize)]
#[serde(
    try_from = "IntegerRepr<T>",
    bound(deserialize = "T: Deserialize<'de> + FromStr<Err: Display>")
)]
struct Integer<T>(T);

/// Variants are tried in order, and failed attempts are costly, so the usual one comes first.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum IntegerRepr<T> {
    String(String),
    Number(T),
}

impl<T: FromStr> TryFrom<IntegerRepr<T>> for Integer<T> {
    type Error = T::Err;

    fn try_from(value: IntegerRepr<T>) -> Result<Self, T::Err> {
        match value {
            IntegerRepr::String(string) => string.parse().map(Self),
            IntegerRepr::Number(number) => Ok(Self(number)),
        }
    }
}

/// A double, which is a JSON number except for `NaN`, `Infinity`, and `-Infinity`.
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "DoubleRepr")]
struct Double(f64);

/// Variants are tried in order, and failed attempts are costly, so the usual one comes first.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum DoubleRepr {
    Number(f64),
    String(String),
}

impl TryFrom<DoubleRepr> for Double {
    type Error = ParseFloatError;

    fn try_from(value: DoubleRepr) -> Result<Self, Self::Error> {
        match value {
            DoubleRepr::Number(number) => Ok(Self(number)),
            DoubleRepr::String(string) => string.parse().map(Self),
        }
    }
}

/// A trace or span ID, which OTLP writes in hexadecimal.
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "String")]
struct Hex(Vec<u8>);

impl TryFrom<String> for Hex {
    type Error = hex::FromHexError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        hex::decode(value).map(Self)
    }
}

/// Bytes other than IDs, which OTLP writes in base64.
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "String")]
struct Base64(Vec<u8>);

impl TryFrom<String> for Base64 {
    type Error = base64::DecodeError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        BASE64_STANDARD.decode(value).map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::{JsonDecodeError, OtlpJsonMessage};
    use crate::otlp::OtlpProtoBytes;
    use crate::otlp::json::{write_logs_json, write_metrics_json, write_traces_json};
    use crate::proto::OtlpProtoMessage;
    use crate::proto::opentelemetry::common::v1::{
        AnyValue, ArrayValue, EntityRef, InstrumentationScope, KeyValue, KeyValueList,
        any_value::Value,
    };
    use crate::proto::opentelemetry::logs::v1::{LogRecord, LogsData, ResourceLogs, ScopeLogs};
    use crate::proto::opentelemetry::metrics::v1::{
        Exemplar, ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram,
        HistogramDataPoint, Metric, MetricsData, NumberDataPoint, ResourceMetrics, ScopeMetrics,
        Sum, Summary, SummaryDataPoint, exemplar, exponential_histogram_data_point::Buckets,
        metric::Data, number_data_point, summary_data_point::ValueAtQuantile,
    };
    use crate::proto::opentelemetry::resource::v1::Resource;
    use crate::proto::opentelemetry::trace::v1::{
        ResourceSpans, ScopeSpans, Span, Status, TracesData, span,
    };
    use otel_arrow_dfe_config::SignalType;
    use prost::Message as _;

    fn read_logs(document: &[u8]) -> Result<LogsData, JsonDecodeError> {
        OtlpJsonMessage::from_slice(SignalType::Logs, document).map(|json| match json.into() {
            OtlpProtoMessage::Logs(logs) => logs,
            other => panic!("expected logs, got {other:?}"),
        })
    }

    fn read_metrics(document: &[u8]) -> Result<MetricsData, JsonDecodeError> {
        OtlpJsonMessage::from_slice(SignalType::Metrics, document).map(|json| match json.into() {
            OtlpProtoMessage::Metrics(metrics) => metrics,
            other => panic!("expected metrics, got {other:?}"),
        })
    }

    fn read_traces(document: &[u8]) -> Result<TracesData, JsonDecodeError> {
        OtlpJsonMessage::from_slice(SignalType::Traces, document).map(|json| match json.into() {
            OtlpProtoMessage::Traces(traces) => traces,
            other => panic!("expected traces, got {other:?}"),
        })
    }

    fn any(value: Value) -> Option<AnyValue> {
        Some(AnyValue { value: Some(value) })
    }

    fn attribute(key: &str, value: Value) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: any(value),
        }
    }

    /// One attribute of every `AnyValue` kind, including empty containers.
    fn all_attribute_kinds() -> Vec<KeyValue> {
        vec![
            attribute(
                "string",
                Value::StringValue("quote \" slash \\ \u{e9}".into()),
            ),
            attribute("empty_string", Value::StringValue(String::new())),
            attribute("bool", Value::BoolValue(false)),
            attribute("int", Value::IntValue(i64::MIN)),
            attribute("double", Value::DoubleValue(1.5)),
            attribute("whole_double", Value::DoubleValue(3.0)),
            attribute("infinity", Value::DoubleValue(f64::NEG_INFINITY)),
            attribute("bytes", Value::BytesValue(vec![0, 1, 254, 255])),
            attribute("empty_array", Value::ArrayValue(ArrayValue::default())),
            attribute(
                "nested",
                Value::ArrayValue(ArrayValue {
                    values: vec![AnyValue {
                        value: Some(Value::KvlistValue(KeyValueList {
                            values: vec![attribute("inner", Value::IntValue(-1))],
                        })),
                    }],
                }),
            ),
        ]
    }

    fn resource() -> Option<Resource> {
        Some(Resource {
            attributes: all_attribute_kinds(),
            dropped_attributes_count: 1,
            ..Default::default()
        })
    }

    fn scope() -> Option<InstrumentationScope> {
        Some(InstrumentationScope {
            name: "scope".into(),
            version: "1.2".into(),
            attributes: vec![attribute("s", Value::BoolValue(true))],
            dropped_attributes_count: 2,
        })
    }

    /// Scenario: A logs message with every field and attribute kind set is encoded to OTLP JSON.
    /// Guarantees: Decoding the document returns the original message.
    #[test]
    fn logs_round_trip() {
        let logs = LogsData {
            resource_logs: vec![ResourceLogs {
                resource: resource(),
                scope_logs: vec![ScopeLogs {
                    scope: scope(),
                    log_records: vec![
                        LogRecord {
                            time_unix_nano: u64::MAX,
                            observed_time_unix_nano: 2,
                            severity_number: 9,
                            severity_text: "INFO".into(),
                            body: any(Value::StringValue("body".into())),
                            attributes: all_attribute_kinds(),
                            dropped_attributes_count: 3,
                            flags: 1,
                            trace_id: vec![0xab; 16],
                            span_id: vec![0xcd; 8],
                            event_name: "event".into(),
                        },
                        LogRecord::default(),
                    ],
                    schema_url: "scope-schema".into(),
                }],
                schema_url: "resource-schema".into(),
            }],
        };

        let mut document = Vec::new();
        write_logs_json(&logs, &mut document).expect("encodes");
        assert_eq!(read_logs(&document).expect("decodes"), logs);
    }

    /// Scenario: A traces message with every span, event, link, and status field set is encoded to
    /// OTLP JSON.
    /// Guarantees: Decoding the document returns the original message.
    #[test]
    fn traces_round_trip() {
        let traces = TracesData {
            resource_spans: vec![ResourceSpans {
                resource: resource(),
                scope_spans: vec![ScopeSpans {
                    scope: scope(),
                    spans: vec![Span {
                        trace_id: vec![1; 16],
                        span_id: vec![2; 8],
                        trace_state: "k=v".into(),
                        parent_span_id: vec![3; 8],
                        flags: 257,
                        name: "GET /".into(),
                        kind: 2,
                        start_time_unix_nano: 10,
                        end_time_unix_nano: 20,
                        attributes: all_attribute_kinds(),
                        dropped_attributes_count: 1,
                        events: vec![span::Event {
                            time_unix_nano: 15,
                            name: "event".into(),
                            attributes: all_attribute_kinds(),
                            dropped_attributes_count: 2,
                        }],
                        dropped_events_count: 3,
                        links: vec![span::Link {
                            trace_id: vec![4; 16],
                            span_id: vec![5; 8],
                            trace_state: "l=w".into(),
                            attributes: all_attribute_kinds(),
                            dropped_attributes_count: 4,
                            flags: 1,
                        }],
                        dropped_links_count: 5,
                        status: Some(Status {
                            message: "failed".into(),
                            code: 2,
                        }),
                    }],
                    schema_url: "scope-schema".into(),
                }],
                schema_url: "resource-schema".into(),
            }],
        };

        let mut document = Vec::new();
        write_traces_json(&traces, &mut document).expect("encodes");
        assert_eq!(read_traces(&document).expect("decodes"), traces);
    }

    /// Scenario: A metrics message with every metric type, point field, and exemplar value kind set is
    /// encoded to OTLP JSON.
    /// Guarantees: Decoding the document returns the original message.
    #[test]
    fn metrics_round_trip() {
        let exemplars = || {
            vec![
                Exemplar {
                    filtered_attributes: all_attribute_kinds(),
                    time_unix_nano: 5,
                    span_id: vec![6; 8],
                    trace_id: vec![7; 16],
                    value: Some(exemplar::Value::AsDouble(0.5)),
                },
                Exemplar {
                    time_unix_nano: 6,
                    value: Some(exemplar::Value::AsInt(-9)),
                    ..Default::default()
                },
            ]
        };
        let points = || {
            vec![
                NumberDataPoint {
                    attributes: all_attribute_kinds(),
                    start_time_unix_nano: 1,
                    time_unix_nano: 2,
                    exemplars: exemplars(),
                    flags: 1,
                    value: Some(number_data_point::Value::AsInt(i64::MAX)),
                },
                NumberDataPoint {
                    value: Some(number_data_point::Value::AsDouble(f64::INFINITY)),
                    ..Default::default()
                },
            ]
        };
        let metric = |name: &str, data| Metric {
            name: name.into(),
            description: "description".into(),
            unit: "By".into(),
            metadata: vec![attribute("m", Value::IntValue(1))],
            data: Some(data),
        };
        let metrics = MetricsData {
            resource_metrics: vec![ResourceMetrics {
                resource: resource(),
                scope_metrics: vec![ScopeMetrics {
                    scope: scope(),
                    metrics: vec![
                        metric(
                            "gauge",
                            Data::Gauge(Gauge {
                                data_points: points(),
                            }),
                        ),
                        metric(
                            "sum",
                            Data::Sum(Sum {
                                data_points: points(),
                                aggregation_temporality: 2,
                                is_monotonic: true,
                            }),
                        ),
                        metric(
                            "histogram",
                            Data::Histogram(Histogram {
                                data_points: vec![HistogramDataPoint {
                                    attributes: all_attribute_kinds(),
                                    start_time_unix_nano: 1,
                                    time_unix_nano: 2,
                                    count: 3,
                                    sum: Some(0.0),
                                    bucket_counts: vec![1, 0, u64::MAX],
                                    explicit_bounds: vec![0.5, 10.0],
                                    exemplars: exemplars(),
                                    flags: 1,
                                    min: Some(-1.0),
                                    max: Some(2.5),
                                }],
                                aggregation_temporality: 1,
                            }),
                        ),
                        metric(
                            "exponential",
                            Data::ExponentialHistogram(ExponentialHistogram {
                                data_points: vec![ExponentialHistogramDataPoint {
                                    attributes: all_attribute_kinds(),
                                    start_time_unix_nano: 1,
                                    time_unix_nano: 2,
                                    count: 3,
                                    sum: Some(4.0),
                                    scale: -5,
                                    zero_count: 6,
                                    positive: Some(Buckets {
                                        offset: -7,
                                        bucket_counts: vec![8, 9],
                                    }),
                                    negative: Some(Buckets {
                                        offset: 10,
                                        bucket_counts: vec![11],
                                    }),
                                    flags: 1,
                                    exemplars: exemplars(),
                                    min: Some(-1.0),
                                    max: Some(2.5),
                                    zero_threshold: 0.25,
                                }],
                                aggregation_temporality: 2,
                            }),
                        ),
                        metric(
                            "summary",
                            Data::Summary(Summary {
                                data_points: vec![SummaryDataPoint {
                                    attributes: all_attribute_kinds(),
                                    start_time_unix_nano: 1,
                                    time_unix_nano: 2,
                                    count: 3,
                                    sum: 4.5,
                                    quantile_values: vec![ValueAtQuantile {
                                        quantile: 0.99,
                                        value: 7.0,
                                    }],
                                    flags: 1,
                                }],
                            }),
                        ),
                    ],
                    schema_url: "scope-schema".into(),
                }],
                schema_url: "resource-schema".into(),
            }],
        };

        let mut document = Vec::new();
        write_metrics_json(&metrics, &mut document).expect("encodes");
        assert_eq!(read_metrics(&document).expect("decodes"), metrics);
    }

    /// Scenario: A logs line has the shape the Collector file exporter writes, including entity
    /// references, an empty body object, an empty array, and a field unknown to this decoder.
    /// Guarantees: Known fields are decoded, empty objects stay present but unset, and the unknown
    /// field is ignored.
    #[test]
    fn decodes_collector_logs_line() {
        let document = br#"{"resourceLogs":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"cart"}}],"entityRefs":[{"schemaUrl":"u","type":"service","idKeys":["service.name"],"descriptionKeys":["service.version"]}]},"scopeLogs":[{"scope":{},"logRecords":[{"timeUnixNano":"1663131734173000000","observedTimeUnixNano":"1663131734173000001","severityNumber":17,"body":{},"attributes":[{"key":"list","value":{"arrayValue":{}}},{"key":"indexed","value":{"stringValueStrindex":4}}],"traceId":"5b8efff798038103d269b633813fc60c","spanId":"","futureField":{"nested":[1,{"a":null}]}}]}]}]}
    "#;

        let logs = read_logs(document).expect("decodes");
        let resource_logs = &logs.resource_logs[0];
        let record = &resource_logs.scope_logs[0].log_records[0];
        assert_eq!(
            resource_logs
                .resource
                .as_ref()
                .expect("resource")
                .entity_refs,
            vec![EntityRef {
                schema_url: "u".into(),
                r#type: "service".into(),
                id_keys: vec!["service.name".into()],
                description_keys: vec!["service.version".into()],
            }]
        );
        assert_eq!(record.time_unix_nano, 1_663_131_734_173_000_000);
        assert_eq!(record.observed_time_unix_nano, 1_663_131_734_173_000_001);
        assert_eq!(record.severity_number, 17);
        assert_eq!(record.body, Some(AnyValue { value: None }));
        assert_eq!(
            record.attributes[0],
            attribute("list", Value::ArrayValue(ArrayValue::default()))
        );
        assert_eq!(record.attributes[1].value, Some(AnyValue { value: None }));
        assert_eq!(record.trace_id[..2], [0x5b, 0x8e]);
        assert!(record.span_id.is_empty());
    }

    /// Scenario: A gauge point and a histogram carry `NaN`, which is only representable as a string.
    /// Guarantees: The values decode to NaN instead of being dropped or rejected.
    #[test]
    fn decodes_nan_values() {
        let document = br#"{"resourceMetrics":[{"scopeMetrics":[{"metrics":[
            {"name":"g","gauge":{"dataPoints":[{"timeUnixNano":"1","asDouble":"NaN"}]}},
            {"name":"h","histogram":{"dataPoints":[{"sum":"NaN","explicitBounds":["-Infinity",1]}]}}
        ]}]}]}"#;

        let metrics = read_metrics(document).expect("decodes");
        let metrics = &metrics.resource_metrics[0].scope_metrics[0].metrics;
        let Some(Data::Gauge(gauge)) = &metrics[0].data else {
            panic!("expected a gauge, got {:?}", metrics[0].data);
        };
        let Some(number_data_point::Value::AsDouble(value)) = gauge.data_points[0].value else {
            panic!("expected a double, got {:?}", gauge.data_points[0].value);
        };
        assert!(value.is_nan());
        let Some(Data::Histogram(histogram)) = &metrics[1].data else {
            panic!("expected a histogram, got {:?}", metrics[1].data);
        };
        assert!(histogram.data_points[0].sum.expect("sum").is_nan());
        assert_eq!(
            histogram.data_points[0].explicit_bounds,
            [f64::NEG_INFINITY, 1.0]
        );
    }

    /// Scenario: 64-bit integers are written as JSON numbers instead of strings.
    /// Guarantees: Both forms allowed by the protobuf JSON mapping decode to the same value.
    #[test]
    fn accepts_64_bit_integers_as_numbers() {
        let document = br#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[
            {"timeUnixNano":18446744073709551615,"body":{"intValue":-5}},
            {"timeUnixNano":"18446744073709551615","body":{"intValue":"-5"}}
        ]}]}]}"#;

        let logs = read_logs(document).expect("decodes");
        let records = &logs.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(records[0].time_unix_nano, u64::MAX);
        assert_eq!(records[0], records[1]);
    }

    /// Scenario: Documents of every signal are converted straight to protobuf bytes.
    /// Guarantees: The bytes have the right signal type and decode to the message that the
    /// document converts to.
    #[test]
    fn converts_to_proto_bytes() {
        let documents = [
            (
                SignalType::Logs,
                r#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"timeUnixNano":"1"}]}]}]}"#,
            ),
            (
                SignalType::Metrics,
                r#"{"resourceMetrics":[{"scopeMetrics":[{"metrics":[{"name":"m","gauge":{"dataPoints":[{"asInt":"1"}]}}]}]}]}"#,
            ),
            (
                SignalType::Traces,
                r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"name":"s"}]}]}]}"#,
            ),
        ];
        for (signal, document) in documents {
            let parse =
                || OtlpJsonMessage::from_slice(signal, document.as_bytes()).expect("decodes");
            let bytes = OtlpProtoBytes::from(parse());
            let from_bytes = OtlpProtoMessage::try_from(bytes).expect("valid protobuf");
            let direct = OtlpProtoMessage::from(parse());

            assert_eq!(from_bytes.signal_type(), signal);
            assert_eq!(from_bytes.num_items(), 1);
            assert_eq!(format!("{from_bytes:?}"), format!("{direct:?}"));
        }
    }

    /// Scenario: A document is parsed as a signal other than the one it holds.
    /// Guarantees: The result is an empty message rather than an error.
    #[test]
    fn other_signals_decode_to_empty_messages() {
        let logs = br#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{}]}]}]}"#;
        let spans = br#"{"resourceSpans":[{"scopeSpans":[{"spans":[{}]}]}]}"#;

        assert_eq!(read_logs(spans).expect("decodes").encoded_len(), 0);
        assert_eq!(read_metrics(logs).expect("decodes").encoded_len(), 0);
        assert_eq!(read_traces(logs).expect("decodes").encoded_len(), 0);
    }

    /// Scenario: Documents contain malformed values in plain, nested, and oneof positions, or are not
    /// one complete JSON object.
    /// Guarantees: Every document is rejected, so bad values are never silently dropped.
    #[test]
    fn rejects_malformed_documents() {
        let record = |fields: &str| {
            format!(r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{{{fields}}}]}}]}}]}}"#)
        };
        let logs = [
            record(r#""timeUnixNano":"12x""#),
            record(r#""timeUnixNano":-1"#),
            record(r#""timeUnixNano":"""#),
            record(r#""traceId":"xyz""#),
            record(r#""body":{"intValue":"1.5"}"#),
            record(r#""body":{"intValue":9223372036854775808}"#),
            record(r#""body":{"doubleValue":"x"}"#),
            record(r#""body":{"bytesValue":"***"}"#),
            record(r#""body":"text""#),
            record(r#""attributes":{}"#),
            String::new(),
            r#"[{"resourceLogs":[]}]"#.to_owned(),
            r#"{"resourceLogs":[{"scopeLogs":[{"logRec"#.to_owned(),
            r#"{"resourceLogs":[]}{"resourceLogs":[]}"#.to_owned(),
        ];
        for document in &logs {
            assert!(
                read_logs(document.as_bytes()).is_err(),
                "accepted {document}"
            );
        }

        let gauge = br#"{"resourceMetrics":[{"scopeMetrics":[{"metrics":[{"gauge":{"dataPoints":[{"asInt":"x"}]}}]}]}]}"#;
        assert!(read_metrics(gauge).is_err());
        assert!(read_logs(b"{\"resourceLogs\":[{\"schemaUrl\":\"\xff\"}]}").is_err());
    }

    /// Scenario: An attribute value nests arrays far deeper than real telemetry.
    /// Guarantees: Decoding returns an error instead of overflowing the stack.
    #[test]
    fn rejects_excessive_nesting() {
        let depth = 10_000;
        let document = format!(
            r#"{{"resourceLogs":[{{"resource":{{"attributes":[{{"value":{}{}}}]}}}}]}}"#,
            r#"{"arrayValue":{"values":["#.repeat(depth),
            "]}}".repeat(depth),
        );
        assert!(read_logs(document.as_bytes()).is_err());
    }
}
