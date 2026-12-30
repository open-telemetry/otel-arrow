// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Telemetry endpoints.
//!
//! - /api/v1/telemetry/live-schema - current semantic conventions registry
//! - /api/v1/telemetry/logs - retained internal logs from the in-memory log tap
//! - /api/v1/telemetry/logs/level - set or reset the running engine's internal log filter
//! - /api/v1/telemetry/logs/stream - live internal log stream over WebSocket
//! - /api/v1/telemetry/metrics - current aggregated metrics in JSON, line protocol, or Prometheus text format
//! - /api/v1/telemetry/metrics/aggregate - aggregated metrics grouped by metric set name and optional attributes

use crate::AppState;
use crate::convert::json_shape;
#[cfg(feature = "live-logs-ws")]
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use otel_arrow_dfe_admin_types::telemetry as api;
use otel_arrow_dfe_config::pipeline::telemetry::AttributeValue as ResourceAttributeValue;
use otel_arrow_dfe_config::settings::telemetry::logs::LogLevel;
use otel_arrow_dfe_telemetry::attributes::{AttributeSetHandler, AttributeValue};
use otel_arrow_dfe_telemetry::descriptor::{
    Instrument, MetricValueType, MetricsDescriptor, MetricsField,
};
use otel_arrow_dfe_telemetry::event::LogEvent;
use otel_arrow_dfe_telemetry::instrument::{DistributionValue, Mmsc};
use otel_arrow_dfe_telemetry::log_tap::{LogQuery, LogQueryResult, RetainedLogEvent};
use otel_arrow_dfe_telemetry::metrics::{MetricValue, MetricsIterator};
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use otel_arrow_dfe_telemetry::self_tracing::format_log_record_to_string;
use otel_arrow_dfe_telemetry::semconv::SemConvRegistry;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
#[cfg(feature = "live-logs-ws")]
use std::sync::Arc;
#[cfg(feature = "live-logs-ws")]
use tokio::sync::broadcast;

/// All the routes for telemetry.
pub(crate) fn routes() -> Router<AppState> {
    let router = Router::new()
        .route("/telemetry/live-schema", get(get_live_schema))
        .route(
            "/telemetry/logs/level",
            put(set_log_level).delete(reset_log_level),
        )
        .route("/telemetry/logs", get(get_logs))
        .route("/telemetry/metrics", get(get_metrics))
        .route("/telemetry/metrics/aggregate", get(get_metrics_aggregate))
        .route("/metrics", get(get_metrics));

    #[cfg(feature = "live-logs-ws")]
    let router = router.route("/telemetry/logs/stream", get(ws_logs_stream));

    router
}

async fn set_log_level(
    State(state): State<AppState>,
    Json(filter): Json<api::LogFilter>,
) -> Response {
    update_log_level(state, Some(filter.level)).await
}

async fn reset_log_level(State(state): State<AppState>) -> Response {
    update_log_level(state, None).await
}

async fn update_log_level(state: AppState, level: Option<LogLevel>) -> Response {
    match state
        .run_terminal_control_plane(move |controller| controller.set_log_level(level))
        .await
    {
        Ok(level) => Json(api::LogFilter { level }).into_response(),
        Err(error) => {
            let status = match error {
                crate::ControlPlaneError::RolloutConflict => StatusCode::CONFLICT,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, Json(error.as_operation_error())).into_response()
        }
    }
}

/// All metric sets.
#[derive(Serialize)]
struct MetricsWithMetadata {
    /// Timestamp when the metrics were collected.
    timestamp: String,
    /// List of metric sets with their values.
    metric_sets: Vec<MetricSetWithMetadata>,
}

/// Metric set (aka multivariate metrics).
#[derive(Serialize)]
struct MetricSetWithMetadata {
    /// Name of the metric set.
    name: String,
    /// Brief of the metric set.
    brief: String,
    /// Attributes associated with this metric set.
    attributes: HashMap<String, AttributeValue>,
    /// Individual metrics within this set.
    metrics: Vec<MetricDataPointWithMetadata>,
}

/// Metric data point with metadata.
#[derive(Serialize)]
struct MetricDataPointWithMetadata {
    /// Descriptor for retrieving metric metadata
    #[serde(flatten)]
    metadata: MetricsField,
    /// Attributes that identify this metric data point.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    attributes: HashMap<String, AttributeValue>,
    /// Current value.
    #[serde(serialize_with = "serialize_metric_value")]
    value: MetricValue,
}

/// Returns true for a distribution that recorded nothing this interval.
///
/// An empty distribution has no min, max or quantile to report -- those fields
/// are zeros carrying no observation -- so it is omitted from the rendered
/// output entirely. Zero-filtering in the registry is per metric-set bucket,
/// not per field, so a set with any active field still yields its idle
/// distribution siblings here.
fn is_empty_distribution(value: &MetricValue) -> bool {
    matches!(value, MetricValue::Distribution(d) if d.is_empty())
}

/// Quantiles estimated for bucketed distributions on the admin endpoints.
///
/// Must stay sorted in non-decreasing order and aligned with the
/// `p50`/`p90`/`p99` fields of [`api::DistributionDetails`].
///
/// TODO: the Prometheus and line-protocol renderers still expose only the
/// exact summary statistics for a distribution, so the bucket detail visible
/// in the JSON endpoints is invisible to a scraper. Exposing it needs a
/// format decision that JSON did not: Prometheus native histograms carry the
/// buckets faithfully but require the protobuf exposition format, whereas
/// classic `_bucket` series or quantile-labelled summaries fit the text
/// format at the cost of fidelity.
const ADMIN_QUANTILES: [f64; 3] = [0.5, 0.9, 0.99];

/// Serializes a [`MetricValue`] for the JSON admin endpoints.
///
/// `MetricValue` has no serde implementation: a distribution's canonical wire
/// form is the OTLP exponential histogram, which the OTLP export path emits
/// directly. The JSON endpoints render a distribution as its min/max/sum/count
/// summary, matching the Prometheus and line-protocol renderings, plus -- for
/// the bucketed tiers only -- a `details` object carrying the exact-zero
/// count, the relative error bound, and quantile estimates computed here from
/// the live histogram.
///
/// The whole `details` object is one bucket walk: the quantile pass reports
/// the zero count it recovered on the way, so nothing here scans the buckets
/// twice. The basic tier encodes no buckets, so it emits no `details` at all.
///
/// The raw bucket counts are available only through the OTLP export. Sending
/// estimates rather than buckets keeps this endpoint cheap for its
/// human-facing consumers, but note that quantiles cannot be merged: a client
/// holding summaries from several series cannot combine them, and the quantile
/// set is fixed by `ADMIN_QUANTILES`. Cross-series aggregation is therefore
/// performed here, against the histograms, before serialization.
fn serialize_metric_value<S>(value: &MetricValue, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeStruct;

    match value {
        MetricValue::U64(v) => serializer.serialize_u64(*v),
        MetricValue::F64(v) => serializer.serialize_f64(*v),
        MetricValue::Distribution(d) => {
            let (count, sum, min, max) = d.summary();
            if count == 0 {
                // Collectors drop empty distributions, so this is only reached
                // for a value assembled elsewhere. min/max/sum are meaningless
                // without an observation, so report the count alone rather than
                // inviting a consumer to read them.
                let mut state = serializer.serialize_struct("DistributionValue", 1)?;
                state.serialize_field("count", &0_u64)?;
                return state.end();
            }
            let details = distribution_details(d);
            let fields = if details.is_some() { 5 } else { 4 };

            let mut state = serializer.serialize_struct("DistributionValue", fields)?;
            state.serialize_field("min", &min)?;
            state.serialize_field("max", &max)?;
            state.serialize_field("sum", &sum)?;
            state.serialize_field("count", &count)?;
            if let Some(details) = &details {
                state.serialize_field("details", details)?;
            }
            state.end()
        }
    }
}

/// Collects the bucket-derived part of a distribution in a single pass.
///
/// Returns `None` for the basic tier, which encodes no buckets and so has no
/// zero population to report and no quantiles to estimate.
fn distribution_details(d: &DistributionValue) -> Option<api::DistributionDetails> {
    let mut estimates = [0.0_f64; ADMIN_QUANTILES.len()];
    // One walk over the buckets yields both the estimates and the zero count;
    // asking for the zero count separately would repeat that walk.
    let totals = d.quantiles(&ADMIN_QUANTILES, &mut estimates)?;
    // NaN is not representable in JSON, so an estimate without an underlying
    // observation is reported as an absent field rather than a misleading 0.0.
    let finite = |v: f64| if v.is_finite() { Some(v) } else { None };
    Some(api::DistributionDetails {
        zero_count: totals.zero_count,
        relative_error: d.relative_error().unwrap_or(0.0),
        p50: finite(estimates[0]),
        p90: finite(estimates[1]),
        p99: finite(estimates[2]),
    })
}

/// Serializes a name-keyed map of [`MetricValue`]s (see
/// [`serialize_metric_value`]).
fn serialize_metric_value_map<S>(
    values: &HashMap<String, MetricValue>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeMap;

    /// Newtype that applies [`serialize_metric_value`] to a map value.
    struct Value<'a>(&'a MetricValue);

    impl Serialize for Value<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serialize_metric_value(self.0, serializer)
        }
    }

    let mut map = serializer.serialize_map(Some(values.len()))?;
    for (name, value) in values {
        map.serialize_entry(name, &Value(value))?;
    }
    map.end()
}

/// Container of all aggregated metrics (no metadata).
#[derive(Serialize)]
struct AllMetrics {
    timestamp: String,
    metric_sets: Vec<MetricSet>,
}

#[derive(Serialize)]
struct MetricSet {
    name: String,
    attributes: HashMap<String, AttributeValue>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    data_point_attributes: HashMap<String, AttributeValue>,
    #[serde(serialize_with = "serialize_metric_value_map")]
    metrics: HashMap<String, MetricValue>,
}

type LogsQuery = api::LogsQuery;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OutputFormat {
    Json,
    JsonCompact,
    LineProtocol,
    #[default]
    Prometheus,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
struct MetricsQuery {
    #[serde(default)]
    reset: bool,
    #[serde(default)]
    format: Option<OutputFormat>,
    #[serde(default)]
    keep_all_zeroes: bool,
}

impl MetricsQuery {
    #[must_use]
    fn output_format(&self) -> OutputFormat {
        self.format.unwrap_or_default()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct AggregateQuery {
    #[serde(default)]
    reset: bool,
    #[serde(default)]
    attrs: Option<String>,
    #[serde(default)]
    format: Option<OutputFormat>,
}

impl AggregateQuery {
    #[must_use]
    fn output_format(&self) -> OutputFormat {
        self.format.unwrap_or_default()
    }
}

/// Internal representation of an aggregated group.
struct AggregateGroup {
    /// Metric set name (descriptor name)
    name: String,
    /// Type of the entities the metric set belongs to, which is its Prometheus scope name.
    entity_type: &'static str,
    /// Metric field descriptors merged across all descriptors sharing this scope name.
    fields: Vec<MetricsField>,
    /// Selected attributes for this group
    attributes: HashMap<String, AttributeValue>,
    /// Aggregated metrics by field name
    metrics: HashMap<String, MetricValue>,
}

#[derive(Serialize)]
pub(crate) struct LogsResponse {
    oldest_seq: Option<u64>,
    newest_seq: Option<u64>,
    next_seq: u64,
    truncated_before_seq: Option<u64>,
    dropped_on_ingest: u64,
    dropped_on_retention: u64,
    retained_bytes: usize,
    logs: Vec<LogEntry>,
}

#[derive(Serialize)]
struct LogEntry {
    seq: u64,
    timestamp: String,
    level: String,
    target: String,
    event_name: String,
    file: Option<String>,
    line: Option<u32>,
    rendered: String,
    contexts: Vec<ResolvedLogContext>,
}

#[derive(Serialize)]
struct ResolvedLogContext {
    entity_key: String,
    schema_name: Option<String>,
    attributes: HashMap<String, AttributeValue>,
}

fn logs_response(registry: &TelemetryRegistryHandle, result: LogQueryResult) -> LogsResponse {
    LogsResponse {
        oldest_seq: result.oldest_seq,
        newest_seq: result.newest_seq,
        next_seq: result.next_seq,
        truncated_before_seq: result.truncated_before_seq,
        dropped_on_ingest: result.dropped_on_ingest,
        dropped_on_retention: result.dropped_on_retention,
        retained_bytes: result.retained_bytes,
        logs: result
            .logs
            .iter()
            .map(|entry| render_log_entry(registry, entry))
            .collect(),
    }
}

fn render_log_entry(registry: &TelemetryRegistryHandle, entry: &RetainedLogEvent) -> LogEntry {
    let callsite = entry.event.record.callsite();
    LogEntry {
        seq: entry.seq,
        timestamp: chrono::DateTime::<chrono::Utc>::from(entry.event.time).to_rfc3339(),
        level: callsite.level().to_string(),
        target: callsite.target().to_string(),
        event_name: callsite.name().to_string(),
        file: callsite.file().map(str::to_string),
        line: callsite.line(),
        rendered: render_log_message(&entry.event),
        contexts: resolve_log_contexts(registry, &entry.event),
    }
}

fn render_log_message(event: &LogEvent) -> String {
    format_log_record_to_string(Some(event.time), &event.record)
}

fn resolve_log_contexts(
    registry: &TelemetryRegistryHandle,
    event: &LogEvent,
) -> Vec<ResolvedLogContext> {
    event
        .record
        .context
        .iter()
        .map(|entity_key| {
            registry
                .visit_entity(*entity_key, |attrs| ResolvedLogContext {
                    entity_key: format!("{entity_key:?}"),
                    schema_name: Some(attrs.schema_name().to_string()),
                    attributes: attrs
                        .iter_attributes()
                        .map(|(key, value)| (key.to_string(), value.into_owned()))
                        .collect(),
                })
                .unwrap_or_else(|| ResolvedLogContext {
                    entity_key: format!("{entity_key:?}"),
                    schema_name: None,
                    attributes: HashMap::new(),
                })
        })
        .collect()
}

/// Handler for the /live-schema endpoint.
///
/// This reflects the current live schema of the metrics registry.
pub async fn get_live_schema(
    State(state): State<AppState>,
) -> Result<Json<SemConvRegistry>, StatusCode> {
    Ok(Json(state.metrics_registry.generate_semconv_registry()))
}

/// Handler for the `/telemetry/logs` endpoint.
pub async fn get_logs(
    State(state): State<AppState>,
    Query(q): Query<LogsQuery>,
) -> Result<Json<api::LogsResponse>, StatusCode> {
    let Some(log_tap) = state.log_tap.as_ref() else {
        return Err(StatusCode::NOT_FOUND);
    };

    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    let result = log_tap.query(LogQuery {
        after: q.after,
        limit,
    });
    Ok(Json(json_shape(&logs_response(
        &state.metrics_registry,
        result,
    ))))
}

/// Handler for the `/api/v1/telemetry/metrics` endpoint.
/// Supports multiple output formats and optional reset.
///
/// Query parameters:
/// - `reset` (bool, default false): whether to reset metrics after reading.
/// - `format` (string, default "prometheus"): output format, one of "json", "json_compact", "line_protocol", "prometheus".
/// - `keep_all_zeroes` (bool, default false): whether JSON formats include all-zero metric sets.
async fn get_metrics(
    State(state): State<AppState>,
    Query(q): Query<MetricsQuery>,
) -> Result<Response, StatusCode> {
    let now = chrono::Utc::now();
    let timestamp = now.to_rfc3339();

    let fmt = q.output_format();

    match fmt {
        OutputFormat::Json => {
            // Snapshot with optional reset
            let metric_sets = if q.reset {
                collect_metrics_snapshot_and_reset(&state.metrics_registry, q.keep_all_zeroes)
            } else {
                collect_metrics_snapshot(&state.metrics_registry, q.keep_all_zeroes)
            };

            let response = MetricsWithMetadata {
                timestamp,
                metric_sets,
            };

            Ok(Json(json_shape::<_, api::MetricsResponse>(&response)).into_response())
        }
        OutputFormat::JsonCompact => {
            let metric_sets = if q.reset {
                collect_compact_snapshot_and_reset(&state.metrics_registry, q.keep_all_zeroes)
            } else {
                collect_compact_snapshot(&state.metrics_registry, q.keep_all_zeroes)
            };

            let response = AllMetrics {
                timestamp,
                metric_sets,
            };
            Ok(Json(json_shape::<_, api::CompactMetricsResponse>(&response)).into_response())
        }
        OutputFormat::LineProtocol => {
            let body = if q.reset {
                format_line_protocol(&state.metrics_registry, true, Some(now.timestamp_millis()))
            } else {
                format_line_protocol(&state.metrics_registry, false, Some(now.timestamp_millis()))
            };
            let mut resp = body.into_response();
            let _ = resp.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            Ok(resp)
        }
        OutputFormat::Prometheus => {
            let body = if q.reset {
                format_prometheus_text(
                    &state.metrics_registry,
                    true,
                    Some(now.timestamp_millis()),
                    &state.target_info,
                )
            } else {
                format_prometheus_text(
                    &state.metrics_registry,
                    false,
                    Some(now.timestamp_millis()),
                    &state.target_info,
                )
            };
            let mut resp = body.into_response();
            // Prometheus text exposition format 0.0.4
            let _ = resp.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
            );
            Ok(resp)
        }
    }
}

/// Handler for the /api/v1/telemetry/metrics/aggregate endpoint.
/// Aggregates metrics by metric set name and optionally by a list of attributes.
///
/// Query parameters:
/// - `reset` (bool, default false): whether to reset metrics after reading.
/// - `attrs` (string, optional): comma-separated list of attribute names to group by.
/// - `format` (string, default "json"): output format, one of "json", "json_compact", "line_protocol", "prometheus".
pub async fn get_metrics_aggregate(
    State(state): State<AppState>,
    Query(q): Query<AggregateQuery>,
) -> Result<Response, (StatusCode, String)> {
    let now = chrono::Utc::now();
    let timestamp = now.to_rfc3339();

    // Parse attribute list (comma-separated), trim whitespace, drop empties
    let group_attrs: Vec<_> = q
        .attrs
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    let fmt = q.output_format();

    if fmt == OutputFormat::Prometheus {
        let prom_groups = aggregate_metric_groups_with_check(
            &state.metrics_registry,
            q.reset,
            &group_attrs,
            |groups| collect_agg_prometheus_metrics(&groups, Some(now.timestamp_millis())),
        )
        .map_err(|err| (StatusCode::CONFLICT, err))?;

        let body = emit_agg_prometheus_text(prom_groups, &state.target_info);
        let mut resp = body.into_response();
        let _ = resp.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        );
        return Ok(resp);
    }

    // Aggregate groups with or without reset
    let groups = aggregate_metric_groups(&state.metrics_registry, q.reset, &group_attrs)
        .map_err(|err| (StatusCode::CONFLICT, err))?;

    match fmt {
        OutputFormat::Json => {
            let response = MetricsWithMetadata {
                timestamp,
                metric_sets: groups_with_metadata(&groups),
            };
            Ok(Json(json_shape::<_, api::MetricsResponse>(&response)).into_response())
        }
        OutputFormat::JsonCompact => {
            let response = AllMetrics {
                timestamp,
                metric_sets: groups_without_metadata(&groups),
            };
            Ok(Json(json_shape::<_, api::CompactMetricsResponse>(&response)).into_response())
        }
        OutputFormat::LineProtocol => {
            let body = agg_line_protocol_text(&groups, Some(now.timestamp_millis()));
            let mut resp = body.into_response();
            let _ = resp.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            Ok(resp)
        }
        OutputFormat::Prometheus => unreachable!("Prometheus format handled above"),
    }
}

fn aggregate_metric_groups(
    telemetry_registry: &TelemetryRegistryHandle,
    reset: bool,
    group_attrs: &[&str],
) -> Result<Vec<AggregateGroup>, String> {
    aggregate_metric_groups_with_check(telemetry_registry, reset, group_attrs, Ok)
}

fn aggregate_metric_groups_with_check<T, C>(
    telemetry_registry: &TelemetryRegistryHandle,
    reset: bool,
    group_attrs: &[&str],
    finalize: C,
) -> Result<T, String>
where
    C: FnOnce(Vec<AggregateGroup>) -> Result<T, String>,
{
    struct AggregateAccumulator {
        entity_type: &'static str,
        attributes: HashMap<String, AttributeValue>,
        metrics: HashMap<String, MetricValue>,
        fields: BTreeMap<&'static str, MetricsField>,
        seen_descriptors: Vec<*const MetricsDescriptor>,
    }

    // Aggregation map keyed by (set name, sorted list of (attr, Option<val_string>))
    type GroupKey = (String, Vec<(String, Option<String>)>);

    // Build a filter set once (if grouping is requested)
    let group_filter: Option<HashSet<&str>> = if group_attrs.is_empty() {
        None
    } else {
        Some(group_attrs.iter().copied().collect())
    };

    let visit = |agg: &mut HashMap<GroupKey, AggregateAccumulator>,
                 descriptor: &'static MetricsDescriptor,
                 attributes: &dyn AttributeSetHandler,
                 metrics_iter: MetricsIterator<'_>|
     -> Result<(), String> {
        // Single-pass collection of only the grouped attributes
        let mut selected: HashMap<&str, (String, AttributeValue)> = HashMap::new();
        if let Some(filter) = &group_filter {
            for (k, v) in attributes.iter_attributes() {
                if filter.contains(k) {
                    let _ = selected.insert(k, (v.to_string_value(), v.into_owned()));
                }
            }
        }

        // Build key attributes vector (name + optional string value)
        let mut key_attrs: Vec<(String, Option<String>)> = Vec::new();
        if !group_attrs.is_empty() {
            key_attrs.reserve(group_attrs.len());
            for gk in group_attrs {
                let val_opt = selected.get(gk).map(|(s, _)| s.clone());
                key_attrs.push(((*gk).to_string(), val_opt));
            }
            key_attrs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        }

        // Prepare group entry
        let attrs_and_metrics = match agg.entry((descriptor.name.to_string(), key_attrs)) {
            Entry::Occupied(o) => o.into_mut(),
            Entry::Vacant(v) => {
                // Build attributes map for this group using the already-selected values
                let mut attrs_map = HashMap::new();
                if !group_attrs.is_empty() {
                    attrs_map.reserve(selected.len());
                    for gk in group_attrs {
                        if let Some((_, attr_val)) = selected.get(gk) {
                            let _ = attrs_map.insert((*gk).to_string(), attr_val.clone());
                        }
                    }
                }
                v.insert(AggregateAccumulator {
                    // A metric set is only registered for entities of one type.
                    entity_type: attributes.schema_name(),
                    attributes: attrs_map,
                    metrics: HashMap::new(),
                    fields: BTreeMap::new(),
                    seen_descriptors: Vec::new(),
                })
            }
        };

        // Merge field metadata once per distinct descriptor sharing this scope name so
        // instruments from secondary descriptors are retained in deterministic name order.
        let desc_ptr: *const MetricsDescriptor = descriptor;
        if !attrs_and_metrics
            .seen_descriptors
            .iter()
            .any(|&seen| std::ptr::eq(seen, desc_ptr))
        {
            attrs_and_metrics.seen_descriptors.push(desc_ptr);
            for field in descriptor.metrics {
                match attrs_and_metrics.fields.entry(field.name) {
                    std::collections::btree_map::Entry::Vacant(v) => {
                        let _ = v.insert(*field);
                    }
                    std::collections::btree_map::Entry::Occupied(mut o) => {
                        merge_aggregate_field(descriptor.name, o.get_mut(), field)?;
                    }
                }
            }
        }

        // Accumulate metrics
        for (field, value) in metrics_iter {
            match attrs_and_metrics.metrics.entry(field.name.to_string()) {
                Entry::Occupied(mut o) => {
                    merge_aggregate_metric_value(
                        descriptor.name,
                        field.name,
                        o.get_mut(),
                        value,
                        attrs_and_metrics.fields.get_mut(field.name),
                    )?;
                }
                Entry::Vacant(v) => {
                    let _ = v.insert(value.clone());
                }
            }
        }
        Ok(())
    };

    let finalize_groups = |agg: HashMap<GroupKey, AggregateAccumulator>| -> Result<T, String> {
        // Convert to vector.
        let mut groups: Vec<AggregateGroup> = Vec::with_capacity(agg.len());
        for ((set_name, _), acc) in agg {
            groups.push(AggregateGroup {
                name: set_name,
                entity_type: acc.entity_type,
                fields: acc.fields.into_values().collect(),
                attributes: acc.attributes,
                metrics: acc.metrics,
            });
        }

        // Unstable sort by set name, then number of metrics.
        groups.sort_unstable_by(|a, b| {
            let ord = a.name.cmp(&b.name);
            if ord == std::cmp::Ordering::Equal {
                a.metrics.len().cmp(&b.metrics.len())
            } else {
                ord
            }
        });

        finalize(groups)
    };

    // Validate, aggregate, run format-specific checks, and conditionally reset
    // under a single registry lock so a concurrent conflicting snapshot or a
    // Prometheus series collision never causes a 409 response to discard
    // unreturned metrics.
    if reset {
        telemetry_registry.try_collect_admin_metrics_and_reset(
            HashMap::new(),
            |agg, d, a, m| visit(agg, d, a, m),
            finalize_groups,
        )
    } else {
        let mut agg = HashMap::new();
        telemetry_registry.try_visit_current_metrics(|d, a, m| visit(&mut agg, d, a, m))?;
        finalize_groups(agg)
    }
}

/// Validates and merges `incoming` into an existing `MetricsField` sharing the
/// same scope and field name.
///
/// Descriptors sharing a scope may legitimately repeat an instrument name with
/// different `brief` strings (for example PData and Control channel metrics) or
/// mix distribution resolution tiers (`Mmsc` and `ExponentialHistogram`). Any
/// other difference in `instrument`, `unit`, `temporality`, or `value_type` is
/// rejected as a conflict instead of silently keeping whichever descriptor was
/// visited first.
fn merge_aggregate_field(
    scope: &str,
    existing: &mut MetricsField,
    incoming: &MetricsField,
) -> Result<(), String> {
    let instruments_compatible = existing.instrument == incoming.instrument
        || matches!(
            (existing.instrument, incoming.instrument),
            (Instrument::Mmsc, Instrument::ExponentialHistogram)
                | (Instrument::ExponentialHistogram, Instrument::Mmsc)
        );
    if !instruments_compatible
        || existing.unit != incoming.unit
        || existing.temporality != incoming.temporality
        || existing.value_type != incoming.value_type
    {
        return Err(format!(
            "conflicting metric definition for '{scope}.{}': existing (instrument={:?}, unit={:?}, temporality={:?}, value_type={:?}) != incoming (instrument={:?}, unit={:?}, temporality={:?}, value_type={:?})",
            existing.name,
            existing.instrument,
            existing.unit,
            existing.temporality,
            existing.value_type,
            incoming.instrument,
            incoming.unit,
            incoming.temporality,
            incoming.value_type,
        ));
    }

    if matches!(
        (existing.instrument, incoming.instrument),
        (Instrument::ExponentialHistogram, Instrument::Mmsc)
    ) {
        existing.instrument = Instrument::Mmsc;
    }

    // Pick the longest non-empty brief with lexicographical tie-breaking so
    // merged metadata is independent of registry visit order.
    if incoming.brief.len() > existing.brief.len()
        || (incoming.brief.len() == existing.brief.len() && incoming.brief < existing.brief)
    {
        existing.brief = incoming.brief;
    }

    Ok(())
}

/// Merges `incoming` into `existing` for an aggregate group.
///
/// When two distributions come from different resolution tiers (for example
/// `Basic`, `Normal`, and `Detailed` descriptors sharing `exporter.attempted`),
/// bucket layouts cannot be merged directly. Downgrade to a `Basic` (`Mmsc`)
/// summary so exact `min`, `max`, `sum`, and `count` survive without panicking
/// or dropping observations.
fn merge_aggregate_metric_value(
    scope: &str,
    field_name: &str,
    existing: &mut MetricValue,
    incoming: &MetricValue,
    merged_field: Option<&mut MetricsField>,
) -> Result<(), String> {
    match (&mut *existing, incoming) {
        (MetricValue::U64(_), MetricValue::U64(_)) | (MetricValue::F64(_), MetricValue::F64(_)) => {
            existing.add_in_place(incoming);
            Ok(())
        }
        (MetricValue::Distribution(dst), MetricValue::Distribution(src)) => {
            if dst.tier_name() == src.tier_name() {
                dst.merge(src);
            } else {
                let (c1, s1, min1, max1) = dst.summary();
                let (c2, s2, min2, max2) = src.summary();
                let mut merged = Mmsc {
                    min: min1,
                    max: max1,
                    sum: s1,
                    count: c1,
                };
                merged.merge(Mmsc {
                    min: min2,
                    max: max2,
                    sum: s2,
                    count: c2,
                });
                *dst = DistributionValue::Basic(Box::new(merged));
                if let Some(field) = merged_field {
                    field.instrument = Instrument::Mmsc;
                }
            }
            Ok(())
        }
        _ => Err(format!(
            "conflicting metric value kinds for '{scope}.{field_name}': cannot merge {existing:?} with {incoming:?}"
        )),
    }
}

fn groups_with_metadata(groups: &[AggregateGroup]) -> Vec<MetricSetWithMetadata> {
    let mut out = Vec::with_capacity(groups.len());
    for g in groups {
        // Build metrics vector using merged descriptor metadata where available
        let mut metrics = Vec::with_capacity(g.metrics.len());
        for field in &g.fields {
            if let Some(val) = g.metrics.get(field.name) {
                if is_empty_distribution(val) {
                    continue;
                }
                metrics.push(MetricDataPointWithMetadata {
                    metadata: *field,
                    attributes: HashMap::new(),
                    value: val.clone(),
                });
            }
        }
        if !metrics.is_empty() {
            out.push(MetricSetWithMetadata {
                name: g.name.clone(),
                brief: String::new(),
                attributes: g.attributes.clone(),
                metrics,
            });
        }
    }
    out
}

fn groups_without_metadata(groups: &[AggregateGroup]) -> Vec<MetricSet> {
    let mut out = Vec::with_capacity(groups.len());
    for g in groups {
        let metrics = g
            .metrics
            .iter()
            .filter(|(_, value)| !is_empty_distribution(value))
            .map(|(name, value)| ((*name).to_string(), value.clone()))
            .collect();
        out.push(MetricSet {
            name: g.name.clone(),
            attributes: g.attributes.clone(),
            data_point_attributes: HashMap::new(),
            metrics,
        });
    }
    out
}

fn format_lp_value(value: &MetricValue, value_type: Option<MetricValueType>) -> String {
    match value {
        MetricValue::U64(_) | MetricValue::F64(_) => {
            let vtype = value_type.unwrap_or(match value {
                MetricValue::U64(_) => MetricValueType::U64,
                MetricValue::F64(_) => MetricValueType::F64,
                MetricValue::Distribution(_) => unreachable!(),
            });
            match vtype {
                MetricValueType::U64 => {
                    let int_val = match value {
                        MetricValue::U64(v) => *v,
                        MetricValue::F64(v) => *v as u64,
                        MetricValue::Distribution(_) => unreachable!(),
                    };
                    format!("{int_val}i")
                }
                MetricValueType::F64 => value.to_f64().to_string(),
            }
        }
        // Distribution values are expanded into multiple fields at the call
        // site; this arm should not be reached.
        MetricValue::Distribution(_) => {
            unreachable!("DistributionValue values must be expanded at the call site")
        }
    }
}

/// Metadata for a Prometheus metric family (HELP, UNIT, TYPE directives).
struct PromMetricMetadata {
    help: Option<String>,
    unit: Option<String>,
    prom_type: String,
}

/// A single metric family group: metadata + collected sample lines.
struct PromMetricGroup {
    metadata: PromMetricMetadata,
    samples: Vec<String>,
}

/// Collects metric samples grouped by metric name, preserving insertion order.
/// After all entities are visited, `emit` writes contiguous metric families.
struct PromGroupedMetrics {
    /// Metric names in insertion order.
    order: Vec<String>,
    /// Metric name -> group.
    groups: HashMap<String, PromMetricGroup>,
}

impl PromGroupedMetrics {
    fn new() -> Self {
        Self {
            order: Vec::new(),
            groups: HashMap::new(),
        }
    }

    /// Returns a mutable reference to the group for `metric_name`, creating it
    /// with the given metadata factory if it doesn't exist yet.
    fn get_or_insert(
        &mut self,
        metric_name: &str,
        metadata_fn: impl FnOnce() -> PromMetricMetadata,
    ) -> &mut PromMetricGroup {
        match self.groups.entry(metric_name.to_string()) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                self.order.push(metric_name.to_string());
                e.insert(PromMetricGroup {
                    metadata: metadata_fn(),
                    samples: Vec::new(),
                })
            }
        }
    }

    /// Emits all collected metrics as contiguous Prometheus text families.
    fn emit(self, out: &mut String) {
        for name in &self.order {
            if let Some(group) = self.groups.get(name) {
                if let Some(ref help) = group.metadata.help {
                    let _ = writeln!(out, "# HELP {name} {help}");
                }
                if let Some(ref unit) = group.metadata.unit {
                    let _ = writeln!(out, "# UNIT {name} {unit}");
                }
                let _ = writeln!(out, "# TYPE {name} {}", group.metadata.prom_type);
                for sample in &group.samples {
                    out.push_str(sample);
                }
            }
        }
    }
}

