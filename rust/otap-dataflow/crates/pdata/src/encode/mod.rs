// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This crate contains code that is used to encode OTAP data.

pub mod producer;
pub mod record;

mod cbor;
mod error;

pub use error::{Error, Result};

use crate::{
    encode::record::{
        attributes::{AttributesRecordBatchBuilder, AttributesRecordBatchBuilderConstructorHelper},
        logs::{LogsRecordBatchBuilder, ScopeBuilder},
        metrics::{
            BucketsRecordBatchBuilder, ExemplarsRecordBatchBuilder,
            ExponentialHistogramDataPointsRecordBatchBuilder,
            HistogramDataPointsRecordBatchBuilder, MetricsRecordBatchBuilder,
            NumberDataPointsRecordBatchBuilder, SummaryDataPointsRecordBatchBuilder,
        },
        traces::{EventsRecordBatchBuilder, LinksRecordBatchBuilder, TracesRecordBatchBuilder},
    },
    otap::{Logs, Metrics, OtapArrowRecords, Traces},
    otlp::attributes::parent_id::ParentId,
    proto::opentelemetry::arrow::v1::ArrowPayloadType,
    views::otlp::bytes::traces::{RawScopeSpans, RawTraceData},
};
use otel_arrow_dfe_pdata_views::views::common::{
    AnyValueView, AttributeView, InstrumentationScopeView, ValueType,
};
use otel_arrow_dfe_pdata_views::views::logs::{
    LogRecordView, LogsDataView, ResourceLogsView, ScopeLogsView,
};
use otel_arrow_dfe_pdata_views::views::metrics::{
    self, BucketsView, DataView, ExemplarView, ExponentialHistogramDataPointView,
    ExponentialHistogramView, GaugeView, HistogramDataPointView, HistogramView, MetricView,
    MetricsView, NumberDataPointView, ResourceMetricsView, ScopeMetricsView, SumView,
    SummaryDataPointView, SummaryView, ValueAtQuantileView,
};
use otel_arrow_dfe_pdata_views::views::resource::ResourceView;
use otel_arrow_dfe_pdata_views::views::trace::{
    EventView, LinkView, ResourceSpansView, ScopeSpansView, SpanView, StatusView, TracesView,
};

/// Traverse the trace structure within the TracesView and produces an `OtapArrowRecords' for the span
/// data.
pub fn encode_spans_otap_batch<T>(traces_view: &T) -> Result<OtapArrowRecords>
where
    T: TracesView,
{
    encode_spans_with_scope_replay::<_, ReplayScopes>(traces_view)
}

pub(crate) fn encode_raw_spans_otap_batch(
    traces_view: &RawTraceData<'_>,
) -> Result<OtapArrowRecords> {
    encode_spans_with_scope_replay::<_, ReplayRepeatedRawScopes>(traces_view)
}

type TraceScope<'res, 'scp, T> =
    <<T as TracesView>::ResourceSpans<'res> as ResourceSpansView>::ScopeSpans<'scp>;

trait ScopeReplay<T: TracesView> {
    fn needed<'res, 'scp>(scope: &TraceScope<'res, 'scp, T>) -> bool
    where
        T: 'res,
        T::ResourceSpans<'res>: 'scp;
}

struct ReplayScopes;

impl<T: TracesView> ScopeReplay<T> for ReplayScopes {
    fn needed<'res, 'scp>(_scope: &TraceScope<'res, 'scp, T>) -> bool
    where
        T: 'res,
        T::ResourceSpans<'res>: 'scp,
    {
        // Arbitrary views can update scope metadata as their span iterators advance.
        true
    }
}

struct ReplayRepeatedRawScopes;

impl<'a> ScopeReplay<RawTraceData<'a>> for ReplayRepeatedRawScopes {
    fn needed<'res, 'scp>(scope: &RawScopeSpans<'scp>) -> bool
    where
        RawTraceData<'a>: 'res,
        <RawTraceData<'a> as TracesView>::ResourceSpans<'res>: 'scp,
    {
        scope.has_repeated_scope()
    }
}

fn encode_spans_with_scope_replay<T: TracesView, Replay: ScopeReplay<T>>(
    traces_view: &T,
) -> Result<OtapArrowRecords> {
    let mut resource_attrs = AttributesRecordBatchBuilder::<u16>::new();
    let mut scope_attrs = AttributesRecordBatchBuilder::<u16>::new();
    let mut span_attrs = AttributesRecordBatchBuilder::<u16>::new();
    let mut event_attrs = AttributesRecordBatchBuilder::<u32>::new();
    let mut link_attrs = AttributesRecordBatchBuilder::<u32>::new();

    let mut curr_resource_id: u16 = 0;
    let mut curr_scope_id: u16 = 0;
    let mut curr_span_id: u16 = 0;
    let mut curr_event_id: u32 = 0;
    let mut curr_link_id: u32 = 0;

    let mut spans = TracesRecordBatchBuilder::new();
    let mut events = EventsRecordBatchBuilder::new();
    let mut links = LinksRecordBatchBuilder::new();

    #[allow(clippy::explicit_counter_loop)]
    for resource_spans in traces_view.resources() {
        let resource_start = curr_span_id;
        if let Some(resource) = resource_spans.resource() {
            for kv in resource.attributes() {
                resource_attrs.append_parent_id(&curr_resource_id);
                append_attribute_value(&mut resource_attrs, &kv)?;
            }
        }

        for scope_spans in resource_spans.scopes() {
            let scope_start = curr_span_id;
            for span in scope_spans.spans() {
                spans.append_id(Some(curr_span_id));

                for kv in span.attributes() {
                    span_attrs.append_parent_id(&curr_span_id);
                    append_attribute_value(&mut span_attrs, &kv)?;
                }

                let start_time = span.start_time_unix_nano();
                spans.append_start_time_unix_nano(start_time.unwrap_or(0) as i64);
                let duration = match (start_time, span.end_time_unix_nano()) {
                    (Some(start), Some(end)) => Some((end as i64) - (start as i64)),
                    _ => None,
                };
                spans.append_duration_time_unix_nano(duration.unwrap_or(0));

                spans.append_trace_id(span.trace_id().copied().unwrap_or_default())?;
                spans.append_span_id(span.span_id().copied().unwrap_or_default())?;
                spans.append_trace_state(span.trace_state());
                spans.append_parent_span_id(span.parent_span_id().copied())?;
                spans.append_flags(span.flags());
                spans.append_name(span.name().unwrap_or_default());
                spans.append_kind(Some(span.kind()));
                spans.append_dropped_attributes_count(Some(span.dropped_attributes_count()));
                spans.append_dropped_events_count(Some(span.dropped_events_count()));
                spans.append_dropped_links_count(Some(span.dropped_links_count()));

                if let Some(status) = &span.status() {
                    let code = status.status_code();
                    let message = status.message();
                    spans.status.append_code((code != 0).then_some(code));
                    spans.status.append_status_message(message);
                } else {
                    spans.status.append_code(None);
                    spans.status.append_status_message(None)
                }

                for event in span.events() {
                    events.append_id(Some(curr_event_id));
                    events.append_parent_id(curr_span_id);
                    events.append_time_unix_nano(event.time_unix_nano().map(|v| v as i64));
                    events.append_name(event.name().unwrap_or_default());
                    events.append_dropped_attributes_count(Some(event.dropped_attributes_count()));

                    append_child_attributes(&mut event_attrs, curr_event_id, event.attributes())?;

                    curr_event_id = curr_event_id
                        .checked_add(1)
                        .ok_or(Error::U32OverflowError)?;
                }

                for link in span.links() {
                    links.append_id(Some(curr_link_id));
                    links.append_parent_id(curr_span_id);
                    links.append_trace_id(link.trace_id().copied())?;
                    links.append_span_id(link.span_id().copied())?;
                    links.append_trace_state(link.trace_state());
                    links.append_dropped_attributes_count(Some(link.dropped_attributes_count()));
                    links.append_flags(link.flags());

                    append_child_attributes(&mut link_attrs, curr_link_id, link.attributes())?;

                    curr_link_id = curr_link_id.checked_add(1).ok_or(Error::U32OverflowError)?;
                }

                curr_span_id = curr_span_id.checked_add(1).ok_or(Error::U16OverflowError)?;
            }

            // Span IDs advance once per row. Use the completed run length rather than
            // walking the protobuf spans again just to size the metadata columns.
            let count = usize::from(curr_span_id - scope_start);
            spans.append_schema_url_n(scope_spans.schema_url(), count);
            spans.scope.append_id_n(curr_scope_id, count);
            if let Some(scope) = scope_spans.scope() {
                for kv in scope.attributes() {
                    scope_attrs.append_parent_id(&curr_scope_id);
                    append_attribute_value(&mut scope_attrs, &kv)?;
                }
            }
            if Replay::needed(&scope_spans) {
                // The raw iterator can update the cached scope when it looks ahead. Reproduce
                // the row-by-row lookups when the metadata can change during traversal.
                for _ in scope_spans.spans() {
                    append_trace_scope_metadata(&mut spans.scope, scope_spans.scope(), 1);
                }
            } else {
                // Reading attributes can advance a raw scope's own scalar caches.
                append_trace_scope_metadata(&mut spans.scope, scope_spans.scope(), count);
            }

            curr_scope_id = curr_scope_id
                .checked_add(1)
                .ok_or(Error::U16OverflowError)?;
        }

        let count = usize::from(curr_span_id - resource_start);
        spans.resource.append_id_n(curr_resource_id, count);
        spans
            .resource
            .append_schema_url_n(resource_spans.schema_url(), count);
        spans.resource.append_dropped_attributes_count_n(
            resource_spans
                .resource()
                .map_or(0, |r| r.dropped_attributes_count()),
            count,
        );

        curr_resource_id = curr_resource_id
            .checked_add(1)
            .ok_or(Error::U16OverflowError)?;
    }

    // If there are no spans, return empty batch (all None record batches).
    // See: https://github.com/open-telemetry/opentelemetry-proto/issues/598
    if curr_span_id == 0 {
        return Ok(OtapArrowRecords::Traces(Traces::default()));
    }

    // Then we build up an OTAP Batch from the RecordBatch builders....

    let mut otap_batch = OtapArrowRecords::Traces(Traces::default());
    let pairs = [
        (spans.finish()?, ArrowPayloadType::Spans),
        (events.finish()?, ArrowPayloadType::SpanEvents),
        (links.finish()?, ArrowPayloadType::SpanLinks),
        (span_attrs.finish()?, ArrowPayloadType::SpanAttrs),
        (resource_attrs.finish()?, ArrowPayloadType::ResourceAttrs),
        (scope_attrs.finish()?, ArrowPayloadType::ScopeAttrs),
        (event_attrs.finish()?, ArrowPayloadType::SpanEventAttrs),
        (link_attrs.finish()?, ArrowPayloadType::SpanLinkAttrs),
    ];
    for (rb, payload_type) in pairs {
        if rb.num_rows() > 0 {
            otap_batch.set(payload_type, rb)?;
        }
    }

    Ok(otap_batch)
}

fn append_trace_scope_metadata(
    builder: &mut ScopeBuilder,
    scope: Option<impl InstrumentationScopeView>,
    count: usize,
) {
    builder.append_name_n(scope.as_ref().and_then(|s| s.name()), count);
    builder.append_version_n(scope.as_ref().and_then(|s| s.version()), count);
    builder.append_dropped_attributes_count_n(
        scope.map_or(0, |s| s.dropped_attributes_count()),
        count,
    );
}

/// traverse the log structure within the LogDataView and produces an `OtapArrowRecords' for the log data
pub fn encode_logs_otap_batch<T>(logs_view: &T) -> Result<OtapArrowRecords>
where
    T: LogsDataView,
{
    let mut resource_attrs = AttributesRecordBatchBuilder::<u16>::new();

    let mut curr_scope_id = 0;
    let mut scope_attrs = AttributesRecordBatchBuilder::<u16>::new();

    let mut curr_log_id = 0;
    let mut logs = LogsRecordBatchBuilder::new();
    let mut log_attrs = AttributesRecordBatchBuilder::<u16>::new();

    let mut total_log_count = 0;

    for (curr_resource_id, resource_logs) in logs_view.resources().enumerate() {
        let curr_resource_id = curr_resource_id as u16;

        // keep reference to resource dropped attributes, which will be appended to log later
        let resource_dropped_attrs_count = if let Some(resource) = resource_logs.resource() {
            // append resource attributes
            for kv in resource.attributes() {
                resource_attrs.append_parent_id(&curr_resource_id);
                append_attribute_value(&mut resource_attrs, &kv)?;
            }
            resource.dropped_attributes_count()
        } else {
            0
        };

        let resource_schema_url = resource_logs.schema_url();

        let mut resource_log_count = 0;

        for scope_logs in resource_logs.scopes() {
            let scope = scope_logs.scope();

            let (scope_name, scope_version, scope_dropped_attributes_count) =
                if let Some(scope) = scope.as_ref() {
                    // since there is an instrumentations scope present, append the attributes
                    for kv in scope.attributes() {
                        scope_attrs.append_parent_id(&curr_scope_id);
                        append_attribute_value(&mut scope_attrs, &kv)?;
                    }

                    // keep track of scope fields, which will be appended to log later on
                    (
                        scope.name(),
                        scope.version(),
                        scope.dropped_attributes_count(),
                    )
                } else {
                    (None, None, 0)
                };

            let scope_schema_url = scope_logs.schema_url();

            let mut logs_record_iter = scope_logs.log_records();

            let mut scope_log_count = 0;

            const CHUNK_SIZE: usize = 64;
            loop {
                let mut logs_count = 0;
                let log_records_chunk: [_; CHUNK_SIZE] = std::array::from_fn(|_| {
                    if let Some(log_record) = logs_record_iter.next() {
                        logs_count += 1;
                        Some(log_record)
                    } else {
                        // if there are no more log records, return a default value
                        None
                    }
                });

                if logs_count == 0 {
                    break;
                }
                scope_log_count += logs_count;

                let log_records_slice = &log_records_chunk[..logs_count];

                // Set the log record fields for all logs in this scope
                for log_record in log_records_slice {
                    logs.append_time_unix_nano(
                        log_record
                            .as_ref()
                            .expect("LogRecord should not be None")
                            .time_unix_nano()
                            .map(|v| v as i64)
                            .unwrap_or(0),
                    );
                }
                for log_record in log_records_slice {
                    logs.append_observed_time_unix_nano(
                        log_record
                            .as_ref()
                            .expect("LogRecord should not be None")
                            .observed_time_unix_nano()
                            .map(|v| v as i64)
                            .unwrap_or(0),
                    );
                }
                logs.append_schema_url_n(scope_schema_url, logs_count);
                for log_record in log_records_slice {
                    logs.append_severity_number(
                        log_record
                            .as_ref()
                            .expect("LogRecord should not be None")
                            .severity_number(),
                    );
                }
                for log_record in log_records_slice {
                    logs.append_severity_text(
                        log_record
                            .as_ref()
                            .expect("LogRecord should not be None")
                            .severity_text(),
                    );
                }
                for log_record in log_records_slice {
                    logs.append_dropped_attributes_count(
                        log_record
                            .as_ref()
                            .expect("LogRecord should not be None")
                            .dropped_attributes_count(),
                    );
                }
                for log_record in log_records_slice {
                    logs.append_flags(
                        log_record
                            .as_ref()
                            .expect("LogRecord should not be None")
                            .flags(),
                    );
                }
                for log_record in log_records_slice {
                    logs.append_trace_id(
                        log_record
                            .as_ref()
                            .expect("LogRecord should not be None")
                            .trace_id(),
                    )?;
                }
                for log_record in log_records_slice {
                    logs.append_span_id(
                        log_record
                            .as_ref()
                            .expect("LogRecord should not be None")
                            .span_id(),
                    )?;
                }

                for log_record in log_records_slice {
                    logs.append_event_name(
                        log_record
                            .as_ref()
                            .expect("LogRecord should not be None")
                            .event_name(),
                    );
                }

                for log_record in log_records_slice {
                    if let Some(body) = log_record
                        .as_ref()
                        .expect("LogRecord should not be None")
                        .body()
                    {
                        match body.value_type() {
                            ValueType::String => {
                                logs.body
                                    .append_str(body.as_string().expect("body to be string"));
                            }
                            ValueType::Double => {
                                logs.body
                                    .append_double(body.as_double().expect("body to be double"));
                            }
                            ValueType::Int64 => {
                                logs.body
                                    .append_int(body.as_int64().expect("body to be int64"));
                            }
                            ValueType::Bool => {
                                logs.body
                                    .append_bool(body.as_bool().expect("body to be bool"));
                            }
                            ValueType::Bytes => {
                                logs.body
                                    .append_bytes(body.as_bytes().expect("body to be bytes"));
                            }
                            ValueType::Array => {
                                let mut serialized_value = vec![];
                                cbor::serialize_any_values(
                                    body.as_array().expect("body to be array"),
                                    &mut serialized_value,
                                )?;
                                logs.body.append_slice(&serialized_value);
                            }

                            ValueType::KeyValueList => {
                                let mut serialized_value = vec![];
                                cbor::serialize_kv_list(
                                    body.as_kvlist().expect("body to be kvlist"),
                                    &mut serialized_value,
                                )?;
                                logs.body.append_map(&serialized_value);
                            }
                            ValueType::Empty => {
                                logs.body.append_null();
                            }
                        }
                    } else {
                        logs.body.append_null();
                    }
                }

                for log_record in log_records_slice {
                    let mut log_attrs_count = 0;
                    for kv in log_record
                        .as_ref()
                        .expect("LogRecord should not be None")
                        .attributes()
                    {
                        log_attrs.append_parent_id(&curr_log_id);
                        log_attrs_count += 1;
                        append_attribute_value(&mut log_attrs, &kv)?;
                    }

                    if log_attrs_count > 0 {
                        logs.append_id(Some(curr_log_id));
                        curr_log_id += 1;
                    } else {
                        logs.append_id(None);
                    }
                }

                // If we didn't fill the entire array, this was the last chunk
                if logs_count < CHUNK_SIZE {
                    break;
                }
            }

            logs.scope.append_id_n(curr_scope_id, scope_log_count);
            logs.scope.append_name_n(scope_name, scope_log_count);
            logs.scope.append_version_n(scope_version, scope_log_count);
            logs.scope
                .append_dropped_attributes_count_n(scope_dropped_attributes_count, scope_log_count);

            resource_log_count += scope_log_count;
            total_log_count += scope_log_count;
            curr_scope_id = curr_scope_id
                .checked_add(1)
                .ok_or(Error::U16OverflowError)?;
        }

        logs.resource
            .append_id_n(curr_resource_id, resource_log_count);
        logs.resource
            .append_schema_url_n(resource_schema_url, resource_log_count);
        logs.resource
            .append_dropped_attributes_count_n(resource_dropped_attrs_count, resource_log_count);
    }

    // If there are no log records, return empty batch (all None record batches).
    // See: https://github.com/open-telemetry/opentelemetry-proto/issues/598
    if total_log_count == 0 {
        return Ok(OtapArrowRecords::Logs(Logs::default()));
    }

    let mut otap_batch = OtapArrowRecords::Logs(Logs::default());

    // append logs record
    otap_batch.set(ArrowPayloadType::Logs, logs.finish()?)?;

    // append log attrs record batch if there is one
    let log_attrs_rb = log_attrs.finish()?;
    if log_attrs_rb.num_rows() > 0 {
        otap_batch.set(ArrowPayloadType::LogAttrs, log_attrs_rb)?;
    }

    let resource_attrs_rb = resource_attrs.finish()?;
    if resource_attrs_rb.num_rows() > 0 {
        otap_batch.set(ArrowPayloadType::ResourceAttrs, resource_attrs_rb)?;
    }

    let scope_attrs_rb = scope_attrs.finish()?;
    if scope_attrs_rb.num_rows() > 0 {
        otap_batch.set(ArrowPayloadType::ScopeAttrs, scope_attrs_rb)?;
    }

    Ok(otap_batch)
}

/// Append a single attribute key-value pair to an [`AttributesRecordBatchBuilder`].
pub fn append_attribute_value<T, KV>(
    attribute_rb_builder: &mut AttributesRecordBatchBuilder<T>,
    kv: &KV,
) -> Result<()>
where
    T: ParentId + AttributesRecordBatchBuilderConstructorHelper,
    KV: AttributeView,
{
    let key = kv.key();
    attribute_rb_builder.append_key(key);

    if let Some(val) = kv.value() {
        match val.value_type() {
            ValueType::String => {
                attribute_rb_builder
                    .any_values_builder
                    .append_str(val.as_string().expect("value to be string"));
            }
            ValueType::Int64 => attribute_rb_builder
                .any_values_builder
                .append_int(val.as_int64().expect("value to be int64")),
            ValueType::Double => {
                attribute_rb_builder
                    .any_values_builder
                    .append_double(val.as_double().expect("value to be double"));
            }
            ValueType::Bool => {
                attribute_rb_builder
                    .any_values_builder
                    .append_bool(val.as_bool().expect("value to be bool"));
            }
            ValueType::Bytes => attribute_rb_builder
                .any_values_builder
                .append_bytes(val.as_bytes().expect("value to be bytes")),
            ValueType::Array => {
                let mut serialized_values = vec![];
                cbor::serialize_any_values(
                    val.as_array().expect("value to be array"),
                    &mut serialized_values,
                )?;
                attribute_rb_builder
                    .any_values_builder
                    .append_slice(&serialized_values)
            }
            ValueType::KeyValueList => {
                let mut serialized_value = vec![];
                cbor::serialize_kv_list(
                    val.as_kvlist().expect("value is kvlist"),
                    &mut serialized_value,
                )?;
                attribute_rb_builder
                    .any_values_builder
                    .append_map(&serialized_value);
            }
            ValueType::Empty => {
                attribute_rb_builder.any_values_builder.append_empty();
            }
        }
    } else {
        attribute_rb_builder.any_values_builder.append_empty();
    }

    Ok(())
}

// Child attributes have dictionary-encoded u32 parents. Resolve the parent once
// per data point, exemplar, event or link, without a second pass over its attributes.
fn append_child_attributes(
    attrs: &mut AttributesRecordBatchBuilder<u32>,
    parent_id: u32,
    values: impl Iterator<Item = impl AttributeView>,
) -> Result<()> {
    let mut count = 0;
    for kv in values {
        append_attribute_value(attrs, &kv)?;
        count += 1;
    }
    attrs.append_parent_id_n(&parent_id, count);
    Ok(())
}

/// A helper function to centralize handling `Exemplar` data since we use it in several places.
fn append_exemplar<View>(
    exemplar: &mut ExemplarsRecordBatchBuilder,
    exemplar_view: &View,
    curr_id: &mut u32,
    parent_id: &u32,
    attrs: &mut AttributesRecordBatchBuilder<u32>,
) -> Result<()>
where
    View: ExemplarView,
{
    exemplar.append_id(*curr_id);
    exemplar.append_parent_id(*parent_id);
    exemplar.append_time_unix_nano(exemplar_view.time_unix_nano() as i64);

    let (double, integer) = match exemplar_view.value() {
        Some(metrics::Value::Double(val)) => (Some(val), None),
        Some(metrics::Value::Integer(val)) => (None, Some(val)),
        None => (None, None),
    };
    exemplar.append_double_value(double);
    exemplar.append_int_value(integer);

    exemplar.append_span_id(exemplar_view.span_id().unwrap_or(&[0; 8]))?;
    exemplar.append_trace_id(exemplar_view.trace_id().unwrap_or(&[0; 16]))?;

    append_child_attributes(attrs, *curr_id, exemplar_view.filtered_attributes())?;

    *curr_id = curr_id.checked_add(1).ok_or(Error::U32OverflowError)?;
    Ok(())
}

/// A helper function to append ExponentialHistogramDataPoint Bucket data
fn append_ehdp_bucket<View>(view: Option<&View>, builder: &mut BucketsRecordBatchBuilder)
where
    View: BucketsView,
{
    let buckets = view.map(|v| (v.offset(), v.bucket_counts()));
    builder.append(buckets)
}

/// A helper function to centralize handling NumberDataPoint data for the Gauge and Sum cases.
fn append_ndp<View>(
    ndp: &mut NumberDataPointsRecordBatchBuilder,
    ndp_view: &View,
    curr_metric_id: &u16,
    curr_ndp_id: &mut u32,
    attrs: &mut AttributesRecordBatchBuilder<u32>,
) -> Result<()>
where
    View: NumberDataPointView,
{
    ndp.append_id(*curr_ndp_id);
    ndp.append_parent_id(*curr_metric_id);
    ndp.append_start_time_unix_nano(Some(ndp_view.start_time_unix_nano() as i64));
    ndp.append_time_unix_nano(ndp_view.time_unix_nano() as i64);
    let (double, integer) = match ndp_view.value() {
        Some(metrics::Value::Double(val)) => (Some(val), None),
        Some(metrics::Value::Integer(val)) => (None, Some(val)),
        None => (None, None),
    };
    ndp.append_double_value(double);
    ndp.append_int_value(integer);
    ndp.append_flags(ndp_view.flags().into_inner());

    append_child_attributes(attrs, *curr_ndp_id, ndp_view.attributes())?;

    *curr_ndp_id = curr_ndp_id.checked_add(1).ok_or(Error::U32OverflowError)?;
    Ok(())
}

/// Traverse the metrics structure within the MetricsView and produces an `OtapArrowRecords` for the
/// metrics data.
pub fn encode_metrics_otap_batch<T>(metrics_view: &T) -> Result<OtapArrowRecords>
where
    T: MetricsView,
{
    let mut resource_attrs = AttributesRecordBatchBuilder::<u16>::new();
    let mut scope_attrs = AttributesRecordBatchBuilder::<u16>::new();
    let mut metric_attrs = AttributesRecordBatchBuilder::<u16>::new();

    // variables for storing `NumberDataPoint` data
    let mut curr_ndp_id: u32 = 0;
    let mut ndp = NumberDataPointsRecordBatchBuilder::new();
    let mut ndp_attrs = AttributesRecordBatchBuilder::<u32>::new();
    // variables for storing `Exemplar` data associated with `NumberDataPoint`
    let mut curr_ndpe_id: u32 = 0;
    let mut ndpe = ExemplarsRecordBatchBuilder::new();
    let mut ndpe_attrs = AttributesRecordBatchBuilder::<u32>::new();

    // `HistogramDataPoints` support
    let mut curr_hdp_id: u32 = 0;
    let mut hdp = HistogramDataPointsRecordBatchBuilder::new();
    let mut hdp_attrs = AttributesRecordBatchBuilder::<u32>::new();
    // `Exemplars` associated wtih `HistogramDataPoints`
    let mut curr_hdpe_id: u32 = 0;
    let mut hdpe = ExemplarsRecordBatchBuilder::new();
    let mut hdpe_attrs = AttributesRecordBatchBuilder::<u32>::new();

    // `Summary` handling...
    let mut curr_summary_id: u32 = 0;
    let mut summary = SummaryDataPointsRecordBatchBuilder::new();
    let mut summary_attrs = AttributesRecordBatchBuilder::<u32>::new();

    // `ExponentialHistogramDataPoint` support...
    let mut curr_ehdp_id: u32 = 0;
    let mut ehdp = ExponentialHistogramDataPointsRecordBatchBuilder::new();
    let mut ehdp_attrs = AttributesRecordBatchBuilder::<u32>::new();
    // `Exemplars` associated wtih `ExponentialHistogramDataPoint`
    let mut curr_ehdpe_id: u32 = 0;
    let mut ehdpe = ExemplarsRecordBatchBuilder::new();
    let mut ehdpe_attrs = AttributesRecordBatchBuilder::<u32>::new();

    let mut metrics = MetricsRecordBatchBuilder::new();
    let mut curr_resource_id: u16 = 0;
    let mut curr_scope_id: u16 = 0;
    let mut curr_metric_id: u16 = 0;

    for resource_metric in metrics_view.resources() {
        let resource_schema_url = resource_metric.schema_url();
        let resource_dropped_attributes_count = if let Some(resource) = resource_metric.resource() {
            for kv in resource.attributes() {
                resource_attrs.append_parent_id(&curr_resource_id);
                append_attribute_value(&mut resource_attrs, &kv)?;
            }
            resource.dropped_attributes_count()
        } else {
            0
        };
        let mut resource_metric_count = 0usize;

        for scope_metric in resource_metric.scopes() {
            let scope_schema_url = scope_metric.schema_url();
            let scope = scope_metric.scope();
            let scope_name = scope.as_ref().and_then(|s| s.name());
            let scope_version = scope.as_ref().and_then(|s| s.version());
            let scope_dropped_attributes_count = scope
                .as_ref()
                .map(|s| s.dropped_attributes_count())
                .unwrap_or(0);
            if let Some(ref scope_ref) = scope {
                for kv in scope_ref.attributes() {
                    scope_attrs.append_parent_id(&curr_scope_id);
                    append_attribute_value(&mut scope_attrs, &kv)?;
                }
            }
            let mut scope_metric_count = 0usize;

            for metric in scope_metric.metrics() {
                metrics.append_id(curr_metric_id);
                let data_obj = metric.data();
                let data = data_obj.as_ref();
                // Note: `metric_type` is not optional in the OTAP schema and it is required in the
                // OTLP `Data` enum, but `Data` is optional for `Metric`, which means it might not
                // exist. Should we panic or use a different sentinel value for that case?
                metrics.append_metric_type(data.map(|data| data.value_type() as u8).unwrap_or(0));
                metrics.append_name(metric.name());
                metrics.append_description(metric.description());
                metrics.append_unit(metric.unit());

                let aggregation_temporality = data.and_then(|data| {
                    let sum = data.as_sum().map(|sum| sum.aggregation_temporality());
                    let hist = data
                        .as_histogram()
                        .map(|hist| hist.aggregation_temporality());
                    let exp = data
                        .as_exponential_histogram()
                        .map(|exp| exp.aggregation_temporality());
                    sum.or(hist).or(exp)
                });

                metrics
                    .append_aggregation_temporality(aggregation_temporality.map(|agg| agg as i32));

                let is_monotonic =
                    data.and_then(|data| data.as_sum().map(|sum| sum.is_monotonic()));
                metrics.append_is_monotonic(is_monotonic);

                for kv in metric.metadata() {
                    metric_attrs.append_parent_id(&curr_metric_id);
                    append_attribute_value(&mut metric_attrs, &kv)?;
                }

                if let Some(data) = data_obj {
                    // FIXME: is there no way to make enums play nicely with our view
                    // implementations so we can match instead of engaging in this abomination?

                    if let Some(gauge) = data.as_gauge() {
                        for ndp_view in gauge.data_points() {
                            // exemplars have to be handled first since `append_ndp` will increment
                            // `curr_ndp_id`.
                            for exemplar in ndp_view.exemplars() {
                                append_exemplar(
                                    &mut ndpe,
                                    &exemplar,
                                    &mut curr_ndpe_id,
                                    &curr_ndp_id,
                                    &mut ndpe_attrs,
                                )?;
                            }

                            append_ndp(
                                &mut ndp,
                                &ndp_view,
                                &curr_metric_id,
                                &mut curr_ndp_id,
                                &mut ndp_attrs,
                            )?;
                        }
                    } else if let Some(sum) = data.as_sum() {
                        for ndp_view in sum.data_points() {
                            // exemplars have to be handled first since `append_ndp` will increment
                            // `curr_ndp_id`.
                            for exemplar in ndp_view.exemplars() {
                                append_exemplar(
                                    &mut ndpe,
                                    &exemplar,
                                    &mut curr_ndpe_id,
                                    &curr_ndp_id,
                                    &mut ndpe_attrs,
                                )?;
                            }

                            append_ndp(
                                &mut ndp,
                                &ndp_view,
                                &curr_metric_id,
                                &mut curr_ndp_id,
                                &mut ndp_attrs,
                            )?;
                        }
                    } else if let Some(histogram) = data.as_histogram() {
                        for hdp_view in histogram.data_points() {
                            append_child_attributes(
                                &mut hdp_attrs,
                                curr_hdp_id,
                                hdp_view.attributes(),
                            )?;

                            for exemplar in hdp_view.exemplars() {
                                append_exemplar(
                                    &mut hdpe,
                                    &exemplar,
                                    &mut curr_hdpe_id,
                                    &curr_hdp_id,
                                    &mut hdpe_attrs,
                                )?;
                            }

                            hdp.append_id(curr_hdp_id);
                            hdp.append_parent_id(curr_metric_id);
                            hdp.append_start_time_unix_nano(hdp_view.start_time_unix_nano() as i64);
                            hdp.append_time_unix_nano(hdp_view.time_unix_nano() as i64);
                            hdp.append_count(hdp_view.count());
                            hdp.append_bucket_counts(hdp_view.bucket_counts());
                            hdp.append_explicit_bounds(hdp_view.explicit_bounds());
                            hdp.append_sum(hdp_view.sum());
                            hdp.append_flags(hdp_view.flags().into_inner());
                            hdp.append_min(hdp_view.min());
                            hdp.append_max(hdp_view.max());

                            curr_hdp_id =
                                curr_hdp_id.checked_add(1).ok_or(Error::U32OverflowError)?;
                        }
                    } else if let Some(exponential_histogram) = data.as_exponential_histogram() {
                        for ehdp_view in exponential_histogram.data_points() {
                            append_child_attributes(
                                &mut ehdp_attrs,
                                curr_ehdp_id,
                                ehdp_view.attributes(),
                            )?;
                            ehdp.append_id(curr_ehdp_id);
                            ehdp.append_parent_id(curr_metric_id);
                            ehdp.append_start_time_unix_nano(
                                ehdp_view.start_time_unix_nano() as i64
                            );
                            ehdp.append_time_unix_nano(ehdp_view.time_unix_nano() as i64);
                            ehdp.append_count(ehdp_view.count());
                            ehdp.append_sum(ehdp_view.sum());
                            ehdp.append_scale(ehdp_view.scale());
                            ehdp.append_zero_count(ehdp_view.zero_count());
                            ehdp.append_flags(ehdp_view.flags().into_inner());
                            ehdp.append_min(ehdp_view.min());
                            ehdp.append_max(ehdp_view.max());
                            ehdp.append_zero_threshold(ehdp_view.zero_threshold());

                            for exemplar in ehdp_view.exemplars() {
                                append_exemplar(
                                    &mut ehdpe,
                                    &exemplar,
                                    &mut curr_ehdpe_id,
                                    &curr_ehdp_id,
                                    &mut ehdpe_attrs,
                                )?;
                            }
                            append_ehdp_bucket(ehdp_view.positive().as_ref(), &mut ehdp.positive);
                            append_ehdp_bucket(ehdp_view.negative().as_ref(), &mut ehdp.negative);

                            curr_ehdp_id =
                                curr_ehdp_id.checked_add(1).ok_or(Error::U32OverflowError)?;
                        }
                    } else if let Some(summary_view) = data.as_summary() {
                        for sdp_view in summary_view.data_points() {
                            append_child_attributes(
                                &mut summary_attrs,
                                curr_summary_id,
                                sdp_view.attributes(),
                            )?;

                            summary.append_id(curr_summary_id);
                            summary.append_parent_id(curr_metric_id);
                            summary.append_start_time_unix_nano(sdp_view.start_time_unix_nano() as i64);
                            summary.append_time_unix_nano(sdp_view.time_unix_nano() as i64);
                            summary.append_count(sdp_view.count());
                            summary.append_sum(sdp_view.sum());
                            summary.append_flags(sdp_view.flags().into_inner());

                            summary.quantile_values.append(
                                sdp_view
                                    .quantile_values()
                                    .map(|qv| (qv.quantile(), qv.value())),
                            );

                            curr_summary_id = curr_summary_id
                                .checked_add(1)
                                .ok_or(Error::U32OverflowError)?;
                        }
                    }
                }

                scope_metric_count += 1;
                curr_metric_id = curr_metric_id
                    .checked_add(1)
                    .ok_or(Error::U16OverflowError)?;
            }

            // Builders are independent, so scope columns can be appended in bulk after the
            // single pass over this scope's metrics.
            metrics.append_scope_schema_url_n(scope_schema_url, scope_metric_count);
            metrics.scope.append_id_n(curr_scope_id, scope_metric_count);
            metrics.scope.append_name_n(scope_name, scope_metric_count);
            metrics
                .scope
                .append_version_n(scope_version, scope_metric_count);
            metrics.scope.append_dropped_attributes_count_n(
                scope_dropped_attributes_count,
                scope_metric_count,
            );
            resource_metric_count += scope_metric_count;

            curr_scope_id = curr_scope_id
                .checked_add(1)
                .ok_or(Error::U16OverflowError)?;
        }

        metrics
            .resource
            .append_schema_url_n(resource_schema_url, resource_metric_count);
        metrics
            .resource
            .append_id_n(curr_resource_id, resource_metric_count);
        metrics.resource.append_dropped_attributes_count_n(
            resource_dropped_attributes_count,
            resource_metric_count,
        );

        curr_resource_id = curr_resource_id
            .checked_add(1)
            .ok_or(Error::U16OverflowError)?;
    }

    // If there are no metrics, return empty batch (all None record batches).
    // See: https://github.com/open-telemetry/opentelemetry-proto/issues/598
    if curr_metric_id == 0 {
        return Ok(OtapArrowRecords::Metrics(Metrics::default()));
    }

    let mut otap_batch = OtapArrowRecords::Metrics(Metrics::default());
    // Note: `pairs` has 18 elements but `Metrics.batches` has 19; the extra one represents
    // `MultivariateMetrics` which we're not implementing.
    let pairs = [
        (metrics.finish()?, ArrowPayloadType::UnivariateMetrics),
        (metric_attrs.finish()?, ArrowPayloadType::MetricAttrs),
        (resource_attrs.finish()?, ArrowPayloadType::ResourceAttrs),
        (scope_attrs.finish()?, ArrowPayloadType::ScopeAttrs),
        (ndp.finish()?, ArrowPayloadType::NumberDataPoints),
        (ndp_attrs.finish()?, ArrowPayloadType::NumberDpAttrs),
        (ndpe.finish()?, ArrowPayloadType::NumberDpExemplars),
        (
            ndpe_attrs.finish()?,
            ArrowPayloadType::NumberDpExemplarAttrs,
        ),
        (hdp.finish()?, ArrowPayloadType::HistogramDataPoints),
        (hdp_attrs.finish()?, ArrowPayloadType::HistogramDpAttrs),
        (hdpe.finish()?, ArrowPayloadType::HistogramDpExemplars),
        (
            hdpe_attrs.finish()?,
            ArrowPayloadType::HistogramDpExemplarAttrs,
        ),
        (ehdp.finish()?, ArrowPayloadType::ExpHistogramDataPoints),
        (ehdp_attrs.finish()?, ArrowPayloadType::ExpHistogramDpAttrs),
        (ehdpe.finish()?, ArrowPayloadType::ExpHistogramDpExemplars),
        (
            ehdpe_attrs.finish()?,
            ArrowPayloadType::ExpHistogramDpExemplarAttrs,
        ),
        (summary.finish()?, ArrowPayloadType::SummaryDataPoints),
        (summary_attrs.finish()?, ArrowPayloadType::SummaryDpAttrs),
    ];
    for (rb, payload_type) in pairs {
        if rb.num_rows() > 0 {
            otap_batch.set(payload_type, rb)?;
        }
    }

    Ok(otap_batch)
}

#[cfg(test)]
mod test {
    use crate::schema::UTC_TIME_ZONE;
    use std::sync::Arc;