fn format_prom_value(value: &MetricValue, value_type: Option<MetricValueType>) -> String {
    match value {
        MetricValue::U64(_) | MetricValue::F64(_) => {
            let vtype = value_type.unwrap_or(match value {
                MetricValue::U64(_) => MetricValueType::U64,
                MetricValue::F64(_) => MetricValueType::F64,
                MetricValue::Distribution(_) => unreachable!(),
            });
            match vtype {
                MetricValueType::U64 => match value {
                    MetricValue::U64(v) => v.to_string(),
                    MetricValue::F64(v) => (*v as u64).to_string(),
                    MetricValue::Distribution(_) => unreachable!(),
                },
                MetricValueType::F64 => value.to_f64().to_string(),
            }
        }
        // Distribution values are expanded into summary lines at the call
        // site; this arm should not be reached.
        MetricValue::Distribution(_) => {
            unreachable!("DistributionValue values must be expanded at the call site")
        }
    }
}

fn agg_line_protocol_text(groups: &[AggregateGroup], timestamp_millis: Option<i64>) -> String {
    let mut out = String::new();
    let ts_suffix = timestamp_millis
        .map(|ms| format!(" {ms}"))
        .unwrap_or_default();

    for g in groups {
        let measurement = escape_lp_measurement(&g.name);
        // Tags from grouped attributes only
        let mut tags = String::new();
        for (k, v) in &g.attributes {
            let _ = write!(
                &mut tags,
                ",{}={}",
                escape_lp_tag_key(k),
                escape_lp_tag_value(&v.to_string_value())
            );
        }
        let mut fields = String::new();
        let mut first = true;
        for field in &g.fields {
            let Some(val) = g.metrics.get(field.name) else {
                continue;
            };
            let fname = field.name;
            let field_type = Some(field.value_type);
            match val {
                MetricValue::U64(_) | MetricValue::F64(_) => {
                    if !first {
                        fields.push(',');
                    }
                    first = false;
                    let _ = write!(
                        &mut fields,
                        "{}={}",
                        escape_lp_field_key(fname),
                        format_lp_value(val, field_type)
                    );
                }
                // Distribution metrics render their summary statistics only;
                // full exponential-bucket rendering is deferred.
                MetricValue::Distribution(d) => {
                    let (count, sum, min, max) = d.summary();
                    if count == 0 {
                        continue;
                    }
                    for (suffix, fval) in [("_min", min), ("_max", max), ("_sum", sum)] {
                        if !first {
                            fields.push(',');
                        }
                        first = false;
                        let _ = write!(
                            &mut fields,
                            "{}{}={}",
                            escape_lp_field_key(fname),
                            suffix,
                            fval
                        );
                    }
                    if !first {
                        fields.push(',');
                    }
                    first = false;
                    let _ = write!(
                        &mut fields,
                        "{}_count={}i",
                        escape_lp_field_key(fname),
                        count
                    );
                }
            }
        }
        if !fields.is_empty() {
            let _ = writeln!(&mut out, "{measurement}{tags} {fields}{ts_suffix}");
        }
    }

    out
}

/// Collects a single scalar metric sample into the grouped buffer.
fn collect_scalar_metric(
    groups: &mut PromGroupedMetrics,
    metric_set_name: &str,
    field: &MetricsField,
    value: &MetricValue,
    base_labels: &str,
    ts_suffix: &str,
) {
    let metric_name =
        build_prom_metric_name(metric_set_name, field.name, field.unit, field.instrument);

    let group = groups.get_or_insert(&metric_name, || {
        let prom_type = match field.instrument {
            Instrument::Counter => "counter",
            Instrument::UpDownCounter => "gauge",
            Instrument::Gauge => "gauge",
            // A distribution-valued field routed here means the descriptor
            // and the stored value disagree. The renderer has a scalar in
            // hand, so it emits a gauge rather than panicking the admin
            // worker and failing the whole scrape.
            Instrument::Mmsc | Instrument::ExponentialHistogram => {
                debug_assert!(
                    false,
                    "distribution instrument {:?} carried a scalar value for metric {}",
                    field.instrument, field.name
                );
                "gauge"
            }
        };
        PromMetricMetadata {
            help: if field.brief.is_empty() {
                None
            } else {
                Some(escape_prom_help(field.brief))
            },
            unit: ucum_to_prometheus_unit(field.unit).map(|u| u.to_string()),
            prom_type: prom_type.to_string(),
        }
    });
    let mut sample = String::new();
    let value_str = format_prom_value(value, Some(field.value_type));
    emit_sample_line(
        &mut sample,
        &metric_name,
        base_labels,
        &value_str,
        ts_suffix,
    );
    group.samples.push(sample);
}

/// Collects a distribution's min/max/sum/count sub-metrics into the grouped
/// buffer.
///
/// Full exponential-bucket rendering is deferred; the admin endpoints expose
/// the summary statistics only.
fn collect_distribution_metric(
    groups: &mut PromGroupedMetrics,
    metric_set_name: &str,
    field: &MetricsField,
    distribution: &DistributionValue,
    base_labels: &str,
    ts_suffix: &str,
) {
    let (count, sum, min, max) = distribution.summary();
    if count == 0 {
        return;
    }
    let base_metric_name =
        build_prom_metric_name(metric_set_name, field.name, field.unit, Instrument::Gauge);
    let brief = if field.brief.is_empty() {
        None
    } else {
        Some(escape_prom_help(field.brief))
    };
    let unit_word = ucum_to_prometheus_unit(field.unit).map(|u| u.to_string());

    // _min and _max as gauges
    for (suffix, prom_type, val) in [("_min", "gauge", min), ("_max", "gauge", max)] {
        let sub_name = format!("{base_metric_name}{suffix}");
        let group = groups.get_or_insert(&sub_name, || PromMetricMetadata {
            help: brief.clone(),
            unit: unit_word.clone(),
            prom_type: prom_type.to_string(),
        });
        let mut sample = String::new();
        emit_sample_line(
            &mut sample,
            &sub_name,
            base_labels,
            &format!("{val}"),
            ts_suffix,
        );
        group.samples.push(sample);
    }

    // _sum uses same unit-bearing base name (histogram-family convention)
    let sum_name = format!("{base_metric_name}_sum");
    {
        let group = groups.get_or_insert(&sum_name, || PromMetricMetadata {
            help: brief.clone(),
            unit: unit_word.clone(),
            prom_type: "counter".to_string(),
        });
        let mut sample = String::new();
        emit_sample_line(
            &mut sample,
            &sum_name,
            base_labels,
            &format!("{sum}"),
            ts_suffix,
        );
        group.samples.push(sample);
    }

    // _count uses same unit-bearing base name (histogram-family convention).
    let count_name = format!("{base_metric_name}_count");
    {
        let group = groups.get_or_insert(&count_name, || PromMetricMetadata {
            help: brief,
            unit: unit_word,
            prom_type: "counter".to_string(),
        });
        let mut sample = String::new();
        emit_sample_line(
            &mut sample,
            &count_name,
            base_labels,
            &format!("{count}"),
            ts_suffix,
        );
        group.samples.push(sample);
    }
}

/// Writes a single sample line with optional labels and timestamp suffix.
fn emit_sample_line(
    out: &mut String,
    metric_name: &str,
    labels: &str,
    value: &str,
    ts_suffix: &str,
) {
    if labels.is_empty() {
        let _ = writeln!(out, "{metric_name} {value}{ts_suffix}");
    } else {
        let _ = writeln!(out, "{metric_name}{{{labels}}} {value}{ts_suffix}");
    }
}

/// Renders the `target_info` gauge block from resource attributes into a
/// reusable string. Returns an empty string when `resource_attributes` is
/// empty (per OTel->Prometheus spec, `target_info` is only emitted when there
/// is metadata to expose). Intended to be called once at server startup; the
/// resulting string is then prepended verbatim to every Prometheus scrape.
///
/// Accepts `AttributeValue` (the same type used in the engine telemetry
/// config) so callers do not need to pre-flatten typed values to strings.
pub(crate) fn render_target_info(
    resource_attributes: &HashMap<String, ResourceAttributeValue>,
) -> String {
    if resource_attributes.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let _ = writeln!(&mut out, "# HELP target_info Target metadata");
    let _ = writeln!(&mut out, "# TYPE target_info gauge");
    let merged = sanitize_and_merge_label_pairs(
        resource_attributes
            .iter()
            .map(|(k, v)| (k.as_str(), v.to_string_value())),
        "",
        // No reserved keys: `target_info` is a separate metric line and
        // resource attributes remain unprefixed.
        &[],
    );
    let mut labels = String::new();
    for (key, value) in &merged {
        if !labels.is_empty() {
            labels.push(',');
        }
        let _ = write!(
            &mut labels,
            "{}=\"{}\"",
            key,
            escape_prom_label_value(value)
        );
    }
    let _ = writeln!(&mut out, "target_info{{{labels}}} 1");
    out
}

/// Builds the canonical sorted Prometheus label string for an aggregate group.
///
/// Sorting by sanitized label key guarantees two groups that export the same
/// Prometheus label set produce identical strings regardless of `HashMap`
/// iteration order, while skipping reserved `otel_scope_*` identity labels.
fn format_agg_prometheus_labels(group: &AggregateGroup) -> String {
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    // `otel_scope_version` is omitted because entities do not have a
    // version (per OTel->Prometheus spec: emit only non-empty labels).
    let _ = labels.insert("otel_scope_name".to_string(), group.entity_type.to_string());
    for (k, v) in sanitize_and_merge_label_pairs(
        group
            .attributes
            .iter()
            .map(|(k, v)| (k.as_str(), v.to_string_value())),
        "otel_scope_",
        RESERVED_SCOPE_LABEL_KEYS,
    ) {
        let _ = labels.insert(k, v);
    }

    let mut base_labels = String::new();
    for (k, v) in &labels {
        if !base_labels.is_empty() {
            base_labels.push(',');
        }
        let _ = write!(&mut base_labels, "{}=\"{}\"", k, escape_prom_label_value(v));
    }
    base_labels
}

/// Records an exported Prometheus series `(metric_name, canonical_labels)` and
/// returns an error if another aggregate field or group already exports the
/// exact same series in this scrape.
fn record_exported_prom_series<'a>(
    seen: &mut HashMap<(String, String), (&'a str, &'static str)>,
    metric_name: String,
    canonical_labels: &str,
    scope: &'a str,
    field_name: &'static str,
) -> Result<(), String> {
    match seen.entry((metric_name, canonical_labels.to_string())) {
        Entry::Vacant(v) => {
            let _ = v.insert((scope, field_name));
            Ok(())
        }
        Entry::Occupied(o) => {
            let (exported_name, labels) = o.key();
            let (prev_scope, prev_field) = *o.get();
            let series = if labels.is_empty() {
                exported_name.clone()
            } else {
                format!("{exported_name}{{{labels}}}")
            };
            Err(format!(
                "duplicate Prometheus exported series '{series}': '{prev_scope}.{prev_field}' collides with '{scope}.{field_name}'"
            ))
        }
    }
}

/// Collects aggregate groups into Prometheus metric families while rejecting
/// duplicate exported series (same translated metric name and canonical labels).
fn collect_agg_prometheus_metrics(
    groups: &[AggregateGroup],
    timestamp_millis: Option<i64>,
) -> Result<PromGroupedMetrics, String> {
    let ts_suffix = timestamp_millis
        .map(|ms| format!(" {ms}"))
        .unwrap_or_default();
    let mut prom_groups = PromGroupedMetrics::new();
    let mut seen_series: HashMap<(String, String), (&str, &'static str)> = HashMap::new();

    for g in groups {
        let base_labels = format_agg_prometheus_labels(g);

        // Collect metrics for this group.
        for field in &g.fields {
            if let Some(value) = g.metrics.get(field.name) {
                match value {
                    MetricValue::U64(_) | MetricValue::F64(_) => {
                        let metric_name = build_prom_metric_name(
                            &g.name,
                            field.name,
                            field.unit,
                            field.instrument,
                        );
                        record_exported_prom_series(
                            &mut seen_series,
                            metric_name,
                            &base_labels,
                            &g.name,
                            field.name,
                        )?;
                        collect_scalar_metric(
                            &mut prom_groups,
                            &g.name,
                            field,
                            value,
                            &base_labels,
                            &ts_suffix,
                        );
                    }
                    MetricValue::Distribution(d) => {
                        if d.is_empty() {
                            continue;
                        }
                        let base_metric_name = build_prom_metric_name(
                            &g.name,
                            field.name,
                            field.unit,
                            Instrument::Gauge,
                        );
                        for suffix in ["_min", "_max", "_sum", "_count"] {
                            record_exported_prom_series(
                                &mut seen_series,
                                format!("{base_metric_name}{suffix}"),
                                &base_labels,
                                &g.name,
                                field.name,
                            )?;
                        }
                        collect_distribution_metric(
                            &mut prom_groups,
                            &g.name,
                            field,
                            d,
                            &base_labels,
                            &ts_suffix,
                        );
                    }
                }
            }
        }
    }

    Ok(prom_groups)
}

fn emit_agg_prometheus_text(prom_groups: PromGroupedMetrics, target_info: &str) -> String {
    let mut out = String::new();
    out.push_str(target_info);
    // Emit all metric families as contiguous groups (Prometheus spec requirement).
    prom_groups.emit(&mut out);
    out
}

#[cfg(test)]
fn agg_prometheus_text(
    groups: &[AggregateGroup],
    timestamp_millis: Option<i64>,
    target_info: &str,
) -> Result<String, String> {
    let prom_groups = collect_agg_prometheus_metrics(groups, timestamp_millis)?;
    Ok(emit_agg_prometheus_text(prom_groups, target_info))
}

/// Collects a snapshot of current metrics without resetting them.
fn collect_metrics_snapshot(
    telemetry_registry: &TelemetryRegistryHandle,
    keep_all_zeroes: bool,
) -> Vec<MetricSetWithMetadata> {
    let mut metric_sets = Vec::new();

    telemetry_registry.visit_current_metrics_with_item_attrs(
        |descriptor, attributes, item_attributes, metrics_iter| {
            let data_point_attributes = data_point_attributes(item_attributes);
            let mut metrics = Vec::new();

            for (field, value) in metrics_iter {
                if is_empty_distribution(value) {
                    continue;
                }
                metrics.push(MetricDataPointWithMetadata {
                    metadata: *field,
                    attributes: data_point_attributes.clone(),
                    value: value.clone(),
                });
            }

            if !metrics.is_empty() {
                // Convert attributes to HashMap using the iterator
                let mut attrs_map = HashMap::new();
                for (key, value) in attributes.iter_attributes() {
                    let _ = attrs_map.insert(key.to_string(), value.into_owned());
                }

                metric_sets.push(MetricSetWithMetadata {
                    name: descriptor.name.to_owned(),
                    brief: String::new(), // MetricsDescriptor doesn't have description field
                    attributes: attrs_map,
                    metrics,
                });
            }
        },
        keep_all_zeroes,
    );

    metric_sets
}

/// Collects a snapshot of current metrics and resets them afterwards.
fn collect_metrics_snapshot_and_reset(
    telemetry_registry: &TelemetryRegistryHandle,
    keep_all_zeroes: bool,
) -> Vec<MetricSetWithMetadata> {
    let mut metric_sets = Vec::new();

    telemetry_registry.visit_admin_metrics_and_reset_with_item_attrs(
        |descriptor, attributes, item_attributes, metrics_iter| {
            let data_point_attributes = data_point_attributes(item_attributes);
            let mut metrics = Vec::new();

            for (field, value) in metrics_iter {
                if is_empty_distribution(value) {
                    continue;
                }
                metrics.push(MetricDataPointWithMetadata {
                    metadata: *field,
                    attributes: data_point_attributes.clone(),
                    value: value.clone(),
                });
            }

            if !metrics.is_empty() {
                let mut attrs_map = HashMap::new();
                for (key, value) in attributes.iter_attributes() {
                    let _ = attrs_map.insert(key.to_string(), value.into_owned());
                }

                metric_sets.push(MetricSetWithMetadata {
                    name: descriptor.name.to_owned(),
                    brief: "".to_owned(),
                    attributes: attrs_map,
                    metrics,
                });
            }
        },
        keep_all_zeroes,
    );

    metric_sets
}

/// Compact snapshot without resetting.
fn collect_compact_snapshot(
    telemetry_registry: &TelemetryRegistryHandle,
    keep_all_zeroes: bool,
) -> Vec<MetricSet> {
    let mut metric_sets = Vec::new();

    telemetry_registry.visit_current_metrics_with_item_attrs(
        |descriptor, attributes, item_attributes, metrics_iter| {
            let mut metrics = HashMap::new();
            for (field, value) in metrics_iter {
                if is_empty_distribution(value) {
                    continue;
                }
                let _ = metrics.insert(field.name.to_string(), value.clone());
            }

            if !metrics.is_empty() {
                // include attributes in compact format
                let mut attrs_map = HashMap::new();
                for (key, value) in attributes.iter_attributes() {
                    let _ = attrs_map.insert(key.to_string(), value.into_owned());
                }

                metric_sets.push(MetricSet {
                    name: descriptor.name.to_string(),
                    attributes: attrs_map,
                    data_point_attributes: data_point_attributes(item_attributes),
                    metrics,
                });
            }
        },
        keep_all_zeroes,
    );

    metric_sets
}

/// Compact snapshot with resetting.
fn collect_compact_snapshot_and_reset(
    telemetry_registry: &TelemetryRegistryHandle,
    keep_all_zeroes: bool,
) -> Vec<MetricSet> {
    let mut metric_sets = Vec::new();

    telemetry_registry.visit_admin_metrics_and_reset_with_item_attrs(
        |descriptor, attributes, item_attributes, metrics_iter| {
            let mut metrics = HashMap::new();
            for (field, value) in metrics_iter {
                if is_empty_distribution(value) {
                    continue;
                }
                let _ = metrics.insert(field.name.to_string(), value.clone());
            }

            if !metrics.is_empty() {
                let mut attrs_map = HashMap::new();
                for (key, value) in attributes.iter_attributes() {
                    let _ = attrs_map.insert(key.to_string(), value.into_owned());
                }

                metric_sets.push(MetricSet {
                    name: descriptor.name.to_string(),
                    attributes: attrs_map,
                    data_point_attributes: data_point_attributes(item_attributes),
                    metrics,
                });
            }
        },
        keep_all_zeroes,
    );

    metric_sets
}

fn data_point_attributes(item_attributes: &[(&str, &str)]) -> HashMap<String, AttributeValue> {
    item_attributes
        .iter()
        .map(|(key, value)| {
            (
                (*key).to_string(),
                AttributeValue::String((*value).to_string()),
            )
        })
        .collect()
}

fn format_line_protocol(
    telemetry_registry: &TelemetryRegistryHandle,
    reset: bool,
    timestamp_millis: Option<i64>,
) -> String {
    let mut out = String::new();
    let ts_suffix = timestamp_millis
        .map(|ms| format!(" {ms}"))
        .unwrap_or_default();

    let mut visit = |descriptor: &'static MetricsDescriptor,
                     attributes: &dyn AttributeSetHandler,
                     item_attributes: &[(&str, &str)],
                     metrics_iter: MetricsIterator<'_>| {
        // Measurement is the metric set name when available; fallback to "metrics".
        let measurement_name = if descriptor.name.is_empty() {
            "metrics"
        } else {
            descriptor.name
        };
        let measurement = escape_lp_measurement(measurement_name);

        // Tags from scope attributes and item-level measurement attributes.
        let mut tags = String::new();
        write_lp_tags(&mut tags, attributes, item_attributes);

        // Collect fields for this metric set into a single line
        let mut fields = String::new();
        let mut first = true;
        for (field, value) in metrics_iter {
            match value {
                MetricValue::U64(_) | MetricValue::F64(_) => {
                    if !first {
                        fields.push(',');
                    }
                    first = false;
                    let _ = write!(
                        &mut fields,
                        "{}={}",
                        escape_lp_field_key(field.name),
                        format_lp_value(value, Some(field.value_type))
                    );
                }
                // Distribution metrics render their summary statistics only;
                // full exponential-bucket rendering is deferred.
                MetricValue::Distribution(d) => {
                    let (count, sum, min, max) = d.summary();
                    if count == 0 {
                        continue;
                    }
                    for (suffix, fval) in [("_min", min), ("_max", max), ("_sum", sum)] {
                        if !first {
                            fields.push(',');
                        }
                        first = false;
                        let _ = write!(
                            &mut fields,
                            "{}{}={}",
                            escape_lp_field_key(field.name),
                            suffix,
                            fval
                        );
                    }
                    if !first {
                        fields.push(',');
                    }
                    first = false;
                    let _ = write!(
                        &mut fields,
                        "{}_count={}i",
                        escape_lp_field_key(field.name),
                        count
                    );
                }
            }
        }

        if !fields.is_empty() {
            let _ = writeln!(&mut out, "{measurement}{tags} {fields}{ts_suffix}");
        }
    };

    if reset {
        telemetry_registry
            .visit_admin_metrics_and_reset_with_item_attrs(|d, a, ia, m| visit(d, a, ia, m), false);
    } else {
        telemetry_registry
            .visit_current_metrics_with_item_attrs(|d, a, ia, m| visit(d, a, ia, m), false);
    }

    out
}

/// Appends InfluxDB line-protocol tags for scope and measurement attributes.
///
/// When a scope attribute key collides with an item attribute key, the scope
/// attribute is renamed with an `otel_scope_` prefix (disambiguated with a
/// numeric suffix if needed) so distinct series never collapse to the same point.
fn write_lp_tags(
    tags: &mut String,
    attributes: &dyn AttributeSetHandler,
    item_attributes: &[(&str, &str)],
) {
    if item_attributes.is_empty() {
        for (key, value) in attributes.iter_attributes() {
            let _ = write!(
                tags,
                ",{}={}",
                escape_lp_tag_key(key),
                escape_lp_tag_value(&value.to_string_value())
            );
        }
        return;
    }

    let item_escaped: Vec<String> = item_attributes
        .iter()
        .map(|(k, _)| escape_lp_tag_key(k))
        .collect();
    let has_scope_collision = attributes
        .iter_attributes()
        .any(|(key, _)| item_escaped.contains(&escape_lp_tag_key(key)));

    if !has_scope_collision {
        for (key, value) in attributes.iter_attributes() {
            let _ = write!(
                tags,
                ",{}={}",
                escape_lp_tag_key(key),
                escape_lp_tag_value(&value.to_string_value())
            );
        }
    } else {
        let scope_attrs: Vec<(&str, String)> = attributes
            .iter_attributes()
            .map(|(k, v)| (k, v.to_string_value()))
            .collect();
        let mut used_keys = HashSet::with_capacity(scope_attrs.len() + item_escaped.len());
        for k in &item_escaped {
            let _ = used_keys.insert(k.clone());
        }
        for &(key, _) in &scope_attrs {
            let _ = used_keys.insert(escape_lp_tag_key(key));
        }
        for (key, value) in scope_attrs {
            let escaped_key = escape_lp_tag_key(key);
            let tag_key = if item_escaped.contains(&escaped_key) {
                distinct_scope_lp_tag_key(key, &mut used_keys)
            } else {
                escaped_key
            };
            let _ = write!(tags, ",{}={}", tag_key, escape_lp_tag_value(&value));
        }
    }

    for ((_, value), escaped_key) in item_attributes.iter().zip(&item_escaped) {
        let _ = write!(tags, ",{}={}", escaped_key, escape_lp_tag_value(value));
    }
}