    use super::*;

    use crate::arrays::StringArrayAccessor;
    use arrow::array::{
        Array, ArrayRef, ArrowPrimitiveType, BinaryArray, BooleanArray, DictionaryArray,
        DurationNanosecondArray, FixedSizeBinaryArray, Float64Array, Int32Array, Int64Array,
        ListArray, ListBuilder, PrimitiveBuilder, RecordBatch, StringArray, StructArray,
        StructBuilder, TimestampNanosecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
    };
    use arrow::buffer::NullBuffer;
    use arrow::datatypes::{
        DataType, Field, Fields, Float64Type, Schema, TimeUnit, UInt8Type, UInt16Type, UInt64Type,
    };

    use crate::otlp::ProtoBuffer;
    use crate::otlp::attributes::AttributeValueType;
    use crate::otlp::attributes::cbor::proto_encode_cbor_bytes;
    use crate::otlp::metrics::MetricType;
    use crate::proto::opentelemetry::common::v1::{
        AnyValue, ArrayValue, InstrumentationScope, KeyValue, KeyValueList, any_value,
    };
    use crate::proto::opentelemetry::logs::v1::{
        LogRecord, LogRecordFlags, LogsData, ResourceLogs, ScopeLogs, SeverityNumber,
    };
    use crate::proto::opentelemetry::resource::v1::Resource;
    use crate::proto::opentelemetry::trace::v1::SpanFlags;
    use crate::proto::opentelemetry::trace::v1::{
        ResourceSpans, ScopeSpans, Span, Status, TracesData,
        span::{Event, Link, SpanKind},
        status::StatusCode,
    };
    use crate::schema::{FieldExt, SpanId, TraceId, consts, no_nulls};
    use crate::views::otlp::bytes::logs::RawLogsData;
    use crate::views::otlp::bytes::traces::RawTraceData;
    use pretty_assertions::assert_eq;
    use prost::Message;