fn distinct_scope_lp_tag_key(raw_key: &str, used_keys: &mut HashSet<String>) -> String {
    let candidate = escape_lp_tag_key(&format!("otel_scope_{raw_key}"));
    if used_keys.insert(candidate.clone()) {
        return candidate;
    }
    for suffix in 2.. {
        let candidate = escape_lp_tag_key(&format!("otel_scope_{raw_key}_{suffix}"));
        if used_keys.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("unbounded suffix range guarantees a fresh tag key")
}

fn format_prometheus_text(
    telemetry_registry: &TelemetryRegistryHandle,
    reset: bool,
    timestamp_millis: Option<i64>,
    target_info: &str,
) -> String {
    let mut out = String::new();
    let ts_suffix = timestamp_millis
        .map(|ms| format!(" {ms}"))
        .unwrap_or_default();
    let mut groups = PromGroupedMetrics::new();

    out.push_str(target_info);

    let mut visit = |descriptor: &'static MetricsDescriptor,
                     attributes: &dyn AttributeSetHandler,
                     item_attributes: &[(&str, &str)],
                     metrics_iter: MetricsIterator<'_>| {
        // Scope and item attributes may sanitize to the same Prometheus
        // label. Merge them before rendering to preserve both values.
        let mut base_labels = String::new();
        let merged = merge_prometheus_metric_labels(attributes, item_attributes);
        for (key, value) in &merged {
            if !base_labels.is_empty() {
                base_labels.push(',');
            }
            let _ = write!(
                &mut base_labels,
                "{}=\"{}\"",
                key,
                escape_prom_label_value(value)
            );
        }

        for (field, value) in metrics_iter {
            match value {
                MetricValue::U64(_) | MetricValue::F64(_) => {
                    collect_scalar_metric(
                        &mut groups,
                        descriptor.name,
                        field,
                        value,
                        &base_labels,
                        &ts_suffix,
                    );
                }
                MetricValue::Distribution(d) => {
                    collect_distribution_metric(
                        &mut groups,
                        descriptor.name,
                        field,
                        d,
                        &base_labels,
                        &ts_suffix,
                    );
                }
            }
        }
    };

    if reset {
        telemetry_registry.visit_admin_metrics_and_reset_with_item_attrs(
            |d, a, item, m| visit(d, a, item, m),
            false,
        );
    } else {
        telemetry_registry
            .visit_current_metrics_with_item_attrs(|d, a, item, m| visit(d, a, item, m), false);
    }

    // Emit all metric families as contiguous groups (Prometheus spec requirement).
    groups.emit(&mut out);

    out
}

/// Merges scope and item attributes into valid Prometheus labels.
///
/// The OpenTelemetry Prometheus compatibility specification requires values from
/// different OpenTelemetry keys that map to the same Prometheus label to be
/// concatenated with `;`, ordered by their original keys.
/// See <https://opentelemetry.io/docs/specs/otel/compatibility/prometheus_and_openmetrics/#metric-attributes>.
fn merge_prometheus_metric_labels(
    scope_attributes: &dyn AttributeSetHandler,
    item_attributes: &[(&str, &str)],
) -> HashMap<String, String> {
    let mut entries = vec![(
        "otel_scope_name".to_string(),
        "otel_scope_name".to_string(),
        scope_attributes.schema_name().to_string(),
    )];

    for (key, value) in scope_attributes.iter_attributes() {
        let label_key = format!("otel_scope_{}", sanitize_prom_label_key(key));
        if RESERVED_SCOPE_LABEL_KEYS.contains(&label_key.as_str()) {
            continue;
        }
        entries.push((key.to_string(), label_key, value.to_string_value()));
    }

    for (key, value) in item_attributes {
        entries.push((
            (*key).to_string(),
            sanitize_prom_label_key(key),
            (*value).to_string(),
        ));
    }

    entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));

    let mut labels: HashMap<String, String> = HashMap::with_capacity(entries.len());
    for (_, label_key, value) in entries {
        let _ = labels
            .entry(label_key)
            .and_modify(|existing| {
                existing.push(';');
                existing.push_str(&value);
            })
            .or_insert(value);
    }
    labels
}

fn escape_lp_measurement(s: &str) -> String {
    // Fast path: no escaping needed
    if !s.as_bytes().iter().any(|&b| b == b',' || b == b' ') {
        return s.to_string();
    }
    // Single-pass escape
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            ',' | ' ' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn escape_lp_tag_key(s: &str) -> String {
    // Fast path: no escaping needed
    if !s
        .as_bytes()
        .iter()
        .any(|&b| b == b',' || b == b' ' || b == b'=')
    {
        return s.to_string();
    }
    // Single-pass escape
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            ',' | ' ' | '=' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn escape_lp_tag_value(s: &str) -> String {
    // Same escaping rules as tag key for spaces/commas/equals
    escape_lp_tag_key(s)
}

fn escape_lp_field_key(s: &str) -> String {
    // Same escaping rules as tag key for spaces/commas/equals
    escape_lp_tag_key(s)
}

fn sanitize_prom_metric_name(name: impl Iterator<Item = char>) -> String {
    let mut out = String::with_capacity(name.size_hint().0);
    for (i, ch) in name.enumerate() {
        let ok = matches!(ch, 'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | ':');
        if ok && !(i == 0 && ch.is_ascii_digit()) {
            out.push(ch);
        } else if ch == '.' || ch == '-' || ch == ' ' {
            out.push('_');
        } else if i == 0 && ch.is_ascii_digit() {
            out.push('_');
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        return "metric".to_string();
    }
    // Collapse multiple consecutive underscores into a single underscore.
    let mut collapsed = String::with_capacity(out.len());
    let mut prev_underscore = false;
    for ch in out.chars() {
        if ch == '_' {
            if !prev_underscore {
                collapsed.push('_');
            }
            prev_underscore = true;
        } else {
            collapsed.push(ch);
            prev_underscore = false;
        }
    }
    // Strip a trailing underscore so callers that append unit / `_total`
    // suffixes don't produce double underscores (e.g. `foo.` -> `foo_` ->
    // `foo__bytes`). If stripping leaves an empty string, fall back to
    // the placeholder name used for fully-invalid inputs.
    if collapsed.ends_with('_') {
        let _ = collapsed.pop();
    }
    if collapsed.is_empty() {
        return "metric".to_string();
    }
    collapsed
}

/// Maps a simple UCUM unit abbreviation to its Prometheus unit word.
fn ucum_simple_unit(unit: &str) -> Option<&'static str> {
    match unit {
        "d" => Some("days"),
        "h" => Some("hours"),
        "min" => Some("minutes"),
        "s" => Some("seconds"),
        "ms" => Some("milliseconds"),
        "us" => Some("microseconds"),
        "ns" => Some("nanoseconds"),
        "By" => Some("bytes"),
        "KiBy" => Some("kibibytes"),
        "MiBy" => Some("mebibytes"),
        "GiBy" => Some("gibibytes"),
        "TiBy" => Some("tebibytes"),
        "kBy" => Some("kilobytes"),
        "MBy" => Some("megabytes"),
        "GBy" => Some("gigabytes"),
        "TBy" => Some("terabytes"),
        "m" => Some("meters"),
        "V" => Some("volts"),
        "A" => Some("amperes"),
        "J" => Some("joules"),
        "W" => Some("watts"),
        "g" => Some("grams"),
        "Cel" => Some("celsius"),
        "Hz" => Some("hertz"),
        "%" => Some("percent"),
        _ => None,
    }
}

/// Maps UCUM unit strings to Prometheus unit words per the OTel spec.
///
/// Handles:
/// - Simple units: `"By"` -> `"bytes"`
/// - Dimensionless `"1"` and empty -> `None`
/// - Bracketed annotations are stripped: `"{packet}/s"` -> `"per_second"`
/// - Compound rate units: `"By/s"` -> `"bytes_per_second"`
fn ucum_to_prometheus_unit(unit: &str) -> Option<&'static str> {
    if unit.is_empty() || unit == "1" {
        return None;
    }

    // Strip bracketed annotation portions (e.g., `{packet}` -> ``).
    let stripped = strip_curly_braces(unit);
    let stripped = stripped.trim();
    if stripped.is_empty() {
        return None;
    }

    // Try as a simple unit first.
    if let Some(w) = ucum_simple_unit(stripped) {
        return Some(w);
    }

    // Handle compound rate units: `<numerator>/<denominator>`
    if let Some(pos) = stripped.find('/') {
        let numer = stripped[..pos].trim();
        let denom = stripped[pos + 1..].trim();
        return compound_rate_unit(numer, denom);
    }

    None
}

/// Strips `{...}` annotation blocks from a unit string.
fn strip_curly_braces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0u32;
    for ch in s.chars() {
        match ch {
            '{' => depth += 1,
            '}' if depth > 0 => depth -= 1,
            // Unbalanced closing brace: silently drop.
            '}' => {}
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Returns the Prometheus unit word for compound rate units like `By/s`.
///
/// Looks up the result in [`COMPOUND_RATE_CACHE`], which is generated by
/// [`rate_entries!`] from the same word list as [`ucum_simple_unit`] -- so
/// every simple unit automatically supports second/minute/hour rates
/// (e.g. `KiBy/h` -> `kibibytes_per_hour`, `Hz/s` -> `hertz_per_second`).
///
/// Note: the denominator only accepts time-division units (`s`, `min`, `h`).
/// A denominator of `"m"` is the UCUM code for *meters*, not minutes
/// (`"min"` is minutes), so `By/m` intentionally returns `None`.
fn compound_rate_unit(numerator: &str, denominator: &str) -> Option<&'static str> {
    let denom_word = match denominator {
        "s" => "second",
        "min" => "minute",
        "h" => "hour",
        _ => return None,
    };

    if numerator.is_empty() {
        // Pure rate like `/s` or `{packet}/s` after stripping brackets.
        return match denom_word {
            "second" => Some("per_second"),
            "minute" => Some("per_minute"),
            "hour" => Some("per_hour"),
            _ => None,
        };
    }

    let numer_word = ucum_simple_unit(numerator)?;
    COMPOUND_RATE_CACHE
        .iter()
        .find(|(n, d, _)| *n == numer_word && *d == denom_word)
        .map(|(_, _, result)| *result)
}

/// Pre-computed compound rate unit strings, keyed by `(numerator_word,
/// denominator_word)`. Generated by [`rate_entries!`] from the list of
/// simple-unit words in [`ucum_simple_unit`] so every simple unit
/// automatically gains second/minute/hour rate forms (e.g. `Hz/h` ->
/// `hertz_per_hour`). Each value is a `&'static str` produced by `concat!`
/// at compile time -- no heap allocation on the scrape path.
///
/// To support a new simple unit, add the word to the list below *and* the
/// matching UCUM mapping to [`ucum_simple_unit`].
macro_rules! rate_entries {
    ($($numer:literal),* $(,)?) => {
        &[
            $(
                ($numer, "second", concat!($numer, "_per_second")),
                ($numer, "minute", concat!($numer, "_per_minute")),
                ($numer, "hour",   concat!($numer, "_per_hour")),
            )*
        ]
    };
}

static COMPOUND_RATE_CACHE: &[(&str, &str, &str)] = rate_entries![
    // Time
    "days",
    "hours",
    "minutes",
    "seconds",
    "milliseconds",
    "microseconds",
    "nanoseconds",
    // Bytes (binary)
    "bytes",
    "kibibytes",
    "mebibytes",
    "gibibytes",
    "tebibytes",
    // Bytes (SI)
    "kilobytes",
    "megabytes",
    "gigabytes",
    "terabytes",
    // Distance / mass / energy / power
    "meters",
    "grams",
    "joules",
    "watts",
    // Electrical / thermal / frequency / dimensionless
    "volts",
    "amperes",
    "celsius",
    "hertz",
    "percent",
];

/// Builds a Prometheus metric name with proper unit and type suffixes per OTel spec.
///
/// Ordering for counters is `<base>_<unit>_total` per the spec, where `<base>` is
/// `<metric_set>_<field>`, as in OTLP. If the field name already ends in `_total`,
/// the suffix is temporarily stripped so the unit can be inserted between the
/// base and `_total` (otherwise a counter named `errors_total` with unit `By` would render as
/// `errors_total_bytes_total`).
fn build_prom_metric_name(
    metric_set_name: &str,
    field_name: &str,
    unit: &str,
    instrument: Instrument,
) -> String {
    let mut name = sanitize_prom_metric_name(
        metric_set_name
            .chars()
            .chain(std::iter::once('.'))
            .chain(field_name.chars()),
    );
    let is_counter = matches!(instrument, Instrument::Counter);

    // For counters, strip any existing `_total` suffix so the unit suffix is
    // placed before it. Re-appended unconditionally below.
    if is_counter && has_total_suffix(&name) {
        if name.eq_ignore_ascii_case("total") {
            name.clear();
        } else {
            // `_total` is 6 ASCII bytes; the suffix check above already
            // confirmed length and the underscore separator.
            name.truncate(name.len() - 6);
        }
    }

    // Append unit suffix if applicable and not already present.
    // The check is done byte-wise to avoid allocating a temporary String:
    // both `name` (post-sanitization) and `unit_word` are ASCII.
    if let Some(unit_word) = ucum_to_prometheus_unit(unit)
        && !ends_with_underscore_word(&name, unit_word)
    {
        if !name.is_empty() {
            name.push('_');
        }
        name.push_str(unit_word);
    }

    // Counters always end in `_total`.
    if is_counter {
        if name.is_empty() {
            name.push_str("total");
        } else {
            name.push_str("_total");
        }
    }

    name
}

/// Returns true if `name` equals `word` or ends with `_<word>`. `word` is
/// compared byte-wise (ASCII). Avoids allocating a temporary `String` for the
/// suffix check.
fn ends_with_underscore_word(name: &str, word: &str) -> bool {
    name == word
        || (name.len() > word.len()
            && name.ends_with(word)
            && name.as_bytes()[name.len() - word.len() - 1] == b'_')
}

/// Returns true if `name` already ends with `_total` as a proper suffix
/// (preceded by `_`, or the entire name is `"total"`). The comparison is
/// case-insensitive: `Foo_Total`, `FOO_TOTAL`, and `foo_total` all match.
fn has_total_suffix(name: &str) -> bool {
    if name.eq_ignore_ascii_case("total") {
        return true;
    }
    let bytes = name.as_bytes();
    bytes.len() >= 6
        && bytes[bytes.len() - 6] == b'_'
        && bytes[bytes.len() - 5..].eq_ignore_ascii_case(b"total")
}

/// Returns the Prometheus label name that an attribute key is exported as.
#[must_use]
pub fn sanitize_prom_label_key(s: &str) -> String {
    // Sanitize each char and collapse runs of `_` inline
    // (per OTel spec sec.Metric Attributes). No intermediate allocation.
    let mut out = String::with_capacity(s.len());
    let mut prev_underscore = false;
    let mut first = true;
    for ch in s.chars() {
        let mapped = match ch {
            'a'..='z' | 'A'..='Z' | '_' | ':' => ch,
            '0'..='9' => {
                if first {
                    // Leading digit: prepend `_` then keep the digit.
                    out.push('_');
                    prev_underscore = true;
                }
                ch
            }
            _ => '_',
        };
        if mapped == '_' {
            if !prev_underscore {
                out.push('_');
                prev_underscore = true;
            }
        } else {
            out.push(mapped);
            prev_underscore = false;
        }
        first = false;
    }
    if out.is_empty() {
        return "label".to_string();
    }
    out
}

fn escape_prom_label_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => {
                out.push('\\');
                out.push('\\');
            }
            '"' => {
                out.push('\\');
                out.push('"');
            }
            '\n' => {
                out.push('\\');
                out.push('n');
            }
            _ => out.push(ch),
        }
    }
    out
}

fn escape_prom_help(s: &str) -> String {
    // Similar escaping to label value per Prometheus recommendations
    escape_prom_label_value(s)
}

/// Sanitizes label keys and merges values that collide after sanitization
/// into a single entry separated by `;`, per the OTel->Prometheus spec.
///
/// Per spec: "OpenTelemetry keys [that] map to the same Prometheus key ...
/// MUST be concatenated together, separated by `;`, and ordered by the
/// lexicographical order of the original keys." We collect and sort by
/// original key before merging so the joined value is deterministic
/// regardless of caller iteration order (e.g. `HashMap::iter`, which has
/// no defined order).
///
/// `prefix` is prepended after sanitization: use `otel_scope_` for scope
/// attributes and `""` for `target_info` resource attributes, which must remain
/// unprefixed.
///
/// `reserved_keys` lists already-emitted labels (after sanitization and
/// prefixing) that must not appear in the merged map. Per the spec, scope
/// identity labels are emitted separately from per-metric attributes; if a
/// metric attribute's final prefixed key collides with one of those reserved
/// names, the conflicting attribute is dropped (Prometheus rejects duplicate
/// label names on a single sample). Pass `&[]` when no reservation applies.
///
/// Iteration order over the returned map is not specified -- Prometheus
/// treats labels as an unordered set.
fn sanitize_and_merge_label_pairs<'a, I>(
    attrs: I,
    prefix: &str,
    reserved_keys: &[&str],
) -> HashMap<String, String>
where
    I: IntoIterator<Item = (&'a str, String)>,
{
    // Collect first so we can sort by original key. Sorting before the
    // sanitize/merge pass guarantees that for collisions like
    // `service.name="a"` + `service_name="b"`, the joined output is
    // always `"a;b"` (lex-ordered by raw key), independent of how the
    // caller iterates its source container.
    let mut entries: Vec<(&'a str, String)> = attrs.into_iter().collect();
    entries.sort_by_key(|(k, _)| *k);

    let mut merged: HashMap<String, String> = HashMap::with_capacity(entries.len());
    for (key, value) in entries {
        let sanitized = sanitize_prom_label_key(key);
        let final_key = if prefix.is_empty() {
            sanitized
        } else {
            let mut key = String::with_capacity(prefix.len() + sanitized.len());
            key.push_str(prefix);
            key.push_str(&sanitized);
            key
        };
        // Skip keys that collide with separately-emitted scope/reserved
        // labels. Comparison is on the final label key after prefixing.
        if reserved_keys.contains(&final_key.as_str()) {
            continue;
        }
        let _ = merged
            .entry(final_key)
            .and_modify(|existing| {
                existing.push(';');
                existing.push_str(&value);
            })
            .or_insert(value);
    }
    merged
}

/// Reserved Prometheus label keys for OTel scope identity. These are emitted
/// separately from per-metric attributes; per the spec, scope attributes whose
/// prefixed keys collide with these reserved identity labels are dropped to
/// avoid duplicate-label scrape errors.
const RESERVED_SCOPE_LABEL_KEYS: &[&str] = &[
    "otel_scope_name",
    "otel_scope_version",
    "otel_scope_schema_url",
];

// ---------------------------------------------------------------------------
// WebSocket live log stream  (/api/v1/telemetry/logs/stream)
// ---------------------------------------------------------------------------

/// Map a level string to a numeric severity (TRACE=0 through ERROR=4).
/// Unknown levels are treated as TRACE (lowest severity).
///
/// Uses ASCII-only comparison to avoid allocating a temporary uppercase string.
fn level_severity(level: &str) -> u8 {
    if level.eq_ignore_ascii_case("ERROR") {
        4
    } else if level.eq_ignore_ascii_case("WARN") {
        3
    } else if level.eq_ignore_ascii_case("INFO") {
        2
    } else if level.eq_ignore_ascii_case("DEBUG") {
        1
    } else {
        0 // TRACE and anything unknown
    }
}

/// Map a `tracing::Level` to the same severity scale used by [`level_severity`].
#[cfg_attr(not(feature = "live-logs-ws"), allow(dead_code))]
fn tracing_level_severity(level: &otel_arrow_dfe_telemetry::Level) -> u8 {
    match *level {
        otel_arrow_dfe_telemetry::Level::ERROR => 4,
        otel_arrow_dfe_telemetry::Level::WARN => 3,
        otel_arrow_dfe_telemetry::Level::INFO => 2,
        otel_arrow_dfe_telemetry::Level::DEBUG => 1,
        _ => 0, // TRACE
    }
}

/// Optional text filter applied to rendered log entries on the server side.
///
/// Applied after rendering so that `search_query` can match against the fully
/// formatted message text as well as metadata fields (level, target, etc.).
#[derive(Default)]
#[cfg_attr(not(feature = "live-logs-ws"), allow(dead_code))]
struct LogFilter {
    /// Case-insensitive substring matched against: rendered message, level,
    /// target, event_name, and file path.
    search_query: Option<String>,
    /// Discard entries whose timestamp is strictly before this instant.
    minimum_timestamp: Option<chrono::DateTime<chrono::Utc>>,
    /// Numeric minimum severity (TRACE=0, DEBUG=1, INFO=2, WARN=3, ERROR=4).
    /// Entries with a lower severity are discarded.
    minimum_level: Option<u8>,
}

#[cfg_attr(not(feature = "live-logs-ws"), allow(dead_code))]
impl LogFilter {
    /// Returns `true` when the rendered log entry passes all active criteria.
    fn matches(&self, entry: &LogEntry) -> bool {
        if let Some(min_ts) = &self.minimum_timestamp
            && let Ok(ts) = chrono::DateTime::parse_from_rfc3339(&entry.timestamp)
            && ts.with_timezone(&chrono::Utc) < *min_ts
        {
            return false;
        }

        if let Some(min_level) = self.minimum_level
            && level_severity(&entry.level) < min_level
        {
            return false;
        }
        if let Some(q) = &self.search_query {
            // `q` is already lowercased at construction time; only the entry
            // fields need to be lowercased per event.
            //
            // TODO(perf): each `to_lowercase()` allocates a temporary String.
            // If filter throughput ever becomes a concern, consider a
            // case-insensitive substring search (e.g. `memchr` + manual ASCII
            // comparison) to avoid per-field heap allocation.
            let matched = entry.rendered.to_lowercase().contains(q.as_str())
                || entry.level.to_lowercase().contains(q.as_str())
                || entry.target.to_lowercase().contains(q.as_str())
                || entry.event_name.to_lowercase().contains(q.as_str())
                || entry
                    .file
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(q.as_str());
            if !matched {
                return false;
            }
        }
        true
    }

    /// Cheap pre-filter on the raw (unrendered) log event.
    ///
    /// Checks `minimum_level` and `minimum_timestamp` without rendering the
    /// entry, so we can skip the more expensive `render_log_entry()` call for
    /// events that would be rejected anyway. `search_query` is intentionally
    /// not checked here because it operates on the rendered text.
    fn prefilter_raw(&self, event: &RetainedLogEvent) -> bool {
        if let Some(min_ts) = &self.minimum_timestamp {
            let event_ts = chrono::DateTime::<chrono::Utc>::from(event.event.time);
            if event_ts < *min_ts {
                return false;
            }
        }
        if let Some(min_level) = self.minimum_level {
            let callsite = event.event.record.callsite();
            if tracing_level_severity(callsite.level()) < min_level {
                return false;
            }
        }
        true
    }

    /// Build a `LogFilter` from optional client-supplied strings.
    fn from_params(
        search_query: Option<String>,
        minimum_timestamp: Option<String>,
        minimum_level: Option<String>,
    ) -> Self {
        let minimum_timestamp = minimum_timestamp.and_then(|s| {
            chrono::DateTime::parse_from_rfc3339(&s)
                .ok()
                .map(|dt| dt.with_timezone(&chrono::Utc))
        });
        Self {
            // Pre-lowercase so `matches()` doesn't allocate a lowercase string
            // on every log event that passes through the filter.
            search_query: search_query.map(|s| s.to_lowercase()),
            minimum_timestamp,
            minimum_level: minimum_level
                .as_deref()
                .filter(|s| !s.eq_ignore_ascii_case("all") && !s.is_empty())
                .map(level_severity),
        }
    }
}

/// Client to server WebSocket messages.
#[cfg(feature = "live-logs-ws")]
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum WsClientMsg {
    /// Begin streaming. Sends an initial retained-log snapshot, then follows
    /// with live events.
    Subscribe {
        /// Cursor: only include retained entries strictly newer than this seq.
        after: Option<u64>,
        /// Maximum retained entries in the initial snapshot (clamped 1-1000).
        limit: Option<usize>,
        /// Case-insensitive text filter (applied server-side).
        #[serde(rename = "searchQuery")]
        search_query: Option<String>,
        /// RFC 3339 minimum timestamp filter.
        #[serde(rename = "minimumTimestamp")]
        minimum_timestamp: Option<String>,
        /// Minimum log level (TRACE/DEBUG/INFO/WARN/ERROR or ALL to disable).
        #[serde(rename = "minimumLevel")]
        minimum_level: Option<String>,
        /// Start paused (no live events sent until `resume`).
        paused: Option<bool>,
    },
    /// Stop forwarding live events (WebSocket stays open; server drains
    /// broadcast to avoid lagging, but does not accumulate a client backlog).
    Pause,
    /// Resume forwarding live events from the current live position.
    Resume,
    /// Update the server-side text/timestamp/level filter.
    SetFilter {
        #[serde(rename = "searchQuery")]
        search_query: Option<String>,
        #[serde(rename = "minimumTimestamp")]
        minimum_timestamp: Option<String>,
        #[serde(rename = "minimumLevel")]
        minimum_level: Option<String>,
    },
    /// Request a retained-log snapshot (same as the HTTP query endpoint).
    Backfill {
        after: Option<u64>,
        limit: Option<usize>,
    },
    /// Keep-alive; server replies with `pong`.
    Ping,
}

/// Server to client WebSocket messages.
#[cfg(feature = "live-logs-ws")]
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsServerMsg {
    /// Initial or backfill snapshot of retained logs.
    Snapshot {
        oldest_seq: Option<u64>,
        newest_seq: Option<u64>,
        next_seq: u64,
        truncated_before_seq: Option<u64>,
        dropped_on_ingest: u64,
        dropped_on_retention: u64,
        retained_bytes: usize,
        logs: Vec<LogEntry>,
    },
    /// Single live log entry pushed by the server.
    Log {
        #[serde(flatten)]
        entry: LogEntry,
    },
    /// Current pause state and cursor position.
    State { paused: bool, next_seq: u64 },
    /// Server-side error notification (e.g. subscriber lagged and dropped events).
    /// `lag_before_seq` is set on lag errors: it is the cursor value from just
    /// before the gap so the client can issue a targeted backfill.
    Error {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        lag_before_seq: Option<u64>,
    },
    /// Reply to a client `ping`.
    Pong,
}

/// Upgrade handler for `GET /api/v1/telemetry/logs/stream`.
#[cfg(feature = "live-logs-ws")]
async fn ws_logs_stream(State(state): State<AppState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| handle_ws_logs(socket, state))
}

/// Send a serialized `WsServerMsg` as a WebSocket text frame.
///
/// Returns `false` if the socket is closed and the caller should stop sending.
#[cfg(feature = "live-logs-ws")]
async fn ws_send(ws: &mut WebSocket, msg: &WsServerMsg) -> bool {
    match serde_json::to_string(msg) {
        Ok(text) => ws.send(Message::Text(text.into())).await.is_ok(),
        Err(_) => false,
    }
}

/// Build and send a `snapshot` message from a `LogQueryResult`.
///
/// Applies `filter` to the rendered entries so that snapshot and backfill
/// responses are consistent with what the live stream sends for the same filter.
#[cfg(feature = "live-logs-ws")]
async fn ws_send_snapshot(
    ws: &mut WebSocket,
    registry: &TelemetryRegistryHandle,
    result: LogQueryResult,
    filter: &LogFilter,
) -> bool {
    let mut resp = logs_response(registry, result);
    resp.logs.retain(|entry| filter.matches(entry));
    let msg = WsServerMsg::Snapshot {
        oldest_seq: resp.oldest_seq,
        newest_seq: resp.newest_seq,
        next_seq: resp.next_seq,
        truncated_before_seq: resp.truncated_before_seq,
        dropped_on_ingest: resp.dropped_on_ingest,
        dropped_on_retention: resp.dropped_on_retention,
        retained_bytes: resp.retained_bytes,
        logs: resp.logs,
    };
    ws_send(ws, &msg).await
}

/// Core WebSocket session loop for the live log stream.
///
/// # Protocol summary
///
/// 1. The client sends `subscribe` first.
/// 2. The server sends the initial retained-log snapshot, then streams live
///    events via `log` messages.
/// 3. `pause` / `resume` toggle server-side forwarding without closing the
///    socket. While paused the server still drains the broadcast channel so
///    that the producer is never slowed by this client.
/// 4. On `backfill` the server re-queries the retained ring buffer and sends a
///    `snapshot`. The cursor is updated so subsequent live events do not
///    duplicate.
/// 5. If the client falls more than `SUBSCRIBER_CHANNEL_CAPACITY` events
///    behind, the broadcast channel drops the overflow; the server notifies the
///    client with an `error` message so it can issue a `backfill`.
#[cfg(feature = "live-logs-ws")]
async fn handle_ws_logs(mut ws: WebSocket, state: AppState) {
    let Some(log_tap) = state.log_tap.as_ref() else {
        let _ = ws_send(
            &mut ws,
            &WsServerMsg::Error {
                message: "log tap is not enabled".to_string(),
                lag_before_seq: None,
            },
        )
        .await;
        return;
    };

    let registry = &state.metrics_registry;

    // Live broadcast receiver; set once on `subscribe`.
    let mut live_rx: Option<broadcast::Receiver<Arc<RetainedLogEvent>>> = None;
    let mut paused = false;
    let mut filter = LogFilter::default();
    // Tracks the sequence number of the last event we acknowledged (sent or
    // deliberately skipped while paused). Used in `state` replies so the client
    // knows where the live cursor stands.
    let mut cursor: u64 = 0;

    loop {
        if let Some(rx) = live_rx.as_mut() {
            // Subscribed: multiplex client messages and live log events.
            tokio::select! {
                biased; // prioritise client control messages

                client_raw = ws.recv() => {
                    match client_raw {
                        Some(Ok(Message::Text(text))) => {
                            match serde_json::from_str::<WsClientMsg>(&text) {
                                Ok(WsClientMsg::Pause) => {
                                    paused = true;
                                    if !ws_send(&mut ws, &WsServerMsg::State { paused, next_seq: cursor }).await {
                                        break;
                                    }
                                }
                                Ok(WsClientMsg::Resume) => {
                                    paused = false;
                                    // Send current cursor so client can decide to backfill.
                                    if !ws_send(&mut ws, &WsServerMsg::State { paused, next_seq: cursor }).await {
                                        break;
                                    }
                                }
                                Ok(WsClientMsg::SetFilter { search_query, minimum_timestamp, minimum_level }) => {
                                    filter = LogFilter::from_params(search_query, minimum_timestamp, minimum_level);
                                }
                                Ok(WsClientMsg::Backfill { after, limit }) => {
                                    let limit = limit.unwrap_or(100).clamp(1, 1000);
                                    let result = log_tap.query(LogQuery { after, limit });
                                    // Only advance cursor; never move it backward. A client may
                                    // request an older `after` (e.g. a lag gap backfill) while the
                                    // live stream has already moved the cursor forward.
                                    cursor = cursor.max(result.next_seq);
                                    if !ws_send_snapshot(&mut ws, registry, result, &filter).await {
                                        break;
                                    }
                                }
                                Ok(WsClientMsg::Ping) => {
                                    if !ws_send(&mut ws, &WsServerMsg::Pong).await {
                                        break;
                                    }
                                }
                                Ok(WsClientMsg::Subscribe { .. }) => {
                                    // Already subscribed; ignore duplicate.
                                }
                                Err(_) => {
                                    // Unknown or malformed message; keep the session open.
                                }
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => {} // binary / ping frames; ignore
                        Some(Err(_)) => break,
                    }
                }

                live_event = rx.recv() => {
                    match live_event {
                        Ok(entry) => {
                            let entry_seq = entry.seq;

                            // Skip entries whose seq is at or below cursor: they
                            // were already delivered in the most recent snapshot
                            // or backfill (the subscribe-before-query race window).
                            if entry_seq <= cursor {
                                // Discard silently; already in the snapshot.
                            } else {
                                // Advance cursor so `state` replies are accurate
                                // even when paused or filtered.
                                cursor = entry_seq;

                                if !paused {
                                    // Cheap pre-filter on level/timestamp before
                                    // the more expensive render + search match.
                                    if filter.prefilter_raw(&entry) {
                                        let rendered = render_log_entry(registry, &entry);
                                        if filter.matches(&rendered) {
                                            let msg = WsServerMsg::Log {
                                                entry: rendered,
                                            };
                                            if !ws_send(&mut ws, &msg).await {
                                                break;
                                            }
                                        }
                                    }
                                }
                                // If paused: drain the channel to avoid lagging the
                                // producer, but send nothing to the client.
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            // The client was too slow; events were dropped from its
                            // receiver slot. `cursor` here is the last seq we
                            // successfully delivered; the client can use it as
                            // the `after` param for a backfill to recover the gap.
                            let msg = WsServerMsg::Error {
                                message: format!(
                                    "dropped {n} log event(s) due to slow consumption; \
                                     send backfill to resync"
                                ),
                                lag_before_seq: Some(cursor),
                            };
                            if !ws_send(&mut ws, &msg).await {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        } else {
            // Not yet subscribed: wait for a `subscribe` message only.
            let client_raw = ws.recv().await;
            match client_raw {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(WsClientMsg::Subscribe {
                        after,
                        limit,
                        search_query,
                        minimum_timestamp,
                        minimum_level,
                        paused: start_paused,
                    }) = serde_json::from_str::<WsClientMsg>(&text)
                    {
                        // Subscribe to the broadcast channel BEFORE querying
                        // retained logs so we do not miss events recorded between
                        // the query and the first receive. Live events with
                        // seq <= cursor (set from snapshot.next_seq below) are
                        // silently discarded in the live_event arm to prevent
                        // duplicates for that race window.
                        live_rx = Some(log_tap.subscribe());

                        filter =
                            LogFilter::from_params(search_query, minimum_timestamp, minimum_level);
                        paused = start_paused.unwrap_or(false);

                        let limit = limit.unwrap_or(100).clamp(1, 1000);
                        let result = log_tap.query(LogQuery { after, limit });
                        cursor = result.next_seq;

                        if !ws_send_snapshot(&mut ws, registry, result, &filter).await {
                            break;
                        }
                        if !ws_send(
                            &mut ws,
                            &WsServerMsg::State {
                                paused,
                                next_seq: cursor,
                            },
                        )
                        .await
                        {
                            break;
                        }
                    }
                    // Other messages before subscribe are silently ignored.
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ControlPlane, ControlPlaneError, PipelineDetails, ReconfigureRequest, RolloutStatus,
        ShutdownStatus,
    };
    use axum::body::{Body, to_bytes};
    use otel_arrow_dfe_config::SignalType;
    use otel_arrow_dfe_config::observed_state::ObservedStateSettings;
    use otel_arrow_dfe_engine::memory_limiter::MemoryPressureState;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsServiceRequest;
    use otel_arrow_dfe_state::store::ObservedStateStore;
    use otel_arrow_dfe_telemetry::attributes::{AttributeSetHandler, AttributeValue};
    use otel_arrow_dfe_telemetry::descriptor::{
        AttributeField, AttributeValueType, AttributesDescriptor, Instrument, MetricsField,
        Temporality,
    };
    use otel_arrow_dfe_telemetry::instrument::{Gauge, HistogramDetailed, HistogramNormal};
    use otel_arrow_dfe_telemetry::metrics::MetricSetHandler;
    use otel_arrow_dfe_telemetry::metrics::otlp::MetricsOtlpEncoder;
    use prost::Message as _;
    use std::sync::Arc;
    use tower::ServiceExt;

    struct NoopControlPlane;

    impl ControlPlane for NoopControlPlane {
        fn shutdown_all(&self, _timeout_secs: u64) -> Result<(), ControlPlaneError> {
            Err(ControlPlaneError::Internal {
                message: "not used in telemetry tests".to_string(),
            })
        }

        fn has_active_instances(&self) -> bool {
            false
        }

        fn shutdown_pipeline(
            &self,
            _pipeline_group_id: &str,
            _pipeline_id: &str,
            _timeout_secs: u64,
            _initiator: crate::PipelineShutdownInitiator,
        ) -> Result<ShutdownStatus, ControlPlaneError> {
            Err(ControlPlaneError::Internal {
                message: "not used in telemetry tests".to_string(),
            })
        }

        fn reconfigure_pipeline(
            &self,
            _pipeline_group_id: &str,
            _pipeline_id: &str,
            _request: ReconfigureRequest,
        ) -> Result<RolloutStatus, ControlPlaneError> {
            Err(ControlPlaneError::Internal {
                message: "not used in telemetry tests".to_string(),
            })
        }

        fn pipeline_details(
            &self,
            _pipeline_group_id: &str,
            _pipeline_id: &str,
        ) -> Result<Option<PipelineDetails>, ControlPlaneError> {
            Ok(None)
        }

        fn rollout_status(
            &self,
            _pipeline_group_id: &str,
            _pipeline_id: &str,
            _rollout_id: &str,
        ) -> Result<Option<RolloutStatus>, ControlPlaneError> {
            Ok(None)
        }

        fn shutdown_status(
            &self,
            _pipeline_group_id: &str,
            _pipeline_id: &str,
            _shutdown_id: &str,
        ) -> Result<Option<ShutdownStatus>, ControlPlaneError> {
            Ok(None)
        }
    }

    static TEST_METRICS_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "test_metrics",
        metrics: &[
            MetricsField {
                name: "requests_total",
                unit: "1",
                instrument: Instrument::Counter,
                temporality: Some(Temporality::Delta),
                brief: "Total number of requests",
                value_type: MetricValueType::U64,
            },
            MetricsField {
                name: "errors_total",
                unit: "1",
                instrument: Instrument::Counter,
                temporality: Some(Temporality::Delta),
                brief: "Total number of errors",
                value_type: MetricValueType::U64,
            },
        ],
    };

    static TEST_METRICS_DESCRIPTOR_2: MetricsDescriptor = MetricsDescriptor {
        name: "database_metrics",
        metrics: &[MetricsField {
            name: "connections_active",
            unit: "1",
            instrument: Instrument::Gauge,
            temporality: None,
            brief: "Active database connections",
            value_type: MetricValueType::U64,
        }],
    };

    fn test_app_state() -> AppState {
        let metrics_registry = TelemetryRegistryHandle::new();
        let observed_state_store =
            ObservedStateStore::new(&ObservedStateSettings::default(), metrics_registry.clone());

        AppState {
            observed_state_store: observed_state_store.handle(),
            metrics_registry,
            controller: Arc::new(NoopControlPlane),
            terminal_control_plane_permits: Arc::new(tokio::sync::Semaphore::new(1)),
            heap_profile_permits: Arc::new(tokio::sync::Semaphore::new(1)),
            cpu_profile_permits: Arc::new(tokio::sync::Semaphore::new(1)),
            log_tap: None,
            memory_pressure_state: MemoryPressureState::default(),
            target_info: Arc::from(""),
        }
    }

    #[tokio::test]
    async fn metrics_handler_keeps_prometheus_text_format() {
        let response = get_metrics(
            State(test_app_state()),
            Query(MetricsQuery {
                format: Some(OutputFormat::Prometheus),
                ..Default::default()
            }),
        )
        .await
        .expect("prometheus metrics should render");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE),
            Some(&header::HeaderValue::from_static(
                "text/plain; version=0.0.4; charset=utf-8"
            ))
        );

        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("metrics body should collect");
        assert!(
            std::str::from_utf8(&body)
                .expect("prometheus body should be utf-8")
                .is_empty()
        );
    }

    #[cfg(feature = "live-logs-ws")]
    #[tokio::test]
    async fn telemetry_routes_include_logs_stream_websocket_endpoint() {
        let response = routes()
            .with_state(test_app_state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/telemetry/logs/stream")
                    .body(Body::empty())
                    .expect("request should build"),
            )
            .await
            .expect("route should respond");

        assert_ne!(response.status(), StatusCode::NOT_FOUND);
    }

    #[cfg(not(feature = "live-logs-ws"))]
    #[tokio::test]
    async fn telemetry_routes_exclude_logs_stream_websocket_endpoint_without_feature() {
        let response = routes()
            .with_state(test_app_state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/telemetry/logs/stream")
                    .body(Body::empty())
                    .expect("request should build"),
            )
            .await
            .expect("route should respond");

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// Ensures aggregate group ordering is deterministic: metric-set name first,
    /// then metric count when names are equal.
    #[test]
    fn test_aggregate_metric_groups_sorting_logic() {
        // Test the sorting logic with mock AggregateGroup structs
        let mut groups = [
            AggregateGroup {
                name: "zebra_metrics".to_string(),
                entity_type: "test_entity",
                fields: TEST_METRICS_DESCRIPTOR.metrics.to_vec(),
                attributes: HashMap::new(),
                metrics: {
                    let mut m = HashMap::new();
                    let _ = m.insert("metric1".to_string(), MetricValue::from(10u64));
                    m
                },
            },
            AggregateGroup {
                name: "alpha_metrics".to_string(),
                entity_type: "test_entity",
                fields: TEST_METRICS_DESCRIPTOR_2.metrics.to_vec(),
                attributes: HashMap::new(),
                metrics: {
                    let mut m = HashMap::new();
                    let _ = m.insert("metric1".to_string(), MetricValue::from(5u64));
                    let _ = m.insert("metric2".to_string(), MetricValue::from(15u64));
                    m
                },
            },
            AggregateGroup {
                name: "alpha_metrics".to_string(),
                entity_type: "test_entity",
                fields: TEST_METRICS_DESCRIPTOR.metrics.to_vec(),
                attributes: HashMap::new(),
                metrics: {
                    let mut m = HashMap::new();
                    let _ = m.insert("metric1".to_string(), MetricValue::from(8u64));
                    m
                },
            },
        ];

        // Apply the same sorting logic as in the function
        groups.sort_by(|a, b| {
            let ord = a.name.cmp(&b.name);
            if ord == std::cmp::Ordering::Equal {
                a.metrics.len().cmp(&b.metrics.len())
            } else {
                ord
            }
        });

        // Verify sorting: first by name alphabetically, then by number of metrics
        assert_eq!(groups[0].name, "alpha_metrics");
        assert_eq!(groups[0].metrics.len(), 1); // smaller metrics count first

        assert_eq!(groups[1].name, "alpha_metrics");
        assert_eq!(groups[1].metrics.len(), 2); // larger metrics count second

        assert_eq!(groups[2].name, "zebra_metrics");
        assert_eq!(groups[2].metrics.len(), 1);
    }

    /// Verifies attribute-based grouping splits and aggregates metric sets by the
    /// selected group keys (`env`, `region`) and preserves grouped attributes.
    #[test]
    fn test_aggregate_metric_groups_group_by_attribute() {
        // Mock Attributes: [env, region]
        static MOCK_ATTR_DESC: AttributesDescriptor = AttributesDescriptor {
            name: "test_attrs",
            fields: &[
                AttributeField {
                    key: "env",
                    r#type: AttributeValueType::String,
                    brief: "Environment",
                },
                AttributeField {
                    key: "region",
                    r#type: AttributeValueType::String,
                    brief: "Region",
                },
            ],
        };

        #[derive(Debug)]
        struct MockAttrSet {
            values: Vec<AttributeValue>,
        }
        impl MockAttrSet {
            fn new(env: &str, region: &str) -> Self {
                Self {
                    values: vec![
                        AttributeValue::String(env.to_string()),
                        AttributeValue::String(region.to_string()),
                    ],
                }
            }
        }
        impl AttributeSetHandler for MockAttrSet {
            fn descriptor(&self) -> &'static AttributesDescriptor {
                &MOCK_ATTR_DESC
            }
            fn attribute_values(&self) -> std::borrow::Cow<'_, [AttributeValue]> {
                std::borrow::Cow::Borrowed(&self.values)
            }
        }

        // Three metric set implementations sharing the same descriptor but different default values
        #[derive(Debug, Default)]
        struct MetricSetA;
        #[derive(Debug, Default)]
        struct MetricSetB;
        #[derive(Debug, Default)]
        struct MetricSetC;
        #[derive(Debug, Default)]
        struct MetricSetD;

        impl MetricSetHandler for MetricSetA {
            fn descriptor(&self) -> &'static MetricsDescriptor {
                &TEST_METRICS_DESCRIPTOR
            }
            fn snapshot_values(&self) -> Vec<MetricValue> {
                vec![MetricValue::from(10u64), MetricValue::from(1u64)]
            } // requests_total=10, errors_total=1
            fn clear_values(&mut self) {}
            fn needs_flush(&self) -> bool {
                true
            }
        }
        impl MetricSetHandler for MetricSetB {
            fn descriptor(&self) -> &'static MetricsDescriptor {
                &TEST_METRICS_DESCRIPTOR
            }
            fn snapshot_values(&self) -> Vec<MetricValue> {
                vec![MetricValue::from(5u64), MetricValue::from(0u64)]
            } // requests_total=5, errors_total=0
            fn clear_values(&mut self) {}
            fn needs_flush(&self) -> bool {
                true
            }
        }
        impl MetricSetHandler for MetricSetC {
            fn descriptor(&self) -> &'static MetricsDescriptor {
                &TEST_METRICS_DESCRIPTOR
            }
            fn snapshot_values(&self) -> Vec<MetricValue> {
                vec![MetricValue::from(5u64), MetricValue::from(4u64)]
            } // requests_total=5, errors_total=4
            fn clear_values(&mut self) {}
            fn needs_flush(&self) -> bool {
                true
            }
        }
        impl MetricSetHandler for MetricSetD {
            fn descriptor(&self) -> &'static MetricsDescriptor {
                &TEST_METRICS_DESCRIPTOR
            }
            fn snapshot_values(&self) -> Vec<MetricValue> {
                vec![MetricValue::from(2u64), MetricValue::from(2u64)]
            } // requests_total=2, errors_total=2
            fn clear_values(&mut self) {}
            fn needs_flush(&self) -> bool {
                true
            }
        }

        // Build registry with two entries for the same metric set but different attributes
        let telemetry_registry = TelemetryRegistryHandle::new();
        let _m1: otel_arrow_dfe_telemetry::metrics::MetricSet<MetricSetA> =
            telemetry_registry.register_metric_set(MockAttrSet::new("prod", "us"));
        let _m2: otel_arrow_dfe_telemetry::metrics::MetricSet<MetricSetB> =
            telemetry_registry.register_metric_set(MockAttrSet::new("dev", "eu"));
        let _m3: otel_arrow_dfe_telemetry::metrics::MetricSet<MetricSetC> =
            telemetry_registry.register_metric_set(MockAttrSet::new("prod", "us"));
        let _m4: otel_arrow_dfe_telemetry::metrics::MetricSet<MetricSetD> =
            telemetry_registry.register_metric_set(MockAttrSet::new("dev", "us"));

        // Group by the "env" attribute and do not reset
        let groups = aggregate_metric_groups(&telemetry_registry, false, &["env"])
            .expect("aggregate groups should succeed");

        // Expect two groups for the same descriptor name, keyed by env values
        assert_eq!(groups.len(), 2);
        assert!(
            groups
                .iter()
                .all(|g| g.name == TEST_METRICS_DESCRIPTOR.name)
        );

        // Find groups by env
        let mut prod_found = false;
        let mut dev_found = false;
        for g in groups {
            let env = g.attributes.get("env").and_then(|v| match v {
                AttributeValue::String(s) => Some(s.as_str()),
                _ => None,
            });
            match env {
                Some("prod") => {
                    prod_found = true;
                    assert_eq!(
                        g.metrics.get("requests_total"),
                        Some(&MetricValue::from(10u64 + 5))
                    );
                    assert_eq!(
                        g.metrics.get("errors_total"),
                        Some(&MetricValue::from(1u64 + 4))
                    );
                    // Only grouped attribute should be present (env), not region
                    assert!(g.attributes.contains_key("env"));
                    assert!(!g.attributes.contains_key("region"));
                }
                Some("dev") => {
                    dev_found = true;
                    assert_eq!(
                        g.metrics.get("requests_total"),
                        Some(&MetricValue::from(5u64 + 2))
                    );
                    assert_eq!(
                        g.metrics.get("errors_total"),
                        Some(&MetricValue::from(2u64))
                    );
                    assert!(g.attributes.contains_key("env"));
                    assert!(!g.attributes.contains_key("region"));
                }
                _ => panic!("unexpected env attribute in group"),
            }
        }
        assert!(prod_found && dev_found);

        // Group by the "env" and region attributes and do not reset
        let groups = aggregate_metric_groups(&telemetry_registry, false, &["env", "region"])
            .expect("aggregate groups should succeed");

        // Expect three groups for the same descriptor name, keyed by env, region values
        assert_eq!(groups.len(), 3);
        assert!(
            groups
                .iter()
                .all(|g| g.name == TEST_METRICS_DESCRIPTOR.name)
        );

        // Find groups by env
        let mut prod_us_found = false;
        let mut dev_us_found = false;
        let mut dev_eu_found = false;
        for g in groups {
            let env = g.attributes.get("env").and_then(|v| match v {
                AttributeValue::String(s) => Some(s.as_str()),
                _ => None,
            });
            let region = g.attributes.get("region").and_then(|v| match v {
                AttributeValue::String(s) => Some(s.as_str()),
                _ => None,
            });
            match (env, region) {
                (Some("prod"), Some("us")) => {
                    prod_us_found = true;
                    assert_eq!(
                        g.metrics.get("requests_total"),
                        Some(&MetricValue::from(10u64 + 5))
                    );
                    assert_eq!(
                        g.metrics.get("errors_total"),
                        Some(&MetricValue::from(1u64 + 4))
                    );
                    assert!(g.attributes.contains_key("env"));
                    assert!(g.attributes.contains_key("region"));
                }
                (Some("dev"), Some("eu")) => {
                    dev_eu_found = true;
                    assert_eq!(
                        g.metrics.get("requests_total"),
                        Some(&MetricValue::from(5u64))
                    );
                    assert_eq!(
                        g.metrics.get("errors_total"),
                        Some(&MetricValue::from(0u64))
                    );
                    assert!(g.attributes.contains_key("env"));
                    assert!(g.attributes.contains_key("region"));
                }
                (Some("dev"), Some("us")) => {
                    dev_us_found = true;
                    assert_eq!(
                        g.metrics.get("requests_total"),
                        Some(&MetricValue::from(2u64))
                    );
                    assert_eq!(
                        g.metrics.get("errors_total"),
                        Some(&MetricValue::from(2u64))
                    );
                    assert!(g.attributes.contains_key("env"));
                    assert!(g.attributes.contains_key("region"));
                }
                _ => panic!("unexpected env, region attributes in group"),
            }
        }
        assert!(prod_us_found && dev_us_found && dev_eu_found);
    }

    /// Validates line-protocol escaping rules for measurement names.
    #[test]
    fn test_escape_lp_measurement() {
        assert_eq!(escape_lp_measurement("cpu, name=avg"), "cpu\\,\\ name=avg");
        assert_eq!(escape_lp_measurement("plain"), "plain");
    }

    /// Validates line-protocol escaping rules for tag keys.
    #[test]
    fn test_escape_lp_tag_key() {
        assert_eq!(
            escape_lp_tag_key("host name,role=primary"),
            "host\\ name\\,role\\=primary"
        );
        assert_eq!(escape_lp_tag_key("plain"), "plain");
    }

    /// Validates line-protocol escaping rules for tag values.
    #[test]
    fn test_escape_lp_tag_value() {
        assert_eq!(
            escape_lp_tag_value("us west,zone=1"),
            "us\\ west\\,zone\\=1"
        );
        assert_eq!(escape_lp_tag_value("plain"), "plain");
    }

    static MMSC_METRICS_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "latency_metrics",
        metrics: &[MetricsField {
            name: "request_duration",
            unit: "ms",
            instrument: Instrument::Mmsc,
            temporality: Some(Temporality::Delta),
            brief: "Request duration",
            value_type: MetricValueType::F64,
        }],
    };

    /// Ensures Prometheus rendering expands MMSC values into min/max/sum/count
    /// sub-metrics with expected HELP/TYPE lines.
    #[test]
    fn test_agg_prometheus_mmsc_metrics() {
        let groups = vec![AggregateGroup {
            name: "latency_metrics".to_string(),
            entity_type: "test_entity",
            fields: MMSC_METRICS_DESCRIPTOR.metrics.to_vec(),
            attributes: HashMap::new(),
            metrics: {
                let mut m = HashMap::new();
                let _ = m.insert(
                    "request_duration".to_string(),
                    MetricValue::from(Mmsc {
                        min: 1.5,
                        max: 100.0,
                        sum: 250.5,
                        count: 10,
                    }),
                );
                m
            },
        }];

        let output = agg_prometheus_text(&groups, Some(1000), "")
            .expect("mmsc aggregate prometheus output should succeed");

        // Each sub-metric should have its own HELP and TYPE.
        // Unit `ms` adds the `_milliseconds` suffix per OTel->Prometheus spec.
        assert!(output.contains(
            "# HELP latency_metrics_request_duration_milliseconds_min Request duration\n"
        ));
        assert!(
            output.contains("# TYPE latency_metrics_request_duration_milliseconds_min gauge\n")
        );
        assert!(output.contains(
            "latency_metrics_request_duration_milliseconds_min{otel_scope_name=\"test_entity\"} 1.5 1000\n"
        ));

        assert!(output.contains(
            "# HELP latency_metrics_request_duration_milliseconds_max Request duration\n"
        ));
        assert!(
            output.contains("# TYPE latency_metrics_request_duration_milliseconds_max gauge\n")
        );
        assert!(output.contains(
            "latency_metrics_request_duration_milliseconds_max{otel_scope_name=\"test_entity\"} 100 1000\n"
        ));

        assert!(output.contains(
            "# HELP latency_metrics_request_duration_milliseconds_sum Request duration\n"
        ));
        assert!(
            output.contains("# TYPE latency_metrics_request_duration_milliseconds_sum counter\n")
        );
        assert!(output.contains(
            "latency_metrics_request_duration_milliseconds_sum{otel_scope_name=\"test_entity\"} 250.5 1000\n"
        ));

        assert!(output.contains(
            "# HELP latency_metrics_request_duration_milliseconds_count Request duration\n"
        ));
        assert!(
            output.contains("# TYPE latency_metrics_request_duration_milliseconds_count counter\n")
        );
        assert!(output.contains(
            "latency_metrics_request_duration_milliseconds_count{otel_scope_name=\"test_entity\"} 10 1000\n"
        ));

        // Should NOT contain the base metric name without suffix
        assert!(!output.contains("# TYPE latency_metrics_request_duration gauge"));
        assert!(!output.contains("# TYPE latency_metrics_request_duration counter"));
        assert!(!output.contains("# TYPE latency_metrics_request_duration summary"));
        assert!(!output.contains("# TYPE latency_metrics_request_duration histogram"));
    }

    /// Ensures line-protocol rendering outputs all MMSC sub-fields for a metric.
    #[test]
    fn test_agg_line_protocol_mmsc_metrics() {
        let groups = vec![AggregateGroup {
            name: "latency_metrics".to_string(),
            entity_type: "test_entity",
            fields: MMSC_METRICS_DESCRIPTOR.metrics.to_vec(),
            attributes: HashMap::new(),
            metrics: {
                let mut m = HashMap::new();
                let _ = m.insert(
                    "request_duration".to_string(),
                    MetricValue::from(Mmsc {
                        min: 1.5,
                        max: 100.0,
                        sum: 250.5,
                        count: 10,
                    }),
                );
                m
            },
        }];

        let output = agg_line_protocol_text(&groups, Some(1000));

        // All four sub-fields should appear in a single line
        assert!(output.contains("request_duration_min=1.5"));
        assert!(output.contains("request_duration_max=100"));
        assert!(output.contains("request_duration_sum=250.5"));
        assert!(output.contains("request_duration_count=10i"));
    }

    #[attribute_set(scope, name = "test.shared.channel")]
    #[derive(Debug, Clone)]
    struct SharedChannelScopeAttributes {
        /// Channel identifier
        #[attribute_key = "channel.id"]
        channel_id: String,
    }

    #[metric_set(name = "channel.sender")]
    #[derive(Debug, Default, Clone)]
    struct SharedScopeSenderMessagesMetrics {
        /// Messages sent
        #[metric(unit = "{msg}")]
        messages: Counter<u64>,
    }

    #[metric_set(name = "channel.sender")]
    #[derive(Debug, Default, Clone)]
    struct SharedScopeSenderFailuresMetrics {
        /// Send failures
        #[metric(unit = "{err}")]
        failures: Counter<u64>,
    }

    #[metric_set(name = "channel.sender")]
    #[derive(Debug, Default, Clone)]
    struct SharedScopeSenderQueueMetrics {
        /// Bytes queued for send
        #[metric(unit = "By")]
        queue_size: Gauge<u64>,
    }

    /// Scenario: Multiple descriptors share the `channel.sender` scope with both
    /// overlapping (`messages`) and disjoint (`failures`, `queue.size`) fields across
    /// counter and gauge instruments, registered in forward and reverse orders.
    /// Guarantees: Aggregate telemetry deduplicates overlapping fields, sums values, and
    /// produces identical deterministic JSON, compact JSON, line-protocol, and Prometheus
    /// outputs regardless of registration order.
    #[test]
    fn shared_scope_descriptors_retain_all_instruments_in_aggregate_outputs() {
        let run = |reverse_order: bool| {
            let registry = TelemetryRegistryHandle::new();
            let attrs = || SharedChannelScopeAttributes {
                channel_id: "ch-1".to_string(),
            };
            if reverse_order {
                let q = registry.register_metric_set::<SharedScopeSenderQueueMetrics>(attrs());
                let f = registry.register_metric_set::<SharedScopeSenderFailuresMetrics>(attrs());
                let c = registry.register_metric_set::<SharedScopeControlMessagesMetrics>(attrs());
                let m = registry.register_metric_set::<SharedScopeSenderMessagesMetrics>(attrs());
                registry.accumulate_metric_set_snapshot(
                    q.metric_set_key(),
                    0,
                    &[MetricValue::from(512u64)],
                );
                registry.accumulate_metric_set_snapshot(
                    f.metric_set_key(),
                    0,
                    &[MetricValue::from(3u64)],
                );
                registry.accumulate_metric_set_snapshot(
                    c.metric_set_key(),
                    0,
                    &[MetricValue::from(10u64)],
                );
                registry.accumulate_metric_set_snapshot(
                    m.metric_set_key(),
                    0,
                    &[MetricValue::from(42u64)],
                );
            } else {
                let m = registry.register_metric_set::<SharedScopeSenderMessagesMetrics>(attrs());
                let c = registry.register_metric_set::<SharedScopeControlMessagesMetrics>(attrs());
                let f = registry.register_metric_set::<SharedScopeSenderFailuresMetrics>(attrs());
                let q = registry.register_metric_set::<SharedScopeSenderQueueMetrics>(attrs());
                registry.accumulate_metric_set_snapshot(
                    m.metric_set_key(),
                    0,
                    &[MetricValue::from(42u64)],
                );
                registry.accumulate_metric_set_snapshot(
                    c.metric_set_key(),
                    0,
                    &[MetricValue::from(10u64)],
                );
                registry.accumulate_metric_set_snapshot(
                    f.metric_set_key(),
                    0,
                    &[MetricValue::from(3u64)],
                );
                registry.accumulate_metric_set_snapshot(
                    q.metric_set_key(),
                    0,
                    &[MetricValue::from(512u64)],
                );
            }

            let groups = aggregate_metric_groups(&registry, false, &["channel.id"])
                .expect("aggregate groups should succeed");
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].name, "channel.sender");
            assert_eq!(groups[0].fields.len(), 3);

            // JSON with metadata retains all instruments with full metadata and summed values.
            let with_meta = groups_with_metadata(&groups);
            assert_eq!(with_meta.len(), 1);
            let meta_summary: Vec<(&str, &str, Instrument, MetricValueType, &str, MetricValue)> =
                with_meta[0]
                    .metrics
                    .iter()
                    .map(|dp| {
                        (
                            dp.metadata.name,
                            dp.metadata.unit,
                            dp.metadata.instrument,
                            dp.metadata.value_type,
                            dp.metadata.brief,
                            dp.value.clone(),
                        )
                    })
                    .collect();
            assert_eq!(
                meta_summary,
                vec![
                    (
                        "failures",
                        "{err}",
                        Instrument::Counter,
                        MetricValueType::U64,
                        "Send failures",
                        MetricValue::from(3u64),
                    ),
                    (
                        "messages",
                        "{msg}",
                        Instrument::Counter,
                        MetricValueType::U64,
                        "Control messages sent through the channel",
                        MetricValue::from(52u64),
                    ),
                    (
                        "queue.size",
                        "By",
                        Instrument::Gauge,
                        MetricValueType::U64,
                        "Bytes queued for send",
                        MetricValue::from(512u64),
                    ),
                ]
            );

            // Compact JSON retains summed values for every instrument.
            let compact = groups_without_metadata(&groups);
            assert_eq!(compact.len(), 1);
            assert_eq!(
                compact[0].metrics.get("failures"),
                Some(&MetricValue::from(3u64))
            );
            assert_eq!(
                compact[0].metrics.get("messages"),
                Some(&MetricValue::from(52u64))
            );
            assert_eq!(
                compact[0].metrics.get("queue.size"),
                Some(&MetricValue::from(512u64))
            );

            // Prometheus renders each instrument once with HELP, UNIT, TYPE, and summed value.
            let prom = agg_prometheus_text(&groups, Some(1000), "")
                .expect("shared-scope aggregate prometheus output should succeed");
            assert!(
                prom.contains(
                    "# HELP channel_sender_failures_total Send failures\n# TYPE channel_sender_failures_total counter\n"
                ),
                "missing channel_sender_failures_total metadata in:\n{prom}"
            );
            assert!(
                prom.contains(
                    "# HELP channel_sender_messages_total Control messages sent through the channel\n# TYPE channel_sender_messages_total counter\n"
                ),
                "missing channel_sender_messages_total metadata in:\n{prom}"
            );
            assert!(
                prom.contains(
                    "# HELP channel_sender_queue_size_bytes Bytes queued for send\n# UNIT channel_sender_queue_size_bytes bytes\n# TYPE channel_sender_queue_size_bytes gauge\n"
                ),
                "missing channel_sender_queue_size_bytes metadata in:\n{prom}"
            );
            assert_eq!(
                prom.matches("channel_sender_messages_total{").count(),
                1,
                "overlapping messages field must not emit duplicate samples:\n{prom}"
            );
            assert!(
                line_has_labels(
                    &prom,
                    "channel_sender_messages_total{",
                    "} 52 1000",
                    &[
                        r#"otel_scope_name="test.shared.channel""#,
                        r#"otel_scope_channel_id="ch-1""#,
                    ],
                ),
                "missing channel_sender_messages_total sample in:\n{prom}"
            );
            assert!(
                line_has_labels(
                    &prom,
                    "channel_sender_failures_total{",
                    "} 3 1000",
                    &[
                        r#"otel_scope_name="test.shared.channel""#,
                        r#"otel_scope_channel_id="ch-1""#,
                    ],
                ),
                "missing channel_sender_failures_total sample in:\n{prom}"
            );
            assert!(
                line_has_labels(
                    &prom,
                    "channel_sender_queue_size_bytes{",
                    "} 512 1000",
                    &[
                        r#"otel_scope_name="test.shared.channel""#,
                        r#"otel_scope_channel_id="ch-1""#,
                    ],
                ),
                "missing channel_sender_queue_size_bytes sample in:\n{prom}"
            );

            // Line protocol renders all fields in deterministic sorted order.
            let lp = agg_line_protocol_text(&groups, Some(1000));
            assert_eq!(
                lp,
                "channel.sender,channel.id=ch-1 failures=3i,messages=52i,queue.size=512i 1000\n"
            );

            (prom, lp)
        };

        let (prom_fwd, lp_fwd) = run(false);
        let (prom_rev, lp_rev) = run(true);
        assert_eq!(prom_fwd, prom_rev);
        assert_eq!(lp_fwd, lp_rev);
    }

    /// Scenario: `get_metrics_aggregate` serves shared-scope metrics across `json`,
    /// `json_compact`, `line_protocol`, and `prometheus` formats (with empty `attrs` and
    /// multi-group `attrs`), and clears metrics when `reset=true`.
    /// Guarantees: All four HTTP response formats preserve merged instruments with expected
    /// headers/payloads, and `reset=true` returns merged values once then drains them.
    #[tokio::test]
    async fn get_metrics_aggregate_handler_covers_all_formats_and_reset() {
        let state = test_app_state();
        let registry = state.metrics_registry.clone();
        let m1 = registry.register_metric_set::<SharedScopeSenderMessagesMetrics>(
            SharedChannelScopeAttributes {
                channel_id: "ch-1".to_string(),
            },
        );
        let f1 = registry.register_metric_set::<SharedScopeSenderFailuresMetrics>(
            SharedChannelScopeAttributes {
                channel_id: "ch-1".to_string(),
            },
        );
        let q2 = registry.register_metric_set::<SharedScopeSenderQueueMetrics>(
            SharedChannelScopeAttributes {
                channel_id: "ch-2".to_string(),
            },
        );
        registry.accumulate_metric_set_snapshot(m1.metric_set_key(), 0, &[MetricValue::from(7u64)]);
        registry.accumulate_metric_set_snapshot(f1.metric_set_key(), 0, &[MetricValue::from(2u64)]);
        registry.accumulate_metric_set_snapshot(
            q2.metric_set_key(),
            0,
            &[MetricValue::from(256u64)],
        );

        // Default empty `attrs` merges all three descriptors into a single group.
        let json_resp = get_metrics_aggregate(
            State(state.clone()),
            Query(AggregateQuery {
                reset: false,
                attrs: None,
                format: Some(OutputFormat::Json),
            }),
        )
        .await
        .expect("aggregate json should succeed");
        assert_eq!(json_resp.status(), StatusCode::OK);
        let json_body = to_bytes(json_resp.into_body(), usize::MAX)
            .await
            .expect("json body should collect");
        let parsed: api::MetricsResponse =
            serde_json::from_slice(&json_body).expect("json response should deserialize");
        assert_eq!(parsed.metric_sets.len(), 1);
        assert_eq!(parsed.metric_sets[0].name, "channel.sender");
        let json_names: Vec<&str> = parsed.metric_sets[0]
            .metrics
            .iter()
            .map(|m| m.metadata.name.as_str())
            .collect();
        assert_eq!(json_names, vec!["failures", "messages", "queue.size"]);

        // `json_compact` with `attrs=channel.id` separates `ch-1` and `ch-2`.
        let compact_resp = get_metrics_aggregate(
            State(state.clone()),
            Query(AggregateQuery {
                reset: false,
                attrs: Some(" channel.id , ".to_string()),
                format: Some(OutputFormat::JsonCompact),
            }),
        )
        .await
        .expect("aggregate json_compact should succeed");
        let compact_body = to_bytes(compact_resp.into_body(), usize::MAX)
            .await
            .expect("compact body should collect");
        let compact: api::CompactMetricsResponse =
            serde_json::from_slice(&compact_body).expect("compact response should deserialize");
        assert_eq!(compact.metric_sets.len(), 2);
        let ch1 = compact
            .metric_sets
            .iter()
            .find(|ms| {
                ms.attributes.get("channel.id")
                    == Some(&api::AttributeValue::String("ch-1".to_string()))
            })
            .expect("ch-1 group should exist");
        assert_eq!(
            ch1.metrics,
            BTreeMap::from([
                ("failures".to_string(), api::MetricValue::U64(2)),
                ("messages".to_string(), api::MetricValue::U64(7)),
            ])
        );
        let ch2 = compact
            .metric_sets
            .iter()
            .find(|ms| {
                ms.attributes.get("channel.id")
                    == Some(&api::AttributeValue::String("ch-2".to_string()))
            })
            .expect("ch-2 group should exist");
        assert_eq!(
            ch2.metrics,
            BTreeMap::from([("queue.size".to_string(), api::MetricValue::U64(256))])
        );

        // `line_protocol` returns text/plain with all merged fields.
        let lp_resp = get_metrics_aggregate(
            State(state.clone()),
            Query(AggregateQuery {
                reset: false,
                attrs: None,
                format: Some(OutputFormat::LineProtocol),
            }),
        )
        .await
        .expect("aggregate line_protocol should succeed");
        assert_eq!(
            lp_resp.headers().get(header::CONTENT_TYPE),
            Some(&header::HeaderValue::from_static(
                "text/plain; charset=utf-8"
            ))
        );
        let lp_body = to_bytes(lp_resp.into_body(), usize::MAX)
            .await
            .expect("line protocol body should collect");
        let lp_text = std::str::from_utf8(&lp_body).expect("line protocol should be utf-8");
        assert!(
            lp_text.contains("channel.sender failures=2i,messages=7i,queue.size=256i "),
            "unexpected line protocol output:\n{lp_text}"
        );

        // Default format (`prometheus`) with `reset=true` emits merged metrics once and resets.
        let prom_resp = get_metrics_aggregate(
            State(state.clone()),
            Query(AggregateQuery {
                reset: true,
                attrs: None,
                format: None,
            }),
        )
        .await
        .expect("aggregate prometheus with reset should succeed");
        assert_eq!(
            prom_resp.headers().get(header::CONTENT_TYPE),
            Some(&header::HeaderValue::from_static(
                "text/plain; version=0.0.4; charset=utf-8"
            ))
        );
        let prom_body = to_bytes(prom_resp.into_body(), usize::MAX)
            .await
            .expect("prometheus body should collect");
        let prom_text = std::str::from_utf8(&prom_body).expect("prometheus should be utf-8");
        assert!(
            prom_text.contains(
                "channel_sender_failures_total{otel_scope_name=\"test.shared.channel\"} 2 "
            )
        );
        assert!(
            prom_text.contains(
                "channel_sender_messages_total{otel_scope_name=\"test.shared.channel\"} 7 "
            )
        );
        assert!(prom_text.contains(
            "channel_sender_queue_size_bytes{otel_scope_name=\"test.shared.channel\"} 256 "
        ));

        // Second scrape after reset returns empty output.
        let after_reset = get_metrics_aggregate(
            State(state),
            Query(AggregateQuery {
                reset: false,
                attrs: None,
                format: Some(OutputFormat::Prometheus),
            }),
        )
        .await
        .expect("post-reset aggregate prometheus should succeed");
        let after_body = to_bytes(after_reset.into_body(), usize::MAX)
            .await
            .expect("post-reset body should collect");
        assert!(
            std::str::from_utf8(&after_body)
                .expect("post-reset body should be utf-8")
                .is_empty(),
            "metrics should be empty after reset=true"
        );
    }

    #[metric_set(name = "exporter.attempted")]
    #[derive(Debug, Default, Clone)]
    struct SharedScopeDurationBasicMetrics {
        /// Attempt duration
        #[metric(unit = "s")]
        duration: Mmsc,
    }

    #[metric_set(name = "exporter.attempted")]
    #[derive(Debug, Default, Clone)]
    struct SharedScopeDurationNormalMetrics {
        /// Attempt duration
        #[metric(unit = "s")]
        duration: HistogramNormal,
    }

    #[metric_set(name = "exporter.attempted")]
    #[derive(Debug, Default, Clone)]
    struct SharedScopeDurationDetailedMetrics {
        /// Attempt duration
        #[metric(unit = "s")]
        duration: HistogramDetailed,
    }

    /// Scenario: Entities sharing a scope record the same distribution field across
    /// mixed resolution tiers (`Basic` + `Normal` and `Normal` + `Detailed`), as well as
    /// matching tiers (`Normal` + `Normal`).
    /// Guarantees: Mixed-tier merges downgrade to `Basic` (`Mmsc`) preserving exact
    /// min/max/sum/count across renderers without panicking, while same-tier merges retain
    /// histogram buckets and `ExponentialHistogram` metadata.
    #[test]
    fn shared_scope_mixed_distribution_tiers_merge_to_basic_summary() {
        let make_basic = |vals: &[f64]| {
            let mut m = Mmsc::default();
            for &v in vals {
                m.record(v);
            }
            MetricValue::from(m)
        };
        let make_normal = |vals: &[f64]| {
            let mut h = HistogramNormal::default();
            for &v in vals {
                h.record(v);
            }
            MetricValue::from(h.get())
        };
        let make_detailed = |vals: &[f64]| {
            let mut h = HistogramDetailed::default();
            for &v in vals {
                h.record(v);
            }
            MetricValue::from(h.get())
        };

        // Case 1: Basic + Normal downgrades to Basic summary.
        let registry = TelemetryRegistryHandle::new();
        let basic = registry.register_metric_set::<SharedScopeDurationBasicMetrics>(
            SharedChannelScopeAttributes {
                channel_id: "exp-1".to_string(),
            },
        );
        let normal = registry.register_metric_set::<SharedScopeDurationNormalMetrics>(
            SharedChannelScopeAttributes {
                channel_id: "exp-1".to_string(),
            },
        );
        registry.accumulate_metric_set_snapshot(
            basic.metric_set_key(),
            0,
            &[make_basic(&[1.0, 5.0])],
        );
        registry.accumulate_metric_set_snapshot(
            normal.metric_set_key(),
            0,
            &[make_normal(&[0.5, 10.0])],
        );

        let groups = aggregate_metric_groups(&registry, false, &["channel.id"])
            .expect("aggregate groups should succeed");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].fields.len(), 1);
        assert_eq!(groups[0].fields[0].instrument, Instrument::Mmsc);
        match groups[0].metrics.get("duration") {
            Some(MetricValue::Distribution(dist)) => {
                assert_eq!(dist.tier_name(), "basic");
                assert_eq!(dist.summary(), (4, 16.5, 0.5, 10.0));
            }
            other => panic!("expected Basic distribution, got {other:?}"),
        }
        let prom = agg_prometheus_text(&groups, Some(1000), "")
            .expect("mixed-tier distribution prometheus output should succeed");
        assert!(prom.contains("duration_seconds_min{"));
        assert!(prom.contains("} 0.5 1000\n"));
        assert!(prom.contains("duration_seconds_max{"));
        assert!(prom.contains("} 10 1000\n"));
        assert!(prom.contains("duration_seconds_sum{"));
        assert!(prom.contains("} 16.5 1000\n"));
        assert!(prom.contains("duration_seconds_count{"));
        assert!(prom.contains("} 4 1000\n"));

        // Case 2: Normal + Detailed (both ExponentialHistogram metadata) also downgrades cleanly.
        let registry = TelemetryRegistryHandle::new();
        let normal = registry.register_metric_set::<SharedScopeDurationNormalMetrics>(
            SharedChannelScopeAttributes {
                channel_id: "exp-2".to_string(),
            },
        );
        let detailed = registry.register_metric_set::<SharedScopeDurationDetailedMetrics>(
            SharedChannelScopeAttributes {
                channel_id: "exp-2".to_string(),
            },
        );
        registry.accumulate_metric_set_snapshot(
            normal.metric_set_key(),
            0,
            &[make_normal(&[2.0, 4.0])],
        );
        registry.accumulate_metric_set_snapshot(
            detailed.metric_set_key(),
            0,
            &[make_detailed(&[1.0, 8.0])],
        );

        let groups = aggregate_metric_groups(&registry, false, &["channel.id"])
            .expect("aggregate groups should succeed");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].fields[0].instrument, Instrument::Mmsc);
        match groups[0].metrics.get("duration") {
            Some(MetricValue::Distribution(dist)) => {
                assert_eq!(dist.tier_name(), "basic");
                assert_eq!(dist.summary(), (4, 15.0, 1.0, 8.0));
            }
            other => panic!("expected Basic distribution, got {other:?}"),
        }

        // Case 3: Matching tiers (Normal + Normal) retain ExponentialHistogram buckets.
        let registry = TelemetryRegistryHandle::new();
        let n1 = registry.register_metric_set::<SharedScopeDurationNormalMetrics>(
            SharedChannelScopeAttributes {
                channel_id: "exp-3".to_string(),
            },
        );
        let n2 = registry.register_metric_set::<SharedScopeDurationNormalMetrics>(
            SharedChannelScopeAttributes {
                channel_id: "exp-3".to_string(),
            },
        );
        registry.accumulate_metric_set_snapshot(n1.metric_set_key(), 0, &[make_normal(&[2.0])]);
        registry.accumulate_metric_set_snapshot(n2.metric_set_key(), 0, &[make_normal(&[6.0])]);

        let groups = aggregate_metric_groups(&registry, false, &["channel.id"])
            .expect("aggregate groups should succeed");
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0].fields[0].instrument,
            Instrument::ExponentialHistogram
        );
        match groups[0].metrics.get("duration") {
            Some(MetricValue::Distribution(dist)) => {
                assert_eq!(dist.tier_name(), "normal");
                assert_eq!(dist.summary(), (2, 8.0, 2.0, 6.0));
                assert!(distribution_details(dist).is_some());
            }
            other => panic!("expected Normal distribution, got {other:?}"),
        }
    }

    #[metric_set(name = "channel.sender")]
    #[derive(Debug, Default, Clone)]
    struct SharedScopeControlMessagesMetrics {
        /// Control messages sent through the channel
        #[metric(unit = "{msg}")]
        messages: Counter<u64>,
    }

    #[metric_set(name = "conflict.scope")]
    #[derive(Debug, Default, Clone)]
    struct ConflictBaseCounterMetrics {
        /// Request latency or count
        #[metric(unit = "s")]
        metric: Counter<u64>,
    }

    #[metric_set(name = "conflict.scope")]
    #[derive(Debug, Default, Clone)]
    struct ConflictUnitMetrics {
        /// Request latency in milliseconds
        #[metric(unit = "ms")]
        metric: Counter<u64>,
    }

    #[metric_set(name = "conflict.scope")]
    #[derive(Debug, Default, Clone)]
    struct ConflictInstrumentMetrics {
        /// Gauge with the same name and unit
        #[metric(unit = "s")]
        metric: Gauge<u64>,
    }

    #[metric_set(name = "conflict.scope")]
    #[derive(Debug, Default, Clone)]
    struct ConflictValueTypeMetrics {
        /// Float counter with the same name and unit
        #[metric(unit = "s")]
        metric: Counter<f64>,
    }

    #[metric_set(name = "conflict.scope")]
    #[derive(Debug, Default, Clone)]
    struct ConflictDistributionMetrics {
        /// Distribution with the same name and unit
        #[metric(unit = "s")]
        metric: Mmsc,
    }

    /// Scenario: Two descriptors share a scope and field name with identical semantic
    /// metadata (`instrument`, `unit`, `temporality`, `value_type`) and different `brief`
    /// strings, registered in both orders.
    /// Guarantees: Aggregate metrics sum their values into one field and choose the same
    /// deterministic `brief` regardless of registration order.
    #[test]
    fn shared_scope_compatible_fields_with_different_briefs_merge_deterministically() {
        let run = |pdata_first: bool| {
            let registry = TelemetryRegistryHandle::new();
            if pdata_first {
                let pdata = registry.register_metric_set::<SharedScopeSenderMessagesMetrics>(
                    SharedChannelScopeAttributes {
                        channel_id: "ch-1".to_string(),
                    },
                );
                let ctrl = registry.register_metric_set::<SharedScopeControlMessagesMetrics>(
                    SharedChannelScopeAttributes {
                        channel_id: "ch-1".to_string(),
                    },
                );
                registry.accumulate_metric_set_snapshot(
                    pdata.metric_set_key(),
                    0,
                    &[MetricValue::from(40u64)],
                );
                registry.accumulate_metric_set_snapshot(
                    ctrl.metric_set_key(),
                    0,
                    &[MetricValue::from(2u64)],
                );
            } else {
                let ctrl = registry.register_metric_set::<SharedScopeControlMessagesMetrics>(
                    SharedChannelScopeAttributes {
                        channel_id: "ch-1".to_string(),
                    },
                );
                let pdata = registry.register_metric_set::<SharedScopeSenderMessagesMetrics>(
                    SharedChannelScopeAttributes {
                        channel_id: "ch-1".to_string(),
                    },
                );
                registry.accumulate_metric_set_snapshot(
                    ctrl.metric_set_key(),
                    0,
                    &[MetricValue::from(2u64)],
                );
                registry.accumulate_metric_set_snapshot(
                    pdata.metric_set_key(),
                    0,
                    &[MetricValue::from(40u64)],
                );
            }

            let groups = aggregate_metric_groups(&registry, false, &["channel.id"])
                .expect("compatible shared-scope fields should merge");
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].fields.len(), 1);
            assert_eq!(
                groups[0].fields[0].brief,
                "Control messages sent through the channel"
            );
            assert_eq!(
                groups[0].metrics.get("messages"),
                Some(&MetricValue::from(42u64))
            );
            agg_prometheus_text(&groups, Some(1000), "")
                .expect("compatible shared-scope prometheus output should succeed")
        };

        let prom_a = run(true);
        let prom_b = run(false);
        assert_eq!(prom_a, prom_b);
        assert_eq!(prom_a.matches("channel_sender_messages_total{").count(), 1);
        assert!(prom_a.contains(
            "# HELP channel_sender_messages_total Control messages sent through the channel\n"
        ));
    }

    #[metric_set(name = "test.parity")]
    #[derive(Debug, Default, Clone)]
    struct ParityMetrics {
        /// Counter without a unit suffix.
        #[metric(unit = "{item}")]
        items: Counter<u64>,
        /// Gauge with a unit suffix.
        #[metric(unit = "By")]
        queue_size: Gauge<u64>,
    }

    #[metric_set(name = "test.parity.phase")]
    #[derive(Debug, Default, Clone)]
    struct ParityPhaseMetrics {
        /// Distribution with a unit suffix.
        #[metric(unit = "s")]
        duration: Mmsc,
    }

    /// Scenario: one entity has two metric sets with a counter, a gauge and a distribution.
    /// Guarantees: both Prometheus endpoints use the scope name of the OTLP export, and build
    /// every metric name from the OTLP metric name.
    #[test]
    fn prometheus_names_match_otlp_names() {
        let registry = TelemetryRegistryHandle::new();
        let controller = otel_arrow_dfe_engine::context::ControllerContext::new(registry.clone());
        let entity = controller.engine_entity();
        let first = registry.register_metric_set_for_entity::<ParityMetrics>(entity);
        let second = registry.register_metric_set_for_entity::<ParityPhaseMetrics>(entity);
        registry.accumulate_metric_set_snapshot(
            first.metric_set_key(),
            0,
            &[MetricValue::from(3u64), MetricValue::from(4u64)],
        );
        let mut phase = ParityPhaseMetrics::default();
        phase.duration.record(1.5);
        registry.accumulate_metric_set_snapshot(
            second.metric_set_key(),
            0,
            &phase.snapshot_values(),
        );

        let instance = format_prometheus_text(&registry, false, None, "");
        let groups = aggregate_metric_groups(&registry, false, &[]).expect("no conflicts");
        let aggregate = agg_prometheus_text(&groups, None, "").expect("no collisions");
        let otlp = MetricsOtlpEncoder::new(&[])
            .encode(&registry.drain_metric_export_batch())
            .expect("batch should encode")
            .expect("batch should not be empty");
        let request =
            ExportMetricsServiceRequest::decode(otlp.as_bytes()).expect("valid OTLP request");
        let [scope_metrics] = request.resource_metrics[0].scope_metrics.as_slice() else {
            panic!("one entity should give one scope")
        };
        let scope = &scope_metrics.scope.as_ref().expect("scope").name;
        assert_eq!(scope, "engine");

        for (otlp_name, suffix) in [
            ("test.parity.items", "_total"),
            ("test.parity.queue.size", "_bytes"),
            ("test.parity.phase.duration", "_seconds_count"),
        ] {
            assert!(
                scope_metrics.metrics.iter().any(|m| m.name == otlp_name),
                "missing {otlp_name}"
            );
            let sample = format!(
                "{}{suffix}{{otel_scope_name=\"{scope}\"",
                otlp_name.replace('.', "_")
            );
            for text in [&instance, &aggregate] {
                assert!(text.contains(&sample), "missing {sample} in:\n{text}");
            }
        }
        assert_eq!(scope_metrics.metrics.len(), 3);
    }

    /// Scenario: Two descriptors sharing a scope declare the same field name with
    /// conflicting `unit`, `instrument`, `value_type`, or scalar-vs-distribution kinds,
    /// including requests with `reset=true`.
    /// Guarantees: Aggregation rejects each conflict with HTTP 409 and a descriptive error
    /// naming the scope and field without resetting the admin accumulator.
    #[tokio::test]
    async fn shared_scope_conflicting_definitions_return_conflict_and_preserve_reset_state() {
        enum ConflictKind {
            Unit,
            Instrument,
            ValueType,
            ScalarVsDistribution,
        }

        for kind in [
            ConflictKind::Unit,
            ConflictKind::Instrument,
            ConflictKind::ValueType,
            ConflictKind::ScalarVsDistribution,
        ] {
            let state = test_app_state();
            let registry = state.metrics_registry.clone();
            let base = registry.register_metric_set::<ConflictBaseCounterMetrics>(
                SharedChannelScopeAttributes {
                    channel_id: "c-1".to_string(),
                },
            );
            registry.accumulate_metric_set_snapshot(
                base.metric_set_key(),
                0,
                &[MetricValue::from(10u64)],
            );

            match kind {
                ConflictKind::Unit => {
                    let other = registry.register_metric_set::<ConflictUnitMetrics>(
                        SharedChannelScopeAttributes {
                            channel_id: "c-1".to_string(),
                        },
                    );
                    registry.accumulate_metric_set_snapshot(
                        other.metric_set_key(),
                        0,
                        &[MetricValue::from(5u64)],
                    );
                }
                ConflictKind::Instrument => {
                    let other = registry.register_metric_set::<ConflictInstrumentMetrics>(
                        SharedChannelScopeAttributes {
                            channel_id: "c-1".to_string(),
                        },
                    );
                    registry.accumulate_metric_set_snapshot(
                        other.metric_set_key(),
                        0,
                        &[MetricValue::from(5u64)],
                    );
                }
                ConflictKind::ValueType => {
                    let other = registry.register_metric_set::<ConflictValueTypeMetrics>(
                        SharedChannelScopeAttributes {
                            channel_id: "c-1".to_string(),
                        },
                    );
                    registry.accumulate_metric_set_snapshot(
                        other.metric_set_key(),
                        0,
                        &[MetricValue::from(2.5f64)],
                    );
                }
                ConflictKind::ScalarVsDistribution => {
                    let other = registry.register_metric_set::<ConflictDistributionMetrics>(
                        SharedChannelScopeAttributes {
                            channel_id: "c-1".to_string(),
                        },
                    );
                    let mut dist = Mmsc::default();
                    dist.record(1.25);
                    registry.accumulate_metric_set_snapshot(
                        other.metric_set_key(),
                        0,
                        &[MetricValue::from(dist)],
                    );
                }
            }

            let err = get_metrics_aggregate(
                State(state),
                Query(AggregateQuery {
                    reset: true,
                    attrs: Some("channel.id".to_string()),
                    format: Some(OutputFormat::Prometheus),
                }),
            )
            .await
            .expect_err("conflicting shared-scope descriptors should fail");
            assert_eq!(err.0, StatusCode::CONFLICT);
            assert!(
                err.1.contains("conflict.scope.metric"),
                "conflict error should name scope and field, got: {}",
                err.1
            );

            // Reset must not have wiped the admin accumulator on conflict.
            let snapshot = collect_metrics_snapshot(&registry, false);
            assert_eq!(
                snapshot.len(),
                2,
                "failed reset=true aggregate request must leave metrics intact"
            );
        }
    }

    /// Scenario: An idle conflicting shared-scope descriptor activates at the boundary
    /// of `aggregate_metric_groups(..., reset = true)` alongside an unrelated healthy scope.
    /// Guarantees: Validation and reset execute atomically under one registry lock, so
    /// every execution either succeeds with the pre-activation snapshot (preserving the
    /// newly activated conflicting snapshot) or returns a conflict error without resetting
    /// the healthy, base, or conflicting metric sets.
    #[test]
    fn shared_scope_idle_conflicting_descriptor_activation_preserves_atomic_reset() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        // Sequential boundary: an idle conflicting descriptor does not poison
        // `reset=true`, and once activated it rejects `reset=true` while leaving
        // both the unrelated healthy scope and the conflicting scope intact.
        {
            let registry = TelemetryRegistryHandle::new();
            let healthy = registry.register_metric_set::<SharedScopeSenderMessagesMetrics>(
                SharedChannelScopeAttributes {
                    channel_id: "ch-1".to_string(),
                },
            );
            let base = registry.register_metric_set::<ConflictBaseCounterMetrics>(
                SharedChannelScopeAttributes {
                    channel_id: "c-1".to_string(),
                },
            );
            let idle_conflict =
                registry.register_metric_set::<ConflictUnitMetrics>(SharedChannelScopeAttributes {
                    channel_id: "c-1".to_string(),
                });
            registry.accumulate_metric_set_snapshot(
                healthy.metric_set_key(),
                0,
                &[MetricValue::from(7u64)],
            );
            registry.accumulate_metric_set_snapshot(
                base.metric_set_key(),
                0,
                &[MetricValue::from(10u64)],
            );

            let groups = aggregate_metric_groups(&registry, true, &["channel.id"])
                .expect("idle conflicting descriptor must not fail aggregation");
            assert_eq!(groups.len(), 2);
            assert!(
                collect_metrics_snapshot(&registry, false).is_empty(),
                "successful reset=true should drain active metrics"
            );

            registry.accumulate_metric_set_snapshot(
                healthy.metric_set_key(),
                0,
                &[MetricValue::from(11u64)],
            );
            registry.accumulate_metric_set_snapshot(
                base.metric_set_key(),
                0,
                &[MetricValue::from(13u64)],
            );
            registry.accumulate_metric_set_snapshot(
                idle_conflict.metric_set_key(),
                0,
                &[MetricValue::from(5u64)],
            );

            let Err(err) = aggregate_metric_groups(&registry, true, &["channel.id"]) else {
                panic!("activated conflicting descriptor must reject reset=true");
            };
            assert!(
                err.contains("conflict.scope.metric"),
                "unexpected conflict error: {err}"
            );
            let remaining = collect_metrics_snapshot(&registry, false);
            assert_eq!(
                remaining.len(),
                3,
                "conflict during reset=true must preserve healthy and conflicting scopes"
            );
        }

        // Concurrent boundary: race `reset=true` aggregation against activating an
        // idle conflicting descriptor and verify strict linearizability each run.
        for _ in 0..64 {
            let registry = TelemetryRegistryHandle::new();
            let healthy = registry.register_metric_set::<SharedScopeSenderMessagesMetrics>(
                SharedChannelScopeAttributes {
                    channel_id: "ch-1".to_string(),
                },
            );
            let base = registry.register_metric_set::<ConflictBaseCounterMetrics>(
                SharedChannelScopeAttributes {
                    channel_id: "c-1".to_string(),
                },
            );
            let idle_conflict =
                registry.register_metric_set::<ConflictUnitMetrics>(SharedChannelScopeAttributes {
                    channel_id: "c-1".to_string(),
                });
            registry.accumulate_metric_set_snapshot(
                healthy.metric_set_key(),
                0,
                &[MetricValue::from(7u64)],
            );
            registry.accumulate_metric_set_snapshot(
                base.metric_set_key(),
                0,
                &[MetricValue::from(10u64)],
            );

            let barrier = Arc::new(Barrier::new(2));
            let bg_barrier = Arc::clone(&barrier);
            let bg_registry = registry.clone();
            let conflict_key = idle_conflict.metric_set_key();
            let activator = thread::spawn(move || {
                let _ = bg_barrier.wait();
                bg_registry.accumulate_metric_set_snapshot(
                    conflict_key,
                    0,
                    &[MetricValue::from(5u64)],
                );
            });

            let _ = barrier.wait();
            let agg_result = aggregate_metric_groups(&registry, true, &["channel.id"]);
            activator
                .join()
                .expect("conflicting descriptor activator should complete");

            let remaining = collect_metrics_snapshot(&registry, false);
            match agg_result {
                Ok(groups) => {
                    // Linearized before activation: returned both active scopes and
                    // reset them, leaving only the newly activated conflicting set.
                    assert_eq!(groups.len(), 2);
                    assert_eq!(
                        remaining.len(),
                        1,
                        "only the post-reset conflicting snapshot should remain"
                    );
                    assert_eq!(remaining[0].name, "conflict.scope");
                    assert_eq!(remaining[0].metrics[0].metadata.unit, "ms");
                    assert_eq!(remaining[0].metrics[0].value, MetricValue::from(5u64));
                }
                Err(err) => {
                    // Linearized after activation: returned conflict and preserved all
                    // three active metric sets without discarding any values.
                    assert!(
                        err.contains("conflict.scope.metric"),
                        "unexpected conflict error: {err}"
                    );
                    assert_eq!(
                        remaining.len(),
                        3,
                        "conflict on reset=true must not discard any metric set"
                    );
                    let mut by_scope_unit: BTreeMap<(&str, &str), MetricValue> = BTreeMap::new();
                    for set in &remaining {
                        let _ = by_scope_unit.insert(
                            (set.name.as_str(), set.metrics[0].metadata.unit),
                            set.metrics[0].value.clone(),
                        );
                    }
                    assert_eq!(
                        by_scope_unit,
                        BTreeMap::from([
                            (("channel.sender", "{msg}"), MetricValue::from(7u64)),
                            (("conflict.scope", "ms"), MetricValue::from(5u64)),
                            (("conflict.scope", "s"), MetricValue::from(10u64)),
                        ])
                    );
                }
            }
        }
    }

    #[metric_set(name = "collision.scope")]
    #[derive(Debug, Default, Clone)]
    struct CollisionMessagesMetrics {
        /// Messages sent
        #[metric(unit = "{msg}")]
        messages: Counter<u64>,
    }

    #[metric_set(name = "collision.scope")]
    #[derive(Debug, Default, Clone)]
    struct CollisionMessagesTotalMetrics {
        /// Total messages sent
        #[metric(unit = "{msg}")]
        messages_total: Counter<u64>,
    }

    #[attribute_set(scope, name = "test.label.collision")]
    #[derive(Debug, Clone)]
    struct CollidingLabelScopeAttributes {
        /// Reserved scope key dropped during Prometheus sanitization
        #[attribute_key = "name"]
        name: String,
    }

    #[metric_set(name = "dist.collision.scope")]
    #[derive(Debug, Default, Clone)]
    struct CollisionDistributionWithSiblingMetrics {
        /// Sibling counter that keeps the bucket active while duration is empty
        #[metric(unit = "1")]
        events: Counter<u64>,
        /// Request duration distribution
        #[metric(unit = "s")]
        duration: Mmsc,
    }

    #[metric_set(name = "dist.collision.scope")]
    #[derive(Debug, Default, Clone)]
    struct CollisionDurationMinGaugeMetrics {
        /// Scalar gauge whose Prometheus name matches duration's `_min` series
        #[metric(unit = "1")]
        duration_seconds_min: Gauge<u64>,
    }

    /// Scenario: Two counters in the same shared-scope group have distinct original
    /// names (`messages` and `messages.total`) with unit `{msg}` and different values,
    /// so both translate to the same Prometheus series `messages_total`.
    /// Guarantees: JSON endpoints retain both fields, Prometheus with `reset=true`
    /// returns HTTP 409 before committing reset, and a subsequent read still sees both
    /// original counter values alongside unrelated scopes.
    #[tokio::test]
    async fn shared_scope_prometheus_series_collision_returns_conflict_and_preserves_reset_state() {
        let state = test_app_state();
        let registry = state.metrics_registry.clone();
        let attrs = || SharedChannelScopeAttributes {
            channel_id: "ch-1".to_string(),
        };

        let healthy = registry.register_metric_set::<SharedScopeSenderMessagesMetrics>(attrs());
        let plain = registry.register_metric_set::<CollisionMessagesMetrics>(attrs());
        let with_total = registry.register_metric_set::<CollisionMessagesTotalMetrics>(attrs());

        registry.accumulate_metric_set_snapshot(
            healthy.metric_set_key(),
            0,
            &[MetricValue::from(7u64)],
        );
        registry.accumulate_metric_set_snapshot(
            plain.metric_set_key(),
            0,
            &[MetricValue::from(10u64)],
        );
        registry.accumulate_metric_set_snapshot(
            with_total.metric_set_key(),
            0,
            &[MetricValue::from(25u64)],
        );

        // JSON retains both distinct fields with their original values.
        let json_resp = get_metrics_aggregate(
            State(state.clone()),
            Query(AggregateQuery {
                reset: false,
                attrs: Some("channel.id".to_string()),
                format: Some(OutputFormat::Json),
            }),
        )
        .await
        .expect("aggregate JSON should retain distinct original names");
        assert_eq!(json_resp.status(), StatusCode::OK);
        let json_body = to_bytes(json_resp.into_body(), usize::MAX)
            .await
            .expect("json body should collect");
        let parsed: api::MetricsResponse =
            serde_json::from_slice(&json_body).expect("json response should deserialize");
        let collision_set = parsed
            .metric_sets
            .iter()
            .find(|ms| ms.name == "collision.scope")
            .expect("collision.scope group should be present in JSON");
        let json_fields: BTreeMap<&str, &api::MetricValue> = collision_set
            .metrics
            .iter()
            .map(|dp| (dp.metadata.name.as_str(), &dp.value))
            .collect();
        assert_eq!(
            json_fields,
            BTreeMap::from([
                ("messages", &api::MetricValue::U64(10)),
                ("messages.total", &api::MetricValue::U64(25)),
            ])
        );

        // Prometheus with `reset=true` rejects the duplicate exported series with 409.
        let err = get_metrics_aggregate(
            State(state.clone()),
            Query(AggregateQuery {
                reset: true,
                attrs: Some("channel.id".to_string()),
                format: Some(OutputFormat::Prometheus),
            }),
        )
        .await
        .expect_err("Prometheus aggregate must reject duplicate exported series");
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(
            err.1.contains("messages_total")
                && err.1.contains("collision.scope.messages")
                && err.1.contains("collision.scope.messages.total"),
            "conflict error should identify exported series and colliding fields, got: {}",
            err.1
        );

        // Prometheus with `reset=false` also rejects the collision with 409.
        let err_no_reset = get_metrics_aggregate(
            State(state.clone()),
            Query(AggregateQuery {
                reset: false,
                attrs: Some("channel.id".to_string()),
                format: Some(OutputFormat::Prometheus),
            }),
        )
        .await
        .expect_err("Prometheus aggregate without reset must also reject collision");
        assert_eq!(err_no_reset.0, StatusCode::CONFLICT);

        // Subsequent read still sees both original values and the unrelated healthy scope.
        let after_resp = get_metrics_aggregate(
            State(state),
            Query(AggregateQuery {
                reset: false,
                attrs: Some("channel.id".to_string()),
                format: Some(OutputFormat::JsonCompact),
            }),
        )
        .await
        .expect("subsequent JSON compact read should succeed");
        let after_body = to_bytes(after_resp.into_body(), usize::MAX)
            .await
            .expect("after body should collect");
        let after_compact: api::CompactMetricsResponse =
            serde_json::from_slice(&after_body).expect("after compact response should deserialize");
        let after_collision = after_compact
            .metric_sets
            .iter()
            .find(|ms| ms.name == "collision.scope")
            .expect("collision.scope must remain after failed reset=true");
        assert_eq!(
            after_collision.metrics,
            BTreeMap::from([
                ("messages".to_string(), api::MetricValue::U64(10)),
                ("messages.total".to_string(), api::MetricValue::U64(25)),
            ])
        );
        let after_healthy = after_compact
            .metric_sets
            .iter()
            .find(|ms| ms.name == "channel.sender")
            .expect("unrelated scope must also remain intact after failed reset=true");
        assert_eq!(
            after_healthy.metrics,
            BTreeMap::from([("messages".to_string(), api::MetricValue::U64(7))])
        );
    }

    /// Scenario: Two separate aggregate groups differ only by a grouped attribute
    /// (`name`) whose prefixed Prometheus label (`otel_scope_name`) is reserved and
    /// dropped during sanitization, collapsing both groups onto the same exported series.
    /// Guarantees: JSON retains both groups, Prometheus with `reset=true` returns HTTP
    /// 409, and neither group's accumulated value is reset.
    #[tokio::test]
    async fn aggregate_prometheus_cross_group_label_collision_returns_conflict_and_preserves_reset()
    {
        let state = test_app_state();
        let registry = state.metrics_registry.clone();
        let a = registry.register_metric_set::<CollisionMessagesMetrics>(
            CollidingLabelScopeAttributes {
                name: "alpha".to_string(),
            },
        );
        let b = registry.register_metric_set::<CollisionMessagesMetrics>(
            CollidingLabelScopeAttributes {
                name: "beta".to_string(),
            },
        );
        registry.accumulate_metric_set_snapshot(a.metric_set_key(), 0, &[MetricValue::from(11u64)]);
        registry.accumulate_metric_set_snapshot(b.metric_set_key(), 0, &[MetricValue::from(29u64)]);

        // JSON retains both distinct groups keyed by `name`.
        let json_resp = get_metrics_aggregate(
            State(state.clone()),
            Query(AggregateQuery {
                reset: false,
                attrs: Some("name".to_string()),
                format: Some(OutputFormat::JsonCompact),
            }),
        )
        .await
        .expect("JSON compact should preserve both groups");
        let json_body = to_bytes(json_resp.into_body(), usize::MAX)
            .await
            .expect("json body should collect");
        let compact: api::CompactMetricsResponse =
            serde_json::from_slice(&json_body).expect("compact response should deserialize");
        assert_eq!(compact.metric_sets.len(), 2);

        // Prometheus drops reserved `otel_scope_name` attribute collision, causing both
        // groups to emit `collision_scope_messages_total{otel_scope_name="test.label.collision"}`.
        let err = get_metrics_aggregate(
            State(state),
            Query(AggregateQuery {
                reset: true,
                attrs: Some("name".to_string()),
                format: Some(OutputFormat::Prometheus),
            }),
        )
        .await
        .expect_err("cross-group exported series collision should fail with 409");
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(
            err.1.contains(
                "collision_scope_messages_total{otel_scope_name=\"test.label.collision\"}"
            ),
            "conflict error should report colliding exported series, got: {}",
            err.1
        );

        let remaining = collect_metrics_snapshot(&registry, false);
        assert_eq!(
            remaining.len(),
            2,
            "cross-group collision on reset=true must preserve both metric sets"
        );
    }

    /// Scenario: A distribution field (`duration`, unit `s`) shares a scope with a
    /// scalar gauge (`duration.seconds.min`, unit `1`) whose Prometheus name collides
    /// with the distribution's `_min` sub-metric.
    /// Guarantees: When the distribution is empty (omitted from Prometheus output),
    /// Prometheus rendering succeeds; once the distribution records an observation,
    /// Prometheus with `reset=true` returns HTTP 409 without resetting metrics.
    #[tokio::test]
    async fn aggregate_prometheus_distribution_submetric_collision_respects_empty_distributions() {
        let state = test_app_state();
        let registry = state.metrics_registry.clone();
        let attrs = || SharedChannelScopeAttributes {
            channel_id: "d-1".to_string(),
        };

        let dist_set =
            registry.register_metric_set::<CollisionDistributionWithSiblingMetrics>(attrs());
        let gauge_set = registry.register_metric_set::<CollisionDurationMinGaugeMetrics>(attrs());

        // Bucket is active due to `events`, while `duration` has zero observations.
        registry.accumulate_metric_set_snapshot(
            dist_set.metric_set_key(),
            0,
            &[MetricValue::from(1u64), MetricValue::from(Mmsc::default())],
        );
        registry.accumulate_metric_set_snapshot(
            gauge_set.metric_set_key(),
            0,
            &[MetricValue::from(42u64)],
        );

        let ok_resp = get_metrics_aggregate(
            State(state.clone()),
            Query(AggregateQuery {
                reset: false,
                attrs: Some("channel.id".to_string()),
                format: Some(OutputFormat::Prometheus),
            }),
        )
        .await
        .expect("empty distribution is not emitted and must not falsely collide");
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let ok_body = to_bytes(ok_resp.into_body(), usize::MAX)
            .await
            .expect("ok body should collect");
        let ok_text = std::str::from_utf8(&ok_body).expect("prometheus body should be utf-8");
        assert!(ok_text.contains("dist_collision_scope_duration_seconds_min{"));

        // Recording a distribution observation activates `duration_seconds_min` from
        // the distribution and triggers a collision with the scalar gauge.
        let mut observed = Mmsc::default();
        observed.record(2.5);
        registry.accumulate_metric_set_snapshot(
            dist_set.metric_set_key(),
            0,
            &[MetricValue::from(0u64), MetricValue::from(observed)],
        );

        let err = get_metrics_aggregate(
            State(state),
            Query(AggregateQuery {
                reset: true,
                attrs: Some("channel.id".to_string()),
                format: Some(OutputFormat::Prometheus),
            }),
        )
        .await
        .expect_err("non-empty distribution colliding with scalar gauge should fail");
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(
            err.1.contains("dist_collision_scope_duration_seconds_min"),
            "conflict error should name colliding distribution sub-metric, got: {}",
            err.1
        );
        assert_eq!(
            collect_metrics_snapshot(&registry, false).len(),
            2,
            "failed reset=true on distribution collision must preserve all metrics"
        );
    }

    /// Scenario: An idle descriptor (`messages.total`) that collides in Prometheus
    /// output with an active descriptor (`messages`) activates concurrently with a
    /// Prometheus `reset=true` aggregate scrape.
    /// Guarantees: Single-lock finalization keeps the scrape linearizable so it either
    /// succeeds with only `messages` and leaves `messages.total` intact, or returns a
    /// conflict error and leaves both original values intact.
    #[test]
    fn aggregate_prometheus_idle_colliding_descriptor_activation_preserves_atomic_reset() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        for _ in 0..64 {
            let registry = TelemetryRegistryHandle::new();
            let attrs = || SharedChannelScopeAttributes {
                channel_id: "ch-1".to_string(),
            };
            let plain = registry.register_metric_set::<CollisionMessagesMetrics>(attrs());
            let idle_colliding =
                registry.register_metric_set::<CollisionMessagesTotalMetrics>(attrs());
            registry.accumulate_metric_set_snapshot(
                plain.metric_set_key(),
                0,
                &[MetricValue::from(10u64)],
            );

            let barrier = Arc::new(Barrier::new(2));
            let bg_barrier = Arc::clone(&barrier);
            let bg_registry = registry.clone();
            let colliding_key = idle_colliding.metric_set_key();
            let activator = thread::spawn(move || {
                let _ = bg_barrier.wait();
                bg_registry.accumulate_metric_set_snapshot(
                    colliding_key,
                    0,
                    &[MetricValue::from(25u64)],
                );
            });

            let _ = barrier.wait();
            let prom_result =
                aggregate_metric_groups_with_check(&registry, true, &["channel.id"], |groups| {
                    collect_agg_prometheus_metrics(&groups, Some(1000))
                });
            activator
                .join()
                .expect("colliding descriptor activator should complete");

            let remaining = collect_metrics_snapshot(&registry, false);
            match prom_result {
                Ok(prom_groups) => {
                    let text = emit_agg_prometheus_text(prom_groups, "");
                    assert!(text.contains("collision_scope_messages_total{"));
                    assert!(text.contains("} 10 1000\n"));
                    assert_eq!(remaining.len(), 1);
                    assert_eq!(remaining[0].metrics[0].metadata.name, "messages.total");
                    assert_eq!(remaining[0].metrics[0].value, MetricValue::from(25u64));
                }
                Err(err) => {
                    assert!(
                        err.contains("collision_scope_messages_total"),
                        "unexpected collision error: {err}"
                    );
                    assert_eq!(remaining.len(), 2);
                    let remaining_map: BTreeMap<&str, MetricValue> = remaining
                        .iter()
                        .map(|ms| (ms.metrics[0].metadata.name, ms.metrics[0].value.clone()))
                        .collect();
                    assert_eq!(
                        remaining_map,
                        BTreeMap::from([
                            ("messages", MetricValue::from(10u64)),
                            ("messages.total", MetricValue::from(25u64)),
                        ])
                    );
                }
            }
        }
    }

    // ---------------------------------------------------------------------------
    // LogFilter unit tests
    // ---------------------------------------------------------------------------

    fn make_log_entry(rendered: &str, level: &str, target: &str, timestamp: &str) -> LogEntry {
        LogEntry {
            seq: 1,
            timestamp: timestamp.to_string(),
            level: level.to_string(),
            target: target.to_string(),
            event_name: "test.event".to_string(),
            file: Some("src/lib.rs".to_string()),
            line: Some(1),
            rendered: rendered.to_string(),
            contexts: vec![],
        }
    }

    #[test]
    fn log_filter_no_criteria_always_matches() {
        let filter = LogFilter::default();
        let entry = make_log_entry("hello world", "INFO", "admin", "2026-01-01T00:00:00Z");
        assert!(filter.matches(&entry));
    }

    #[test]
    fn log_filter_search_query_matches_rendered() {
        let filter = LogFilter::from_params(Some("hello".to_string()), None, None);
        let yes = make_log_entry("say hello world", "INFO", "admin", "2026-01-01T00:00:00Z");
        let no = make_log_entry("goodbye world", "INFO", "admin", "2026-01-01T00:00:00Z");
        assert!(filter.matches(&yes));
        assert!(!filter.matches(&no));
    }

    #[test]
    fn log_filter_search_query_matches_level() {
        let filter = LogFilter::from_params(Some("WARN".to_string()), None, None);
        let yes = make_log_entry("msg", "WARN", "admin", "2026-01-01T00:00:00Z");
        let no = make_log_entry("msg", "INFO", "admin", "2026-01-01T00:00:00Z");
        assert!(filter.matches(&yes));
        assert!(!filter.matches(&no));
    }

    #[test]
    fn log_filter_search_query_is_case_insensitive() {
        let filter = LogFilter::from_params(Some("HELLO".to_string()), None, None);
        let entry = make_log_entry("say hello world", "INFO", "admin", "2026-01-01T00:00:00Z");
        assert!(filter.matches(&entry));
    }

    #[test]
    fn log_filter_minimum_timestamp_excludes_older_entries() {
        let filter = LogFilter::from_params(None, Some("2026-06-01T00:00:00Z".to_string()), None);
        let old_entry = make_log_entry("old", "INFO", "admin", "2026-01-01T00:00:00Z");
        let new_entry = make_log_entry("new", "INFO", "admin", "2026-07-01T00:00:00Z");
        assert!(!filter.matches(&old_entry));
        assert!(filter.matches(&new_entry));
    }

    #[test]
    fn log_filter_invalid_minimum_timestamp_is_ignored() {
        // A malformed timestamp should not crash; the filter passes without the constraint.
        let filter = LogFilter::from_params(None, Some("not-a-date".to_string()), None);
        let entry = make_log_entry("msg", "INFO", "admin", "2026-01-01T00:00:00Z");
        assert!(filter.matches(&entry));
    }

    /// Verifies that snapshot filtering is applied consistently: a filter that
    /// excludes an entry in the live stream must also exclude it in a snapshot.
    #[test]
    fn log_filter_applied_consistently_to_snapshot_logs() {
        let filter = LogFilter::from_params(Some("important".to_string()), None, None);
        let match_entry = make_log_entry(
            "important event occurred",
            "INFO",
            "admin",
            "2026-01-01T00:00:00Z",
        );
        let no_match_entry = make_log_entry(
            "routine heartbeat",
            "DEBUG",
            "admin",
            "2026-01-01T00:00:01Z",
        );

        assert!(filter.matches(&match_entry));
        assert!(!filter.matches(&no_match_entry));

        let mut logs = vec![match_entry, no_match_entry];
        logs.retain(|e| filter.matches(e));
        assert_eq!(logs.len(), 1);
        assert!(logs[0].rendered.contains("important"));
    }

    #[test]
    fn level_severity_ordering_is_correct() {
        assert!(level_severity("TRACE") < level_severity("DEBUG"));
        assert!(level_severity("DEBUG") < level_severity("INFO"));
        assert!(level_severity("INFO") < level_severity("WARN"));
        assert!(level_severity("WARN") < level_severity("ERROR"));
    }

    #[test]
    fn level_severity_is_case_insensitive() {
        assert_eq!(level_severity("error"), level_severity("ERROR"));
        assert_eq!(level_severity("warn"), level_severity("WARN"));
        assert_eq!(level_severity("info"), level_severity("INFO"));
        assert_eq!(level_severity("debug"), level_severity("DEBUG"));
        assert_eq!(level_severity("trace"), level_severity("TRACE"));
    }

    #[test]
    fn log_filter_minimum_level_excludes_lower_severity() {
        let filter = LogFilter::from_params(None, None, Some("WARN".to_string()));
        let trace = make_log_entry("msg", "TRACE", "t", "2026-01-01T00:00:00Z");
        let debug = make_log_entry("msg", "DEBUG", "t", "2026-01-01T00:00:00Z");
        let info = make_log_entry("msg", "INFO", "t", "2026-01-01T00:00:00Z");
        let warn = make_log_entry("msg", "WARN", "t", "2026-01-01T00:00:00Z");
        let error = make_log_entry("msg", "ERROR", "t", "2026-01-01T00:00:00Z");
        assert!(!filter.matches(&trace));
        assert!(!filter.matches(&debug));
        assert!(!filter.matches(&info));
        assert!(filter.matches(&warn));
        assert!(filter.matches(&error));
    }

    #[test]
    fn log_filter_minimum_level_all_disables_level_filter() {
        let filter = LogFilter::from_params(None, None, Some("ALL".to_string()));
        let trace = make_log_entry("msg", "TRACE", "t", "2026-01-01T00:00:00Z");
        let error = make_log_entry("msg", "ERROR", "t", "2026-01-01T00:00:00Z");
        assert!(filter.matches(&trace));
        assert!(filter.matches(&error));
    }

    #[test]
    fn log_filter_minimum_level_empty_string_disables_level_filter() {
        let filter = LogFilter::from_params(None, None, Some(String::new()));
        let trace = make_log_entry("msg", "TRACE", "t", "2026-01-01T00:00:00Z");
        assert!(filter.matches(&trace));
    }

    #[test]
    fn log_filter_minimum_level_and_search_query_combine() {
        let filter = LogFilter::from_params(
            Some("critical".to_string()),
            None,
            Some("ERROR".to_string()),
        );
        let match_entry = make_log_entry("critical failure", "ERROR", "t", "2026-01-01T00:00:00Z");
        let wrong_level = make_log_entry("critical info", "INFO", "t", "2026-01-01T00:00:00Z");
        let wrong_text = make_log_entry("normal error", "ERROR", "t", "2026-01-01T00:00:00Z");
        assert!(filter.matches(&match_entry));
        assert!(!filter.matches(&wrong_level));
        assert!(!filter.matches(&wrong_text));
    }

    // ---------------------------------------------------------------------------
    // Distribution JSON rendering tests
    // ---------------------------------------------------------------------------

    /// Serializes a single `MetricValue` through the admin JSON path.
    fn distribution_json(value: &MetricValue) -> serde_json::Value {
        #[derive(serde::Serialize)]
        struct Wrapper<'a> {
            #[serde(serialize_with = "serialize_metric_value")]
            value: &'a MetricValue,
        }
        serde_json::to_value(Wrapper { value })
            .unwrap()
            .get("value")
            .unwrap()
            .clone()
    }

    /// Builds a bucketed distribution over the integers 1..=n.
    #[allow(unused_qualifications)]
    fn normal_distribution(n: u64) -> MetricValue {
        let mut histogram = HistogramNormal::default();
        for i in 1..=n {
            histogram.record(i as f64);
        }
        MetricValue::Distribution(histogram.get())
    }

    /// Builds an empty detailed-tier distribution.
    #[allow(unused_qualifications)]
    fn detailed_distribution() -> MetricValue {
        MetricValue::Distribution(HistogramDetailed::default().get())
    }

    /// Scenario: Empty distributions of every tier are passed to the admin
    /// JSON serializer and to the collectors' emptiness predicate.
    /// Guarantees: the predicate reports them empty so collectors drop them,
    /// and the serializer emits `count` alone -- never a min, max, sum or
    /// quantile fabricated from an interval with no observation.
    #[test]
    fn empty_distribution_json_reports_count_only() {
        let tiers = [
            MetricValue::from(Mmsc::default()),
            normal_distribution(0),
            detailed_distribution(),
        ];
        for value in &tiers {
            assert!(is_empty_distribution(value));
            let json = distribution_json(value);
            let obj = json.as_object().unwrap();
            assert_eq!(obj.len(), 1, "{obj:?}");
            assert_eq!(obj.get("count").unwrap(), 0);
        }
        assert!(!is_empty_distribution(&normal_distribution(1)));
        assert!(!is_empty_distribution(&MetricValue::U64(0)));
    }

    /// Scenario: A basic-tier distribution, which encodes no buckets, is
    /// rendered for the admin JSON endpoints.
    /// Guarantees: only the exact mmsc statistics appear, with no `details`
    /// object, since the tier supports neither a zero count nor quantiles.
    #[test]
    fn basic_tier_json_reports_only_exact_statistics() {
        let value = MetricValue::from(Mmsc {
            min: 1.0,
            max: 9.0,
            sum: 20.0,
            count: 4,
        });
        let json = distribution_json(&value);
        let obj = json.as_object().unwrap();

        assert_eq!(obj.get("min").unwrap(), 1.0);
        assert_eq!(obj.get("max").unwrap(), 9.0);
        assert_eq!(obj.get("sum").unwrap(), 20.0);
        assert_eq!(obj.get("count").unwrap(), 4);
        // The basic tier keeps no bucket structure and so tracks no zero
        // population; a zero there is an ordinary observation that lowers min.
        assert!(!obj.contains_key("details"));
    }

    /// Scenario: A bucketed normal-tier distribution over 1..=1000 is rendered
    /// for the admin JSON endpoints.
    /// Guarantees: the exact statistics stay at the top level while every
    /// bucket-derived value is grouped under a single `details` object holding
    /// the zero count, the relative error bound, and ordered p50/p90/p99
    /// estimates that each land within that bound of the true quantile.
    #[test]
    fn bucketed_tier_json_reports_quantiles_and_error_bound() {
        let value = normal_distribution(1000);
        let json = distribution_json(&value);
        let obj = json.as_object().unwrap();

        assert_eq!(obj.get("count").unwrap(), 1000);
        assert!(!obj.contains_key("zero_count"), "{obj:?}");
        assert!(!obj.contains_key("scale"), "{obj:?}");

        let details = obj.get("details").unwrap().as_object().unwrap();
        assert_eq!(details.get("zero_count").unwrap(), 0);
        assert!(!details.contains_key("scale"), "{details:?}");

        let bound = details.get("relative_error").unwrap().as_f64().unwrap();
        assert!(bound > 0.0 && bound < 0.5, "bound = {bound}");

        let p50 = details.get("p50").unwrap().as_f64().unwrap();
        let p90 = details.get("p90").unwrap().as_f64().unwrap();
        let p99 = details.get("p99").unwrap().as_f64().unwrap();
        assert!(p50 <= p90 && p90 <= p99, "{p50} {p90} {p99}");

        for (est, exact) in [(p50, 500.0), (p90, 900.0), (p99, 990.0)] {
            let err = (est - exact).abs() / exact;
            assert!(err <= bound * 1.5, "est={est} exact={exact} err={err}");
        }
    }

    // ---------------------------------------------------------------------------
    // WebSocket / HTTP schema alignment tests
    // ---------------------------------------------------------------------------

    #[cfg(feature = "live-logs-ws")]
    #[test]
    fn ws_log_msg_serializes_same_fields_as_api_log_entry() {
        let entry = make_log_entry("hello", "INFO", "admin", "2026-01-01T00:00:00Z");
        let expected_seq = entry.seq;
        let expected_timestamp = entry.timestamp.clone();
        let expected_level = entry.level.clone();
        let expected_target = entry.target.clone();
        let expected_event_name = entry.event_name.clone();
        let expected_rendered = entry.rendered.clone();
        let msg = WsServerMsg::Log { entry };
        let json: serde_json::Value = serde_json::to_value(&msg).unwrap();
        let obj = json.as_object().unwrap();

        assert_eq!(obj.get("type").unwrap(), "log");
        assert_eq!(obj.get("seq").unwrap(), expected_seq);
        assert_eq!(obj.get("timestamp").unwrap(), &expected_timestamp);
        assert_eq!(obj.get("level").unwrap(), &expected_level);
        assert_eq!(obj.get("target").unwrap(), &expected_target);
        assert_eq!(obj.get("event_name").unwrap(), &expected_event_name);
        assert_eq!(obj.get("rendered").unwrap(), &expected_rendered);
        assert!(obj.contains_key("contexts"));

        let roundtrip: api::LogEntry =
            serde_json::from_value(json).expect("log message should match api::LogEntry shape");
        assert_eq!(roundtrip.seq, 1);
        assert_eq!(roundtrip.rendered, "hello");
    }

    #[cfg(feature = "live-logs-ws")]
    #[test]
    fn ws_snapshot_logs_use_api_log_entry_shape() {
        let entry = make_log_entry("hello", "INFO", "admin", "2026-01-01T00:00:00Z");
        let msg = WsServerMsg::Snapshot {
            oldest_seq: Some(1),
            newest_seq: Some(1),
            next_seq: 1,
            truncated_before_seq: None,
            dropped_on_ingest: 0,
            dropped_on_retention: 0,
            retained_bytes: 0,
            logs: vec![entry],
        };
        let json: serde_json::Value = serde_json::to_value(&msg).unwrap();
        let logs = json.get("logs").unwrap().as_array().unwrap();
        assert_eq!(logs.len(), 1);

        let roundtrip: api::LogEntry = serde_json::from_value(logs[0].clone())
            .expect("snapshot log should match api::LogEntry");
        assert_eq!(roundtrip.seq, 1);
        assert_eq!(roundtrip.rendered, "hello");
    }

    // ---------------------------------------------------------------------
    // OTel->Prometheus metric name & unit suffix (build_prom_metric_name)
    // ---------------------------------------------------------------------

    #[test]
    fn test_build_prom_metric_name_counter_with_unit() {
        assert_eq!(
            build_prom_metric_name("set", "http_request_duration", "s", Instrument::Counter),
            "set_http_request_duration_seconds_total"
        );
    }

    /// Scenario: A counter name exactly matches the Prometheus word for its UCUM unit.
    /// Guarantees: The unit word is not duplicated before the counter `_total` suffix.
    #[test]
    fn test_build_prom_metric_name_counter_named_for_unit() {
        assert_eq!(
            build_prom_metric_name("set", "bytes", "By", Instrument::Counter),
            "set_bytes_total"
        );
    }

    #[test]
    fn test_build_prom_metric_name_no_double_suffix() {
        assert_eq!(
            build_prom_metric_name("set", "requests_total", "1", Instrument::Counter),
            "set_requests_total"
        );
    }

    #[test]
    fn test_build_prom_metric_name_gauge_with_unit() {
        assert_eq!(
            build_prom_metric_name("set", "memory_usage", "By", Instrument::Gauge),
            "set_memory_usage_bytes"
        );
    }

    #[test]
    fn test_build_prom_metric_name_subtotal_gets_total() {
        // "subtotal" does NOT end with a proper "_total" suffix, so _total should be added.
        assert_eq!(
            build_prom_metric_name("set", "subtotal", "1", Instrument::Counter),
            "set_subtotal_total"
        );
    }

    #[test]
    fn test_build_prom_metric_name_total_with_unit_orders_correctly() {
        // Per OTel spec: counter name ordering is `<base>_<unit>_total`.
        // A base name that already ends in `_total` must not push the unit
        // suffix after `_total` (would be `errors_total_bytes_total`).
        assert_eq!(
            build_prom_metric_name("set", "errors_total", "By", Instrument::Counter),
            "set_errors_bytes_total"
        );
        // Already in spec-compliant form: don't duplicate the unit suffix.
        assert_eq!(
            build_prom_metric_name("set", "errors_bytes_total", "By", Instrument::Counter),
            "set_errors_bytes_total"
        );
        // Case-insensitive `_total` recognition (sanitizer preserves case).
        assert_eq!(
            build_prom_metric_name("set", "Errors_Total", "By", Instrument::Counter),
            "set_Errors_bytes_total"
        );
    }

    #[test]
    fn test_has_total_suffix_case_insensitive() {
        assert!(has_total_suffix("total"));
        assert!(has_total_suffix("Total"));
        assert!(has_total_suffix("TOTAL"));
        assert!(has_total_suffix("requests_total"));
        assert!(has_total_suffix("Requests_Total"));
        assert!(has_total_suffix("REQUESTS_TOTAL"));
        // Not a proper suffix: must be preceded by `_`.
        assert!(!has_total_suffix("subtotal"));
        assert!(!has_total_suffix("Subtotal"));
        assert!(!has_total_suffix(""));
    }

    #[test]
    fn test_ucum_to_prometheus_unit() {
        assert_eq!(ucum_to_prometheus_unit("By"), Some("bytes"));
        assert_eq!(ucum_to_prometheus_unit("s"), Some("seconds"));
        assert_eq!(ucum_to_prometheus_unit("1"), None);
        assert_eq!(ucum_to_prometheus_unit(""), None);
        assert_eq!(ucum_to_prometheus_unit("{requests}"), None);
    }

    #[test]
    fn test_ucum_to_prometheus_unit_bracketed_units() {
        // Pure annotation: {packet} -> None
        assert_eq!(ucum_to_prometheus_unit("{packet}"), None);
        // Annotation with rate: {packet}/s -> per_second (brackets stripped)
        assert_eq!(ucum_to_prometheus_unit("{packet}/s"), Some("per_second"));
        // Pure annotation: {requests} -> None
        assert_eq!(ucum_to_prometheus_unit("{requests}"), None);
    }

    #[test]
    fn test_ucum_to_prometheus_unit_compound_rate_units() {
        assert_eq!(ucum_to_prometheus_unit("By/s"), Some("bytes_per_second"));
        assert_eq!(ucum_to_prometheus_unit("m/s"), Some("meters_per_second"));
        // "m" in UCUM is meters, not minutes ("min" is minutes).
        // By/m (bytes per meter) is not a meaningful rate, so returns None.
        assert_eq!(ucum_to_prometheus_unit("By/m"), None);
        // "min" is the correct UCUM code for minute
        assert_eq!(ucum_to_prometheus_unit("By/min"), Some("bytes_per_minute"));
        // Unsupported denominator
        assert_eq!(ucum_to_prometheus_unit("By/d"), None);
        // Newly supported via dynamic composition
        assert_eq!(
            ucum_to_prometheus_unit("KiBy/s"),
            Some("kibibytes_per_second")
        );
        assert_eq!(
            ucum_to_prometheus_unit("MiBy/s"),
            Some("mebibytes_per_second")
        );
        assert_eq!(ucum_to_prometheus_unit("g/s"), Some("grams_per_second"));
        assert_eq!(ucum_to_prometheus_unit("By/h"), Some("bytes_per_hour"));
        // Every simple unit gains second/minute/hour rates via rate_entries!.
        // Combinations the previous static table missed:
        assert_eq!(
            ucum_to_prometheus_unit("KiBy/h"),
            Some("kibibytes_per_hour")
        );
        assert_eq!(
            ucum_to_prometheus_unit("MiBy/min"),
            Some("mebibytes_per_minute")
        );
        assert_eq!(ucum_to_prometheus_unit("Hz/s"), Some("hertz_per_second"));
        assert_eq!(
            ucum_to_prometheus_unit("Cel/min"),
            Some("celsius_per_minute")
        );
        assert_eq!(ucum_to_prometheus_unit("V/h"), Some("volts_per_hour"));
        assert_eq!(ucum_to_prometheus_unit("W/s"), Some("watts_per_second"));
        assert_eq!(ucum_to_prometheus_unit("J/h"), Some("joules_per_hour"));
        assert_eq!(
            ucum_to_prometheus_unit("ms/s"),
            Some("milliseconds_per_second")
        );
    }

    #[test]
    fn test_strip_curly_braces() {
        assert_eq!(strip_curly_braces("{packet}/s"), "/s");
        assert_eq!(strip_curly_braces("{requests}"), "");
        assert_eq!(strip_curly_braces("By"), "By");
        assert_eq!(strip_curly_braces("{a}By{b}"), "By");
        // Unbalanced braces
        assert_eq!(strip_curly_braces("{unclosed"), "");
        assert_eq!(strip_curly_braces("extra}close"), "extraclose");
    }

    #[test]
    fn test_sanitize_prom_metric_name_collapses_underscores() {
        assert_eq!(
            sanitize_prom_metric_name("foo__bar___baz".chars()),
            "foo_bar_baz"
        );
    }

    #[test]
    fn test_sanitize_prom_metric_name_strips_trailing_underscore() {
        // A trailing non-alphanumeric character (e.g. `.`, `-`) sanitizes to
        // `_`. If left in place, downstream callers that append `_<unit>` or
        // `_total` would produce double underscores (e.g.
        // `foo.` -> `foo_` -> `foo__bytes`). `sanitize_prom_metric_name` strips
        // the trailing `_` so suffix-appending callers don't have to.
        assert_eq!(sanitize_prom_metric_name("foo.".chars()), "foo");
        assert_eq!(sanitize_prom_metric_name("foo___".chars()), "foo");
        assert_eq!(sanitize_prom_metric_name("req.count.".chars()), "req_count");
        // After stripping, the unit suffix joins cleanly with a single `_`.
        assert_eq!(
            build_prom_metric_name("set", "foo.", "By", Instrument::Gauge),
            "set_foo_bytes"
        );
        assert_eq!(
            build_prom_metric_name("set", "req.count.", "By", Instrument::Counter),
            "set_req_count_bytes_total"
        );
        // All-invalid input still falls back to the placeholder.
        assert_eq!(sanitize_prom_metric_name("...".chars()), "metric");
    }

    // ---------------------------------------------------------------------
    // Label key sanitization & collision merging
    // ---------------------------------------------------------------------

    #[test]
    fn test_sanitize_prom_label_key_collapses_underscores() {
        // Per OTel spec sec.Metric Attributes: "Multiple consecutive _ characters
        // SHOULD be replaced with a single _ character." This applies to label
        // keys, not just metric names.
        assert_eq!(sanitize_prom_label_key("foo..bar"), "foo_bar");
        assert_eq!(sanitize_prom_label_key("a__b___c"), "a_b_c");
        assert_eq!(sanitize_prom_label_key("trailing__"), "trailing_");
        assert_eq!(sanitize_prom_label_key(""), "label");
    }

    #[test]
    fn test_sanitize_and_merge_label_pairs_collisions_use_semicolon() {
        // Per OTel->Prometheus spec: when two original keys collide after
        // sanitization, their values are concatenated with `;`.
        let merged = sanitize_and_merge_label_pairs(
            vec![
                ("http.method", "GET".to_string()),
                ("http_method", "POST".to_string()),
            ],
            "",
            &[],
        );
        // Keys are merged into a single sanitized entry.
        assert_eq!(merged.len(), 1);
        // Values are joined in lexicographical order of the original keys
        // (`http.method` < `http_method` because `.` < `_`).
        assert_eq!(
            merged.get("http_method").map(String::as_str),
            Some("GET;POST")
        );
    }

    #[test]
    fn test_sanitize_and_merge_label_pairs_collision_is_lex_ordered_by_original_key() {
        // Per OTel->Prometheus spec: "values MUST be concatenated together,
        // separated by `;`, and ordered by the lexicographical order of the
        // original keys." This must hold regardless of caller iteration
        // order -- including `HashMap::iter()`, which is unspecified.
        //
        // Three keys all sanitize to `service_name`. Lex order of the raw
        // keys is: "service-name" < "service.name" < "service_name".
        // Vary the input order to confirm the output is independent of it.
        let cases = [
            vec![
                ("service.name", "dot".to_string()),
                ("service_name", "underscore".to_string()),
                ("service-name", "dash".to_string()),
            ],
            vec![
                ("service_name", "underscore".to_string()),
                ("service-name", "dash".to_string()),
                ("service.name", "dot".to_string()),
            ],
            vec![
                ("service-name", "dash".to_string()),
                ("service.name", "dot".to_string()),
                ("service_name", "underscore".to_string()),
            ],
        ];
        for input in cases {
            let merged = sanitize_and_merge_label_pairs(input, "", &[]);
            assert_eq!(merged.len(), 1);
            assert_eq!(
                merged.get("service_name").map(String::as_str),
                Some("dash;dot;underscore"),
                "merge order must be lex-by-original-key, not caller order"
            );
        }

        // HashMap input (genuinely unordered) must also produce the same
        // deterministic output.
        let mut hm = HashMap::new();
        let _ = hm.insert("service.name", "dot".to_string());
        let _ = hm.insert("service_name", "underscore".to_string());
        let _ = hm.insert("service-name", "dash".to_string());
        let merged =
            sanitize_and_merge_label_pairs(hm.iter().map(|(k, v)| (*k, v.clone())), "", &[]);
        assert_eq!(
            merged.get("service_name").map(String::as_str),
            Some("dash;dot;underscore")
        );
    }

    #[test]
    fn test_sanitize_and_merge_label_pairs_distinct_keys_unchanged() {
        let merged = sanitize_and_merge_label_pairs(
            vec![("a", "1".to_string()), ("b", "2".to_string())],
            "",
            &[],
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged.get("a").map(String::as_str), Some("1"));
        assert_eq!(merged.get("b").map(String::as_str), Some("2"));
    }

    #[test]
    fn test_sanitize_and_merge_label_pairs_drops_reserved_keys() {
        // Per OTel->Prometheus spec: scope attributes are prefixed with
        // `otel_scope_`, and prefixed labels that collide with reserved scope
        // identity labels are dropped to avoid Prometheus duplicate-label
        // rejection.
        let merged = sanitize_and_merge_label_pairs(
            vec![
                ("name", "user_value".to_string()),
                ("version", "1.0.0".to_string()),
                ("schema.url", "https://example.test/schema".to_string()),
                ("node.kind", "processor".to_string()),
            ],
            "otel_scope_",
            RESERVED_SCOPE_LABEL_KEYS,
        );
        // Only the non-reserved key survives.
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged.get("otel_scope_node_kind").map(String::as_str),
            Some("processor")
        );
        assert!(!merged.contains_key("otel_scope_name"));
        assert!(!merged.contains_key("otel_scope_version"));
        assert!(!merged.contains_key("otel_scope_schema_url"));
    }

    /// Returns true if `output` contains a line of the shape
    /// `<prefix><labels><suffix>` where `<labels>` (the comma-separated
    /// content between `{` and `}`) is exactly the set in `expected_labels`,
    /// regardless of order. Used by tests that assert label *content* without
    /// pinning down emission order (Prometheus treats labels as unordered).
    fn line_has_labels(output: &str, prefix: &str, suffix: &str, expected_labels: &[&str]) -> bool {
        let expected: HashSet<&str> = expected_labels.iter().copied().collect();
        output.lines().any(|line| {
            if !line.starts_with(prefix) || !line.ends_with(suffix) {
                return false;
            }
            let labels_str = &line[prefix.len()..line.len() - suffix.len()];
            let actual: HashSet<&str> = labels_str.split(',').collect();
            actual == expected
        })
    }

    // -------------------------------------------------------------------
    // End-to-end integration test: format_prometheus_text with real metrics
    // -------------------------------------------------------------------

    use otel_arrow_dfe_telemetry::descriptor::MetricValueType;
    use otel_arrow_dfe_telemetry::instrument::Counter;
    use otel_arrow_dfe_telemetry::metrics::MetricValue;
    use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
    use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set, metric_set};

    #[derive(Debug)]
    struct E2eMetricSet {
        values: Vec<MetricValue>,
    }

    impl Default for E2eMetricSet {
        fn default() -> Self {
            Self {
                values: vec![
                    MetricValue::U64(0),   // http_requests counter
                    MetricValue::F64(0.0), // http_request_duration counter
                    MetricValue::U64(0),   // memory_usage gauge
                ],
            }
        }
    }

    static E2E_METRICS_DESCRIPTOR: MetricsDescriptor = MetricsDescriptor {
        name: "http_server",
        metrics: &[
            MetricsField {
                name: "http_requests",
                unit: "1",
                instrument: Instrument::Counter,
                temporality: Some(Temporality::Delta),
                brief: "Total HTTP requests",
                value_type: MetricValueType::U64,
            },
            MetricsField {
                name: "http_request_duration",
                unit: "s",
                instrument: Instrument::Counter,
                temporality: Some(Temporality::Delta),
                brief: "Total request duration",
                value_type: MetricValueType::F64,
            },
            MetricsField {
                name: "memory_usage",
                unit: "By",
                instrument: Instrument::Gauge,
                temporality: None,
                brief: "Current memory usage",
                value_type: MetricValueType::U64,
            },
        ],
    };

    static E2E_ATTRIBUTES_DESCRIPTOR: AttributesDescriptor = AttributesDescriptor {
        name: "http_attrs",
        fields: &[AttributeField {
            key: "http.method",
            r#type: AttributeValueType::String,
            brief: "HTTP method",
        }],
    };

    impl MetricSetHandler for E2eMetricSet {
        fn descriptor(&self) -> &'static MetricsDescriptor {
            &E2E_METRICS_DESCRIPTOR
        }

        fn snapshot_values(&self) -> Vec<MetricValue> {
            self.values.clone()
        }

        fn clear_values(&mut self) {
            self.values.iter_mut().for_each(MetricValue::reset);
        }

        fn needs_flush(&self) -> bool {
            self.values.iter().any(|v| !v.is_zero())
        }
    }

    #[derive(Debug)]
    struct E2eAttributeSet {
        values: Vec<AttributeValue>,
    }

    impl AttributeSetHandler for E2eAttributeSet {
        fn descriptor(&self) -> &'static AttributesDescriptor {
            &E2E_ATTRIBUTES_DESCRIPTOR
        }

        fn attribute_values(&self) -> std::borrow::Cow<'_, [AttributeValue]> {
            std::borrow::Cow::Borrowed(&self.values)
        }
    }

    /// Scenario: compact JSON requests retain an unobserved all-zero metric set.
    /// Guarantees: `keep_all_zeroes` is honored with and without resetting metrics.
    #[tokio::test]
    async fn metrics_handler_compact_json_honors_keep_all_zeroes() {
        for reset in [false, true] {
            let state = test_app_state();
            let _metric_set =
                state
                    .metrics_registry
                    .register_metric_set::<E2eMetricSet>(E2eAttributeSet {
                        values: vec![AttributeValue::String("GET".to_string())],
                    });

            let response = get_metrics(
                State(state),
                Query(MetricsQuery {
                    reset,
                    format: Some(OutputFormat::JsonCompact),
                    keep_all_zeroes: true,
                }),
            )
            .await
            .expect("compact JSON metrics should render");
            let body = to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("compact JSON metrics body should collect");
            let metrics: api::CompactMetricsResponse = serde_json::from_slice(&body)
                .expect("compact JSON metrics response should deserialize");

            assert_eq!(metrics.metric_sets.len(), 1);
            assert_eq!(metrics.metric_sets[0].name, "http_server");
            assert_eq!(
                metrics.metric_sets[0].metrics,
                BTreeMap::from([
                    (
                        "http_request_duration".to_string(),
                        api::MetricValue::F64(0.0)
                    ),
                    ("http_requests".to_string(), api::MetricValue::U64(0)),
                    ("memory_usage".to_string(), api::MetricValue::U64(0)),
                ])
            );
        }
    }

    #[attribute_set(scope, name = "test.prometheus.scope")]
    #[derive(Debug, Clone)]
    struct PrometheusScopeAttributes {
        #[attribute_key = "foo"]
        foo: String,
    }

    #[derive(Debug, Clone, Copy, AttributeEnum)]
    enum DatapointCollision {
        Value,
    }

    #[attribute_set(item, measurement)]
    #[derive(Debug, Clone, Copy)]
    struct DatapointSignalAttributes {
        #[attribute_key = "signal"]
        signal: SignalType,
        #[attribute_key = "otel.scope.foo"]
        scope_foo: DatapointCollision,
    }

    #[metric_set(
        name = "test.prometheus.measurement",
        measurement_attributes = DatapointSignalAttributes
    )]
    #[derive(Debug, Default, Clone)]
    struct DatapointSignalMetrics {
        #[metric(unit = "1")]
        events: Counter<u64>,
    }

    /// Scenario: two measurement attribute buckets share one scope and metric set.
    /// Guarantees: Prometheus emits one distinct series with the recorded value
    /// per bucket.
    #[test]
    fn test_format_prometheus_text_preserves_measurement_item_attributes() {
        let registry = TelemetryRegistryHandle::new();
        let (receiver, mut reporter) = MetricsReporter::create_new_and_receiver(2);
        let mut metrics = registry
            .register_metric_set_with_measurement_attributes::<DatapointSignalMetrics>(
                PrometheusScopeAttributes {
                    foo: "scope".to_string(),
                },
            );
        metrics
            .with(DatapointSignalAttributes {
                signal: SignalType::Logs,
                scope_foo: DatapointCollision::Value,
            })
            .events
            .add(7);
        metrics
            .with(DatapointSignalAttributes {
                signal: SignalType::Metrics,
                scope_foo: DatapointCollision::Value,
            })
            .events
            .add(11);
        reporter
            .report_measurement(&mut metrics)
            .expect("measurement metrics should report");

        while let Ok(snapshot) = receiver.try_recv() {
            registry.accumulate_metric_set_snapshot(
                snapshot.key(),
                snapshot.bucket(),
                snapshot.get_metrics(),
            );
        }

        let output = format_prometheus_text(&registry, false, None, "");
        let samples: Vec<&str> = output
            .lines()
            .filter(|line| line.starts_with("test_prometheus_measurement_events_total{"))
            .collect();

        assert_eq!(samples.len(), 2, "expected two item series:\n{output}");
        assert!(
            samples
                .iter()
                .any(|line| line.contains(r#"signal="logs""#) && line.ends_with(" 7")),
            "missing logs series:\n{output}"
        );
        assert!(
            samples
                .iter()
                .any(|line| line.contains(r#"signal="metrics""#) && line.ends_with(" 11")),
            "missing metrics series:\n{output}"
        );
        let label_sets: Vec<&str> = samples
            .iter()
            .map(|line| line.split_once('}').expect("sample should have labels").0)
            .collect();
        assert_ne!(
            label_sets[0], label_sets[1],
            "measurement buckets must not emit duplicate label sets:\n{output}"
        );
        assert_eq!(
            output.matches(r#"otel_scope_foo="scope;value""#).count(),
            2,
            "scope and item collisions should merge values:\n{output}"
        );
    }

    /// Scenario: a metric data point has measurement attributes in an admin JSON response.
    /// Guarantees: verbose JSON preserves data point attributes separately from scope attributes.
    #[tokio::test]
    async fn metrics_handler_json_preserves_measurement_item_attributes() {
        let state = test_app_state();
        let registry = state.metrics_registry.clone();
        let (receiver, mut reporter) = MetricsReporter::create_new_and_receiver(1);
        let mut metrics = registry
            .register_metric_set_with_measurement_attributes::<DatapointSignalMetrics>(
                PrometheusScopeAttributes {
                    foo: "scope".to_string(),
                },
            );
        metrics
            .with(DatapointSignalAttributes {
                signal: SignalType::Logs,
                scope_foo: DatapointCollision::Value,
            })
            .events
            .add(7);
        reporter
            .report_measurement(&mut metrics)
            .expect("measurement metrics should report");

        while let Ok(snapshot) = receiver.try_recv() {
            registry.accumulate_metric_set_snapshot(
                snapshot.key(),
                snapshot.bucket(),
                snapshot.get_metrics(),
            );
        }

        let response = get_metrics(
            State(state),
            Query(MetricsQuery {
                format: Some(OutputFormat::Json),
                ..Default::default()
            }),
        )
        .await
        .expect("JSON metrics should render");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("JSON metrics body should collect");
        let metrics: api::MetricsResponse =
            serde_json::from_slice(&body).expect("JSON metrics response should deserialize");

        assert_eq!(metrics.metric_sets.len(), 1);
        assert_eq!(
            metrics.metric_sets[0].attributes.get("foo"),
            Some(&api::AttributeValue::String("scope".to_string()))
        );
        assert_eq!(metrics.metric_sets[0].metrics.len(), 1);
        assert_eq!(
            metrics.metric_sets[0].metrics[0].attributes.get("signal"),
            Some(&api::AttributeValue::String("logs".to_string()))
        );
        assert_eq!(
            metrics.metric_sets[0].metrics[0]
                .attributes
                .get("otel.scope.foo"),
            Some(&api::AttributeValue::String("value".to_string()))
        );
    }

    /// Scenario: a metric data point has measurement attributes in compact admin JSON.
    /// Guarantees: compact JSON preserves data point attributes separately from scope attributes.
    #[tokio::test]
    async fn metrics_handler_compact_json_preserves_measurement_item_attributes() {
        let state = test_app_state();
        let registry = state.metrics_registry.clone();
        let (receiver, mut reporter) = MetricsReporter::create_new_and_receiver(1);
        let mut metrics = registry
            .register_metric_set_with_measurement_attributes::<DatapointSignalMetrics>(
                PrometheusScopeAttributes {
                    foo: "scope".to_string(),
                },
            );
        metrics
            .with(DatapointSignalAttributes {
                signal: SignalType::Logs,
                scope_foo: DatapointCollision::Value,
            })
            .events
            .add(7);
        reporter
            .report_measurement(&mut metrics)
            .expect("measurement metrics should report");

        while let Ok(snapshot) = receiver.try_recv() {
            registry.accumulate_metric_set_snapshot(
                snapshot.key(),
                snapshot.bucket(),
                snapshot.get_metrics(),
            );
        }

        let response = get_metrics(
            State(state),
            Query(MetricsQuery {
                format: Some(OutputFormat::JsonCompact),
                ..Default::default()
            }),
        )
        .await
        .expect("compact JSON metrics should render");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("compact JSON metrics body should collect");
        let metrics: api::CompactMetricsResponse = serde_json::from_slice(&body)
            .expect("compact JSON metrics response should deserialize");

        assert_eq!(metrics.metric_sets.len(), 1);
        assert_eq!(
            metrics.metric_sets[0].attributes.get("foo"),
            Some(&api::AttributeValue::String("scope".to_string()))
        );
        assert_eq!(
            metrics.metric_sets[0].data_point_attributes.get("signal"),
            Some(&api::AttributeValue::String("logs".to_string()))
        );
        assert_eq!(
            metrics.metric_sets[0]
                .data_point_attributes
                .get("otel.scope.foo"),
            Some(&api::AttributeValue::String("value".to_string()))
        );
    }

    #[test]
    fn test_render_target_info_typed_resource_attributes() {
        // Verifies the typed `AttributeValue` path: numerics, booleans,
        // and arrays are rendered through `to_string_value()` (Display
        // for scalars, bare JSON for arrays) into Prometheus label values.
        let mut attrs: HashMap<String, ResourceAttributeValue> = HashMap::new();
        let _ = attrs.insert(
            "service.name".into(),
            ResourceAttributeValue::String("svc".into()),
        );
        let _ = attrs.insert(
            "service.instance.port".into(),
            ResourceAttributeValue::I64(4317),
        );
        let _ = attrs.insert(
            "deployment.staging".into(),
            ResourceAttributeValue::Bool(true),
        );
        let _ = attrs.insert(
            "service.tags".into(),
            ResourceAttributeValue::Array(
                otel_arrow_dfe_config::pipeline::telemetry::AttributeValueArray::String(vec![
                    "edge".into(),
                    "us-west".into(),
                ]),
            ),
        );

        let out = render_target_info(&attrs);
        assert!(out.contains("# HELP target_info Target metadata"));
        assert!(out.contains("# TYPE target_info gauge"));
        assert!(
            out.contains(r#"service_name="svc""#),
            "missing service_name. Output:\n{out}"
        );
        assert!(
            out.contains(r#"service_instance_port="4317""#),
            "i64 should render as decimal. Output:\n{out}"
        );
        assert!(
            out.contains(r#"deployment_staging="true""#),
            "bool should render as `true`/`false`. Output:\n{out}"
        );
        // JSON array escaping: the inner `"` must be escaped per Prometheus
        // label-value rules so the whole value parses as a single token.
        assert!(
            out.contains(r#"service_tags="[\"edge\",\"us-west\"]""#),
            "array should render as bare JSON with escaped quotes. Output:\n{out}"
        );
    }

    /// Scenario: a metric set with scope and resource attributes is rendered as Prometheus text.
    /// Guarantees: translated metric names, metadata, values, and labels follow OTel rules.
    #[test]
    fn test_format_prometheus_text_e2e_otel_compliance() {
        let registry = TelemetryRegistryHandle::new();

        // Register a metric set with attributes
        let metric_set = registry.register_metric_set::<E2eMetricSet>(E2eAttributeSet {
            values: vec![AttributeValue::String("GET".to_string())],
        });

        // Accumulate some metric values
        registry.accumulate_metric_set_snapshot(
            metric_set.metric_set_key(),
            0,
            &[
                MetricValue::U64(42),   // http_requests counter
                MetricValue::F64(1.25), // http_request_duration counter (seconds)
                MetricValue::U64(1024), // memory_usage gauge (bytes)
            ],
        );

        // Format with resource attributes for target_info
        let mut resource_attrs = HashMap::new();
        let _ = resource_attrs.insert(
            "service.name".to_string(),
            ResourceAttributeValue::String("my-service".to_string()),
        );
        let _ = resource_attrs.insert(
            "service.instance.id".to_string(),
            ResourceAttributeValue::String("host1:8080".to_string()),
        );

        let target_info = render_target_info(&resource_attrs);
        let output = format_prometheus_text(&registry, false, Some(1000), &target_info);

        // --- Validate target_info metric ---
        assert!(
            output.contains("# HELP target_info Target metadata\n"),
            "missing target_info HELP"
        );
        assert!(
            output.contains("# TYPE target_info gauge\n"),
            "missing target_info TYPE"
        );
        // target_info labels: order is unspecified (HashMap iteration).
        assert!(
            line_has_labels(
                &output,
                "target_info{",
                "} 1",
                &[
                    "service_instance_id=\"host1:8080\"",
                    "service_name=\"my-service\"",
                ],
            ),
            "target_info should carry both resource-derived labels. Output:\n{output}"
        );

        // --- Validate counter with _total suffix (dimensionless unit "1") ---
        assert!(
            output.contains("# HELP http_server_http_requests_total Total HTTP requests\n"),
            "counter should get _total suffix. Output:\n{output}"
        );
        assert!(
            output.contains("# TYPE http_server_http_requests_total counter\n"),
            "counter TYPE should be counter"
        );
        assert!(
            line_has_labels(
                &output,
                "http_server_http_requests_total{",
                "} 42 1000",
                &[
                    r#"otel_scope_name="http_attrs""#,
                    r#"otel_scope_http_method="GET""#,
                ],
            ),
            "counter should have otel_scope_name and (omitted-when-empty) otel_scope_version labels. Output:\n{output}"
        );
        // No UNIT metadata for dimensionless "1"
        assert!(
            !output.contains("# UNIT http_server_http_requests_total"),
            "dimensionless counter should not have UNIT"
        );

        // --- Validate counter with unit suffix ---
        assert!(
            output.contains(
                "# HELP http_server_http_request_duration_seconds_total Total request duration\n"
            ),
            "counter with unit 's' should get _seconds_total suffix. Output:\n{output}"
        );
        assert!(
            output.contains("# UNIT http_server_http_request_duration_seconds_total seconds\n"),
            "should emit UNIT metadata for seconds"
        );
        assert!(
            output.contains("# TYPE http_server_http_request_duration_seconds_total counter\n"),
            "TYPE should be counter"
        );
        assert!(
            line_has_labels(
                &output,
                "http_server_http_request_duration_seconds_total{",
                "} 1.25 1000",
                &[
                    r#"otel_scope_name="http_attrs""#,
                    r#"otel_scope_http_method="GET""#,
                ],
            ),
            "should have correct value with labels. Output:\n{output}"
        );

        // --- Validate gauge with unit suffix ---
        assert!(
            output.contains("# HELP http_server_memory_usage_bytes Current memory usage\n"),
            "gauge with unit 'By' should get _bytes suffix. Output:\n{output}"
        );
        assert!(
            output.contains("# UNIT http_server_memory_usage_bytes bytes\n"),
            "should emit UNIT metadata for bytes"
        );
        assert!(
            output.contains("# TYPE http_server_memory_usage_bytes gauge\n"),
            "TYPE should be gauge"
        );
        assert!(
            line_has_labels(
                &output,
                "http_server_memory_usage_bytes{",
                "} 1024 1000",
                &[
                    r#"otel_scope_name="http_attrs""#,
                    r#"otel_scope_http_method="GET""#,
                ],
            ),
            "gauge should have correct value. Output:\n{output}"
        );

        // --- Validate labels ---
        assert!(!output.contains("set=\""), "should not use old 'set' label");
        assert!(
            output.contains("otel_scope_name=\"http_attrs\""),
            "should use otel_scope_name label"
        );
        assert!(
            !output.contains("otel_scope_version"),
            "otel_scope_version label should be omitted when empty"
        );

        // --- Validate no double _total suffix ---
        assert!(
            !output.contains("_total_total"),
            "should not double-add _total suffix"
        );
    }

    /// Verifies that multi-entity metrics are emitted as contiguous groups
    /// per the Prometheus exposition format spec: all samples for a given
    /// metric name must appear together, preceded by at most one HELP/TYPE.
    #[test]
    fn test_format_prometheus_text_multi_entity_contiguous_grouping() {
        let registry = TelemetryRegistryHandle::new();

        // Register two entities sharing the same metric set (simulates
        // multiple pipeline-thread cores).
        let ms1 = registry.register_metric_set::<E2eMetricSet>(E2eAttributeSet {
            values: vec![AttributeValue::String("core_0".to_string())],
        });
        let ms2 = registry.register_metric_set::<E2eMetricSet>(E2eAttributeSet {
            values: vec![AttributeValue::String("core_1".to_string())],
        });

        registry.accumulate_metric_set_snapshot(
            ms1.metric_set_key(),
            0,
            &[
                MetricValue::U64(100),
                MetricValue::F64(1.0),
                MetricValue::U64(512),
            ],
        );
        registry.accumulate_metric_set_snapshot(
            ms2.metric_set_key(),
            0,
            &[
                MetricValue::U64(200),
                MetricValue::F64(2.0),
                MetricValue::U64(1024),
            ],
        );

        let output = format_prometheus_text(&registry, false, None, "");

        // For each metric name, verify:
        // 1. Exactly one HELP and one TYPE directive exists
        // 2. All sample lines appear contiguously after the TYPE directive
        for metric_name in [
            "http_server_http_requests_total",
            "http_server_http_request_duration_seconds_total",
            "http_server_memory_usage_bytes",
        ] {
            let help_count = output.matches(&format!("# HELP {metric_name} ")).count();
            let type_count = output.matches(&format!("# TYPE {metric_name} ")).count();
            assert_eq!(
                help_count, 1,
                "expected exactly one HELP for {metric_name}, got {help_count}.\nOutput:\n{output}"
            );
            assert_eq!(
                type_count, 1,
                "expected exactly one TYPE for {metric_name}, got {type_count}.\nOutput:\n{output}"
            );

            // Verify contiguity: collect line indices for this metric's
            // samples and directives; they must form a contiguous block.
            let lines: Vec<(usize, &str)> = output
                .lines()
                .enumerate()
                .filter(|(_, l)| {
                    l.starts_with(&format!("{metric_name}{{"))
                        || l.starts_with(&format!("{metric_name} "))
                        || l.starts_with(&format!("# HELP {metric_name} "))
                        || l.starts_with(&format!("# UNIT {metric_name} "))
                        || l.starts_with(&format!("# TYPE {metric_name} "))
                })
                .collect();
            assert!(
                lines.len() >= 3,
                "expected at least 3 lines (HELP, TYPE, 2 samples) for {metric_name}, got {}.\nOutput:\n{output}",
                lines.len()
            );
            // Check that line indices are contiguous (no gaps).
            for window in lines.windows(2) {
                assert_eq!(
                    window[1].0,
                    window[0].0 + 1,
                    "lines for {metric_name} are not contiguous: line {} '{}' and line {} '{}' have a gap.\nOutput:\n{output}",
                    window[0].0,
                    window[0].1,
                    window[1].0,
                    window[1].1
                );
            }
        }

        // Both core_0 and core_1 samples should be present
        assert!(
            output.contains("core_0") && output.contains("core_1"),
            "output should contain samples from both entities.\nOutput:\n{output}"
        );
    }

    #[attribute_set(scope, name = "test.line_protocol.scope")]
    #[derive(Debug, Clone)]
    struct LineProtocolAuthScopeAttributes {
        #[attribute_key = "pipeline_extension.id"]
        extension_id: String,
    }

    #[attribute_set(item, registration)]
    #[derive(Debug, Clone)]
    struct LineProtocolAuthRegistrationAttributes {
        #[attribute_key = "extension.type"]
        extension_type: String,
    }

    #[derive(Debug, Clone, Copy, AttributeEnum)]
    enum LineProtocolAuthOutcome {
        Success,
        Failure,
    }

    #[attribute_set(item, measurement)]
    #[derive(Debug, Clone, Copy)]
    struct LineProtocolAuthOutcomeAttributes {
        #[attribute_key = "outcome"]
        outcome: LineProtocolAuthOutcome,
    }

    #[metric_set(
        name = "extension.auth",
        registration_attributes = LineProtocolAuthRegistrationAttributes,
        measurement_attributes = LineProtocolAuthOutcomeAttributes
    )]
    #[derive(Debug, Default, Clone)]
    struct LineProtocolAuthMetrics {
        #[metric(unit = "{acquisition}")]
        acquisitions: Counter<u64>,
    }

    // Ensures ?format=line_protocol preserves both registration and measurement item tags across scrapes.
    #[tokio::test]
    async fn metrics_handler_line_protocol_preserves_measurement_item_attributes() {
        let state = test_app_state();
        let registry = state.metrics_registry.clone();
        let (receiver, mut reporter) = MetricsReporter::create_new_and_receiver(2);
        let mut metrics = registry
            .register_metric_set_with_registration_and_measurement_attributes::<LineProtocolAuthMetrics>(
                LineProtocolAuthScopeAttributes {
                    extension_id: "primary_auth".to_string(),
                },
                &LineProtocolAuthRegistrationAttributes {
                    extension_type: "urn:otel:extension:test_auth".to_string(),
                },
            );
        metrics
            .with(LineProtocolAuthOutcomeAttributes {
                outcome: LineProtocolAuthOutcome::Success,
            })
            .acquisitions
            .add(2);
        metrics
            .with(LineProtocolAuthOutcomeAttributes {
                outcome: LineProtocolAuthOutcome::Failure,
            })
            .acquisitions
            .add(1);
        reporter
            .report_measurement(&mut metrics)
            .expect("measurement metrics should report");

        while let Ok(snapshot) = receiver.try_recv() {
            registry.accumulate_metric_set_snapshot(
                snapshot.key(),
                snapshot.bucket(),
                snapshot.get_metrics(),
            );
        }

        let assert_scrape = |body_str: &str| {
            let lines: Vec<&str> = body_str
                .lines()
                .filter(|line| line.starts_with("extension.auth,"))
                .collect();
            assert_eq!(
                lines.len(),
                2,
                "expected two extension.auth points:\n{body_str}"
            );

            let success_line = lines
                .iter()
                .find(|line| line.contains("outcome=success"))
                .copied()
                .unwrap_or_else(|| panic!("missing outcome=success line:\n{body_str}"));
            let failure_line = lines
                .iter()
                .find(|line| line.contains("outcome=failure"))
                .copied()
                .unwrap_or_else(|| panic!("missing outcome=failure line:\n{body_str}"));

            for line in [success_line, failure_line] {
                assert!(
                    line.contains("pipeline_extension.id=primary_auth"),
                    "missing pipeline_extension.id scope tag on line:\n{line}"
                );
                assert!(
                    line.contains("extension.type=urn:otel:extension:test_auth"),
                    "missing extension.type tag on line:\n{line}"
                );
            }
            assert!(
                success_line.contains("acquisitions=2i"),
                "expected acquisitions=2i on success line:\n{success_line}"
            );
            assert!(
                failure_line.contains("acquisitions=1i"),
                "expected acquisitions=1i on failure line:\n{failure_line}"
            );
            assert_ne!(
                success_line.split_once(' ').expect("lp tags/fields").0,
                failure_line.split_once(' ').expect("lp tags/fields").0,
                "measurement buckets must produce distinct tag sets:\n{body_str}"
            );
        };

        // Non-reset scrape must preserve both item-level points.
        let non_reset_resp = get_metrics(
            State(state.clone()),
            Query(MetricsQuery {
                format: Some(OutputFormat::LineProtocol),
                reset: false,
                ..Default::default()
            }),
        )
        .await
        .expect("line protocol non-reset scrape should render");
        let non_reset_body = to_bytes(non_reset_resp.into_body(), usize::MAX)
            .await
            .expect("line protocol non-reset body should collect");
        assert_scrape(
            std::str::from_utf8(&non_reset_body).expect("line protocol body should be utf-8"),
        );

        // Reset scrape must also use item-aware visitor and reset counters afterward.
        let reset_resp = get_metrics(
            State(state.clone()),
            Query(MetricsQuery {
                format: Some(OutputFormat::LineProtocol),
                reset: true,
                ..Default::default()
            }),
        )
        .await
        .expect("line protocol reset scrape should render");
        let reset_body = to_bytes(reset_resp.into_body(), usize::MAX)
            .await
            .expect("line protocol reset body should collect");
        assert_scrape(
            std::str::from_utf8(&reset_body).expect("line protocol body should be utf-8"),
        );

        let after_reset_resp = get_metrics(
            State(state),
            Query(MetricsQuery {
                format: Some(OutputFormat::LineProtocol),
                reset: false,
                ..Default::default()
            }),
        )
        .await
        .expect("line protocol post-reset scrape should render");
        let after_reset_body = to_bytes(after_reset_resp.into_body(), usize::MAX)
            .await
            .expect("line protocol post-reset body should collect");
        let after_reset_str =
            std::str::from_utf8(&after_reset_body).expect("line protocol body should be utf-8");
        assert!(
            !after_reset_str
                .lines()
                .any(|line| line.starts_with("extension.auth")),
            "reset scrape should clear zeroed counters:\n{after_reset_str}"
        );
    }

    #[attribute_set(scope, name = "test.lp.collision.scope")]
    #[derive(Debug, Clone)]
    struct LineProtocolCollisionScopeAttributes {
        #[attribute_key = "shared.key"]
        shared_key: String,
    }

    #[attribute_set(scope, name = "test.lp.collision.nested_scope")]
    #[derive(Debug, Clone)]
    struct LineProtocolPrefixedCollisionScopeAttributes {
        #[attribute_key = "shared.key"]
        shared_key: String,
        #[attribute_key = "otel_scope_shared.key"]
        otel_scope_shared_key: String,
    }

    #[derive(Debug, Clone, Copy, AttributeEnum)]
    enum LineProtocolCollisionValue {
        Same,
        #[allow(dead_code)]
        Other,
    }

    #[attribute_set(item, measurement)]
    #[derive(Debug, Clone, Copy)]
    struct LineProtocolCollisionItemAttributes {
        #[attribute_key = "shared.key"]
        shared_key: LineProtocolCollisionValue,
    }

    #[metric_set(
        name = "test.lp.collision",
        measurement_attributes = LineProtocolCollisionItemAttributes
    )]
    #[derive(Debug, Default, Clone)]
    struct LineProtocolCollisionMetrics {
        #[metric(unit = "{item}")]
        count: Counter<u64>,
    }

    #[tokio::test]
    async fn metrics_handler_line_protocol_preserves_colliding_scope_and_item_attributes() {
        let state = test_app_state();
        let registry = state.metrics_registry.clone();
        let (receiver, mut reporter) = MetricsReporter::create_new_and_receiver(4);

        let mut metrics_a = registry
            .register_metric_set_with_measurement_attributes::<LineProtocolCollisionMetrics>(
                LineProtocolCollisionScopeAttributes {
                    shared_key: "A".to_string(),
                },
            );
        metrics_a
            .with(LineProtocolCollisionItemAttributes {
                shared_key: LineProtocolCollisionValue::Same,
            })
            .count
            .add(2);

        let mut metrics_b = registry
            .register_metric_set_with_measurement_attributes::<LineProtocolCollisionMetrics>(
                LineProtocolCollisionScopeAttributes {
                    shared_key: "B".to_string(),
                },
            );
        metrics_b
            .with(LineProtocolCollisionItemAttributes {
                shared_key: LineProtocolCollisionValue::Same,
            })
            .count
            .add(3);

        reporter
            .report_measurement(&mut metrics_a)
            .expect("metrics_a should report");
        reporter
            .report_measurement(&mut metrics_b)
            .expect("metrics_b should report");

        while let Ok(snapshot) = receiver.try_recv() {
            registry.accumulate_metric_set_snapshot(
                snapshot.key(),
                snapshot.bucket(),
                snapshot.get_metrics(),
            );
        }

        let assert_distinct = |body_str: &str| {
            let lines: Vec<&str> = body_str
                .lines()
                .filter(|line| line.starts_with("test.lp.collision,"))
                .collect();
            assert_eq!(
                lines.len(),
                2,
                "expected two colliding-key series:\n{body_str}"
            );

            let line_a = lines
                .iter()
                .find(|line| line.contains("otel_scope_shared.key=A"))
                .copied()
                .unwrap_or_else(|| panic!("missing scope A line:\n{body_str}"));
            let line_b = lines
                .iter()
                .find(|line| line.contains("otel_scope_shared.key=B"))
                .copied()
                .unwrap_or_else(|| panic!("missing scope B line:\n{body_str}"));

            assert!(
                line_a.contains(",shared.key=same") && line_a.contains("count=2i"),
                "unexpected series A line:\n{line_a}"
            );
            assert!(
                line_b.contains(",shared.key=same") && line_b.contains("count=3i"),
                "unexpected series B line:\n{line_b}"
            );
            assert_ne!(
                line_a.split_once(' ').expect("lp tags/fields").0,
                line_b.split_once(' ').expect("lp tags/fields").0,
                "colliding scope/item keys must produce distinct tag sets:\n{body_str}"
            );
        };

        for reset in [false, true] {
            let resp = get_metrics(
                State(state.clone()),
                Query(MetricsQuery {
                    format: Some(OutputFormat::LineProtocol),
                    reset,
                    ..Default::default()
                }),
            )
            .await
            .expect("line protocol scrape should render");
            let body = to_bytes(resp.into_body(), usize::MAX)
                .await
                .expect("line protocol body should collect");
            assert_distinct(
                std::str::from_utf8(&body).expect("line protocol body should be utf-8"),
            );
        }
    }

    #[test]
    fn format_line_protocol_disambiguates_existing_otel_scope_tag_on_collision() {
        let registry = TelemetryRegistryHandle::new();
        let (receiver, mut reporter) = MetricsReporter::create_new_and_receiver(2);

        let mut metrics = registry
            .register_metric_set_with_measurement_attributes::<LineProtocolCollisionMetrics>(
                LineProtocolPrefixedCollisionScopeAttributes {
                    shared_key: "A".to_string(),
                    otel_scope_shared_key: "preexisting".to_string(),
                },
            );
        metrics
            .with(LineProtocolCollisionItemAttributes {
                shared_key: LineProtocolCollisionValue::Same,
            })
            .count
            .add(4);

        reporter
            .report_measurement(&mut metrics)
            .expect("metrics should report");
        while let Ok(snapshot) = receiver.try_recv() {
            registry.accumulate_metric_set_snapshot(
                snapshot.key(),
                snapshot.bucket(),
                snapshot.get_metrics(),
            );
        }

        let output = format_line_protocol(&registry, false, Some(1000));
        let line = output
            .lines()
            .find(|l| l.starts_with("test.lp.collision,"))
            .unwrap_or_else(|| panic!("missing collision line:\n{output}"));

        assert!(
            line.contains("otel_scope_shared.key_2=A"),
            "expected suffixed scope tag for colliding key:\n{line}"
        );
        assert!(
            line.contains("otel_scope_shared.key=preexisting"),
            "expected existing otel_scope_ scope tag preserved:\n{line}"
        );
        assert!(
            line.contains(",shared.key=same"),
            "expected item tag preserved:\n{line}"
        );
        assert!(
            line.contains("count=4i"),
            "expected counter field preserved:\n{line}"
        );
    }
}