    #[test]
    fn test_metrics_round_trip() {
        use crate::proto::opentelemetry::metrics::v1::{
            Exemplar, ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram,
            HistogramDataPoint, Metric, MetricsData, NumberDataPoint, ResourceMetrics,
            ScopeMetrics, Sum, Summary, SummaryDataPoint,
            exponential_histogram_data_point::Buckets, summary_data_point::ValueAtQuantile,
        };

        let a_trace_id: TraceId = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let a_span_id: SpanId = [17, 18, 19, 20, 21, 22, 23, 24];

        let metrics_data = MetricsData::new(vec![ResourceMetrics::new(
            Resource::build()
                .attributes(vec![KeyValue::new(
                    "resource_attr1",
                    AnyValue::new_string("resource_val"),
                )])
                .dropped_attributes_count(99u32)
                .finish(),
            vec![{
                ScopeMetrics::new(
                    InstrumentationScope::build()
                        .name("library")
                        .version("scopev1")
                        .attributes(vec![KeyValue::new(
                            "scope_attr1",
                            AnyValue::new_string("scope_val1"),
                        )])
                        .dropped_attributes_count(17u32)
                        .finish(),
                    vec![
                        Metric::build()
                            .name("gauge name")
                            .data_gauge(Gauge::new(vec![
                                NumberDataPoint::build()
                                    .time_unix_nano(123u64)
                                    .value_double(std::f64::consts::PI)
                                    .attributes(vec![KeyValue::new(
                                        "gauge_attr1",
                                        AnyValue::new_string("gauge_val"),
                                    )])
                                    .start_time_unix_nano(456u64)
                                    .exemplars(vec![
                                        Exemplar::build()
                                            .time_unix_nano(678u64)
                                            .value_int(234i64)
                                            .filtered_attributes(vec![KeyValue::new(
                                                "exemplar_attr",
                                                AnyValue::new_string("exemplar_val"),
                                            )])
                                            .span_id(a_span_id)
                                            .trace_id(a_trace_id)
                                            .finish(),
                                    ])
                                    .flags(1u32)
                                    .finish(),
                            ]))
                            .description("here's a description")
                            .unit("a unit")
                            .metadata(vec![KeyValue::new(
                                "metric_attr",
                                AnyValue::new_string("metric_val"),
                            )])
                            .finish(),
                        Metric::build()
                            .name("sum name")
                            .data_sum(Sum::new(
                                2,
                                false,
                                vec![
                                    NumberDataPoint::build()
                                        .time_unix_nano(34u64)
                                        .value_int(47i64)
                                        .exemplars(vec![
                                            Exemplar::build()
                                                .time_unix_nano(11u64)
                                                .value_double(22.5)
                                                .filtered_attributes(vec![KeyValue::new(
                                                    "exemplar_attr2",
                                                    AnyValue::new_string("exemplar_val2"),
                                                )])
                                                .span_id(a_span_id)
                                                .trace_id(a_trace_id)
                                                .finish(),
                                        ])
                                        .finish(),
                                ],
                            ))
                            .finish(),
                        Metric::build()
                            .name("a summary")
                            .data_summary(Summary::new(vec![
                                SummaryDataPoint::build()
                                    .time_unix_nano(765u64)
                                    .quantile_values(vec![
                                        ValueAtQuantile::new(0., 123.),
                                        ValueAtQuantile::new(0.5, 29.),
                                    ])
                                    .attributes(vec![KeyValue::new(
                                        "summary_attr",
                                        AnyValue::new_string("summary_val"),
                                    )])
                                    .start_time_unix_nano(543u64)
                                    .count(23u64)
                                    .sum(34.0)
                                    .flags(2u32)
                                    .finish(),
                            ]))
                            .finish(),
                        Metric::build()
                            .name("a histogram")
                            .data_histogram(Histogram::new(
                                1,
                                vec![
                                    HistogramDataPoint::build()
                                        .time_unix_nano(567u64)
                                        .bucket_counts(vec![3, 4, 5])
                                        .explicit_bounds(vec![5.0, 6.0, 7.0])
                                        .attributes(vec![KeyValue::new(
                                            "hist_attr",
                                            AnyValue::new_string("hist_val"),
                                        )])
                                        .start_time_unix_nano(23u64)
                                        .count(9u64)
                                        .sum(8)
                                        .exemplars(vec![
                                            Exemplar::build()
                                                .time_unix_nano(678u64)
                                                .value_int(235i64)
                                                .filtered_attributes(vec![KeyValue::new(
                                                    "hist_exemplar_attr",
                                                    AnyValue::new_string("hist_exemplar_val"),
                                                )])
                                                .span_id(a_span_id)
                                                .trace_id(a_trace_id)
                                                .finish(),
                                            Exemplar::build()
                                                .time_unix_nano(678u64)
                                                .value_double(235.)
                                                .span_id(a_span_id)
                                                .trace_id(a_trace_id)
                                                .finish(),
                                        ])
                                        .flags(1u32)
                                        .min(1.)
                                        .max(2.)
                                        .finish(),
                                ],
                            ))
                            .finish(),
                        Metric::build()
                            .name("exp hist")
                            .data_exponential_histogram(ExponentialHistogram::new(
                                3,
                                vec![
                                    ExponentialHistogramDataPoint::build()
                                        .time_unix_nano(345u64)
                                        .scale(67)
                                        .positive(Buckets::new(2, vec![34, 45, 67]))
                                        .attributes(vec![KeyValue::new(
                                            "exp_hist_attr",
                                            AnyValue::new_string("exp_hist_val"),
                                        )])
                                        .start_time_unix_nano(234u64)
                                        .count(9999u64)
                                        .sum(123.)
                                        .zero_count(7u64)
                                        .exemplars(vec![
                                            Exemplar::build()
                                                .time_unix_nano(678u64)
                                                .value_int(235i64)
                                                .filtered_attributes(vec![KeyValue::new(
                                                    "exp_hist_exemplar_attr",
                                                    AnyValue::new_string("exp_hist_exemplar_val"),
                                                )])
                                                .span_id(a_span_id)
                                                .trace_id(a_trace_id)
                                                .finish(),
                                            Exemplar::build()
                                                .time_unix_nano(678u64)
                                                .value_double(235.)
                                                .span_id(a_span_id)
                                                .trace_id(a_trace_id)
                                                .finish(),
                                        ])
                                        .flags(5u32)
                                        .min(4.)
                                        .max(44.)
                                        .zero_threshold(-1.1)
                                        .finish(),
                                ],
                            ))
                            .finish(),
                    ],
                )
                .set_schema_url("another url")
            }],
        )]);
        let otap_batch = encode_metrics_otap_batch(&metrics_data).unwrap();
        let metrics = otap_batch.get(ArrowPayloadType::UnivariateMetrics).unwrap();
        let expected_metrics_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "resource",
                    DataType::Struct(
                        vec![
                            Field::new("id", DataType::UInt16, true).with_plain_encoding(),
                            Field::new("dropped_attributes_count", DataType::UInt32, true),
                        ]
                        .into(),
                    ),
                    true,
                ),
                Field::new(
                    "scope",
                    DataType::Struct(
                        vec![
                            Field::new("id", DataType::UInt16, true).with_plain_encoding(),
                            Field::new(
                                "name",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                            Field::new(
                                "version",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                            Field::new("dropped_attributes_count", DataType::UInt32, true),
                        ]
                        .into(),
                    ),
                    true,
                ),
                Field::new(
                    "schema_url",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("metric_type", DataType::UInt8, false),
                Field::new(
                    "name",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new(
                    "description",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new(
                    "unit",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new(
                    "aggregation_temporality",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Int32)),
                    true,
                ),
            ])),
            vec![
                // id
                Arc::new(UInt16Array::from_iter(vec![0, 1, 2, 3, 4])),
                // resource
                Arc::new(StructArray::from(vec![
                    (
                        Arc::new(Field::new("id", DataType::UInt16, true).with_plain_encoding()),
                        // resource.id
                        Arc::new(UInt16Array::from(vec![0; 5])) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "dropped_attributes_count",
                            DataType::UInt32,
                            true,
                        )),
                        // resource.dropped_attributes.count
                        Arc::new(UInt32Array::from(vec![99; 5])) as ArrayRef,
                    ),
                ])),
                // scope
                Arc::new(StructArray::from(vec![
                    (
                        Arc::new(Field::new("id", DataType::UInt16, true).with_plain_encoding()),
                        // scope.id
                        Arc::new(UInt16Array::from(vec![0; 5])) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "name",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        // scope.name
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0; 5]),
                            Arc::new(StringArray::from(vec!["library"])),
                        )) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "version",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        // scope.version
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0; 5]),
                            Arc::new(StringArray::from(vec!["scopev1"])),
                        )) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "dropped_attributes_count",
                            DataType::UInt32,
                            true,
                        )),
                        // scope.dropped_attributes.count
                        Arc::new(UInt32Array::from(vec![17; 5])) as ArrayRef,
                    ),
                ])) as ArrayRef,
                // scope_schema_url
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0; 5]),
                    Arc::new(StringArray::from_iter_values(vec!["another url"])),
                )),
                // metric_type
                Arc::new(UInt8Array::from_iter(
                    [
                        MetricType::Gauge,
                        MetricType::Sum,
                        MetricType::Summary,
                        MetricType::Histogram,
                        MetricType::ExponentialHistogram,
                    ]
                    .iter()
                    .map(|i| *i as u8),
                )),
                // name
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0, 1, 2, 3, 4]),
                    Arc::new(StringArray::from_iter_values(vec![
                        "gauge name",
                        "sum name",
                        "a summary",
                        "a histogram",
                        "exp hist",
                    ])),
                )),
                // description
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0, 1, 1, 1, 1]),
                    Arc::new(StringArray::from_iter_values(vec![
                        "here's a description",
                        "",
                    ])),
                )),
                // unit
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0, 1, 1, 1, 1]),
                    Arc::new(StringArray::from_iter_values(vec!["a unit", ""])),
                )),
                // aggregation_temporality
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![None, Some(0), None, Some(1), Some(2)]),
                    Arc::new(Int32Array::from_iter(vec![2, 1, 0])),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(metrics, &expected_metrics_batch);
        assert_eq!(metrics, &expected_metrics_batch);

        let resource_attrs = otap_batch.get(ArrowPayloadType::ResourceAttrs).unwrap();
        let expected_resource_attrs_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                // parent_id
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                // key
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["resource_attr1"])),
                )),
                // type
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                // str
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["resource_val"])),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(resource_attrs, &expected_resource_attrs_batch);
        assert_eq!(resource_attrs, &expected_resource_attrs_batch);

        let scope_attrs = otap_batch.get(ArrowPayloadType::ScopeAttrs).unwrap();
        let expected_scope_attrs_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                // parent_id
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                // key
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["scope_attr1"])),
                )),
                // type
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                // str
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["scope_val1"])),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(scope_attrs, &expected_scope_attrs_batch);
        assert_eq!(scope_attrs, &expected_scope_attrs_batch);

        let metric_attrs = otap_batch.get(ArrowPayloadType::MetricAttrs).unwrap();
        let expected_metric_attrs_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                // parent_id
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                // key
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["metric_attr"])),
                )),
                // type
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                // str
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["metric_val"])),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(metric_attrs, &expected_metric_attrs_batch);
        assert_eq!(metric_attrs, &expected_metric_attrs_batch);

        let ndp = otap_batch.get(ArrowPayloadType::NumberDataPoints).unwrap();
        let expected_ndp_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt32, false).with_plain_encoding(),
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "start_time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    true,
                ),
                Field::new(
                    "time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new("int_value", DataType::Int64, true),
                Field::new("double_value", DataType::Float64, true),
                Field::new("flags", DataType::UInt32, false),
            ])),
            vec![
                // id
                Arc::new(UInt32Array::from_iter(vec![0, 1])),
                // parent_id
                Arc::new(UInt16Array::from_iter(vec![0, 1])),
                // start_time_unix_nano
                Arc::new(
                    TimestampNanosecondArray::from(vec![Some(456), Some(0)])
                        .with_timezone(UTC_TIME_ZONE),
                ),
                // time_unix_nano
                Arc::new(
                    TimestampNanosecondArray::from(vec![123, 34]).with_timezone(UTC_TIME_ZONE),
                ),
                // int_value
                Arc::new(Int64Array::from_iter(vec![None, Some(47)])),
                // double_value
                Arc::new(Float64Array::from_iter(vec![
                    Some(std::f64::consts::PI),
                    None,
                ])),
                // flags
                Arc::new(UInt32Array::from_iter(vec![1, 0])),
            ],
        )
        .unwrap();
        compare_record_batches(ndp, &expected_ndp_batch);
        assert_eq!(ndp, &expected_ndp_batch);

        let ndpa = otap_batch.get(ArrowPayloadType::NumberDpAttrs).unwrap();
        let expected_ndpa_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    "parent_id",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                    false,
                )
                .with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                // parent_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(UInt32Array::from_iter_values(vec![0])),
                )),
                // key
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["gauge_attr1"])),
                )),
                // type
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                // str
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["gauge_val"])),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(ndpa, &expected_ndpa_batch);
        assert_eq!(ndpa, &expected_ndpa_batch);

        let ndpe = otap_batch.get(ArrowPayloadType::NumberDpExemplars).unwrap();
        let expected_ndpe_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt32, false).with_plain_encoding(),
                Field::new("parent_id", DataType::UInt32, false).with_plain_encoding(),
                Field::new(
                    "time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new("int_value", DataType::Int64, true),
                Field::new("double_value", DataType::Float64, true),
                Field::new(
                    "span_id",
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::FixedSizeBinary(8)),
                    ),
                    false,
                ),
                Field::new(
                    "trace_id",
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::FixedSizeBinary(16)),
                    ),
                    false,
                ),
            ])),
            vec![
                // id
                Arc::new(UInt32Array::from_iter(vec![0, 1])),
                // parent_id
                Arc::new(UInt32Array::from_iter(vec![0, 1])),
                // time_unix_nano
                Arc::new(
                    TimestampNanosecondArray::from(vec![678, 11]).with_timezone(UTC_TIME_ZONE),
                ),
                // int_value
                Arc::new(Int64Array::from_iter(vec![Some(234), None])),
                // double_value
                Arc::new(Float64Array::from_iter(vec![None, Some(22.5)])),
                // span_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0, 0]),
                    Arc::new(
                        FixedSizeBinaryArray::try_from_iter(std::iter::once(a_span_id.to_vec()))
                            .unwrap(),
                    ),
                )),
                // trace_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0, 0]),
                    Arc::new(
                        FixedSizeBinaryArray::try_from_iter(std::iter::once(a_trace_id.to_vec()))
                            .unwrap(),
                    ),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(ndpe, &expected_ndpe_batch);
        assert_eq!(ndpe, &expected_ndpe_batch);

        let ndpea = otap_batch
            .get(ArrowPayloadType::NumberDpExemplarAttrs)
            .unwrap();
        let expected_ndpea_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    "parent_id",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                    false,
                )
                .with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                // parent_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0, 1]),
                    Arc::new(UInt32Array::from_iter_values(vec![0, 1])),
                )),
                // key
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0, 1]),
                    Arc::new(StringArray::from_iter_values(vec![
                        "exemplar_attr",
                        "exemplar_attr2",
                    ])),
                )),
                // type
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str
                        as u8;
                    2
                ])),
                // str
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0, 1]),
                    Arc::new(StringArray::from_iter_values(vec![
                        "exemplar_val",
                        "exemplar_val2",
                    ])),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(ndpea, &expected_ndpea_batch);
        assert_eq!(ndpea, &expected_ndpea_batch);

        let sdp = otap_batch.get(ArrowPayloadType::SummaryDataPoints).unwrap();
        let expected_sdp_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt32, false).with_plain_encoding(),
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "start_time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    "time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new("count", DataType::UInt64, false),
                Field::new("sum", DataType::Float64, false),
                Field::new(
                    "quantile",
                    DataType::List(Arc::new(Field::new(
                        "item",
                        DataType::Struct(Fields::from(vec![
                            Field::new("quantile", DataType::Float64, false),
                            Field::new("value", DataType::Float64, false),
                        ])),
                        true,
                    ))),
                    false,
                ),
                Field::new("flags", DataType::UInt32, false),
            ])),
            vec![
                // id
                Arc::new(UInt32Array::from_iter(vec![0])),
                // parent_id
                Arc::new(UInt16Array::from_iter(vec![2])),
                // start_time_unix_nano
                Arc::new(TimestampNanosecondArray::from(vec![543]).with_timezone(UTC_TIME_ZONE)),
                // time_unix_nano
                Arc::new(TimestampNanosecondArray::from(vec![765]).with_timezone(UTC_TIME_ZONE)),
                // count
                Arc::new(UInt64Array::from_iter(vec![23])),
                // sum
                Arc::new(Float64Array::from_iter(vec![34.0])),
                // quantile
                Arc::new(make_quantile_value_list(&[0., 0.5], &[123., 29.])),
                // flags
                Arc::new(UInt32Array::from_iter(vec![2])),
            ],
        )
        .unwrap();
        compare_record_batches(sdp, &expected_sdp_batch);
        assert_eq!(sdp, &expected_sdp_batch);

        let sdpa = otap_batch.get(ArrowPayloadType::SummaryDpAttrs).unwrap();
        let expected_sdpa_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    "parent_id",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                    false,
                )
                .with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                // parent_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(UInt32Array::from_iter_values(vec![0])),
                )),
                // key
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["summary_attr"])),
                )),
                // type
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                // str
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["summary_val"])),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(sdpa, &expected_sdpa_batch);
        assert_eq!(sdpa, &expected_sdpa_batch);

        let hdp = otap_batch
            .get(ArrowPayloadType::HistogramDataPoints)
            .unwrap();
        let expected_hdp_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt32, false).with_plain_encoding(),
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "start_time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    "time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new("count", DataType::UInt64, false),
                Field::new_list(
                    "bucket_counts",
                    Field::new_list_field(DataType::UInt64, false),
                    false,
                ),
                Field::new_list(
                    "explicit_bounds",
                    Field::new_list_field(DataType::Float64, false),
                    false,
                ),
                Field::new("sum", DataType::Float64, true),
                Field::new("flags", DataType::UInt32, false),
                Field::new("min", DataType::Float64, true),
                Field::new("max", DataType::Float64, true),
            ])),
            vec![
                // id
                Arc::new(UInt32Array::from_iter(vec![0])),
                // parent_id
                Arc::new(UInt16Array::from_iter(vec![3])),
                // start_time_unix_nano
                Arc::new(TimestampNanosecondArray::from(vec![23]).with_timezone(UTC_TIME_ZONE)),
                // time_unix_nano
                Arc::new(TimestampNanosecondArray::from(vec![567]).with_timezone(UTC_TIME_ZONE)),
                // count
                Arc::new(UInt64Array::from_iter(vec![9])),
                // bucket_counts
                make_list_of_primitives::<UInt64Type>(&[3, 4, 5]),
                // explicit_bounds
                make_list_of_primitives::<Float64Type>(&[5., 6., 7.]),
                // sum
                Arc::new(Float64Array::from_iter(vec![Some(8.0)])),
                // flags
                Arc::new(UInt32Array::from_iter(vec![1])),
                // min
                Arc::new(Float64Array::from_iter(vec![Some(1.0)])),
                // max
                Arc::new(Float64Array::from_iter(vec![Some(2.0)])),
            ],
        )
        .unwrap();
        compare_record_batches(hdp, &expected_hdp_batch);
        assert_eq!(hdp, &expected_hdp_batch);

        let hdpa = otap_batch.get(ArrowPayloadType::HistogramDpAttrs).unwrap();
        let expected_hdpa_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    "parent_id",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                    false,
                )
                .with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                // parent_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(UInt32Array::from_iter_values(vec![0])),
                )),
                // key
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["hist_attr"])),
                )),
                // type
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                // str
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["hist_val"])),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(hdpa, &expected_hdpa_batch);
        assert_eq!(hdpa, &expected_hdpa_batch);

        let hdpe = otap_batch
            .get(ArrowPayloadType::HistogramDpExemplars)
            .unwrap();
        let expected_hdpe_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt32, false).with_plain_encoding(),
                Field::new("parent_id", DataType::UInt32, false).with_plain_encoding(),
                Field::new(
                    "time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new("int_value", DataType::Int64, true),
                Field::new("double_value", DataType::Float64, true),
                Field::new(
                    "span_id",
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::FixedSizeBinary(8)),
                    ),
                    false,
                ),
                Field::new(
                    "trace_id",
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::FixedSizeBinary(16)),
                    ),
                    false,
                ),
            ])),
            vec![
                // id
                Arc::new(UInt32Array::from_iter(vec![0, 1])),
                // parent_id
                Arc::new(UInt32Array::from_iter(vec![0, 0])),
                // time_unix_nano
                Arc::new(
                    TimestampNanosecondArray::from(vec![678, 678]).with_timezone(UTC_TIME_ZONE),
                ),
                // int_value
                Arc::new(Int64Array::from_iter(vec![Some(235), None])),
                // double_value
                Arc::new(Float64Array::from_iter(vec![None, Some(235.)])),
                // span_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0, 0]),
                    Arc::new(
                        FixedSizeBinaryArray::try_from_iter(std::iter::once(a_span_id.to_vec()))
                            .unwrap(),
                    ),
                )),
                // trace_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0, 0]),
                    Arc::new(
                        FixedSizeBinaryArray::try_from_iter(std::iter::once(a_trace_id.to_vec()))
                            .unwrap(),
                    ),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(hdpe, &expected_hdpe_batch);
        assert_eq!(hdpe, &expected_hdpe_batch);

        let hdpea = otap_batch
            .get(ArrowPayloadType::HistogramDpExemplarAttrs)
            .unwrap();
        let expected_hdpea_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    "parent_id",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                    false,
                )
                .with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                // parent_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(UInt32Array::from_iter_values(vec![0])),
                )),
                // key
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["hist_exemplar_attr"])),
                )),
                // type
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                // str
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["hist_exemplar_val"])),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(hdpea, &expected_hdpea_batch);
        assert_eq!(hdpea, &expected_hdpea_batch);

        let edp = otap_batch
            .get(ArrowPayloadType::ExpHistogramDataPoints)
            .unwrap();
        let expected_edp_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt32, false).with_plain_encoding(),
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "start_time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    "time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new("count", DataType::UInt64, false),
                Field::new("sum", DataType::Float64, true),
                Field::new("scale", DataType::Int32, false),
                Field::new("zero_count", DataType::UInt64, false),
                Field::new(
                    "positive",
                    DataType::Struct(Fields::from(vec![
                        Field::new("offset", DataType::Int32, false),
                        Field::new(
                            "bucket_counts",
                            DataType::List(Arc::new(Field::new("item", DataType::UInt64, false))),
                            false,
                        ),
                    ])),
                    false,
                ),
                Field::new(
                    "negative",
                    DataType::Struct(Fields::from(vec![
                        Field::new("offset", DataType::Int32, false),
                        Field::new(
                            "bucket_counts",
                            DataType::List(Arc::new(Field::new("item", DataType::UInt64, false))),
                            false,
                        ),
                    ])),
                    false,
                ),
                Field::new("flags", DataType::UInt32, false),
                Field::new("min", DataType::Float64, true),
                Field::new("max", DataType::Float64, true),
                Field::new("zero_threshold", DataType::Float64, true),
            ])),
            vec![
                // id
                Arc::new(UInt32Array::from_iter(vec![0])),
                // parent_id
                Arc::new(UInt16Array::from_iter(vec![4])),
                // start_time_unix_nano
                Arc::new(TimestampNanosecondArray::from(vec![234]).with_timezone(UTC_TIME_ZONE)),
                // time_unix_nano
                Arc::new(TimestampNanosecondArray::from(vec![345]).with_timezone(UTC_TIME_ZONE)),
                // count
                Arc::new(UInt64Array::from_iter(vec![9999])),
                // sum
                Arc::new(Float64Array::from_iter(vec![Some(123.0)])),
                // scale
                Arc::new(Int32Array::from_iter(vec![67])),
                // zero_count
                Arc::new(UInt64Array::from_iter(vec![7])),
                // positive
                make_bucket(Some((2, &[34, 45, 67]))),
                // negative
                make_bucket(None),
                // flags
                Arc::new(UInt32Array::from_iter(vec![5])),
                // min
                Arc::new(Float64Array::from_iter(vec![Some(4.0)])),
                // max
                Arc::new(Float64Array::from_iter(vec![Some(44.0)])),
                // zero threshold
                Arc::new(Float64Array::from_iter(vec![Some(-1.1)])),
            ],
        )
        .unwrap();
        compare_record_batches(edp, &expected_edp_batch);
        assert_eq!(edp, &expected_edp_batch);

        let edpa = otap_batch
            .get(ArrowPayloadType::ExpHistogramDpAttrs)
            .unwrap();
        let expected_edpa_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    "parent_id",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                    false,
                )
                .with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                // parent_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(UInt32Array::from_iter_values(vec![0])),
                )),
                // key
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["exp_hist_attr"])),
                )),
                // type
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                // str
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["exp_hist_val"])),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(edpa, &expected_edpa_batch);
        assert_eq!(edpa, &expected_edpa_batch);

        let edpe = otap_batch
            .get(ArrowPayloadType::ExpHistogramDpExemplars)
            .unwrap();
        let expected_edpe_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt32, false).with_plain_encoding(),
                Field::new("parent_id", DataType::UInt32, false).with_plain_encoding(),
                Field::new(
                    "time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new("int_value", DataType::Int64, true),
                Field::new("double_value", DataType::Float64, true),
                Field::new(
                    "span_id",
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::FixedSizeBinary(8)),
                    ),
                    false,
                ),
                Field::new(
                    "trace_id",
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::FixedSizeBinary(16)),
                    ),
                    false,
                ),
            ])),
            vec![
                // id
                Arc::new(UInt32Array::from_iter(vec![0, 1])),
                // parent_id
                Arc::new(UInt32Array::from_iter(vec![0, 0])),
                // time_unix_nano
                Arc::new(
                    TimestampNanosecondArray::from(vec![678, 678]).with_timezone(UTC_TIME_ZONE),
                ),
                // int_value
                Arc::new(Int64Array::from_iter(vec![Some(235), None])),
                // double_value
                Arc::new(Float64Array::from_iter(vec![None, Some(235.)])),
                // span_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0, 0]),
                    Arc::new(
                        FixedSizeBinaryArray::try_from_iter(std::iter::once(a_span_id.to_vec()))
                            .unwrap(),
                    ),
                )),
                // trace_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0, 0]),
                    Arc::new(
                        FixedSizeBinaryArray::try_from_iter(std::iter::once(a_trace_id.to_vec()))
                            .unwrap(),
                    ),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(edpe, &expected_edpe_batch);
        assert_eq!(edpe, &expected_edpe_batch);

        let edpea = otap_batch
            .get(ArrowPayloadType::ExpHistogramDpExemplarAttrs)
            .unwrap();
        let expected_edpea_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    "parent_id",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                    false,
                )
                .with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                // parent_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(UInt32Array::from_iter_values(vec![0])),
                )),
                // key
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec![
                        "exp_hist_exemplar_attr",
                    ])),
                )),
                // type
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                // str
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["exp_hist_exemplar_val"])),
                )),
            ],
        )
        .unwrap();
        compare_record_batches(edpea, &expected_edpea_batch);
        assert_eq!(edpea, &expected_edpea_batch);
    }

    fn make_bucket(offset_counts: Option<(i32, &[u64])>) -> Arc<dyn Array> {
        let (offset, counts) = offset_counts.unwrap_or((0, &[]));
        let offset = Int32Array::from_value(offset, 1);
        let mut counts_builder: ListBuilder<PrimitiveBuilder<UInt64Type>> =
            ListBuilder::new(PrimitiveBuilder::new());
        counts_builder.append_value(counts.iter().copied().map(Some));

        Arc::new(StructArray::new(
            Fields::from(vec![
                Field::new("offset", DataType::Int32, false),
                Field::new(
                    "bucket_counts",
                    DataType::List(Arc::new(Field::new("item", DataType::UInt64, false))),
                    false,
                ),
            ]),
            vec![
                Arc::new(offset),
                Arc::new(no_nulls(counts_builder.finish())),
            ],
            None,
        ))
    }

    fn make_list_of_primitives<ArrowType>(data: &[ArrowType::Native]) -> Arc<dyn Array>
    where
        ArrowType: ArrowPrimitiveType,
    {
        let mut builder: ListBuilder<PrimitiveBuilder<ArrowType>> =
            ListBuilder::new(PrimitiveBuilder::new());
        builder.append_value(data.iter().copied().map(Some));
        Arc::new(no_nulls(builder.finish()))
    }

    /// A tiny helper function to deal with the messiness of ListOf(StructOf()) construction; it
    /// generates a single list.
    fn make_quantile_value_list(quantiles: &[f64], values: &[f64]) -> ListArray {
        let mut lists = ListBuilder::new(StructBuilder::from_fields(
            vec![
                Field::new(consts::SUMMARY_QUANTILE, DataType::Float64, false),
                Field::new(consts::SUMMARY_VALUE, DataType::Float64, false),
            ],
            2,
        ));

        let builder = lists.values();
        let (left, right) = builder.field_builders_mut().split_at_mut(1);
        let quantile_builder: &mut PrimitiveBuilder<Float64Type> = left
            .get_mut(0)
            .unwrap()
            .as_any_mut()
            .downcast_mut()
            .unwrap();
        let value_builder: &mut PrimitiveBuilder<Float64Type> = right
            .get_mut(0)
            .unwrap()
            .as_any_mut()
            .downcast_mut()
            .unwrap();
        assert_eq!(quantiles.len(), values.len());
        for (quantile, value) in quantiles.iter().zip(values) {
            quantile_builder.append_value(*quantile);
            value_builder.append_value(*value);
        }
        for _ in 0..quantiles.len() {
            builder.append(true);
        }
        lists.append(true); // just one list!
        lists.finish()
    }

    fn _generate_logs_for_verify_all_columns() -> LogsData {
        LogsData::new(vec![{
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new(
                        "resource_attr1",
                        AnyValue::new_string("resource_value"),
                    )])
                    .dropped_attributes_count(1u32)
                    .finish(),
                vec![
            ScopeLogs::new(
                InstrumentationScope::build()
                    .name("library")
                    .version("scopev1")
                    .attributes(vec![KeyValue::new(
                        "scope_attr1",
                        AnyValue::new_string("scope_val1"),
                    )])
                    .dropped_attributes_count(2u32)
                    .finish(),
                vec![
                    LogRecord::build()
                        .time_unix_nano(2_000_000_000u64)
                        .severity_number(SeverityNumber::Info)
                        .event_name("event1")
                        .observed_time_unix_nano(3_000_000_000u64)
                        .trace_id(vec![0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3])
                        .span_id(vec![0, 0, 0, 0, 1, 1, 1, 1])
                        .severity_text("Info")
                        .attributes(vec![
                            KeyValue::new("log_attr1", AnyValue::new_string("log_val_1")),
                            // test some realistic attrs with special characters & whitespaces..
                            KeyValue::new("syslog_type", AnyValue::new_string("syslog rfc3164")),
                            KeyValue::new("az.service_request_id", AnyValue::new_string("00000000-0000-0000-0000-000000000000")),
                            KeyValue::new("cloud.resource_id", AnyValue::new_string("/subscriptions/<SUBSCRIPTION_GUID>/resourceGroups/<RG>/providers/Microsoft.Web/sites/<FUNCAPP>/functions/<FUNC>")),
                        ])
                        .dropped_attributes_count(3u32)
                        .flags(LogRecordFlags::TraceFlagsMask)
                        .body(AnyValue::new_string("log_body"))
                        .finish(),
                ],
            ).set_schema_url("https://schema.opentelemetry.io/scope_schema")
                ])
                .set_schema_url("https://schema.opentelemetry.io/resource_schema")
        }])
    }

    fn _test_encode_logs_verify_all_columns_generic<T>(logs_data: T)
    where
        T: LogsDataView,
    {
        // verify that every column for each record batch gets encoded as the correct type
        let result = encode_logs_otap_batch(&logs_data);
        let otap_batch = result.unwrap();

        // check that the logs record batch is what we expect
        let expected_log_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt16, true).with_plain_encoding(),
                Field::new(
                    "resource",
                    DataType::Struct(
                        vec![
                            Field::new("id", DataType::UInt16, true).with_plain_encoding(),
                            Field::new(
                                "schema_url",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                            Field::new("dropped_attributes_count", DataType::UInt32, true),
                        ]
                        .into(),
                    ),
                    true,
                ),
                Field::new(
                    "scope",
                    DataType::Struct(
                        vec![
                            Field::new("id", DataType::UInt16, true).with_plain_encoding(),
                            Field::new(
                                "name",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                            Field::new(
                                "version",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                            Field::new("dropped_attributes_count", DataType::UInt32, true),
                        ]
                        .into(),
                    ),
                    true,
                ),
                Field::new(
                    "schema_url",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    true,
                ),
                Field::new(
                    "time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    "observed_time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    "trace_id",
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::FixedSizeBinary(16)),
                    ),
                    true,
                ),
                Field::new(
                    "span_id",
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::FixedSizeBinary(8)),
                    ),
                    true,
                ),
                Field::new(
                    "severity_number",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Int32)),
                    true,
                ),
                Field::new(
                    "severity_text",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    true,
                ),
                Field::new(
                    "body",
                    DataType::Struct(
                        vec![
                            Field::new("type", DataType::UInt8, false),
                            Field::new(
                                "str",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt16),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                        ]
                        .into(),
                    ),
                    true,
                ),
                Field::new("dropped_attributes_count", DataType::UInt32, false),
                Field::new("flags", DataType::UInt32, true),
                Field::new(
                    "event_name",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                // id
                Arc::new(UInt16Array::from_iter(vec![Some(0)])),
                // resource
                Arc::new(StructArray::from(vec![
                    (
                        Arc::new(Field::new("id", DataType::UInt16, true).with_plain_encoding()),
                        // resource.id
                        Arc::new(UInt16Array::from(vec![0])) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "schema_url",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        // resource.schema_url
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0]),
                            Arc::new(StringArray::from_iter_values(vec![
                                "https://schema.opentelemetry.io/resource_schema",
                            ])),
                        )) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "dropped_attributes_count",
                            DataType::UInt32,
                            true,
                        )),
                        // resource.dropped_attributes.count
                        Arc::new(UInt32Array::from(vec![1])) as ArrayRef,
                    ),
                ])),
                // scope
                Arc::new(StructArray::from(vec![
                    (
                        Arc::new(Field::new("id", DataType::UInt16, true).with_plain_encoding()),
                        // scope.id
                        Arc::new(UInt16Array::from(vec![0])) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "name",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        // scope.name
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0]),
                            Arc::new(StringArray::from(vec!["library"])),
                        )) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "version",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        // scope.version
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0]),
                            Arc::new(StringArray::from(vec!["scopev1"])),
                        )) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "dropped_attributes_count",
                            DataType::UInt32,
                            true,
                        )),
                        // scope.dropped_attributes.count
                        Arc::new(UInt32Array::from(vec![2])) as ArrayRef,
                    ),
                ])) as ArrayRef,
                // schema_url
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec![
                        "https://schema.opentelemetry.io/scope_schema",
                    ])),
                )),
                // timestamps
                Arc::new(
                    TimestampNanosecondArray::from(vec![2_000_000_000])
                        .with_timezone(UTC_TIME_ZONE),
                ),
                // observed_time_unix_nano
                Arc::new(
                    TimestampNanosecondArray::from(vec![3_000_000_000i64])
                        .with_timezone(UTC_TIME_ZONE),
                ) as ArrayRef,
                // trace_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(
                        FixedSizeBinaryArray::try_from_iter(
                            vec![vec![0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3]].into_iter(),
                        )
                        .unwrap(),
                    ),
                )) as ArrayRef,
                // span_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(
                        FixedSizeBinaryArray::try_from_iter(
                            vec![vec![0, 0, 0, 0, 1, 1, 1, 1]].into_iter(),
                        )
                        .unwrap(),
                    ),
                )) as ArrayRef,
                // severity_number
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(Int32Array::from(vec![9])),
                )) as ArrayRef,
                // severity_text
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(StringArray::from(vec!["Info"])),
                )) as ArrayRef,
                // body
                Arc::new(StructArray::new(
                    vec![
                        Field::new("type", DataType::UInt8, false),
                        Field::new(
                            "str",
                            DataType::Dictionary(
                                Box::new(DataType::UInt16),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        ),
                    ]
                    .into(),
                    vec![
                        Arc::new(UInt8Array::from(vec![AttributeValueType::Str as u8])),
                        Arc::new(DictionaryArray::<UInt16Type>::new(
                            UInt16Array::from(vec![0]),
                            Arc::new(StringArray::from(vec!["log_body"])),
                        )) as ArrayRef,
                    ],
                    Some(NullBuffer::from_iter(vec![true])),
                )) as ArrayRef,
                // dropped_attributes_count
                Arc::new(UInt32Array::from(vec![3])) as ArrayRef,
                // flags
                Arc::new(UInt32Array::from(vec![
                    LogRecordFlags::TraceFlagsMask as u32,
                ])) as ArrayRef,
                // event_name
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(StringArray::from(vec!["event1"])),
                )),
            ],
        )
        .unwrap();
        let logs_rb = otap_batch.get(ArrowPayloadType::Logs).unwrap();
        assert_eq!(logs_rb, &expected_log_batch);

        // check that the resource_attrs record batch is what we expect
        let expected_resource_attrs_log_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["resource_attr1"])),
                )),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["resource_value"])),
                )),
            ],
        )
        .unwrap();
        let resource_attrs_batch = otap_batch.get(ArrowPayloadType::ResourceAttrs).unwrap();
        assert_eq!(resource_attrs_batch, &expected_resource_attrs_log_batch);

        // check that the scope_attrs record batch is what we expect
        let expected_scope_attrs_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["scope_attr1"])),
                )),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["scope_val1"])),
                )),
            ],
        )
        .unwrap();
        let scope_attrs_batch = otap_batch.get(ArrowPayloadType::ScopeAttrs).unwrap();
        assert_eq!(scope_attrs_batch, &expected_scope_attrs_batch);

        // check that the log_attrs record batch is what we expect
        let expected_log_attrs_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0,0,0,0])),
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0, 1, 2, 3]),
                    Arc::new(StringArray::from_iter_values(vec![
                        "log_attr1", "syslog_type", "az.service_request_id", "cloud.resource_id"
                        ])),
                )),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0, 1, 2, 3]),
                    Arc::new(StringArray::from_iter_values(vec![
                        "log_val_1", "syslog rfc3164",
                        "00000000-0000-0000-0000-000000000000", 
                        "/subscriptions/<SUBSCRIPTION_GUID>/resourceGroups/<RG>/providers/Microsoft.Web/sites/<FUNCAPP>/functions/<FUNC>"
                    ])),
                )),
            ],
        )
        .unwrap();
        let log_attrs_batch = otap_batch.get(ArrowPayloadType::LogAttrs).unwrap();
        assert_eq!(log_attrs_batch, &expected_log_attrs_batch);
    }

    /// Generate a `MetricsData` with all metric types for generic view testing.
    fn _generate_metrics_data_all_fields() -> crate::proto::opentelemetry::metrics::v1::MetricsData
    {
        use crate::proto::opentelemetry::metrics::v1::{
            Exemplar, ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram,
            HistogramDataPoint, Metric, MetricsData, NumberDataPoint, ResourceMetrics,
            ScopeMetrics, Sum, Summary, SummaryDataPoint,
            exponential_histogram_data_point::Buckets, summary_data_point::ValueAtQuantile,
        };

        let a_trace_id: TraceId = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let a_span_id: SpanId = [17, 18, 19, 20, 21, 22, 23, 24];

        MetricsData::new(vec![ResourceMetrics::new(
            Resource::build()
                .attributes(vec![KeyValue::new(
                    "resource_attr1",
                    AnyValue::new_string("resource_val"),
                )])
                .dropped_attributes_count(99u32)
                .finish(),
            vec![{
                ScopeMetrics::new(
                    InstrumentationScope::build()
                        .name("library")
                        .version("scopev1")
                        .attributes(vec![KeyValue::new(
                            "scope_attr1",
                            AnyValue::new_string("scope_val1"),
                        )])
                        .dropped_attributes_count(17u32)
                        .finish(),
                    vec![
                        Metric::build()
                            .name("gauge name")
                            .data_gauge(Gauge::new(vec![
                                NumberDataPoint::build()
                                    .time_unix_nano(123u64)
                                    .value_double(std::f64::consts::PI)
                                    .attributes(vec![KeyValue::new(
                                        "gauge_attr1",
                                        AnyValue::new_string("gauge_val"),
                                    )])
                                    .start_time_unix_nano(456u64)
                                    .exemplars(vec![
                                        Exemplar::build()
                                            .time_unix_nano(678u64)
                                            .value_int(234i64)
                                            .filtered_attributes(vec![KeyValue::new(
                                                "exemplar_attr",
                                                AnyValue::new_string("exemplar_val"),
                                            )])
                                            .span_id(a_span_id)
                                            .trace_id(a_trace_id)
                                            .finish(),
                                    ])
                                    .flags(1u32)
                                    .finish(),
                            ]))
                            .description("here's a description")
                            .unit("a unit")
                            .metadata(vec![KeyValue::new(
                                "metric_attr",
                                AnyValue::new_string("metric_val"),
                            )])
                            .finish(),
                        Metric::build()
                            .name("sum name")
                            .data_sum(Sum::new(
                                2,
                                false,
                                vec![
                                    NumberDataPoint::build()
                                        .time_unix_nano(34u64)
                                        .value_int(47i64)
                                        .exemplars(vec![
                                            Exemplar::build()
                                                .time_unix_nano(11u64)
                                                .value_double(22.5)
                                                .filtered_attributes(vec![KeyValue::new(
                                                    "exemplar_attr2",
                                                    AnyValue::new_string("exemplar_val2"),
                                                )])
                                                .span_id(a_span_id)
                                                .trace_id(a_trace_id)
                                                .finish(),
                                        ])
                                        .finish(),
                                ],
                            ))
                            .finish(),
                        Metric::build()
                            .name("a summary")
                            .data_summary(Summary::new(vec![
                                SummaryDataPoint::build()
                                    .time_unix_nano(765u64)
                                    .quantile_values(vec![
                                        ValueAtQuantile::new(0., 123.),
                                        ValueAtQuantile::new(0.5, 29.),
                                    ])
                                    .attributes(vec![KeyValue::new(
                                        "summary_attr",
                                        AnyValue::new_string("summary_val"),
                                    )])
                                    .start_time_unix_nano(543u64)
                                    .count(23u64)
                                    .sum(34.0)
                                    .flags(2u32)
                                    .finish(),
                            ]))
                            .finish(),
                        Metric::build()
                            .name("a histogram")
                            .data_histogram(Histogram::new(
                                1,
                                vec![
                                    HistogramDataPoint::build()
                                        .time_unix_nano(567u64)
                                        .bucket_counts(vec![3, 4, 5])
                                        .explicit_bounds(vec![5.0, 6.0, 7.0])
                                        .attributes(vec![KeyValue::new(
                                            "hist_attr",
                                            AnyValue::new_string("hist_val"),
                                        )])
                                        .start_time_unix_nano(23u64)
                                        .count(9u64)
                                        .sum(8)
                                        .exemplars(vec![
                                            Exemplar::build()
                                                .time_unix_nano(678u64)
                                                .value_int(235i64)
                                                .filtered_attributes(vec![KeyValue::new(
                                                    "hist_exemplar_attr",
                                                    AnyValue::new_string("hist_exemplar_val"),
                                                )])
                                                .span_id(a_span_id)
                                                .trace_id(a_trace_id)
                                                .finish(),
                                            Exemplar::build()
                                                .time_unix_nano(678u64)
                                                .value_double(235.)
                                                .span_id(a_span_id)
                                                .trace_id(a_trace_id)
                                                .finish(),
                                        ])
                                        .flags(1u32)
                                        .min(1.)
                                        .max(2.)
                                        .finish(),
                                ],
                            ))
                            .finish(),
                        Metric::build()
                            .name("exp hist")
                            .data_exponential_histogram(ExponentialHistogram::new(
                                3,
                                vec![
                                    ExponentialHistogramDataPoint::build()
                                        .time_unix_nano(345u64)
                                        .scale(67)
                                        .positive(Buckets::new(2, vec![34, 45, 67]))
                                        .attributes(vec![KeyValue::new(
                                            "exp_hist_attr",
                                            AnyValue::new_string("exp_hist_val"),
                                        )])
                                        .start_time_unix_nano(234u64)
                                        .count(9999u64)
                                        .sum(123.)
                                        .zero_count(7u64)
                                        .exemplars(vec![
                                            Exemplar::build()
                                                .time_unix_nano(678u64)
                                                .value_int(235i64)
                                                .filtered_attributes(vec![KeyValue::new(
                                                    "exp_hist_exemplar_attr",
                                                    AnyValue::new_string("exp_hist_exemplar_val"),
                                                )])
                                                .span_id(a_span_id)
                                                .trace_id(a_trace_id)
                                                .finish(),
                                            Exemplar::build()
                                                .time_unix_nano(678u64)
                                                .value_double(235.)
                                                .span_id(a_span_id)
                                                .trace_id(a_trace_id)
                                                .finish(),
                                        ])
                                        .flags(5u32)
                                        .min(4.)
                                        .max(44.)
                                        .zero_threshold(-1.1)
                                        .finish(),
                                ],
                            ))
                            .finish(),
                    ],
                )
                .set_schema_url("another url")
            }],
        )])
    }

    /// Validate the view API for a generic `MetricsView` implementation.
    ///
    /// This function exercises the view trait hierarchy using the data produced
    /// by `_generate_metrics_data_all_fields()`. It can be called with any
    /// `MetricsView` implementation (e.g. `MetricsData` or `OtapMetricsView`).
    fn _test_metrics_data_all_fields<T>(metrics_view: &T)
    where
        T: MetricsView,
    {
        use otel_arrow_dfe_pdata_views::views::common::InstrumentationScopeView;
        use otel_arrow_dfe_pdata_views::views::metrics::*;
        use otel_arrow_dfe_pdata_views::views::resource::ResourceView;

        let resources: Vec<_> = metrics_view.resources().collect();
        assert_eq!(resources.len(), 1, "expected 1 resource");

        let resource_metrics = &resources[0];

        // Validate resource
        let resource = resource_metrics.resource().expect("resource should exist");
        assert_eq!(resource.dropped_attributes_count(), 99);
        let resource_attrs: Vec<_> = resource.attributes().collect();
        assert_eq!(resource_attrs.len(), 1);
        assert_eq!(resource_attrs[0].key(), b"resource_attr1");

        // Validate schema_url on resource_metrics
        let schema_url = resource_metrics.schema_url();
        // Resource-level schema_url is not set in this test data
        assert!(schema_url.is_none());

        // Validate scopes
        let scopes: Vec<_> = resource_metrics.scopes().collect();
        assert_eq!(scopes.len(), 1, "expected 1 scope");

        let scope_metrics = &scopes[0];

        // Validate scope schema_url
        let scope_schema_url = scope_metrics.schema_url();
        assert_eq!(scope_schema_url, b"another url");

        // Validate scope
        let scope = scope_metrics.scope().expect("scope should exist");
        assert_eq!(scope.name(), Some(b"library".as_slice()));
        assert_eq!(scope.version(), Some(b"scopev1".as_slice()));
        assert_eq!(scope.dropped_attributes_count(), 17);
        let scope_attrs: Vec<_> = scope.attributes().collect();
        assert_eq!(scope_attrs.len(), 1);
        assert_eq!(scope_attrs[0].key(), b"scope_attr1");

        // Validate metrics
        let metrics: Vec<_> = scope_metrics.metrics().collect();
        assert_eq!(metrics.len(), 5, "expected 5 metrics");

        // ------ Gauge ------
        assert_eq!(metrics[0].name(), b"gauge name");
        assert_eq!(metrics[0].description(), b"here's a description");
        assert_eq!(metrics[0].unit(), b"a unit");
        let gauge_data = metrics[0].data().expect("gauge data should exist");
        assert_eq!(gauge_data.value_type(), DataType::Gauge);
        let gauge = gauge_data.as_gauge().expect("should be gauge");
        let gauge_dps: Vec<_> = gauge.data_points().collect();
        assert_eq!(gauge_dps.len(), 1);
        assert_eq!(gauge_dps[0].time_unix_nano(), 123);
        assert_eq!(gauge_dps[0].start_time_unix_nano(), 456);
        assert_eq!(gauge_dps[0].flags().into_inner(), 1);
        assert_eq!(
            gauge_dps[0].value(),
            Some(Value::Double(std::f64::consts::PI))
        );
        let gauge_dp_attrs: Vec<_> = gauge_dps[0].attributes().collect();
        assert_eq!(gauge_dp_attrs.len(), 1);
        assert_eq!(gauge_dp_attrs[0].key(), b"gauge_attr1");

        // Gauge exemplar
        let gauge_exemplars: Vec<_> = gauge_dps[0].exemplars().collect();
        assert_eq!(gauge_exemplars.len(), 1);
        assert_eq!(gauge_exemplars[0].time_unix_nano(), 678);
        assert_eq!(gauge_exemplars[0].value(), Some(Value::Integer(234)));

        // Gauge metric metadata
        let gauge_metadata: Vec<_> = metrics[0].metadata().collect();
        assert_eq!(gauge_metadata.len(), 1);
        assert_eq!(gauge_metadata[0].key(), b"metric_attr");

        // ------ Sum ------
        assert_eq!(metrics[1].name(), b"sum name");
        let sum_data = metrics[1].data().expect("sum data should exist");
        assert_eq!(sum_data.value_type(), DataType::Sum);
        let sum = sum_data.as_sum().expect("should be sum");
        assert_eq!(
            sum.aggregation_temporality(),
            AggregationTemporality::Cumulative
        );
        assert!(!sum.is_monotonic());
        let sum_dps: Vec<_> = sum.data_points().collect();
        assert_eq!(sum_dps.len(), 1);
        assert_eq!(sum_dps[0].time_unix_nano(), 34);
        assert_eq!(sum_dps[0].value(), Some(Value::Integer(47)));

        // ------ Summary ------
        assert_eq!(metrics[2].name(), b"a summary");
        let summary_data = metrics[2].data().expect("summary data should exist");
        assert_eq!(summary_data.value_type(), DataType::Summary);
        let summary = summary_data.as_summary().expect("should be summary");
        let summary_dps: Vec<_> = summary.data_points().collect();
        assert_eq!(summary_dps.len(), 1);
        assert_eq!(summary_dps[0].time_unix_nano(), 765);
        assert_eq!(summary_dps[0].start_time_unix_nano(), 543);
        assert_eq!(summary_dps[0].count(), 23);
        assert!((summary_dps[0].sum() - 34.0).abs() < f64::EPSILON);
        assert_eq!(summary_dps[0].flags().into_inner(), 2);
        let quantiles: Vec<_> = summary_dps[0].quantile_values().collect();
        assert_eq!(quantiles.len(), 2);
        assert!((quantiles[0].quantile() - 0.0).abs() < f64::EPSILON);
        assert!((quantiles[0].value() - 123.0).abs() < f64::EPSILON);
        assert!((quantiles[1].quantile() - 0.5).abs() < f64::EPSILON);
        assert!((quantiles[1].value() - 29.0).abs() < f64::EPSILON);

        // ------ Histogram ------
        assert_eq!(metrics[3].name(), b"a histogram");
        let hist_data = metrics[3].data().expect("histogram data should exist");
        assert_eq!(hist_data.value_type(), DataType::Histogram);
        let histogram = hist_data.as_histogram().expect("should be histogram");
        assert_eq!(
            histogram.aggregation_temporality(),
            AggregationTemporality::Delta
        );
        let hist_dps: Vec<_> = histogram.data_points().collect();
        assert_eq!(hist_dps.len(), 1);
        assert_eq!(hist_dps[0].time_unix_nano(), 567);
        assert_eq!(hist_dps[0].start_time_unix_nano(), 23);
        assert_eq!(hist_dps[0].count(), 9);
        assert!((hist_dps[0].sum().unwrap() - 8.0).abs() < f64::EPSILON);
        assert_eq!(hist_dps[0].flags().into_inner(), 1);
        assert!((hist_dps[0].min().unwrap() - 1.0).abs() < f64::EPSILON);
        assert!((hist_dps[0].max().unwrap() - 2.0).abs() < f64::EPSILON);
        let bucket_counts: Vec<_> = hist_dps[0].bucket_counts().collect();
        assert_eq!(bucket_counts, vec![3, 4, 5]);
        let explicit_bounds: Vec<_> = hist_dps[0].explicit_bounds().collect();
        assert_eq!(explicit_bounds, vec![5.0, 6.0, 7.0]);

        // Histogram dp attributes
        let hist_dp_attrs: Vec<_> = hist_dps[0].attributes().collect();
        assert_eq!(hist_dp_attrs.len(), 1);
        assert_eq!(hist_dp_attrs[0].key(), b"hist_attr");

        // Histogram dp exemplars
        let hist_exemplars: Vec<_> = hist_dps[0].exemplars().collect();
        assert_eq!(hist_exemplars.len(), 2);
        assert_eq!(hist_exemplars[0].time_unix_nano(), 678);
        assert_eq!(hist_exemplars[0].value(), Some(Value::Integer(235)));
        let hist_exemplar_attrs: Vec<_> = hist_exemplars[0].filtered_attributes().collect();
        assert_eq!(hist_exemplar_attrs.len(), 1);
        assert_eq!(hist_exemplar_attrs[0].key(), b"hist_exemplar_attr");
        assert_eq!(hist_exemplars[1].value(), Some(Value::Double(235.0)));

        // ------ Exponential Histogram ------
        assert_eq!(metrics[4].name(), b"exp hist");
        let exp_data = metrics[4].data().expect("exp histogram data should exist");
        assert_eq!(exp_data.value_type(), DataType::ExponentialHistogram);
        let exp_hist = exp_data
            .as_exponential_histogram()
            .expect("should be exp histogram");
        assert_eq!(
            exp_hist.aggregation_temporality(),
            AggregationTemporality::Unspecified
        );
        let exp_dps: Vec<_> = exp_hist.data_points().collect();
        assert_eq!(exp_dps.len(), 1);
        assert_eq!(exp_dps[0].time_unix_nano(), 345);
        assert_eq!(exp_dps[0].start_time_unix_nano(), 234);
        assert_eq!(exp_dps[0].count(), 9999);
        assert!((exp_dps[0].sum().unwrap() - 123.0).abs() < f64::EPSILON);
        assert_eq!(exp_dps[0].zero_count(), 7);
        assert_eq!(exp_dps[0].scale(), 67);
        assert_eq!(exp_dps[0].flags().into_inner(), 5);
        assert!((exp_dps[0].min().unwrap() - 4.0).abs() < f64::EPSILON);
        assert!((exp_dps[0].max().unwrap() - 44.0).abs() < f64::EPSILON);
        assert!((exp_dps[0].zero_threshold() - (-1.1)).abs() < f64::EPSILON);

        // Exponential histogram dp attributes
        let exp_dp_attrs: Vec<_> = exp_dps[0].attributes().collect();
        assert_eq!(exp_dp_attrs.len(), 1);
        assert_eq!(exp_dp_attrs[0].key(), b"exp_hist_attr");

        // Exponential histogram dp exemplars
        let exp_exemplars: Vec<_> = exp_dps[0].exemplars().collect();
        assert_eq!(exp_exemplars.len(), 2);
        assert_eq!(exp_exemplars[0].time_unix_nano(), 678);
        assert_eq!(exp_exemplars[0].value(), Some(Value::Integer(235)));
        let exp_exemplar_attrs: Vec<_> = exp_exemplars[0].filtered_attributes().collect();
        assert_eq!(exp_exemplar_attrs.len(), 1);
        assert_eq!(exp_exemplar_attrs[0].key(), b"exp_hist_exemplar_attr");
        assert_eq!(exp_exemplars[1].value(), Some(Value::Double(235.0)));

        // Positive/negative buckets
        let positive = exp_dps[0]
            .positive()
            .expect("positive buckets should exist");
        assert_eq!(positive.offset(), 2);
        let pos_counts: Vec<_> = positive.bucket_counts().collect();
        assert_eq!(pos_counts, vec![34, 45, 67]);
        // No negative buckets were set -- the view may return None or Some with empty counts
        let neg_counts: Vec<_> = exp_dps[0]
            .negative()
            .map(|b| b.bucket_counts().collect())
            .unwrap_or_default();
        assert!(neg_counts.is_empty(), "expected no negative bucket counts");
    }

    /// Scenario: A metric exemplar has no timestamp set (time_unix_nano defaults to 0).
    /// Guarantees: Encoding does not fail with `MissingRequiredFields`, and the zero
    /// timestamp round-trips as a real (non-null) value. Regression test for
    /// https://github.com/open-telemetry/otel-arrow/issues/4056.
    #[test]
    fn test_exemplar_with_no_timestamp() {
        use crate::proto::opentelemetry::metrics::v1::{
            AggregationTemporality, Exemplar, ExponentialHistogram, ExponentialHistogramDataPoint,
            Metric, MetricsData, ResourceMetrics, ScopeMetrics,
        };

        let metrics_data = MetricsData {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![
                        Metric::build()
                            .data_exponential_histogram(ExponentialHistogram {
                                aggregation_temporality: AggregationTemporality::Cumulative as i32,
                                data_points: vec![
                                    ExponentialHistogramDataPoint::build()
                                        .exemplars(vec![Exemplar::build().finish()])
                                        .finish(),
                                ],
                            })
                            .finish(),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let otap_batch = encode_metrics_otap_batch(&metrics_data)
            .expect("encoding an exemplar with no timestamp should not fail (issue #4056)");

        let exemplars_batch = otap_batch
            .get(ArrowPayloadType::ExpHistogramDpExemplars)
            .expect("ExpHistogramDpExemplars payload should be present");
        let time_col = exemplars_batch
            .column_by_name(consts::TIME_UNIX_NANO)
            .expect("time_unix_nano column should be present, not elided")
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .expect("time_unix_nano should be a TimestampNanosecondArray");
        assert_eq!(
            time_col.null_count(),
            0,
            "time_unix_nano must never be null since it is a required field"
        );
        assert_eq!(
            time_col.value(0),
            0,
            "the proto3 default (unset) timestamp should round-trip as 0, not be lost"
        );

        // Complete the round trip: decode the OTAP batch back to OTLP and confirm the
        // exemplar's timestamp survives as 0 rather than being dropped or defaulted
        // to something else.
        let decoded = crate::testing::round_trip::decode_metrics(otap_batch);
        let decoded_exemplar_ts = decoded.resource_metrics[0].scope_metrics[0].metrics[0]
            .data
            .as_ref()
            .and_then(|d| match d {
                crate::proto::opentelemetry::metrics::v1::metric::Data::ExponentialHistogram(
                    eh,
                ) => eh.data_points[0].exemplars.first(),
                _ => None,
            })
            .expect("decoded metric should be an exponential histogram with an exemplar")
            .time_unix_nano;
        assert_eq!(
            decoded_exemplar_ts, 0,
            "the exemplar's time_unix_nano should decode back to 0 after a full OTLP -> OTAP -> OTLP round trip"
        );
    }

    /// Scenario: Two metrics without a resource precede one metric with resource metadata.
    /// Guarantees: Each metric receives aligned resource IDs, schema URLs, and dropped counts.
    #[test]
    fn test_metrics_with_mixed_resource_presence() {
        use crate::proto::opentelemetry::metrics::v1::{
            Gauge, Metric, MetricsData, ResourceMetrics, ScopeMetrics,
        };

        let metric = |name| {
            Metric::build()
                .name(name)
                .data_gauge(Gauge::new(vec![]))
                .finish()
        };
        let metrics_data = MetricsData::new(vec![
            ResourceMetrics {
                resource: None,
                scope_metrics: vec![ScopeMetrics {
                    scope: None,
                    metrics: vec![
                        metric("without-resource-first"),
                        metric("without-resource-second"),
                    ],
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            },
            ResourceMetrics {
                resource: Some(Resource::build().dropped_attributes_count(7u32).finish()),
                scope_metrics: vec![ScopeMetrics {
                    scope: None,
                    metrics: vec![metric("with-resource")],
                    schema_url: String::new(),
                }],
                schema_url: "resource-schema".to_string(),
            },
        ]);

        let otap_batch = encode_metrics_otap_batch(&metrics_data).expect("encode metrics");
        let metrics = otap_batch
            .get(ArrowPayloadType::UnivariateMetrics)
            .expect("metrics definition batch");
        assert_eq!(metrics.num_rows(), 3);

        let resources = metrics
            .column_by_name(consts::RESOURCE)
            .expect("resource column")
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("resource struct");
        let resource_ids = resources
            .column_by_name(consts::ID)
            .expect("resource id column")
            .as_any()
            .downcast_ref::<UInt16Array>()
            .expect("resource ids");
        let dropped_attributes_counts = resources
            .column_by_name(consts::DROPPED_ATTRIBUTES_COUNT)
            .expect("resource dropped attributes count column")
            .as_any()
            .downcast_ref::<UInt32Array>()
            .expect("resource dropped attributes counts");
        let resource_schema_urls = StringArrayAccessor::try_new(
            resources
                .column_by_name(consts::SCHEMA_URL)
                .expect("resource schema URL column"),
        )
        .expect("resource schema URLs");

        assert_eq!(resource_ids.values(), &[0, 0, 1]);
        assert_eq!(dropped_attributes_counts.values(), &[0, 0, 7]);
        assert_eq!(
            (0..3)
                .map(|index| resource_schema_urls.str_at(index))
                .collect::<Vec<_>>(),
            vec![None, None, Some("resource-schema")]
        );
    }

    /// Scenario: Serialized metrics contain two empty-schema rows before a non-empty scope schema.
    /// Guarantees: Raw protobuf encoding emits one aligned scope schema value for every metric.
    #[test]
    fn test_metrics_proto_bytes_scope_schema_alignment() {
        use crate::proto::opentelemetry::metrics::v1::{
            Gauge, Metric, MetricsData, ResourceMetrics, ScopeMetrics,
        };
        use crate::views::otlp::bytes::metrics::RawMetricsData;

        let metric = |name| {
            Metric::build()
                .name(name)
                .data_gauge(Gauge::new(vec![]))
                .finish()
        };
        let metrics_data = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![
                ScopeMetrics {
                    scope: None,
                    metrics: vec![metric("first"), metric("second")],
                    schema_url: String::new(),
                },
                ScopeMetrics {
                    scope: None,
                    metrics: vec![metric("third")],
                    schema_url: "scope-schema".to_string(),
                },
            ],
        )]);

        let bytes = metrics_data.encode_to_vec();
        let metrics_view = RawMetricsData::new(&bytes);
        let otap_batch = encode_metrics_otap_batch(&metrics_view).expect("encode metrics");
        let metrics = otap_batch
            .get(ArrowPayloadType::UnivariateMetrics)
            .expect("metrics definition batch");
        let scope_schema_urls = StringArrayAccessor::try_new(
            metrics
                .column_by_name(consts::SCHEMA_URL)
                .expect("scope schema URL column"),
        )
        .expect("scope schema URLs");

        assert_eq!(metrics.num_rows(), 3);
        assert_eq!(
            (0..3)
                .map(|index| scope_schema_urls.str_at(index))
                .collect::<Vec<_>>(),
            vec![Some(""), Some(""), Some("scope-schema")]
        );
    }

    /// Scenario: Data points with varying attribute counts widen the parent dictionary past u8.
    /// Guarantees: Empty runs do not shift attributes to adjacent points, including after widening.
    #[test]
    fn datapoint_attribute_runs_preserve_parents() {
        use crate::proto::opentelemetry::metrics::v1::{Gauge, Metric, NumberDataPoint};
        use crate::testing::round_trip::{test_metrics_round_trip, to_metrics_data};

        let points: Vec<_> = (0..400i64)
            .map(|i| {
                let attrs: Vec<_> = (0..i % 4)
                    .map(|j| KeyValue::new(format!("key{j}"), AnyValue::new_int(i)))
                    .collect();
                NumberDataPoint::build()
                    .value_int(i)
                    .attributes(attrs)
                    .finish()
            })
            .collect();
        let metric = Metric::build()
            .name("requests")
            .data_gauge(Gauge::new(points))
            .finish();
        test_metrics_round_trip(to_metrics_data(vec![metric]));
    }

    #[test]
    fn test_metrics_all_fields_proto_struct() {
        let metrics_view = _generate_metrics_data_all_fields();
        _test_metrics_data_all_fields(&metrics_view);
    }

    #[test]
    fn test_metrics_all_fields_otap_view() {
        use crate::views::otap::OtapMetricsView;
        let metrics_view = _generate_metrics_data_all_fields();
        let otap_batch = encode_metrics_otap_batch(&metrics_view).unwrap();
        let otap_metrics_view = OtapMetricsView::try_from(&otap_batch).unwrap();
        _test_metrics_data_all_fields(&otap_metrics_view);
    }

    #[test]
    fn test_encode_logs_verify_all_columns_proto_struct() {
        let logs_data = _generate_logs_for_verify_all_columns();
        _test_encode_logs_verify_all_columns_generic(logs_data);
    }

    #[test]
    fn test_encode_logs_verify_all_columns_proto_bytes() {
        let logs_data = _generate_logs_for_verify_all_columns();
        let mut logs_data_bytes = vec![];
        logs_data.encode(&mut logs_data_bytes).unwrap();
        _test_encode_logs_verify_all_columns_generic(RawLogsData::new(&logs_data_bytes));
    }

    fn _generate_logs_for_verify_nullability() -> LogsData {
        // logs data with all empty/default fields
        LogsData::new(vec![ResourceLogs {
            resource: None,
            schema_url: "".to_string(),
            scope_logs: vec![ScopeLogs {
                scope: None,
                schema_url: "".to_string(),
                log_records: vec![LogRecord {
                    time_unix_nano: 0,
                    observed_time_unix_nano: 0,
                    severity_number: 0,
                    severity_text: "".to_string(),
                    body: None,
                    attributes: vec![],
                    dropped_attributes_count: 0,
                    flags: 0,
                    trace_id: vec![],
                    span_id: vec![],
                    event_name: "".to_string(),
                }],
            }],
        }])
    }

    fn _test_encode_logs_verify_nullability_generic<T>(logs_data: &T)
    where
        T: LogsDataView,
    {
        // check that every column handles nulls correctly through the correct strategy which for
        // various columns consists of one of the following:
        // - not being present in the record batch
        // - having nulls in the columns
        // - using default values

        let result = encode_logs_otap_batch(logs_data);
        let otap_batch = result.unwrap();

        let expected_logs_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    consts::RESOURCE,
                    DataType::Struct(
                        vec![Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding()]
                            .into(),
                    ),
                    true,
                ),
                Field::new(
                    consts::SCOPE,
                    DataType::Struct(
                        vec![Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding()]
                            .into(),
                    ),
                    true,
                ),
                Field::new(
                    consts::TIME_UNIX_NANO,
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    consts::OBSERVED_TIME_UNIX_NANO,
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
            ])),
            vec![
                Arc::new(StructArray::new(
                    vec![Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding()]
                        .into(),
                    vec![Arc::new(UInt16Array::from(vec![0]))],
                    None,
                )),
                Arc::new(StructArray::new(
                    vec![Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding()]
                        .into(),
                    vec![Arc::new(UInt16Array::from(vec![0]))],
                    None,
                )),
                Arc::new(
                    TimestampNanosecondArray::from_iter_values(vec![0])
                        .with_timezone(UTC_TIME_ZONE),
                ),
                Arc::new(
                    TimestampNanosecondArray::from_iter_values(vec![0])
                        .with_timezone(UTC_TIME_ZONE),
                ),
            ],
        )
        .unwrap();

        let logs_rb = otap_batch.get(ArrowPayloadType::Logs).unwrap();
        assert_eq!(logs_rb, &expected_logs_batch);
    }

    #[test]
    fn test_encode_logs_verify_nullability_proto_struct() {
        let logs_data = _generate_logs_for_verify_nullability();
        _test_encode_logs_verify_nullability_generic(&logs_data);
    }

    #[test]
    fn test_encode_logs_verify_nullability_proto_bytes() {
        let logs_data = _generate_logs_for_verify_nullability();
        let mut logs_data_bytes = vec![];
        logs_data.encode(&mut logs_data_bytes).unwrap();
        _test_encode_logs_verify_nullability_generic(&RawLogsData::new(&logs_data_bytes));
    }

    fn _generate_logs_no_attributes() -> LogsData {
        LogsData::new(vec![{
            ResourceLogs::new(
                Resource::default(),
                vec![ScopeLogs::new(
                    InstrumentationScope::build().name("scope").finish(),
                    vec![
                        LogRecord::build()
                            .time_unix_nano(2_000_000_000u64)
                            .severity_number(SeverityNumber::Debug)
                            .event_name("event")
                            .finish(),
                    ],
                )],
            )
            .set_schema_url("https://schema.opentelemetry.io/resource_schema")
        }])
    }

    fn _test_logs_logs_no_attributes<T>(logs_view: &T)
    where
        T: LogsDataView,
    {
        let otap_batch = encode_logs_otap_batch(logs_view).unwrap();

        let logs_batch = otap_batch.get(ArrowPayloadType::Logs).unwrap();

        let expected_logs_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    consts::RESOURCE,
                    DataType::Struct(
                        vec![
                            Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
                            Field::new(
                                "schema_url",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                        ]
                        .into(),
                    ),
                    true,
                ),
                Field::new(
                    "scope",
                    DataType::Struct(
                        vec![
                            Field::new("id", DataType::UInt16, true).with_plain_encoding(),
                            Field::new(
                                "name",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                        ]
                        .into(),
                    ),
                    true,
                ),
                Field::new(
                    "time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    "observed_time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    "severity_number",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Int32)),
                    true,
                ),
                Field::new(
                    "event_name",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                Arc::new(StructArray::from(vec![
                    (
                        Arc::new(Field::new("id", DataType::UInt16, true).with_plain_encoding()),
                        // resource.id
                        Arc::new(UInt16Array::from(vec![0])) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "schema_url",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        // resource.schema_url
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0]),
                            Arc::new(StringArray::from_iter_values(vec![
                                "https://schema.opentelemetry.io/resource_schema",
                            ])),
                        )) as ArrayRef,
                    ),
                ])),
                Arc::new(StructArray::from(vec![
                    (
                        Arc::new(Field::new("id", DataType::UInt16, true).with_plain_encoding()),
                        // scope.id
                        Arc::new(UInt16Array::from(vec![0])) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "name",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        // scope.name
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0]),
                            Arc::new(StringArray::from(vec!["scope"])),
                        )) as ArrayRef,
                    ),
                ])),
                // timestamps
                Arc::new(
                    TimestampNanosecondArray::from(vec![2_000_000_000])
                        .with_timezone(UTC_TIME_ZONE),
                ),
                // observed_time_unix_nano
                Arc::new(TimestampNanosecondArray::from(vec![0i64]).with_timezone(UTC_TIME_ZONE))
                    as ArrayRef,
                // severity_number
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(Int32Array::from(vec![5])),
                )) as ArrayRef,
                // event_name
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(StringArray::from(vec!["event"])),
                )) as ArrayRef,
            ],
        )
        .unwrap();

        assert_eq!(logs_batch, &expected_logs_batch);

        assert!(otap_batch.get(ArrowPayloadType::ResourceAttrs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::ScopeAttrs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::LogAttrs).is_none());
    }

    #[test]
    fn test_logs_no_attributes_proto_struct() {
        let logs_data = _generate_logs_no_attributes();
        _test_logs_logs_no_attributes(&logs_data);
    }

    #[test]
    fn test_logs_no_attributes_proto_bytes() {
        let logs_data = _generate_logs_no_attributes();
        let mut logs_data_bytes = vec![];
        logs_data.encode(&mut logs_data_bytes).unwrap();
        _test_logs_logs_no_attributes(&RawLogsData::new(&logs_data_bytes));
    }

    fn _generate_logs_multiple_logs_and_attrs() -> LogsData {
        LogsData::new(vec![
            ResourceLogs::new(
                Resource::default(),
                vec![
                    ScopeLogs::new(
                        InstrumentationScope::build().name("scope").finish(),
                        vec![
                            LogRecord::build()
                                .time_unix_nano(0u64)
                                .severity_number(SeverityNumber::Debug)
                                .event_name("event")
                                .attributes(vec![
                                    KeyValue::new("key1", AnyValue::new_string("val1")),
                                    KeyValue::new("key2", AnyValue::new_string("val2")),
                                ])
                                .finish(),
                        ],
                    ),
                    ScopeLogs::new(
                        InstrumentationScope::build().name("scope2").finish(),
                        vec![
                            LogRecord::build()
                                .time_unix_nano(0u64)
                                .severity_number(SeverityNumber::Info)
                                .event_name("event")
                                .finish(),
                        ],
                    ),
                ],
            )
            .set_schema_url("https://schema.opentelemetry.io/resource_schema"),
            ResourceLogs::new(
                Resource::default(),
                vec![ScopeLogs::new(
                    InstrumentationScope::build().name("scope").finish(),
                    vec![
                        LogRecord::build()
                            .time_unix_nano(0u64)
                            .severity_number(SeverityNumber::Debug)
                            .event_name("event")
                            .attributes(vec![
                                KeyValue::new("key1", AnyValue::new_string("val1")),
                                KeyValue::new("key2", AnyValue::new_string("val2.b")),
                            ])
                            .finish(),
                    ],
                )],
            )
            .set_schema_url("https://schema.opentelemetry.io/resource_schema"),
        ])
    }

    fn _test_logs_multiple_logs_and_attrs_generic<T>(logs_view: &T)
    where
        T: LogsDataView,
    {
        let otap_batch = encode_logs_otap_batch(logs_view).unwrap();

        let logs_batch = otap_batch.get(ArrowPayloadType::Logs).unwrap();

        let expected_logs_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
                Field::new(
                    consts::RESOURCE,
                    DataType::Struct(
                        vec![
                            Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
                            Field::new(
                                "schema_url",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                        ]
                        .into(),
                    ),
                    true,
                ),
                Field::new(
                    "scope",
                    DataType::Struct(
                        vec![
                            Field::new("id", DataType::UInt16, true).with_plain_encoding(),
                            Field::new(
                                "name",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                        ]
                        .into(),
                    ),
                    true,
                ),
                Field::new(
                    "time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    "observed_time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    "severity_number",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Int32)),
                    true,
                ),
                Field::new(
                    "event_name",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                // id
                Arc::new(UInt16Array::from_iter(vec![Some(0), None, Some(1)])),
                // resource
                Arc::new(StructArray::from(vec![
                    (
                        Arc::new(Field::new("id", DataType::UInt16, true).with_plain_encoding()),
                        // resource.id
                        Arc::new(UInt16Array::from(vec![0, 0, 1])) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "schema_url",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        // resource.schema_url
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0, 0, 0]),
                            Arc::new(StringArray::from_iter_values(vec![
                                "https://schema.opentelemetry.io/resource_schema",
                            ])),
                        )) as ArrayRef,
                    ),
                ])),
                Arc::new(StructArray::from(vec![
                    (
                        Arc::new(Field::new("id", DataType::UInt16, true).with_plain_encoding()),
                        // scope.id
                        Arc::new(UInt16Array::from(vec![0, 1, 2])) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "name",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        // scope.name
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0, 1, 0]),
                            Arc::new(StringArray::from(vec!["scope", "scope2"])),
                        )) as ArrayRef,
                    ),
                ])),
                // timestamps
                Arc::new(
                    TimestampNanosecondArray::from(vec![0, 0, 0]).with_timezone(UTC_TIME_ZONE),
                ),
                // observed_time_unix_nano
                Arc::new(
                    TimestampNanosecondArray::from(vec![0i64, 0, 0]).with_timezone(UTC_TIME_ZONE),
                ) as ArrayRef,
                // severity_number
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0, 1, 0]),
                    Arc::new(Int32Array::from(vec![5, 9, 5])),
                )) as ArrayRef,
                // event_name
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0, 0, 0]),
                    Arc::new(StringArray::from(vec!["event"])),
                )),
            ],
        )
        .unwrap();

        assert_eq!(logs_batch, &expected_logs_batch);

        let log_attrs_batch = otap_batch.get(ArrowPayloadType::LogAttrs).unwrap();

        // check that the log_attrs record batch is what we expect
        let expected_log_attrs_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0, 0, 1, 1])),
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0, 1, 0, 1]),
                    Arc::new(StringArray::from_iter_values(vec!["key1", "key2"])),
                )),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0, 1, 0, 2]),
                    Arc::new(StringArray::from_iter_values(vec![
                        "val1", "val2", "val2.b",
                    ])),
                )),
            ],
        )
        .unwrap();

        assert_eq!(log_attrs_batch, &expected_log_attrs_batch);

        assert!(otap_batch.get(ArrowPayloadType::ResourceAttrs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::ScopeAttrs).is_none());
    }

    #[test]
    fn test_logs_multiple_logs_and_attrs_prost_structs() {
        let logs_data = _generate_logs_multiple_logs_and_attrs();
        _test_logs_multiple_logs_and_attrs_generic(&logs_data);
    }

    #[test]
    fn test_logs_multiple_logs_and_attrs_proto_bytes() {
        let logs_data = _generate_logs_multiple_logs_and_attrs();
        let mut logs_data_bytes = vec![];
        logs_data.encode(&mut logs_data_bytes).unwrap();
        _test_logs_multiple_logs_and_attrs_generic(&RawLogsData::new(&logs_data_bytes));
    }

    fn _generate_log_body_all_field_types_data() -> LogsData {
        let log_bodies = vec![
            AnyValue::new_string("terry"),
            AnyValue::new_bool(true),
            AnyValue::new_int(5),
            AnyValue::new_double(2.0),
            AnyValue::new_bytes(b"hi"),
            AnyValue {
                // test the empty value
                value: None,
            },
            AnyValue::new_array(vec![AnyValue::new_bool(true)]),
            AnyValue::new_kvlist(vec![KeyValue::new("key1", AnyValue::new_bool(true))]),
        ];

        let mut log_records = vec![
            // log with empty body
            LogRecord::build()
                .time_unix_nano(5u64)
                .severity_number(SeverityNumber::Info)
                .event_name("event")
                .finish(),
        ];
        log_records.append(
            &mut log_bodies
                .clone()
                .into_iter()
                .map(|body| {
                    LogRecord::build()
                        .time_unix_nano(5u64)
                        .severity_number(SeverityNumber::Info)
                        .body(body)
                        .finish()
                })
                .collect::<Vec<_>>(),
        );
        LogsData::new(vec![ResourceLogs {
            resource: None,
            schema_url: "".to_string(),
            scope_logs: vec![ScopeLogs {
                scope: None,
                schema_url: "".to_string(),
                log_records,
            }],
        }])
    }

    fn _test_encode_logs_body_all_field_types_generic<T>(logs_data: &T)
    where
        T: LogsDataView,
    {
        // check that all the field types allowed for a body are able to be encoded
        let result = encode_logs_otap_batch(logs_data);
        assert!(result.is_ok());

        let otap_batch = result.unwrap();
        let logs_rb = otap_batch.get(ArrowPayloadType::Logs).unwrap();
        let body_column = logs_rb
            .column_by_name(consts::BODY)
            .unwrap()
            .as_any()
            .downcast_ref::<StructArray>()
            .unwrap();

        // if the generated test data changes, the values can be found by rerunning the test
        // and inspecting the test failures
        let expected_serialized_array = vec![159, 245, 255];
        let expected_serialized_kvs = vec![191, 100, 107, 101, 121, 49, 245, 255];

        let expected_body = StructArray::try_new(
            vec![
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(
                    consts::ATTRIBUTE_STR,
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
                Field::new(
                    consts::ATTRIBUTE_INT,
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Int64)),
                    true,
                ),
                Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
                Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true),
                Field::new(
                    consts::ATTRIBUTE_BYTES,
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Binary)),
                    true,
                ),
                Field::new(
                    consts::ATTRIBUTE_SER,
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Binary)),
                    true,
                ),
            ]
            .into(),
            vec![
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Empty as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Bool as u8,
                    AttributeValueType::Int as u8,
                    AttributeValueType::Double as u8,
                    AttributeValueType::Bytes as u8,
                    AttributeValueType::Empty as u8,
                    AttributeValueType::Slice as u8,
                    AttributeValueType::Map as u8,
                ])),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter(vec![
                        None,
                        Some(0),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ]),
                    Arc::new(StringArray::from(vec![Some("terry")])),
                )),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter(vec![
                        None,
                        None,
                        None,
                        Some(0),
                        None,
                        None,
                        None,
                        None,
                        None,
                    ]),
                    Arc::new(Int64Array::from(vec![Some(5)])),
                )),
                Arc::new(Float64Array::from(vec![
                    None,
                    None,
                    None,
                    None,
                    Some(2.0),
                    None,
                    None,
                    None,
                    None,
                ])),
                Arc::new(BooleanArray::from(vec![
                    None,
                    None,
                    Some(true),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                ])),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter(vec![
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(0),
                        None,
                        None,
                        None,
                    ]),
                    Arc::new(BinaryArray::from(vec![Some(b"hi".to_vec().as_slice())])),
                )),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter(vec![
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(0),
                        Some(1),
                    ]),
                    Arc::new(BinaryArray::from(vec![
                        Some(expected_serialized_array.as_slice()),
                        Some(expected_serialized_kvs.as_slice()),
                    ])),
                )),
            ],
            Some(NullBuffer::from(vec![
                false, true, true, true, true, true, false, true, true,
            ])),
        )
        .unwrap();

        assert_eq!(body_column.fields(), expected_body.fields());
        assert_eq!(body_column, &expected_body);

        assert!(otap_batch.get(ArrowPayloadType::ResourceAttrs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::ScopeAttrs).is_none());
        assert!(otap_batch.get(ArrowPayloadType::LogAttrs).is_none());

        // check the serialized values are what is expected
        let mut proto_buf = ProtoBuffer::default();
        proto_encode_cbor_bytes(&expected_serialized_array, &mut proto_buf).unwrap();
        let deserialized_array = AnyValue::decode(proto_buf.as_ref()).unwrap();

        assert_eq!(
            deserialized_array.value,
            Some(any_value::Value::ArrayValue(ArrayValue {
                values: vec![AnyValue::new_bool(true)]
            }))
        );

        proto_buf.clear();
        proto_encode_cbor_bytes(&expected_serialized_kvs, &mut proto_buf).unwrap();
        let deserialized_kvs = AnyValue::decode(proto_buf.as_ref()).unwrap();
        assert_eq!(
            deserialized_kvs.value,
            Some(any_value::Value::KvlistValue(KeyValueList {
                values: vec![KeyValue::new("key1", AnyValue::new_bool(true))]
            }))
        );
    }

    #[test]
    fn test_encode_logs_body_all_field_types_proto_struct() {
        let logs_data = _generate_log_body_all_field_types_data();
        _test_encode_logs_body_all_field_types_generic(&logs_data);
    }

    #[test]
    fn test_encode_logs_body_all_fields_proto_bytes() {
        let logs_data = _generate_log_body_all_field_types_data();
        let mut logs_data_bytes = vec![];
        logs_data.encode(&mut logs_data_bytes).unwrap();
        _test_encode_logs_body_all_field_types_generic(&RawLogsData::new(&logs_data_bytes));
    }

    fn _generate_test_data_all_field_types() -> LogsData {
        let attr_values = vec![
            AnyValue::new_string("terry"),
            AnyValue::new_bool(true),
            AnyValue::new_int(5),
            AnyValue::new_double(2.0),
            AnyValue::new_bytes(b"hi"),
            AnyValue { value: None },
            AnyValue::new_array(vec![AnyValue::new_bool(true)]),
            AnyValue::new_kvlist(vec![KeyValue::new("key1", AnyValue::new_bool(true))]),
        ];
        let mut attributes = attr_values
            .into_iter()
            .enumerate()
            .map(|(i, val)| KeyValue {
                key: format!("{i:?}"),
                value: Some(val),
            })
            .collect::<Vec<_>>();

        // test none value
        attributes.push(KeyValue {
            key: "noneval".to_string(),
            value: None,
        });

        LogsData::new(vec![ResourceLogs {
            resource: None,
            schema_url: "".to_string(),
            scope_logs: vec![ScopeLogs {
                scope: None,
                schema_url: "".to_string(),
                log_records: vec![
                    LogRecord::build()
                        .time_unix_nano(0u64)
                        .severity_number(SeverityNumber::Info)
                        .body(AnyValue::new_string(""))
                        .attributes(attributes)
                        .finish(),
                ],
            }],
        }])
    }

    fn _test_attributes_all_field_types_generic<T>(logs_data: T)
    where
        T: LogsDataView,
    {
        let result = encode_logs_otap_batch(&logs_data);
        assert!(result.is_ok());

        let otap_batch = result.unwrap();
        let logs_attrs = otap_batch.get(ArrowPayloadType::LogAttrs).unwrap();

        // if the generated test data changes, the values can be found by rerunning the test
        // and inspecting the test failures
        let expected_serialized_array = vec![159, 245, 255];
        let expected_serialized_kvs = vec![191, 100, 107, 101, 121, 49, 245, 255];

        let expected_attrs = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    consts::ATTRIBUTE_KEY,
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(
                    consts::ATTRIBUTE_STR,
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
                Field::new(
                    consts::ATTRIBUTE_INT,
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Int64)),
                    true,
                ),
                Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
                Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true),
                Field::new(
                    consts::ATTRIBUTE_BYTES,
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Binary)),
                    true,
                ),
                Field::new(
                    consts::ATTRIBUTE_SER,
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Binary)),
                    true,
                ),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![
                    0, 0, 0, 0, 0, 0, 0, 0, 0,
                ])),
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(0..9),
                    Arc::new(StringArray::from(vec![
                        Some("0"),
                        Some("1"),
                        Some("2"),
                        Some("3"),
                        Some("4"),
                        Some("5"),
                        Some("6"),
                        Some("7"),
                        Some("noneval"),
                    ])),
                )),
                Arc::new(UInt8Array::from_iter_values([
                    AttributeValueType::Str as u8,
                    AttributeValueType::Bool as u8,
                    AttributeValueType::Int as u8,
                    AttributeValueType::Double as u8,
                    AttributeValueType::Bytes as u8,
                    AttributeValueType::Empty as u8,
                    AttributeValueType::Slice as u8,
                    AttributeValueType::Map as u8,
                    AttributeValueType::Empty as u8,
                ])),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter([
                        Some(0), // "terry"
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ]),
                    Arc::new(StringArray::from(vec![Some("terry")])),
                )),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter([
                        None,
                        None,
                        Some(0), // 5
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ]),
                    Arc::new(Int64Array::from(vec![Some(5)])),
                )),
                Arc::new(Float64Array::from(vec![
                    None,
                    None,
                    None,
                    Some(2.0),
                    None,
                    None,
                    None,
                    None,
                    None,
                ])),
                Arc::new(BooleanArray::from(vec![
                    None,
                    Some(true),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                ])),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter([
                        None,
                        None,
                        None,
                        None,
                        Some(0), // b"hi"
                        None,
                        None,
                        None,
                        None,
                    ]),
                    Arc::new(BinaryArray::from(vec![Some(b"hi".to_vec().as_slice())])),
                )),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter(vec![
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(0), // expected slice
                        Some(1), // expected map
                        None,
                    ]),
                    Arc::new(BinaryArray::from(vec![
                        Some(expected_serialized_array.as_slice()),
                        Some(expected_serialized_kvs.as_slice()),
                    ])),
                )),
            ],
        )
        .unwrap();

        assert_eq!(logs_attrs, &expected_attrs);

        // check the serialized values are what is expected
        let mut proto_buf = ProtoBuffer::default();
        proto_encode_cbor_bytes(&expected_serialized_array, &mut proto_buf).unwrap();
        let deserialized_array = AnyValue::decode(proto_buf.as_ref()).unwrap();
        assert_eq!(
            deserialized_array.value,
            Some(any_value::Value::ArrayValue(ArrayValue {
                values: vec![AnyValue::new_bool(true)]
            }))
        );

        proto_buf.clear();
        proto_encode_cbor_bytes(&expected_serialized_kvs, &mut proto_buf).unwrap();
        let deserialized_kvs = AnyValue::decode(proto_buf.as_ref()).unwrap();
        assert_eq!(
            deserialized_kvs.value,
            Some(any_value::Value::KvlistValue(KeyValueList {
                values: vec![KeyValue::new("key1", AnyValue::new_bool(true))]
            }))
        );
    }

    #[test]
    fn test_attributes_all_field_types_proto_struct() {
        let logs_data = _generate_test_data_all_field_types();
        _test_attributes_all_field_types_generic(logs_data)
    }

    #[test]
    fn test_attributes_all_field_types_proto_bytes() {
        let logs_data = _generate_test_data_all_field_types();
        let mut logs_data_bytes = vec![];
        logs_data.encode(&mut logs_data_bytes).unwrap();
        _test_attributes_all_field_types_generic(RawLogsData::new(&logs_data_bytes));
    }

    #[test]
    fn test_encode_logs_num_items_counts_rows() {
        use crate::otap::OtapArrowRecords;
        use crate::proto::opentelemetry::common::v1::{AnyValue, InstrumentationScope, KeyValue};
        use crate::proto::opentelemetry::logs::v1::{
            LogRecord, LogsData, ResourceLogs, ScopeLogs, SeverityNumber,
        };
        use crate::proto::opentelemetry::resource::v1::Resource;

        // Build logs with at least one attribute per record so log ids are set
        let logs: Vec<LogRecord> = (0..3)
            .map(|i| {
                LogRecord::build()
                    .time_unix_nano(i as u64)
                    .severity_number(SeverityNumber::Info)
                    .body(AnyValue::new_string(format!("log{i}")))
                    .attributes(vec![KeyValue::new("k", AnyValue::new_string("v"))])
                    .finish()
            })
            .collect();

        let logs_data = LogsData::new(vec![ResourceLogs::new(
            Resource::default(),
            vec![ScopeLogs::new(
                InstrumentationScope::build().name("lib").finish(),
                logs,
            )],
        )]);

        let rec = encode_logs_otap_batch(&logs_data).expect("encode logs");
        assert!(matches!(rec, OtapArrowRecords::Logs(_)));
        let n = rec.num_items();
        assert!(n >= 3, "expected at least 3 log rows, got {n}");
    }

    fn _generate_traces_data_all_fields() -> TracesData {
        let a_trace_id: TraceId = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let a_span_id: SpanId = [17, 18, 19, 20, 21, 22, 23, 24];
        let a_parent_span_id: SpanId = [27, 28, 19, 20, 21, 22, 23, 24];

        TracesData::new(vec![
            ResourceSpans::new(
                Resource::build()
                    .attributes(vec![KeyValue::new(
                        "attr1",
                        AnyValue::new_string("some_value"),
                    )])
                    .dropped_attributes_count(123u32)
                    .finish(),
                vec![
                    ScopeSpans::new(
                        InstrumentationScope::build()
                            .name("library")
                            .version("scopev1")
                            .attributes(vec![KeyValue::new(
                                "scope_attr1",
                                AnyValue::new_string("scope_val1"),
                            )])
                            .dropped_attributes_count(17u32)
                            .finish(),
                        vec![
                            Span::build()
                                .trace_id(a_trace_id.to_vec())
                                .span_id(a_span_id.to_vec())
                                .name("span_name_1")
                                .start_time_unix_nano(999u64)
                                .trace_state("some_state")
                                .end_time_unix_nano(1999u64)
                                .parent_span_id(a_parent_span_id.to_vec())
                                .flags(SpanFlags::TraceFlagsMask)
                                .dropped_attributes_count(7u32)
                                .dropped_events_count(11u32)
                                .dropped_links_count(29u32)
                                .kind(SpanKind::Consumer)
                                .status(Status::new(StatusCode::Error, "something happened"))
                                .events(vec![
                                    Event::build()
                                        .name("an_event")
                                        .time_unix_nano(456u64)
                                        .attributes(vec![KeyValue::new(
                                            "event_attr1",
                                            AnyValue::new_string("hi"),
                                        )])
                                        .dropped_attributes_count(12345u32)
                                        .finish(),
                                ])
                                .links(vec![
                                    Link::build()
                                        .trace_id(a_trace_id.to_vec())
                                        .span_id(a_span_id.to_vec())
                                        .trace_state("some link state")
                                        .dropped_attributes_count(567u32)
                                        .flags(7u32)
                                        .attributes(vec![KeyValue::new(
                                            "link_attr1",
                                            AnyValue::new_string("hello"),
                                        )])
                                        .flags(255u32)
                                        .finish(),
                                ])
                                .finish(),
                        ],
                    )
                    .set_schema_url("https://schema.opentelemetry.io/scope_schema"),
                ],
            )
            .set_schema_url("https://schema.opentelemetry.io/resource_schema"),
        ])
    }

    fn _test_traces_data_all_fields<T>(traces_view: &T)
    where
        T: TracesView,
    {
        let a_trace_id: TraceId = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let a_span_id: SpanId = [17, 18, 19, 20, 21, 22, 23, 24];
        let a_parent_span_id: SpanId = [27, 28, 19, 20, 21, 22, 23, 24];

        let otap_batch = encode_spans_otap_batch(traces_view).unwrap();

        let expected_span_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt16, true).with_plain_encoding(),
                Field::new(
                    "resource",
                    DataType::Struct(
                        vec![
                            Field::new("id", DataType::UInt16, true).with_plain_encoding(),
                            Field::new(
                                "schema_url",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                            Field::new("dropped_attributes_count", DataType::UInt32, true),
                        ]
                        .into(),
                    ),
                    true,
                ),
                Field::new(
                    "scope",
                    DataType::Struct(
                        vec![
                            Field::new("id", DataType::UInt16, true).with_plain_encoding(),
                            Field::new(
                                "name",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                            Field::new(
                                "version",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                            Field::new("dropped_attributes_count", DataType::UInt32, true),
                        ]
                        .into(),
                    ),
                    true,
                ),
                Field::new(
                    "schema_url",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    true,
                ),
                Field::new(
                    "start_time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    false,
                ),
                Field::new(
                    "duration_time_unix_nano",
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::Duration(TimeUnit::Nanosecond)),
                    ),
                    false,
                ),
                Field::new("trace_id", DataType::FixedSizeBinary(16), false),
                Field::new("span_id", DataType::FixedSizeBinary(8), false),
                Field::new(
                    "trace_state",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    true,
                ),
                Field::new("parent_span_id", DataType::FixedSizeBinary(8), true),
                Field::new("flags", DataType::UInt32, true),
                Field::new(
                    "name",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new(
                    "kind",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Int32)),
                    true,
                ),
                Field::new("dropped_attributes_count", DataType::UInt32, true),
                Field::new("dropped_events_count", DataType::UInt32, true),
                Field::new("dropped_links_count", DataType::UInt32, true),
                Field::new(
                    "status",
                    DataType::Struct(
                        vec![
                            Field::new(
                                "code",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Int32),
                                ),
                                true,
                            ),
                            Field::new(
                                "status_message",
                                DataType::Dictionary(
                                    Box::new(DataType::UInt8),
                                    Box::new(DataType::Utf8),
                                ),
                                true,
                            ),
                        ]
                        .into(),
                    ),
                    true,
                ),
            ])),
            vec![
                // id
                Arc::new(UInt16Array::from_iter(vec![Some(0)])),
                // resource
                Arc::new(StructArray::from(vec![
                    (
                        Arc::new(Field::new("id", DataType::UInt16, true).with_plain_encoding()),
                        // resource.id
                        Arc::new(UInt16Array::from(vec![0])) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "schema_url",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        // resource.schema_url
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0]),
                            Arc::new(StringArray::from_iter_values(vec![
                                "https://schema.opentelemetry.io/resource_schema",
                            ])),
                        )) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "dropped_attributes_count",
                            DataType::UInt32,
                            true,
                        )),
                        // resource.dropped_attributes.count
                        Arc::new(UInt32Array::from(vec![123])) as ArrayRef,
                    ),
                ])),
                // scope
                Arc::new(StructArray::from(vec![
                    (
                        Arc::new(Field::new("id", DataType::UInt16, true).with_plain_encoding()),
                        // scope.id
                        Arc::new(UInt16Array::from(vec![0])) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "name",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        // scope.name
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0]),
                            Arc::new(StringArray::from(vec!["library"])),
                        )) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "version",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        // scope.version
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0]),
                            Arc::new(StringArray::from(vec!["scopev1"])),
                        )) as ArrayRef,
                    ),
                    (
                        Arc::new(Field::new(
                            "dropped_attributes_count",
                            DataType::UInt32,
                            true,
                        )),
                        // scope.dropped_attributes.count
                        Arc::new(UInt32Array::from(vec![17])) as ArrayRef,
                    ),
                ])) as ArrayRef,
                // schema_url
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec![
                        "https://schema.opentelemetry.io/scope_schema",
                    ])),
                )) as ArrayRef,
                // timestamps
                Arc::new(TimestampNanosecondArray::from(vec![999]).with_timezone(UTC_TIME_ZONE)),
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(DurationNanosecondArray::from(vec![1000])),
                )),
                // trace_id
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(vec![a_trace_id.to_vec()].into_iter())
                        .unwrap(),
                ),
                // span_id
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(vec![a_span_id.to_vec()].into_iter())
                        .unwrap(),
                ),
                // trace_state
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(StringArray::from(vec!["some_state"])),
                )) as ArrayRef,
                // parent_span_id
                Arc::new(
                    FixedSizeBinaryArray::try_from_iter(
                        vec![a_parent_span_id.to_vec()].into_iter(),
                    )
                    .unwrap(),
                ),
                // flags
                Arc::new(UInt32Array::from_iter_values([255])),
                // name
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(StringArray::from(vec!["span_name_1"])),
                )) as ArrayRef,
                // kind
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(Int32Array::from(vec![SpanKind::Consumer as i32])),
                )),
                // dropped_attributes_count
                Arc::new(UInt32Array::from(vec![7])) as ArrayRef,
                // dropped_events_count
                Arc::new(UInt32Array::from(vec![11])) as ArrayRef,
                // dropped_links_count
                Arc::new(UInt32Array::from(vec![29])) as ArrayRef,
                // status
                Arc::new(StructArray::from(vec![
                    // status code
                    (
                        Arc::new(Field::new(
                            "code",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Int32),
                            ),
                            true,
                        )),
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0]),
                            Arc::new(Int32Array::from(vec![StatusCode::Error as i32])),
                        )) as ArrayRef,
                    ),
                    // status message
                    (
                        Arc::new(Field::new(
                            "status_message",
                            DataType::Dictionary(
                                Box::new(DataType::UInt8),
                                Box::new(DataType::Utf8),
                            ),
                            true,
                        )),
                        Arc::new(DictionaryArray::<UInt8Type>::new(
                            UInt8Array::from(vec![0]),
                            Arc::new(StringArray::from(vec!["something happened"])),
                        )) as ArrayRef,
                    ),
                ])) as ArrayRef,
            ],
        )
        .unwrap();
        let spans_rb = otap_batch.get(ArrowPayloadType::Spans).unwrap();
        compare_record_batches(spans_rb, &expected_span_batch);
        assert_eq!(spans_rb, &expected_span_batch);

        let expected_events_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt32, true).with_plain_encoding(),
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "time_unix_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                    true,
                ),
                Field::new(
                    "name",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("dropped_attributes_count", DataType::UInt32, true),
            ])),
            vec![
                // id
                Arc::new(UInt32Array::from_iter(vec![Some(0)])),
                // parent_id
                Arc::new(UInt16Array::from_iter(vec![0])),
                // time_unix_nano
                Arc::new(TimestampNanosecondArray::from(vec![456]).with_timezone(UTC_TIME_ZONE)),
                // name
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(StringArray::from(vec!["an_event"])),
                )) as ArrayRef,
                // dropped_attributes_count
                Arc::new(UInt32Array::from(vec![12345])) as ArrayRef,
            ],
        )
        .unwrap();
        let events_rb = otap_batch.get(ArrowPayloadType::SpanEvents).unwrap();
        compare_record_batches(events_rb, &expected_events_batch);
        assert_eq!(events_rb, &expected_events_batch);

        let expected_links_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::UInt32, true).with_plain_encoding(),
                Field::new("parent_id", DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    "trace_id",
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::FixedSizeBinary(16)),
                    ),
                    true,
                ),
                Field::new(
                    "span_id",
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::FixedSizeBinary(8)),
                    ),
                    true,
                ),
                Field::new(
                    "trace_state",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    true,
                ),
                Field::new("dropped_attributes_count", DataType::UInt32, true),
                Field::new("flags", DataType::UInt32, true),
            ])),
            vec![
                // id
                Arc::new(UInt32Array::from_iter(vec![Some(0)])),
                // parent_id
                Arc::new(UInt16Array::from_iter(vec![0])),
                // trace_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(
                        FixedSizeBinaryArray::try_from_iter(vec![a_trace_id.to_vec()].into_iter())
                            .unwrap(),
                    ),
                )) as ArrayRef,
                // span_id
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(
                        FixedSizeBinaryArray::try_from_iter(vec![a_span_id.to_vec()].into_iter())
                            .unwrap(),
                    ),
                )) as ArrayRef,
                // trace_state
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from(vec![0]),
                    Arc::new(StringArray::from(vec!["some link state"])),
                )) as ArrayRef,
                // dropped_attributes_count
                Arc::new(UInt32Array::from(vec![567])) as ArrayRef,
                // flags
                Arc::new(UInt32Array::from_iter_values([255])),
            ],
        )
        .unwrap();
        let links_rb = otap_batch.get(ArrowPayloadType::SpanLinks).unwrap();
        compare_record_batches(links_rb, &expected_links_batch);
        assert_eq!(links_rb, &expected_links_batch);

        let expected_event_attrs_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    "parent_id",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                    false,
                )
                .with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(UInt32Array::from_iter_values(vec![0])),
                )),
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["event_attr1"])),
                )),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["hi"])),
                )),
            ],
        )
        .unwrap();
        let event_attrs_rb = otap_batch.get(ArrowPayloadType::SpanEventAttrs).unwrap();
        compare_record_batches(event_attrs_rb, &expected_event_attrs_batch);
        assert_eq!(event_attrs_rb, &expected_event_attrs_batch);

        let expected_link_attrs_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    "parent_id",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt32)),
                    false,
                )
                .with_plain_encoding(),
                Field::new(
                    "key",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new("type", DataType::UInt8, false),
                Field::new(
                    "str",
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                    true,
                ),
            ])),
            vec![
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(UInt32Array::from_iter_values(vec![0])),
                )),
                Arc::new(DictionaryArray::<UInt8Type>::new(
                    UInt8Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["link_attr1"])),
                )),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(DictionaryArray::<UInt16Type>::new(
                    UInt16Array::from_iter_values(vec![0]),
                    Arc::new(StringArray::from_iter_values(vec!["hello"])),
                )),
            ],
        )
        .unwrap();
        let link_attrs_rb = otap_batch.get(ArrowPayloadType::SpanLinkAttrs).unwrap();
        compare_record_batches(link_attrs_rb, &expected_link_attrs_batch);
        assert_eq!(link_attrs_rb, &expected_link_attrs_batch);
    }

    #[test]
    fn test_spans_all_fields_proto_struct() {
        let traces_view = _generate_traces_data_all_fields();
        _test_traces_data_all_fields(&traces_view);
    }

    #[test]
    fn test_traces_all_fields_otap_view() {
        use crate::views::otap::OtapTracesView;
        let traces_view = _generate_traces_data_all_fields();
        let otap_batch = encode_spans_otap_batch(&traces_view).unwrap();
        let otap_traces_view = OtapTracesView::try_from(&otap_batch).unwrap();
        _test_traces_data_all_fields(&otap_traces_view);
    }

    #[test]
    fn test_traces_all_fields_proto_bytes() {
        let traces_data = _generate_traces_data_all_fields();
        let mut traces_data_bytes = vec![];
        traces_data.encode(&mut traces_data_bytes).unwrap();
        _test_traces_data_all_fields(&RawTraceData::new(&traces_data_bytes));
    }

    /// Scenario: Serialized traces have empty groups, missing scope metadata and unequal span runs.
    /// Guarantees: Each span retains its resource, scope, schema URLs and dropped counts.
    #[test]
    fn trace_metadata_runs_preserve_scope_and_resource() {
        use crate::testing::equiv::assert_equivalent;
        use crate::testing::round_trip::decode_traces;

        let mut traces = crate::testing::fixtures::traces_with_full_resource_and_scope();
        let first = &mut traces.resource_spans[0];
        first.schema_url = "resource-schema".into();
        first.resource.as_mut().unwrap().dropped_attributes_count = 7;
        let named = &mut first.scope_spans[0];
        named.schema_url = "scope-schema".into();
        named.scope.as_mut().unwrap().dropped_attributes_count = 13;
        first.scope_spans.push(ScopeSpans::default());
        first.scope_spans.push(ScopeSpans {
            spans: vec![Span::build().name("no-scope").finish()],
            ..Default::default()
        });
        traces.resource_spans.push(ResourceSpans::default());
        traces.resource_spans.push(ResourceSpans::new(
            Resource::default(),
            vec![ScopeSpans::new(
                InstrumentationScope::build().name("next").finish(),
                vec![Span::build().name("last").finish()],
            )],
        ));

        let wire = traces.encode_to_vec();
        let expected = [traces.into()];
        for batch in encode_trace_bytes(wire) {
            assert_equivalent(&expected, &[decode_traces(batch).into()]);
        }
    }

    /// Scenario: Separate wire occurrences supply the resource attributes and dropped count, and
    /// the final scope occurrence precedes all spans.
    /// Guarantees: Conversion agrees with Prost merging for this layout, retaining the early
    /// resource attributes and the later resource count and scope metadata.
    #[test]
    fn trace_repeated_metadata_matches_prost() {
        use prost::encoding::{bytes, message};

        let mut scope_spans = Vec::new();
        message::encode(
            1,
            &InstrumentationScope::build().name("early").finish(),
            &mut scope_spans,
        );
        message::encode(
            1,
            &InstrumentationScope::build()
                .name("late")
                .version("v2")
                .attributes(vec![KeyValue::new("scope", AnyValue::new_int(1))])
                .dropped_attributes_count(3u32)
                .finish(),
            &mut scope_spans,
        );
        message::encode(2, &Span::build().name("span").finish(), &mut scope_spans);

        let mut resource_spans = Vec::new();
        message::encode(
            1,
            &Resource::build()
                .attributes(vec![KeyValue::new("resource", AnyValue::new_int(2))])
                .finish(),
            &mut resource_spans,
        );
        bytes::encode(2, &scope_spans, &mut resource_spans);
        message::encode(
            1,
            &Resource::build().dropped_attributes_count(7u32).finish(),
            &mut resource_spans,
        );

        let mut wire = Vec::new();
        bytes::encode(1, &resource_spans, &mut wire);
        let prost = TracesData::decode(wire.as_slice()).unwrap();
        let expected = encode_spans_otap_batch(&prost).unwrap();
        for actual in encode_trace_bytes(wire) {
            for payload in [
                ArrowPayloadType::Spans,
                ArrowPayloadType::ResourceAttrs,
                ArrowPayloadType::ScopeAttrs,
            ] {
                assert_eq!(actual.get(payload).unwrap(), expected.get(payload).unwrap());
            }
        }
    }

    /// Scenario: Raw trace scopes contain duplicate metadata between or after spans.
    /// Guarantees: Span rows preserve the legacy raw-view lookup order, including the last cached
    /// occurrence for rows that precede any update in the second traversal.
    #[test]
    fn trace_repeated_scope_preserves_row_metadata() {
        use prost::encoding::{bytes, message};

        for (between, trailing, expected_names) in
            [(Some("B"), "C", ["B", "C"]), (None, "B", ["B", "B"])]
        {
            let mut scope_spans = Vec::new();
            let encode_scope = |name, buf: &mut Vec<u8>| {
                message::encode(1, &InstrumentationScope::build().name(name).finish(), buf);
            };
            encode_scope("A", &mut scope_spans);
            message::encode(2, &Span::build().name("one").finish(), &mut scope_spans);
            if let Some(name) = between {
                encode_scope(name, &mut scope_spans);
            }
            message::encode(2, &Span::build().name("two").finish(), &mut scope_spans);
            encode_scope(trailing, &mut scope_spans);

            let mut resource_spans = Vec::new();
            bytes::encode(2, &scope_spans, &mut resource_spans);
            let mut wire = Vec::new();
            bytes::encode(1, &resource_spans, &mut wire);
            for batch in encode_trace_bytes(wire) {
                let scopes = trace_scope_column(&batch);
                let names =
                    StringArrayAccessor::try_new(scopes.column_by_name(consts::NAME).unwrap())
                        .unwrap();
                assert_eq!([names.str_at(0), names.str_at(1)], expected_names.map(Some));
            }
        }
    }

    /// Scenario: A single raw scope has duplicate scalar fields on either side of an attribute.
    /// Guarantees: Reading scope attributes does not change which scalar occurrence span rows use.
    #[test]
    fn trace_repeated_scope_scalars_preserve_fresh_lookup() {
        use prost::encoding::{bytes, message};

        let mut scope = InstrumentationScope::build()
            .name("first")
            .version("v1")
            .dropped_attributes_count(3u32)
            .finish()
            .encode_to_vec();
        message::encode(3, &KeyValue::new("scope", AnyValue::new_int(1)), &mut scope);
        InstrumentationScope::build()
            .name("last")
            .version("v2")
            .dropped_attributes_count(7u32)
            .finish()
            .encode(&mut scope)
            .unwrap();

        let mut scope_spans = Vec::new();
        bytes::encode(1, &scope, &mut scope_spans);
        message::encode(2, &Span::build().name("span").finish(), &mut scope_spans);
        let mut resource_spans = Vec::new();
        bytes::encode(2, &scope_spans, &mut resource_spans);
        let mut wire = Vec::new();
        bytes::encode(1, &resource_spans, &mut wire);

        for batch in encode_trace_bytes(wire) {
            let scopes = trace_scope_column(&batch);
            for (column, expected) in [(consts::NAME, "first"), (consts::VERSION, "v1")] {
                let values =
                    StringArrayAccessor::try_new(scopes.column_by_name(column).unwrap()).unwrap();
                assert_eq!(values.str_at(0), Some(expected));
            }
            let counts = scopes
                .column_by_name(consts::DROPPED_ATTRIBUTES_COUNT)
                .unwrap()
                .as_any()
                .downcast_ref::<UInt32Array>()
                .unwrap();
            assert_eq!(counts.values(), &[3]);
        }
    }

    fn encode_trace_bytes(wire: Vec<u8>) -> [OtapArrowRecords; 2] {
        use crate::{OtlpProtoBytes, TryIntoWithOptions};

        [
            encode_spans_otap_batch(&RawTraceData::new(&wire)).unwrap(),
            OtlpProtoBytes::ExportTracesRequest(wire.into())
                .try_into_with_default()
                .unwrap(),
        ]
    }

    fn trace_scope_column(batch: &OtapArrowRecords) -> &StructArray {
        batch
            .get(ArrowPayloadType::Spans)
            .unwrap()
            .column_by_name(consts::SCOPE)
            .unwrap()
            .as_any()
            .downcast_ref()
            .unwrap()
    }

    /// I'm a small helper function for examining differences between expected and under-test
    /// `RecordBatch`es. For large `RecordBatch`es, I produce debug output that's much simpler to
    /// understand than the results of an `assert_eq!` failure.
    fn compare_record_batches(a: &RecordBatch, b: &RecordBatch) {
        //  Ideally we could use something like
        //  https://docs.rs/datafusion/48.0.1/datafusion/macro.assert_batches_eq.html but right now
        //  it doesn't support the nested types we rely on, so this hack will have to suffice.
        if a == b {
            return;
        }

        let a_schema = a.schema();
        let b_schema = b.schema();
        let a_names: Vec<_> = a_schema
            .fields()
            .into_iter()
            .map(|field| field.name())
            .collect();
        let b_names: Vec<_> = b_schema
            .fields()
            .into_iter()
            .map(|field| field.name())
            .collect();
        assert_eq!(a_names, b_names);

        for field in a.schema().fields() {
            let col_name = field.name();
            let a_field = a_schema.field_with_name(col_name).unwrap();
            let b_field = b_schema.field_with_name(col_name).unwrap();
            if a_field != b_field {
                dbg!(col_name, a_field, b_field);
            }

            let a_col = format!("{:?}", a.column_by_name(col_name).unwrap());
            let b_col = format!("{:?}", b.column_by_name(col_name).unwrap());
            if a_col != b_col {
                dbg!(col_name, a_col, b_col);
            }
        }
    }

    /// Scenario: Full logs, traces, and metrics payloads are encoded into OTAP
    /// record batches, and every timestamp column of every produced payload
    /// type is inspected.
    /// Guarantees: The encoders never emit a timestamp column without the UTC
    /// time zone, so OTAP data placed on the wire always satisfies the
    /// producer requirement in section 5.5.2 of the OTAP spec.
    #[test]
    fn test_encoders_emit_utc_timestamps_for_all_signals() {
        use crate::otap::OtapArrowRecords;

        /// Asserts every timestamp column in the batch carries UTC, and returns
        /// how many timestamp columns were checked.
        fn check(records: &OtapArrowRecords, label: &str) -> usize {
            let expected = DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into()));

            let mut checked = 0;
            for payload_type in records.allowed_payload_types() {
                let Some(batch) = records.get(*payload_type) else {
                    continue;
                };

                for field in batch.schema_ref().fields() {
                    // Unwrap a dictionary encoding to inspect the value type.
                    let data_type = match field.data_type() {
                        DataType::Dictionary(_, value_type) => value_type.as_ref(),
                        other => other,
                    };

                    if let DataType::Timestamp(unit, _) = data_type {
                        assert_eq!(
                            data_type,
                            &expected,
                            "{label}/{payload_type:?} column `{}` must be UTC, got unit {unit:?}",
                            field.name()
                        );
                        checked += 1;
                    }
                }
            }
            checked
        }

        let logs =
            encode_logs_otap_batch(&crate::testing::fixtures::logs_with_full_resource_and_scope())
                .expect("encode logs");
        let logs_checked = check(&logs, "logs");
        assert!(
            logs_checked > 0,
            "expected at least one logs timestamp column"
        );

        let traces = encode_spans_otap_batch(
            &crate::testing::fixtures::traces_with_full_resource_and_scope(),
        )
        .expect("encode traces");
        let traces_checked = check(&traces, "traces");
        assert!(
            traces_checked > 0,
            "expected at least one traces timestamp column"
        );

        let metrics = encode_metrics_otap_batch(
            &crate::testing::fixtures::metrics_sum_with_full_resource_and_scope(),
        )
        .expect("encode metrics");
        let metrics_checked = check(&metrics, "metrics");
        assert!(
            metrics_checked > 0,
            "expected at least one metrics timestamp column"
        );
    }
}
