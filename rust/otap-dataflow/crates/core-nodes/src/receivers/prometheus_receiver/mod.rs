// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Prometheus scrape receiver backed by `prometheus_scrape_manager::scrape::ScrapeManager`.
//!
//! Scrapes configured HTTP `/metrics` endpoints (static URLs and optional headless DNS service
//! endpoints) in a one-core source pipeline using bounded body/decoder pools and cooperative
//! decoding into OTAP Arrow record batches without intermediate protobuf materialization.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = PROMETHEUS_RECEIVER_URN,
    target = "otel.receiver.prometheus",
);

use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_channel::error::SendError;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_engine::MessageSourceLocalEffectHandlerExtension;
use otel_arrow_dfe_engine::ReceiverFactory;
use otel_arrow_dfe_engine::config::ReceiverConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::control::NodeControlMsg;
use otel_arrow_dfe_engine::error::{Error, ReceiverErrorKind, TypedError};
use otel_arrow_dfe_engine::local::receiver as local;
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_otap::OTAP_RECEIVER_FACTORIES;
use otel_arrow_dfe_otap::pdata::{Context, OtapPdata};
use otel_arrow_dfe_pdata::otap::transform::{
    AttributesTransform, LiteralValue, UpsertTransform, apply_attribute_transform,
};
use otel_arrow_dfe_pdata::otap::{Metrics, OtapArrowRecords, OtapBatchStore};
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_telemetry::instrument::{Counter, Mmsc};
use otel_arrow_dfe_telemetry::metrics::{MetricSet, MetricSetSnapshot};
use otel_arrow_dfe_telemetry_macros::metric_set;
use prometheus_expfmt::arrow::OtapMetricRecords;
use prometheus_expfmt::format::{
    DEFAULT_SCRAPE_PROTOCOLS, EscapingScheme, ResolvedScrapeFormat, ScrapeFormatWarning,
    ScrapeProtocol, accept_header, resolve_scrape_format,
};
use prometheus_scrape_manager::scrape::{
    ArrowScrapeSink, BodyBufferPool, FetchedScrape, ScrapeConfig, ScrapeControl, ScrapeError,
    ScrapeManager, ScrapeReport, ScrapeTarget, TargetFetcher, format_scrape_timeout_seconds,
};
use reqwest::Url;
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE, HeaderMap, HeaderValue,
};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant as StdInstant, SystemTime, UNIX_EPOCH};
use tokio::net::lookup_host;
use tokio::time::{Instant, sleep_until};

mod config;

pub use config::Config;
use config::{build_scrape_config, normalize_target_url, validate_config};

/// The URN for the Prometheus scrape receiver.
pub const PROMETHEUS_RECEIVER_URN: &str = "urn:otel:receiver:prometheus";

/// Telemetry metrics for the Prometheus scrape receiver.
#[metric_set(name = "receiver.prometheus")]
#[derive(Debug, Default, Clone)]
pub struct PrometheusReceiverMetrics {
    /// Number of target scrapes started.
    #[metric(unit = "{scrape}")]
    pub scrapes_started: Counter<u64>,
    /// Number of target scrapes that succeeded.
    #[metric(unit = "{scrape}")]
    pub scrapes_completed: Counter<u64>,
    /// Number of target scrapes that failed HTTP fetch or exposition decoding.
    #[metric(unit = "{scrape}")]
    pub scrapes_failed: Counter<u64>,
    /// Total number of metric data points decoded across all scrapes.
    #[metric(unit = "{data_point}")]
    pub data_points_decoded: Counter<u64>,
    /// Number of OTAP batches sent downstream.
    #[metric(unit = "{batch}")]
    pub batches_sent: Counter<u64>,
    /// Number of downstream send failures.
    #[metric(unit = "{error}")]
    pub send_failures: Counter<u64>,
    /// Per-target wall-clock scrape + decode duration.
    #[metric(unit = "ns")]
    pub scrape_duration_ns: Mmsc,
}

// TODO(bwplotka): Replace static and DNS target resolution with scrape.rs discovery once
// https://github.com/prometheus/scrape.rs/issues/36 lands.
/// Discovers and resolves configured static and DNS scrape target URLs.
///
/// Kept separate from [`ScrapeManager`] so future shared work coordination can supply per-core
/// receiver instances with assigned targets while reusing the local scrape and decode path.
struct TargetDiscovery {
    static_urls: Vec<Url>,
    dns_sd_targets: Vec<String>,
    metrics_path: String,
}

impl TargetDiscovery {
    fn from_config(config: &Config) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let mut static_urls = Vec::with_capacity(config.targets.len());
        for target in &config.targets {
            static_urls.push(normalize_target_url(target, &config.metrics_path)?);
        }
        Ok(Self {
            static_urls,
            dns_sd_targets: config.dns_sd_targets.clone(),
            metrics_path: config.metrics_path.clone(),
        })
    }

    async fn resolve_targets(&self) -> Vec<Url> {
        let mut all_urls =
            Vec::with_capacity(self.static_urls.len() + self.dns_sd_targets.len() * 4);
        all_urls.extend(self.static_urls.iter().cloned());

        for dns_target in &self.dns_sd_targets {
            match lookup_host(dns_target.as_str()).await {
                Ok(addrs) => {
                    let mut sorted_addrs: Vec<_> = addrs.collect();
                    sorted_addrs.sort_unstable();
                    sorted_addrs.dedup();
                    for addr in sorted_addrs {
                        if let Ok(url) = Url::parse(&format!("http://{addr}{}", self.metrics_path))
                        {
                            all_urls.push(url);
                        }
                    }
                }
                Err(err) => {
                    otel_warn!(
                        "prometheus_receiver.dns_lookup_failed",
                        target = dns_target.as_str(),
                        error = err.to_string(),
                        message = "failed to resolve dns_sd_targets entry"
                    );
                }
            }
        }

        all_urls
    }
}

/// Prometheus scrape receiver.
pub struct PrometheusReceiver {
    config: Config,
    discovery: TargetDiscovery,
    metrics: Option<MetricSet<PrometheusReceiverMetrics>>,
}

#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Receiver)]
#[distributed_slice(OTAP_RECEIVER_FACTORIES)]
/// Declares the Prometheus scrape receiver as a local receiver factory.
pub static PROMETHEUS_RECEIVER: ReceiverFactory<OtapPdata> = ReceiverFactory {
    name: PROMETHEUS_RECEIVER_URN,
    create:
        |pipeline: PipelineContext,
         node: NodeId,
         node_config: Arc<NodeUserConfig>,
         receiver_config: &ReceiverConfig,
         _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities| {
            create_prometheus_receiver(pipeline, node, node_config, receiver_config)
        },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
    validate_config: validate_prometheus_config,
};

fn create_prometheus_receiver(
    pipeline: PipelineContext,
    node: NodeId,
    node_config: Arc<NodeUserConfig>,
    receiver_config: &ReceiverConfig,
) -> Result<ReceiverWrapper<OtapPdata>, otel_arrow_dfe_config::error::Error> {
    if pipeline.num_cores() > 1 {
        // See https://github.com/open-telemetry/otel-arrow/issues/4001
        return Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig {
            error: "prometheus receiver must run in a one-core source pipeline; use \
                receiver:prometheus -> exporter:topic and fan out downstream"
                .to_owned(),
        });
    }
    let mut receiver = PrometheusReceiver::from_config(&node_config.config)?;
    receiver.metrics = Some(PrometheusReceiverMetrics::register(&pipeline));
    Ok(ReceiverWrapper::local(
        receiver,
        node,
        node_config,
        receiver_config,
    ))
}

fn validate_prometheus_config(config: &Value) -> Result<(), otel_arrow_dfe_config::error::Error> {
    let parsed: Config = serde_json::from_value(config.clone()).map_err(|err| {
        otel_arrow_dfe_config::error::Error::InvalidUserConfig {
            error: err.to_string(),
        }
    })?;
    validate_config(&parsed)
}

impl PrometheusReceiver {
    /// Creates a new `PrometheusReceiver`.
    pub fn new(config: Config) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        validate_config(&config)?;
        let discovery = TargetDiscovery::from_config(&config)?;
        Ok(Self {
            config,
            discovery,
            metrics: None,
        })
    }

    /// Creates a `PrometheusReceiver` from a raw JSON configuration value.
    pub fn from_config(config: &Value) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let parsed: Config = serde_json::from_value(config.clone()).map_err(|err| {
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: err.to_string(),
            }
        })?;
        Self::new(parsed)
    }
}

struct ScrapeAttemptState {
    started: StdInstant,
    fetch_logged_error: bool,
    admitted: bool,
    send_failed: bool,
    dropped_for_drain: bool,
}

impl Default for ScrapeAttemptState {
    fn default() -> Self {
        Self {
            started: StdInstant::now(),
            fetch_logged_error: false,
            admitted: false,
            send_failed: false,
            dropped_for_drain: false,
        }
    }
}

struct SharedReceiverState {
    metrics: Option<MetricSet<PrometheusReceiverMetrics>>,
    attempts: HashMap<Url, ScrapeAttemptState>,
    admitted_scrapes: usize,
    drain_deadline: Option<StdInstant>,
}

const SCRAPE_TIMEOUT_HEADER: &str = "X-Prometheus-Scrape-Timeout-Seconds";

fn current_timestamp_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|dur| i64::try_from(dur.as_millis()).ok())
        .unwrap_or(0)
}

fn terminal_state(
    deadline: StdInstant,
    metrics: &Option<MetricSet<PrometheusReceiverMetrics>>,
) -> TerminalState {
    if let Some(metrics) = metrics {
        TerminalState::new(deadline, [metrics.snapshot()])
    } else {
        TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, [])
    }
}

/// Resolves the HTTP `Accept` header value advertised during scrapes.
pub(crate) fn build_accept_header(enable_open_metrics: bool) -> String {
    let protocols: &[ScrapeProtocol] = if enable_open_metrics {
        DEFAULT_SCRAPE_PROTOCOLS
    } else {
        &[
            ScrapeProtocol::PrometheusText1_0_0,
            ScrapeProtocol::PrometheusText0_0_4,
        ]
    };
    accept_header(protocols, EscapingScheme::AllowUtf8)
}

/// Maps a [`ScrapeFormatWarning`] to a bounded, low-cardinality category so fallback telemetry
/// never logs raw `Content-Type` header values returned by scrape targets.
fn scrape_format_warning_category(warning: &ScrapeFormatWarning) -> &'static str {
    match warning {
        ScrapeFormatWarning::BlankContentType { .. } => "blank_content_type",
        ScrapeFormatWarning::UnparsableContentType { .. } => "unparsable_content_type",
        ScrapeFormatWarning::OpenMetrics2Disabled { .. } => "openmetrics2_disabled",
        ScrapeFormatWarning::UnsupportedContentType { .. } => "unsupported_content_type",
        _ => "unknown",
    }
}

/// Determines the exposition [`prometheus_expfmt::format::Format`] from an HTTP `Content-Type`
/// header using scraper-side resolution, falling back to Prometheus text `0.0.4` with a warning
/// when missing or unsupported.
pub(crate) fn resolve_response_format(content_type: Option<&str>) -> ResolvedScrapeFormat {
    // Fallback is always `Some(...)`, so `resolve_scrape_format` cannot return `Err`.
    resolve_scrape_format(
        content_type,
        Some(ScrapeProtocol::PrometheusText0_0_4),
        true,
    )
    .expect("resolve_scrape_format with fallback protocol never fails")
}

// TODO(bwplotka): Construct OtapArrowRecords::Metrics through otel-arrow-dfe-pdata-views
// MetricsView once https://github.com/prometheus/scrape.rs/issues/28 lands.
/// Converts a decoded [`OtapMetricRecords`] batch into [`OtapArrowRecords::Metrics`].
///
/// When `honor_timestamps` is `false`, sample timestamps on metric data point tables are
/// overwritten with `scrape_timestamp_ms` so endpoint-provided timestamps are ignored.
#[cfg(test)]
pub(crate) fn records_to_otap(
    records: &OtapMetricRecords,
    honor_timestamps: bool,
    scrape_timestamp_ms: i64,
) -> Result<OtapArrowRecords, otel_arrow_dfe_pdata::error::Error> {
    records_to_otap_with_resource(records, honor_timestamps, scrape_timestamp_ms, None, None)
}

/// Converts a decoded [`OtapMetricRecords`] batch into [`OtapArrowRecords::Metrics`], optionally
/// populating missing cumulative `start_time_unix_nano` columns and target `ResourceAttrs`.
pub(crate) fn records_to_otap_with_resource(
    records: &OtapMetricRecords,
    honor_timestamps: bool,
    scrape_timestamp_ms: i64,
    default_start_timestamp_ns: Option<i64>,
    resource_transform: Option<&AttributesTransform>,
) -> Result<OtapArrowRecords, otel_arrow_dfe_pdata::error::Error> {
    let mut store = Metrics::new();
    let scrape_timestamp_ns = scrape_timestamp_ms.saturating_mul(1_000_000);
    let univariate_batch =
        records.get(prometheus_expfmt::arrow::MetricPayloadType::UnivariateMetrics);
    for (payload_type, batch) in records.iter() {
        if let Ok(wire_type) = ArrowPayloadType::try_from(payload_type.as_i32()) {
            let mut batch = if !honor_timestamps && is_metric_data_point_table(wire_type) {
                // NOTE: `DecodeOptions::with_timestamp_ms` only populates untimestamped samples,
                // so `honor_timestamps: false` must replace the `time_unix_nano` column while
                // keeping `honor_timestamps: true` zero-allocation via `RecordBatch::clone`.
                override_time_unix_nano(batch, scrape_timestamp_ns)?
            } else {
                batch.clone()
            };
            if let Some(start_ts_ns) = default_start_timestamp_ns
                && is_metric_data_point_table(wire_type)
            {
                let clamped_start_ns =
                    start_ts_ns.min(scrape_timestamp_ns.saturating_sub(1_000_000));
                batch = ensure_cumulative_start_time_unix_nano(
                    wire_type,
                    &batch,
                    univariate_batch,
                    clamped_start_ns,
                )?;
            }
            store.set(wire_type, batch)?;
        }
    }
    let mut otap = OtapArrowRecords::Metrics(store);
    if let Some(transform) = resource_transform {
        let _ = apply_attribute_transform(
            &mut otap,
            ArrowPayloadType::ResourceAttrs,
            transform,
            false,
        )?;
    }
    Ok(otap)
}

/// Extracts `<host>:<port>` (or `<host>`) from a scrape target URL for `service.instance.id`.
pub(crate) fn target_instance_id(target_url: &Url) -> String {
    match (target_url.host_str(), target_url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_owned(),
        _ => target_url.as_str().to_owned(),
    }
}

/// Builds an [`AttributesTransform`] that upserts `service.name` and `service.instance.id` on
/// scraped target batches.
pub(crate) fn build_target_resource_transform(
    job_name: &str,
    target_url: &Url,
) -> AttributesTransform {
    AttributesTransform::default().with_upsert(UpsertTransform::new(BTreeMap::from([
        (
            "service.name".into(),
            LiteralValue::Str(job_name.to_owned()),
        ),
        (
            "service.instance.id".into(),
            LiteralValue::Str(target_instance_id(target_url)),
        ),
    ])))
}

const fn is_metric_data_point_table(payload_type: ArrowPayloadType) -> bool {
    matches!(
        payload_type,
        ArrowPayloadType::NumberDataPoints
            | ArrowPayloadType::SummaryDataPoints
            | ArrowPayloadType::HistogramDataPoints
            | ArrowPayloadType::ExpHistogramDataPoints
    )
}

/// Populates `start_time_unix_nano` on cumulative metric data points when the exposition payload
/// omits `_created` timestamps (such as Prometheus text `0.0.4`).
fn ensure_cumulative_start_time_unix_nano(
    payload_type: ArrowPayloadType,
    batch: &arrow::record_batch::RecordBatch,
    univariate_batch: Option<&arrow::record_batch::RecordBatch>,
    start_timestamp_ns: i64,
) -> Result<arrow::record_batch::RecordBatch, otel_arrow_dfe_pdata::error::Error> {
    if batch.num_rows() == 0 {
        return Ok(batch.clone());
    }
    let schema = batch.schema();
    if schema
        .index_of(otel_arrow_dfe_pdata::schema::consts::START_TIME_UNIX_NANO)
        .is_ok()
    {
        return Ok(batch.clone());
    }
    let Ok(parent_idx) = schema.index_of(otel_arrow_dfe_pdata::schema::consts::PARENT_ID) else {
        return Ok(batch.clone());
    };
    let tz: Option<Arc<str>> = schema
        .index_of(otel_arrow_dfe_pdata::schema::consts::TIME_UNIX_NANO)
        .ok()
        .and_then(|idx| match schema.field(idx).data_type() {
            arrow::datatypes::DataType::Timestamp(arrow::datatypes::TimeUnit::Nanosecond, tz) => {
                tz.clone()
            }
            _ => None,
        })
        .or_else(|| Some("UTC".into()));

    let (start_col, nullable): (arrow::array::ArrayRef, bool) =
        if payload_type == ArrowPayloadType::NumberDataPoints {
            // MetricType::Sum == 2; Gauge == 1. Only cumulative Sum rows receive a start timestamp.
            let metric_types = univariate_batch
                .and_then(|ub| ub.column_by_name(otel_arrow_dfe_pdata::schema::consts::METRIC_TYPE))
                .and_then(|col| col.as_any().downcast_ref::<arrow::array::UInt8Array>());
            let parent_ids = batch
                .column(parent_idx)
                .as_any()
                .downcast_ref::<arrow::array::UInt16Array>();
            if let (Some(metric_types), Some(parent_ids)) = (metric_types, parent_ids) {
                let mut any_sum = false;
                let mut all_sum = true;
                for i in 0..parent_ids.len() {
                    let pid = parent_ids.value(i) as usize;
                    let is_sum = pid < metric_types.len() && metric_types.value(pid) == 2;
                    any_sum |= is_sum;
                    all_sum &= is_sum;
                }
                if !any_sum {
                    return Ok(batch.clone());
                }
                if all_sum {
                    let mut arr = arrow::array::TimestampNanosecondArray::from_value(
                        start_timestamp_ns,
                        batch.num_rows(),
                    );
                    if let Some(ref tz) = tz {
                        arr = arr.with_timezone(Arc::clone(tz));
                    }
                    (Arc::new(arr), false)
                } else {
                    let mut arr: arrow::array::TimestampNanosecondArray = (0..parent_ids.len())
                        .map(|i| {
                            let pid = parent_ids.value(i) as usize;
                            (pid < metric_types.len() && metric_types.value(pid) == 2)
                                .then_some(start_timestamp_ns)
                        })
                        .collect();
                    if let Some(ref tz) = tz {
                        arr = arr.with_timezone(Arc::clone(tz));
                    }
                    (Arc::new(arr), true)
                }
            } else {
                return Ok(batch.clone());
            }
        } else {
            let mut arr = arrow::array::TimestampNanosecondArray::from_value(
                start_timestamp_ns,
                batch.num_rows(),
            );
            if let Some(ref tz) = tz {
                arr = arr.with_timezone(Arc::clone(tz));
            }
            (Arc::new(arr), false)
        };

    let insert_idx = parent_idx + 1;
    let mut fields: Vec<arrow::datatypes::FieldRef> = schema.fields().iter().cloned().collect();
    fields.insert(
        insert_idx,
        Arc::new(arrow::datatypes::Field::new(
            otel_arrow_dfe_pdata::schema::consts::START_TIME_UNIX_NANO,
            arrow::datatypes::DataType::Timestamp(arrow::datatypes::TimeUnit::Nanosecond, tz),
            nullable,
        )),
    );
    let mut columns = batch.columns().to_vec();
    columns.insert(insert_idx, start_col);
    let new_schema = Arc::new(arrow::datatypes::Schema::new_with_metadata(
        fields,
        schema.metadata().clone(),
    ));
    arrow::record_batch::RecordBatch::try_new(new_schema, columns).map_err(|err| {
        otel_arrow_dfe_pdata::error::Error::UnexpectedRecordBatchState {
            reason: err.to_string(),
        }
    })
}

// TODO(bwplotka): Remove post-decode timestamp column replacement once
// DecodeOptions::with_honor_timestamps lands in https://github.com/prometheus/scrape.rs/issues/33.
fn override_time_unix_nano(
    batch: &arrow::record_batch::RecordBatch,
    scrape_timestamp_ns: i64,
) -> Result<arrow::record_batch::RecordBatch, otel_arrow_dfe_pdata::error::Error> {
    if batch.num_rows() == 0 {
        return Ok(batch.clone());
    }
    let schema = batch.schema();
    let Ok(col_idx) = schema.index_of(otel_arrow_dfe_pdata::schema::consts::TIME_UNIX_NANO) else {
        return Ok(batch.clone());
    };
    let tz = match schema.field(col_idx).data_type() {
        arrow::datatypes::DataType::Timestamp(arrow::datatypes::TimeUnit::Nanosecond, tz) => {
            tz.clone()
        }
        _ => None,
    };
    let mut ts_col =
        arrow::array::TimestampNanosecondArray::from_value(scrape_timestamp_ns, batch.num_rows());
    if let Some(tz) = tz {
        ts_col = ts_col.with_timezone(tz);
    }
    let mut columns = batch.columns().to_vec();
    columns[col_idx] = Arc::new(ts_col);
    arrow::record_batch::RecordBatch::try_new(schema, columns).map_err(|err| {
        otel_arrow_dfe_pdata::error::Error::UnexpectedRecordBatchState {
            reason: err.to_string(),
        }
    })
}

fn map_reqwest_error(err: reqwest::Error, timeout: Duration) -> ScrapeError {
    if err.is_timeout() {
        ScrapeError::TimedOut { timeout }
    } else {
        // Strip the full URL rather than only its password so usernames and query tokens never
        // leak into `http_error` or `body_error` logs; `target` already logs `target_instance_id`.
        ScrapeError::from(err.without_url())
    }
}

fn validate_identity_encoding(headers: &HeaderMap) -> Result<(), ScrapeError> {
    for raw_header in headers.get_all(CONTENT_ENCODING) {
        let Ok(raw_str) = raw_header.to_str() else {
            return Err(ScrapeError::UnsupportedEncoding {
                encoding: "non-ascii".to_owned(),
            });
        };
        for token in raw_str.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if !token.eq_ignore_ascii_case("identity") {
                let trimmed = raw_str.trim();
                let mut end = trimmed.len().min(64);
                while !trimmed.is_char_boundary(end) {
                    end -= 1;
                }
                return Err(ScrapeError::UnsupportedEncoding {
                    encoding: trimmed[..end].to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// Local HTTP [`TargetFetcher`] reusing `prometheus-scrape-manager`'s [`BodyBufferPool`] while
/// preserving `prometheus-expfmt` format negotiation, OpenMetrics 2.0 support, fallback warnings,
/// and typed semconv error events.
// TODO(bwplotka): Replace with `prometheus_scrape_manager::scrape::ReqwestFetcher` (which adds
// bounded streaming gzip decompression) once https://github.com/prometheus/scrape.rs/pull/124
// (plus an OpenMetrics 2.0 toggle) ships in a published `prometheus-scrape-manager` release.
struct OtelTargetFetcher {
    client: reqwest::Client,
    accept_header: HeaderValue,
    timeout_header: HeaderValue,
    scrape_timeout: Duration,
    max_body_bytes: usize,
    state: Rc<RefCell<SharedReceiverState>>,
}

impl OtelTargetFetcher {
    fn new(
        config: &Config,
        scrape_config: &ScrapeConfig,
        state: Rc<RefCell<SharedReceiverState>>,
        receiver_id: &NodeId,
    ) -> Result<Self, Error> {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let config_err = |msg: String| Error::ReceiverError {
            receiver: receiver_id.clone(),
            kind: ReceiverErrorKind::Configuration,
            error: msg,
            source_detail: String::new(),
        };
        // Disable automatic `reqwest` decompression even when workspace feature unification
        // enables `gzip`/`deflate`/`zstd`, preventing unpooled 128 MiB zstd window allocations
        // past `max_body_bytes` and keeping `wire_bytes` exact.
        let client = reqwest::Client::builder()
            .no_gzip()
            .no_brotli()
            .no_zstd()
            .no_deflate()
            .build()
            .map_err(|err| config_err(format!("failed to build HTTP scrape client: {err}")))?;
        let accept_header = HeaderValue::from_str(&build_accept_header(config.enable_open_metrics))
            .map_err(|err| config_err(format!("invalid Accept header: {err}")))?;
        let timeout_header =
            HeaderValue::from_str(&format_scrape_timeout_seconds(config.scrape_timeout))
                .map_err(|err| config_err(format!("invalid scrape timeout header: {err}")))?;
        Ok(Self {
            client,
            accept_header,
            timeout_header,
            scrape_timeout: config.scrape_timeout,
            max_body_bytes: scrape_config.max_body_bytes,
            state,
        })
    }

    fn record_fetch_error(&self, target_url: &Url) {
        let mut state = self.state.borrow_mut();
        state
            .attempts
            .entry(target_url.clone())
            .or_default()
            .fetch_logged_error = true;
    }

    fn fail_http_error(&self, target_url: &Url, target_id: &str, err: ScrapeError) -> ScrapeError {
        self.record_fetch_error(target_url);
        otel_warn!(
            "prometheus_receiver.http_error",
            target = target_id,
            error = err.to_string(),
            message = "HTTP scrape request failed"
        );
        err
    }

    fn fail_body_error(&self, target_url: &Url, target_id: &str, err: ScrapeError) -> ScrapeError {
        self.record_fetch_error(target_url);
        otel_warn!(
            "prometheus_receiver.body_error",
            target = target_id,
            error = err.to_string(),
            message = "failed to read scrape response body"
        );
        err
    }
}

impl TargetFetcher for OtelTargetFetcher {
    async fn fetch(
        &self,
        target: &ScrapeTarget,
        pool: &BodyBufferPool,
    ) -> Result<FetchedScrape, ScrapeError> {
        let target_url = target.url();
        let target_id = target_instance_id(target_url);
        let started = Instant::now();
        let scrape_timestamp_ms = current_timestamp_ms();
        let timeout = self.scrape_timeout;

        {
            let mut state = self.state.borrow_mut();
            if let Some(metrics) = state.metrics.as_mut() {
                metrics.scrapes_started.add(1);
            }
            let _ = state
                .attempts
                .insert(target_url.clone(), ScrapeAttemptState::default());
        }

        let req = self
            .client
            .get(target_url.clone())
            .header(ACCEPT, self.accept_header.clone())
            .header(ACCEPT_ENCODING, HeaderValue::from_static("identity"))
            .header(SCRAPE_TIMEOUT_HEADER, self.timeout_header.clone());

        let mut response = match tokio::time::timeout(timeout, req.send()).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(err)) => {
                let err = map_reqwest_error(err, timeout);
                return Err(self.fail_http_error(target_url, target_id.as_str(), err));
            }
            Err(_) => {
                return Err(self.fail_http_error(
                    target_url,
                    target_id.as_str(),
                    ScrapeError::TimedOut { timeout },
                ));
            }
        };

        if !response.status().is_success() {
            let status = response.status().as_u16();
            self.record_fetch_error(target_url);
            otel_warn!(
                "prometheus_receiver.bad_status",
                target = target_id.as_str(),
                status = status,
                message = "target returned non-2xx HTTP status"
            );
            return Err(ScrapeError::UnexpectedStatus { status });
        }

        if let Err(err) = validate_identity_encoding(response.headers()) {
            return Err(self.fail_body_error(target_url, target_id.as_str(), err));
        }

        let content_length = response.content_length();
        if self.max_body_bytes > 0
            && let Some(len) = content_length
            && len > u64::try_from(self.max_body_bytes).unwrap_or(u64::MAX)
        {
            return Err(self.fail_body_error(
                target_url,
                target_id.as_str(),
                ScrapeError::BodyTooLarge {
                    limit_bytes: self.max_body_bytes,
                },
            ));
        }

        let resolved = resolve_response_format(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|val| val.to_str().ok()),
        );
        if let Some(warning) = resolved.warning {
            otel_warn!(
                "prometheus_receiver.content_type_fallback",
                target = target_id.as_str(),
                warning = scrape_format_warning_category(&warning),
                message = "falling back to Prometheus text 0.0.4 after Content-Type warning"
            );
        }

        let header_elapsed = started.elapsed();
        let remaining = timeout.saturating_sub(header_elapsed);
        if remaining.is_zero() {
            return Err(self.fail_body_error(
                target_url,
                target_id.as_str(),
                ScrapeError::TimedOut { timeout },
            ));
        }

        let mut cap_hint = content_length
            .and_then(|len| usize::try_from(len).ok())
            .unwrap_or(0)
            .min(256 * 1024);
        if self.max_body_bytes > 0 {
            cap_hint = cap_hint.min(self.max_body_bytes);
        }
        // Acquire the pooled buffer outside `scrape_timeout` so pool backpressure does not time
        // out healthy HTTP targets.
        let mut body = pool.acquire(cap_hint).await;
        let body_started = Instant::now();
        let max_body_bytes = self.max_body_bytes;

        let read_res = tokio::time::timeout(remaining, async {
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|err| map_reqwest_error(err, timeout))?
            {
                if max_body_bytes > 0 && body.len().saturating_add(chunk.len()) > max_body_bytes {
                    return Err(ScrapeError::BodyTooLarge {
                        limit_bytes: max_body_bytes,
                    });
                }
                body.extend_from_slice(&chunk);
            }
            Ok::<(), ScrapeError>(())
        })
        .await;

        let err = match read_res {
            Ok(Ok(())) => None,
            Ok(Err(err)) => Some(err),
            Err(_) => Some(ScrapeError::TimedOut { timeout }),
        };
        if let Some(err) = err {
            return Err(self.fail_body_error(target_url, target_id.as_str(), err));
        }

        let wire_bytes = body.len();
        Ok(FetchedScrape {
            body,
            format: resolved.format,
            scrape_timestamp_ms,
            fetch_duration: header_elapsed.saturating_add(body_started.elapsed()),
            wire_bytes,
        })
    }
}

/// Streams decoded OTAP batches directly downstream without staging for per-scrape rollback
/// (matching the receiver's pre-existing streaming behavior when `max_data_points_per_batch > 0`).
struct ReceiverSink<'a> {
    job_name: String,
    honor_timestamps: bool,
    start_timestamp_ns: i64,
    effect_handler: &'a local::EffectHandler<OtapPdata>,
    state: Rc<RefCell<SharedReceiverState>>,
}

impl ArrowScrapeSink for ReceiverSink<'_> {
    async fn on_batch(
        &self,
        target: &ScrapeTarget,
        scrape_timestamp_ms: i64,
        records: OtapMetricRecords,
    ) -> ControlFlow<()> {
        let target_url = target.url();
        {
            let mut state = self.state.borrow_mut();
            let draining = state.drain_deadline.is_some();
            let attempt = state.attempts.entry(target_url.clone()).or_default();
            // TODO(bwplotka): https://github.com/prometheus/scrape.rs/issues/133 abort remaining
            // chunks of a failed scrape without stopping `ScrapeManager`.
            if attempt.send_failed {
                return ControlFlow::Continue(());
            }
            if draining && !attempt.admitted {
                attempt.dropped_for_drain = true;
                return ControlFlow::Continue(());
            }
            if !attempt.admitted {
                attempt.admitted = true;
                state.admitted_scrapes += 1;
            }
            if let Some(metrics) = state.metrics.as_mut() {
                metrics
                    .data_points_decoded
                    .add(records.num_data_points() as u64);
            }
        }

        let resource_transform = build_target_resource_transform(&self.job_name, target_url);
        let otap = match records_to_otap_with_resource(
            &records,
            self.honor_timestamps,
            scrape_timestamp_ms,
            Some(self.start_timestamp_ns),
            Some(&resource_transform),
        ) {
            Ok(otap) => otap,
            Err(err) => {
                let mut state = self.state.borrow_mut();
                if let Some(metrics) = state.metrics.as_mut() {
                    metrics.send_failures.add(1);
                }
                state
                    .attempts
                    .entry(target_url.clone())
                    .or_default()
                    .send_failed = true;
                otel_warn!(
                    "prometheus_receiver.otap_conversion_error",
                    error = err.to_string(),
                    message = "failed to convert decoded Arrow batch into OtapArrowRecords"
                );
                return ControlFlow::Continue(());
            }
        };

        let pdata = OtapPdata::new(Context::default(), otap.into());
        let send_result = match self.effect_handler.try_send_message_with_source_node(pdata) {
            Ok(()) => Ok(()),
            Err(TypedError::ChannelSendError(SendError::Full(pdata))) => {
                // Downstream consumers run on the same single-threaded `LocalSet`, so awaiting
                // capacity lets them poll while the outer `tokio::select!` continues servicing
                // control messages and enforcing any active drain deadline.
                self.effect_handler
                    .send_message_with_source_node(pdata)
                    .await
            }
            Err(other) => Err(other),
        };

        let mut state = self.state.borrow_mut();
        match send_result {
            Ok(()) => {
                if let Some(metrics) = state.metrics.as_mut() {
                    metrics.batches_sent.add(1);
                }
            }
            Err(err) => {
                if let Some(metrics) = state.metrics.as_mut() {
                    metrics.send_failures.add(1);
                }
                state
                    .attempts
                    .entry(target_url.clone())
                    .or_default()
                    .send_failed = true;
                otel_warn!(
                    "prometheus_receiver.send_error",
                    error = err.to_string(),
                    message = "failed to send scraped metrics batch downstream"
                );
            }
        }
        ControlFlow::Continue(())
    }

    async fn on_scrape_complete(
        &self,
        target: &ScrapeTarget,
        report: ScrapeReport,
    ) -> ControlFlow<()> {
        let mut state = self.state.borrow_mut();
        let attempt = state.attempts.remove(target.url()).unwrap_or_default();
        if attempt.admitted {
            state.admitted_scrapes = state.admitted_scrapes.saturating_sub(1);
        }
        if !report.up && !attempt.fetch_logged_error {
            let target_id = target_instance_id(target.url());
            otel_warn!(
                "prometheus_receiver.decode_error",
                target = target_id.as_str(),
                error = report.error.unwrap_or_default(),
                message = "failed to decode exposition payload"
            );
        }
        if let Some(metrics) = state.metrics.as_mut() {
            if report.up && !attempt.send_failed && !attempt.dropped_for_drain {
                metrics.scrapes_completed.add(1);
            } else {
                metrics.scrapes_failed.add(1);
            }
            metrics
                .scrape_duration_ns
                .record(report.duration.as_secs_f64() * 1e9);
        }
        if state.drain_deadline.is_some() && state.admitted_scrapes == 0 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

fn advance_next_due(next_due: Instant, now: Instant, interval: Duration) -> Instant {
    let elapsed = now.saturating_duration_since(next_due);
    let interval_nanos = interval.as_nanos().max(1);
    let steps = elapsed.as_nanos() / interval_nanos + 1;
    let advanced = u32::try_from(steps)
        .ok()
        .and_then(|n| interval.checked_mul(n))
        .and_then(|delta| next_due.checked_add(delta));
    match advanced {
        Some(due) if due > now => due,
        _ => now.checked_add(interval).unwrap_or(now),
    }
}

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for PrometheusReceiver {
    async fn start(
        self: Box<Self>,
        mut ctrl_msg_recv: local::ControlChannel<OtapPdata>,
        effect_handler: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let PrometheusReceiver {
            config,
            discovery,
            metrics,
        } = *self;

        let receiver_id = effect_handler.receiver_id();
        let has_dns = !discovery.dns_sd_targets.is_empty();
        // Construct the scrape config, HTTP fetcher, and manager before waiting on `initial_delay`
        // or DNS resolution so configuration and client errors fail fast at startup.
        let manager_initial_delay = if has_dns {
            Duration::ZERO
        } else {
            config.initial_delay
        };
        let scrape_config = build_scrape_config(&config, manager_initial_delay);
        let state = Rc::new(RefCell::new(SharedReceiverState {
            metrics,
            attempts: HashMap::new(),
            admitted_scrapes: 0,
            drain_deadline: None,
        }));
        let fetcher =
            OtelTargetFetcher::new(&config, &scrape_config, Rc::clone(&state), &receiver_id)?;
        // Verified `prometheus-scrape-manager` 0.3.0 runtime assumptions:
        // - `BodyBufferPool`/`DecoderPool` use `Arc`/`Mutex`/`Semaphore` internally (locks never
        //   held across `.await`), which stay strictly uncontended because this receiver enforces
        //   `num_cores() == 1` and `SchedulingMode::sequential()`.
        // - `ScrapeManager` spawns no background threads or tasks, does not retry internally,
        //   retains at most 4 MiB per idle body/decoder buffer, and yields cooperatively per
        //   `DecodeBudget::default()` (1,024 entries / 64 KiB / 1 ms).
        let manager =
            ScrapeManager::new(scrape_config, fetcher).map_err(|err| Error::ReceiverError {
                receiver: receiver_id,
                kind: ReceiverErrorKind::Configuration,
                error: err.to_string(),
                source_detail: String::new(),
            })?;

        // Subtract 1s from scraper creation time so the first scrape at `initial_delay = 0s`
        // strictly satisfies `start_time_unix_nano < time_unix_nano` on cumulative metrics.
        let start_timestamp_ns = current_timestamp_ms()
            .saturating_sub(1_000)
            .saturating_mul(1_000_000);
        let sink = ReceiverSink {
            job_name: config.job_name,
            honor_timestamps: config.honor_timestamps,
            start_timestamp_ns,
            effect_handler: &effect_handler,
            state: Rc::clone(&state),
        };
        let scrape_interval = config.scrape_interval;
        let initial_delay = config.initial_delay;

        // For `dns_sd_targets`, resolve targets right before each sequential tick via
        // `run_once_arrow` so DNS changes apply on the current tick (never lagging behind a
        // parallel timer) and no lookups fire while draining. Static targets run directly on
        // `ScrapeManager::run_arrow`.
        let mut run_fut: std::pin::Pin<Box<dyn Future<Output = ()> + '_>> = if has_dns {
            let discovery_ref = &discovery;
            let manager_ref = &manager;
            let sink_ref = &sink;
            Box::pin(async move {
                let start_now = Instant::now();
                let mut next_due = start_now.checked_add(initial_delay).unwrap_or(start_now);
                loop {
                    sleep_until(next_due).await;
                    next_due = advance_next_due(next_due, Instant::now(), scrape_interval);
                    let targets: Vec<ScrapeTarget> = discovery_ref
                        .resolve_targets()
                        .await
                        .into_iter()
                        .map(ScrapeTarget::new)
                        .collect();
                    if manager_ref
                        .run_once_arrow(&targets, sink_ref)
                        .await
                        .is_break()
                    {
                        break;
                    }
                    let finish_now = Instant::now();
                    if finish_now >= next_due {
                        next_due = advance_next_due(next_due, finish_now, scrape_interval);
                    }
                }
            })
        } else {
            let initial_targets: Vec<ScrapeTarget> = discovery
                .static_urls
                .iter()
                .cloned()
                .map(ScrapeTarget::new)
                .collect();
            // Keep `scrape_ctrl` alive explicitly for the lifetime of `run_arrow`; dropping it
            // closes `scrape_ctrl_rx` (unbounded channel carrying zero messages in static mode)
            // and causes `run_arrow` to exit immediately.
            let (scrape_ctrl, scrape_ctrl_rx) = ScrapeControl::channel();
            let manager_ref = &manager;
            let sink_ref = &sink;
            Box::pin(async move {
                let _keep_ctrl_open = scrape_ctrl;
                manager_ref
                    .run_arrow(initial_targets, scrape_ctrl_rx, sink_ref)
                    .await;
            })
        };

        enum LoopExit {
            Drained {
                deadline: StdInstant,
                timed_out: bool,
            },
            Shutdown {
                deadline: StdInstant,
            },
        }

        let exit_result = loop {
            let active_drain = state.borrow().drain_deadline;
            tokio::select! {
                biased;

                () = async {
                    if let Some(deadline) = active_drain {
                        sleep_until(Instant::from_std(deadline)).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if active_drain.is_some() => {
                    break Ok(LoopExit::Drained {
                        deadline: active_drain.expect("active_drain checked Some"),
                        timed_out: true,
                    });
                }

                msg = ctrl_msg_recv.recv() => {
                    match msg {
                        Ok(NodeControlMsg::CollectTelemetry { mut metrics_reporter }) => {
                            let mut st = state.borrow_mut();
                            if let Some(metrics) = st.metrics.as_mut() {
                                let _ = metrics_reporter.report(metrics);
                            }
                        }
                        Ok(NodeControlMsg::DrainIngress { deadline, .. }) => {
                            otel_info!("prometheus_receiver.drain_ingress");
                            let mut st = state.borrow_mut();
                            let effective = st
                                .drain_deadline
                                .map_or(deadline, |prev| prev.min(deadline));
                            st.drain_deadline = Some(effective);
                            if st.admitted_scrapes == 0 {
                                break Ok(LoopExit::Drained {
                                    deadline: effective,
                                    timed_out: false,
                                });
                            }
                        }
                        Ok(NodeControlMsg::Shutdown { deadline, .. }) => {
                            otel_info!("prometheus_receiver.shutdown");
                            break Ok(LoopExit::Shutdown { deadline });
                        }
                        Err(err) => break Err(Error::ChannelRecvError(err)),
                        Ok(_) => {}
                    }
                }

                () = run_fut.as_mut() => {
                    match state.borrow().drain_deadline {
                        Some(deadline) => {
                            break Ok(LoopExit::Drained {
                                deadline,
                                timed_out: false,
                            });
                        }
                        None => {
                            break Ok(LoopExit::Shutdown {
                                deadline: StdInstant::now(),
                            });
                        }
                    }
                }
            }
        };

        drop(run_fut);
        drop(sink);

        match exit_result {
            Ok(LoopExit::Drained {
                deadline,
                timed_out,
            }) => {
                if timed_out {
                    let mut st = state.borrow_mut();
                    let SharedReceiverState {
                        metrics,
                        attempts,
                        admitted_scrapes,
                        ..
                    } = &mut *st;
                    *admitted_scrapes = 0;
                    for (_, attempt) in attempts.drain() {
                        if attempt.admitted
                            && let Some(metrics) = metrics.as_mut()
                        {
                            metrics.scrapes_failed.add(1);
                            metrics
                                .scrape_duration_ns
                                .record(attempt.started.elapsed().as_secs_f64() * 1e9);
                        }
                    }
                }
                effect_handler.notify_receiver_drained().await?;
                Ok(terminal_state(deadline, &state.borrow().metrics))
            }
            Ok(LoopExit::Shutdown { deadline }) => {
                Ok(terminal_state(deadline, &state.borrow().metrics))
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_engine::control::{RuntimeControlMsg, runtime_ctrl_msg_channel};
    use otel_arrow_dfe_engine::local::receiver::Receiver as _;
    use otel_arrow_dfe_engine::message::Sender;
    use otel_arrow_dfe_engine::testing::{
        setup_test_runtime, test_node, test_pipeline_runtime_services,
    };
    use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
    use otel_arrow_dfe_pdata::testing::round_trip::otap_to_otlp;
    use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
    use prometheus_expfmt::arrow::{ArrowDecoder, DecodeOptions};
    use prometheus_expfmt::format::Format;
    use std::collections::HashMap;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct TestReceiverHarness {
        ctrl_chan: local::ControlChannel<OtapPdata>,
        ctrl_tx: otel_arrow_dfe_channel::mpsc::Sender<NodeControlMsg<OtapPdata>>,
        effect_handler: local::EffectHandler<OtapPdata>,
        out_rx: otel_arrow_dfe_channel::mpsc::Receiver<OtapPdata>,
        runtime_ctrl_rx: otel_arrow_dfe_engine::control::RuntimeCtrlMsgReceiver<OtapPdata>,
    }

    async fn read_http_request_headers(socket: &mut tokio::net::TcpStream, limit: usize) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 512];
        while buf.len() < limit {
            let max_read = chunk.len().min(limit - buf.len());
            match socket.read(&mut chunk[..max_read]).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn attach_test_metrics(
        receiver: &mut PrometheusReceiver,
    ) -> otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle {
        let (pipeline, registry) = otel_arrow_dfe_engine::testing::test_pipeline_ctx();
        receiver.metrics = Some(PrometheusReceiverMetrics::register(&pipeline));
        registry
    }

    fn find_metric<'a>(
        snapshots: &'a [MetricSetSnapshot],
        field: &str,
    ) -> Option<&'a otel_arrow_dfe_telemetry::metrics::MetricValue> {
        snapshots.iter().find_map(|snap| {
            if snap.descriptor().name != "receiver.prometheus" {
                return None;
            }
            let idx = snap
                .descriptor()
                .metrics
                .iter()
                .position(|m| m.name == field)?;
            snap.get_metrics().get(idx)
        })
    }

    fn counter_value(snapshots: &[MetricSetSnapshot], field: &str) -> u64 {
        find_metric(snapshots, field)
            .map(otel_arrow_dfe_telemetry::metrics::MetricValue::to_u64_lossy)
            .unwrap_or(0)
    }

    fn build_test_harness(channel_capacity: usize) -> TestReceiverHarness {
        let (out_tx, out_rx) = otel_arrow_dfe_channel::mpsc::Channel::new(channel_capacity);
        let mut senders = HashMap::new();
        let _ = senders.insert(
            "".into(),
            Sender::Local(otel_arrow_dfe_engine::local::message::LocalSender::mpsc(
                out_tx,
            )),
        );
        let (pipe_tx, runtime_ctrl_rx) = runtime_ctrl_msg_channel(8);
        let (_metrics_rx, reporter) = MetricsReporter::create_new_and_receiver(4);
        let effect_handler = local::EffectHandler::new(
            test_node("prometheus_test"),
            senders,
            None,
            pipe_tx,
            reporter,
            test_pipeline_runtime_services(),
        );
        let (ctrl_tx, ctrl_rx) = otel_arrow_dfe_channel::mpsc::Channel::new(8);
        let ctrl_rx = otel_arrow_dfe_engine::message::Receiver::Local(
            otel_arrow_dfe_engine::local::message::LocalReceiver::mpsc(ctrl_rx),
        );
        let ctrl_chan = local::ControlChannel::new(ctrl_rx);
        TestReceiverHarness {
            ctrl_chan,
            ctrl_tx,
            effect_handler,
            out_rx,
            runtime_ctrl_rx,
        }
    }

    /// Scenario: configuration specifies a zero scrape interval.
    /// Guarantees: validation rejects the configuration before starting the receiver.
    #[test]
    fn rejects_zero_scrape_interval() {
        let config = Config {
            scrape_interval: Duration::ZERO,
            targets: vec!["127.0.0.1:9001".to_owned()],
            ..Config::default()
        };
        assert!(matches!(
            validate_config(&config),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));
    }

    /// Scenario: configuration specifies a scrape timeout larger than the scrape interval.
    /// Guarantees: validation rejects overlapping scrape timeouts.
    #[test]
    fn rejects_timeout_exceeding_interval() {
        let config = Config {
            scrape_interval: Duration::from_secs(5),
            scrape_timeout: Duration::from_secs(10),
            targets: vec!["127.0.0.1:9001".to_owned()],
            ..Config::default()
        };
        assert!(matches!(
            validate_config(&config),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));
    }

    /// Scenario: configuration omits both `targets` and `dns_sd_targets`.
    /// Guarantees: validation rejects target-less receiver configurations.
    #[test]
    fn rejects_empty_targets() {
        let config = Config::default();
        assert!(matches!(
            validate_config(&config),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));
    }

    /// Scenario: configuration specifies `scrape_interval` or `initial_delay` exceeding
    /// `prometheus-scrape-manager`'s 365-day scheduling bound.
    /// Guarantees: `validate_config` rejects oversized schedule durations upfront instead of
    /// failing later during `start()`.
    #[test]
    fn rejects_schedule_durations_exceeding_scrape_manager_limit() {
        let over_year = Duration::from_secs(366 * 24 * 60 * 60);

        let oversized_interval = Config {
            scrape_interval: over_year,
            scrape_timeout: Duration::from_secs(10),
            targets: vec!["127.0.0.1:9001".to_owned()],
            ..Config::default()
        };
        assert!(matches!(
            validate_config(&oversized_interval),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));

        let oversized_delay = Config {
            initial_delay: over_year,
            dns_sd_targets: vec!["127.0.0.1:9001".to_owned()],
            ..Config::default()
        };
        assert!(matches!(
            validate_config(&oversized_delay),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));
    }

    /// Scenario: bare `host:port` and full URL targets are normalized.
    /// Guarantees: `normalize_target_url` prepends `http://` and appends `metrics_path` for bare endpoints.
    #[test]
    fn normalizes_bare_host_port_targets() {
        let bare = normalize_target_url("127.0.0.1:9001", "/metrics").expect("valid bare target");
        assert_eq!(bare.as_str(), "http://127.0.0.1:9001/metrics");

        let full = normalize_target_url("http://localhost:9090/custom", "/metrics")
            .expect("valid full url");
        assert_eq!(full.as_str(), "http://localhost:9090/custom");
    }

    /// Scenario: the receiver factory is invoked on a pipeline with more than one core allocated.
    /// Guarantees: `create_prometheus_receiver` rejects multi-core source pipelines with
    /// `InvalidUserConfig` so targets cannot be scraped multiple times without coordination.
    #[test]
    fn factory_rejects_multi_core_pipeline() {
        let registry = otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle::new();
        let controller = otel_arrow_dfe_engine::context::ControllerContext::new(registry);
        let pipeline =
            controller.pipeline_context_with("test-group".into(), "test-pipeline".into(), 0, 2, 0);
        let mut node_config = NodeUserConfig::new_receiver_config(PROMETHEUS_RECEIVER_URN);
        node_config.config = serde_json::json!({
            "targets": ["127.0.0.1:9001"],
        });
        let receiver_config = ReceiverConfig::new("prometheus");

        let result = create_prometheus_receiver(
            pipeline,
            NodeId {
                index: 0,
                name: "prometheus".into(),
            },
            Arc::new(node_config),
            &receiver_config,
        );

        let Err(err) = result else {
            panic!("prometheus receiver must reject multi-core source pipelines");
        };
        assert!(
            err.to_string().contains("one-core source pipeline"),
            "unexpected error: {err}"
        );
    }

    /// Scenario: a one-core source pipeline is placed on a non-zero physical CPU ID (e.g. CPU 4).
    /// Guarantees: factory construction succeeds and `TargetDiscovery` retains every configured
    /// static and DNS target without filtering targets by OS CPU ID.
    #[tokio::test(flavor = "local")]
    async fn single_core_on_non_zero_cpu_id_retains_all_targets() {
        let registry = otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle::new();
        let controller = otel_arrow_dfe_engine::context::ControllerContext::new(registry);
        let pipeline =
            controller.pipeline_context_with("test-group".into(), "test-pipeline".into(), 4, 1, 0);
        let raw_config = serde_json::json!({
            "targets": ["127.0.0.1:9001", "127.0.0.1:9002"],
            "dns_sd_targets": ["127.0.0.1:9003"],
        });
        let mut node_config = NodeUserConfig::new_receiver_config(PROMETHEUS_RECEIVER_URN);
        node_config.config = raw_config.clone();
        let receiver_config = ReceiverConfig::new("prometheus");

        let _ = create_prometheus_receiver(
            pipeline,
            NodeId {
                index: 0,
                name: "prometheus".into(),
            },
            Arc::new(node_config),
            &receiver_config,
        )
        .expect("single-core pipeline on CPU 4 must be accepted");

        let receiver = PrometheusReceiver::from_config(&raw_config).expect("valid config");
        let resolved: Vec<String> = receiver
            .discovery
            .resolve_targets()
            .await
            .into_iter()
            .map(|url| url.to_string())
            .collect();
        assert_eq!(
            resolved,
            vec![
                "http://127.0.0.1:9001/metrics",
                "http://127.0.0.1:9002/metrics",
                "http://127.0.0.1:9003/metrics",
            ]
        );
    }

    /// Scenario: an HTTP target serves an `avalanche`-style payload with counters, gauges,
    /// classic histograms, and summaries.
    /// Guarantees: `ArrowDecoder` + `records_to_otap` produces valid `OtapArrowRecords` that
    /// convert cleanly into OTLP metrics (`Sum`, `Gauge`, `Histogram`, and `Summary`).
    #[tokio::test(flavor = "local")]
    async fn scrapes_and_converts_avalanche_payload_to_otap_and_otlp() {
        let payload = concat!(
            "# HELP avalanche_metric_mmmmm_0_0 Counter metric.\n",
            "# TYPE avalanche_metric_mmmmm_0_0 counter\n",
            "avalanche_metric_mmmmm_0_0{series_id=\"0\",cycle_id=\"0\"} 42\n",
            "# HELP avalanche_gauge_0 Gauge metric.\n",
            "# TYPE avalanche_gauge_0 gauge\n",
            "avalanche_gauge_0{series_id=\"0\"} 12.5\n",
            "# HELP avalanche_histogram_0 Latency histogram.\n",
            "# TYPE avalanche_histogram_0 histogram\n",
            "avalanche_histogram_0_bucket{series_id=\"0\",le=\"0.1\"} 3\n",
            "avalanche_histogram_0_bucket{series_id=\"0\",le=\"+Inf\"} 5\n",
            "avalanche_histogram_0_sum{series_id=\"0\"} 1.2\n",
            "avalanche_histogram_0_count{series_id=\"0\"} 5\n",
            "# HELP avalanche_summary_0 Request summary.\n",
            "# TYPE avalanche_summary_0 summary\n",
            "avalanche_summary_0{series_id=\"0\",quantile=\"0.5\"} 0.2\n",
            "avalanche_summary_0{series_id=\"0\",quantile=\"0.99\"} 0.8\n",
            "avalanche_summary_0_sum{series_id=\"0\"} 2.4\n",
            "avalanche_summary_0_count{series_id=\"0\"} 10\n",
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local test listener");
        let addr = listener.local_addr().expect("listener address");

        let server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });

        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/metrics");
        let resp = client
            .get(&url)
            .header(ACCEPT, build_accept_header(true))
            .send()
            .await
            .expect("HTTP GET succeeds");
        let fmt = resolve_response_format(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|val| val.to_str().ok()),
        )
        .format;
        let body = resp.bytes().await.expect("body reads");
        let _ = server.await;

        let mut decoder = ArrowDecoder::new();
        let opts = DecodeOptions::new().with_timestamp_ms(1_700_000_000_000);
        let decoded = decoder
            .decode(body.as_ref(), &fmt, &opts)
            .expect("decode succeeds");
        assert_eq!(decoded.num_metrics(), 4);
        assert_eq!(decoded.num_data_points(), 4);

        let otap =
            records_to_otap(&decoded, true, 1_700_000_000_000).expect("records_to_otap succeeds");
        let otlp = otap_to_otlp(&otap);
        let OtlpProtoMessage::Metrics(metrics_data) = otlp else {
            panic!("expected OtlpProtoMessage::Metrics");
        };
        let total_metrics: usize = metrics_data
            .resource_metrics
            .iter()
            .flat_map(|rm| &rm.scope_metrics)
            .map(|sm| sm.metrics.len())
            .sum();
        assert_eq!(total_metrics, 4);
    }

    /// Scenario: a target serves four metrics with `max_data_points_per_batch = 1` while the
    /// downstream channel has capacity 1 on the same single-threaded `LocalSet`.
    /// Guarantees: chunk sending awaits downstream capacity instead of dropping batches so all
    /// four chunks arrive in full before shutdown.
    #[test]
    fn awaits_downstream_capacity_across_streamed_chunks() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let payload = concat!(
                "# TYPE test_metric_0 counter\ntest_metric_0 1\n",
                "# TYPE test_metric_1 counter\ntest_metric_1 2\n",
                "# TYPE test_metric_2 counter\ntest_metric_2 3\n",
                "# TYPE test_metric_3 counter\ntest_metric_3 4\n",
            );

            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local test listener");
            let addr = listener.local_addr().expect("listener address");

            let server = tokio::task::spawn_local(async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });

            let receiver = PrometheusReceiver::new(Config {
                scrape_interval: Duration::from_secs(60),
                scrape_timeout: Duration::from_secs(5),
                initial_delay: Duration::ZERO,
                max_data_points_per_batch: 1,
                targets: vec![addr.to_string()],
                ..Config::default()
            })
            .expect("valid receiver config");

            let TestReceiverHarness {
                ctrl_chan,
                ctrl_tx,
                effect_handler,
                out_rx,
                runtime_ctrl_rx: _runtime_ctrl_rx,
            } = build_test_harness(1);

            let handle = tokio::task::spawn_local(async move {
                Box::new(receiver).start(ctrl_chan, effect_handler).await
            });

            let mut received_points = 0usize;
            for _ in 0..4 {
                let mut pdata = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                    .await
                    .expect("chunk arrives before timeout")
                    .expect("downstream channel stays open");
                received_points += pdata.num_items();
            }
            assert_eq!(received_points, 4);

            ctrl_tx
                .send(NodeControlMsg::Shutdown {
                    deadline: StdInstant::now() + Duration::from_secs(1),
                    reason: "test complete".to_owned(),
                })
                .expect("send shutdown control message");

            let _ = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("receiver stops before timeout")
                .expect("receiver task joins")
                .expect("receiver exits cleanly");
            let _ = server.await;
        });
    }

    /// Scenario: `DrainIngress` arrives while the receiver is parked waiting for capacity on a
    /// full downstream channel during a multi-chunk scrape.
    /// Guarantees: pending and remaining chunks of the already-fetched scrape are sent until the
    /// drain deadline before `ReceiverDrained` is notified, and if the channel stays full past
    /// the deadline, the receiver stops waiting at the deadline and exits cleanly.
    #[test]
    fn handles_drain_ingress_while_blocked_on_full_downstream_channel() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let payload = concat!(
                "# TYPE blocked_metric_0 counter\nblocked_metric_0 10\n",
                "# TYPE blocked_metric_1 counter\nblocked_metric_1 20\n",
                "# TYPE blocked_metric_2 counter\nblocked_metric_2 30\n",
            );

            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local test listener");
            let addr = listener.local_addr().expect("listener address");

            let server = tokio::task::spawn_local(async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });

            let receiver = PrometheusReceiver::new(Config {
                scrape_interval: Duration::from_secs(60),
                scrape_timeout: Duration::from_secs(5),
                initial_delay: Duration::ZERO,
                max_data_points_per_batch: 1,
                targets: vec![addr.to_string()],
                ..Config::default()
            })
            .expect("valid receiver config");

            let TestReceiverHarness {
                ctrl_chan,
                ctrl_tx,
                effect_handler,
                out_rx,
                mut runtime_ctrl_rx,
            } = build_test_harness(1);

            let handle = tokio::task::spawn_local(async move {
                Box::new(receiver).start(ctrl_chan, effect_handler).await
            });

            // Wait until the first chunk fills the capacity-1 channel, then yield once more so
            // the second chunk parks on `send_message_with_source_node` without draining `out_rx`.
            tokio::time::timeout(Duration::from_secs(2), async {
                while out_rx.is_empty() {
                    tokio::task::yield_now().await;
                }
                tokio::task::yield_now().await;
            })
            .await
            .expect("first chunk fills downstream channel");

            ctrl_tx
                .send(NodeControlMsg::DrainIngress {
                    deadline: StdInstant::now() + Duration::from_secs(2),
                    reason: "test ingress drain".to_owned(),
                })
                .expect("send drain ingress control message");
            tokio::task::yield_now().await;

            // Drain all three chunks from the admitted scrape before the deadline expires.
            let mut received_points = 0usize;
            for _ in 0..3 {
                let mut pdata = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                    .await
                    .expect("admitted chunk arrives before drain deadline")
                    .expect("downstream channel stays open");
                received_points += pdata.num_items();
            }
            assert_eq!(received_points, 3);

            let _ = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("receiver drains before timeout")
                .expect("receiver task joins")
                .expect("receiver exits cleanly on drain");

            let ctrl_event = tokio::time::timeout(Duration::from_secs(1), runtime_ctrl_rx.recv())
                .await
                .expect("runtime control message arrives")
                .expect("runtime control channel open");
            assert!(matches!(ctrl_event, RuntimeControlMsg::ReceiverDrained { .. }));
            let _ = server.await;
        });
    }

    /// Scenario: an exposition payload supplies explicit per-sample timestamps across counter,
    /// gauge, classic histogram, and summary metrics while `honor_timestamps` is toggled between
    /// `true` and `false` (including through `PrometheusReceiver`).
    /// Guarantees: `honor_timestamps = true` preserves the endpoint's wire timestamps, whereas
    /// `honor_timestamps = false` overwrites every metric data point timestamp with the scrape
    /// timestamp.
    #[test]
    fn applies_honor_timestamps_setting_across_metric_types() {
        use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::metric::Data;

        let wire_ts_ms = 1_600_000_123_456_i64;
        let scrape_ts_ms = 1_700_000_999_000_i64;
        let payload = format!(
            concat!(
                "# TYPE ts_counter_total counter\n",
                "ts_counter_total{{job=\"app\"}} 7 {ts}\n",
                "# TYPE ts_gauge gauge\n",
                "ts_gauge{{job=\"app\"}} 3.5 {ts}\n",
                "# TYPE ts_hist histogram\n",
                "ts_hist_bucket{{le=\"1\"}} 2 {ts}\n",
                "ts_hist_bucket{{le=\"+Inf\"}} 4 {ts}\n",
                "ts_hist_sum 5.0 {ts}\n",
                "ts_hist_count 4 {ts}\n",
                "# TYPE ts_summary summary\n",
                "ts_summary{{quantile=\"0.5\"}} 1.1 {ts}\n",
                "ts_summary_sum 2.2 {ts}\n",
                "ts_summary_count 2 {ts}\n",
            ),
            ts = wire_ts_ms,
        );

        let mut decoder = ArrowDecoder::new();
        let opts = DecodeOptions::new().with_timestamp_ms(scrape_ts_ms);
        let decoded = decoder
            .decode(payload.as_bytes(), &Format::TEXT, &opts)
            .expect("decode succeeds");

        for (honor_timestamps, expected_ts_ns) in [
            (true, (wire_ts_ms as u64) * 1_000_000),
            (false, (scrape_ts_ms as u64) * 1_000_000),
        ] {
            let otap = records_to_otap(&decoded, honor_timestamps, scrape_ts_ms)
                .expect("records_to_otap succeeds");
            let OtlpProtoMessage::Metrics(metrics_data) = otap_to_otlp(&otap) else {
                panic!("expected OtlpProtoMessage::Metrics");
            };
            let mut observed = Vec::new();
            for metric in metrics_data
                .resource_metrics
                .iter()
                .flat_map(|rm| &rm.scope_metrics)
                .flat_map(|sm| &sm.metrics)
            {
                match metric.data.as_ref().expect("metric data") {
                    Data::Sum(sum) => {
                        observed.extend(sum.data_points.iter().map(|dp| dp.time_unix_nano))
                    }
                    Data::Gauge(gauge) => {
                        observed.extend(gauge.data_points.iter().map(|dp| dp.time_unix_nano))
                    }
                    Data::Histogram(hist) => {
                        observed.extend(hist.data_points.iter().map(|dp| dp.time_unix_nano))
                    }
                    Data::Summary(summary) => {
                        observed.extend(summary.data_points.iter().map(|dp| dp.time_unix_nano))
                    }
                    other => panic!("unexpected metric data variant: {other:?}"),
                }
            }
            assert_eq!(observed.len(), 4, "honor_timestamps={honor_timestamps}");
            for ts_ns in observed {
                assert_eq!(
                    ts_ns, expected_ts_ns,
                    "honor_timestamps={honor_timestamps} produced unexpected timestamp"
                );
            }
        }

        // Also exercise the live receiver loop with `honor_timestamps: false` to verify config
        // plumbing into `TargetScraper`.
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local test listener");
            let addr = listener.local_addr().expect("listener address");

            let server = tokio::task::spawn_local(async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });

            let before_scrape_ns = (current_timestamp_ms() as u64) * 1_000_000;
            let receiver = PrometheusReceiver::new(Config {
                scrape_interval: Duration::from_secs(60),
                scrape_timeout: Duration::from_secs(5),
                initial_delay: Duration::ZERO,
                honor_timestamps: false,
                targets: vec![addr.to_string()],
                ..Config::default()
            })
            .expect("valid receiver config");

            let TestReceiverHarness {
                ctrl_chan,
                ctrl_tx,
                effect_handler,
                out_rx,
                runtime_ctrl_rx: _runtime_ctrl_rx,
            } = build_test_harness(4);

            let handle = tokio::task::spawn_local(async move {
                Box::new(receiver).start(ctrl_chan, effect_handler).await
            });

            let pdata = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                .await
                .expect("batch arrives before timeout")
                .expect("downstream channel open");
            let otap = pdata
                .payload_ref()
                .otap_ref()
                .expect("OTAP arrow records");
            let OtlpProtoMessage::Metrics(metrics_data) = otap_to_otlp(otap) else {
                panic!("expected OtlpProtoMessage::Metrics");
            };
            for metric in metrics_data
                .resource_metrics
                .iter()
                .flat_map(|rm| &rm.scope_metrics)
                .flat_map(|sm| &sm.metrics)
            {
                if let Some(Data::Sum(sum)) = &metric.data {
                    for dp in &sum.data_points {
                        assert!(
                            dp.time_unix_nano >= before_scrape_ns,
                            "expected scrape timestamp >= {before_scrape_ns}, got {}",
                            dp.time_unix_nano
                        );
                    }
                }
            }

            ctrl_tx
                .send(NodeControlMsg::Shutdown {
                    deadline: StdInstant::now() + Duration::from_secs(1),
                    reason: "done".to_owned(),
                })
                .expect("send shutdown");
            let _ = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("receiver stops")
                .expect("task joins")
                .expect("clean exit");
            let _ = server.await;
        });
    }

    /// Scenario: `PrometheusReceiver` scrapes a target with `job_name = "avalanche"` and
    /// downstream pipeline processors upsert cluster and GCP resource attributes.
    /// Guarantees: `service.name`, `service.instance.id`, and downstream resource attributes are
    /// attached to the decoded `ResourceMetrics` batch, and cumulative metrics receive a valid
    /// `start_time_unix_nano < time_unix_nano`.
    #[test]
    fn attaches_target_resource_attributes_and_supports_downstream_resource_upserts() {
        use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value::Value as AnyVal;
        use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::metric::Data;

        let payload = concat!(
            "# TYPE avalanche_counter_total counter\n",
            "avalanche_counter_total{series_id=\"0\"} 10\n",
            "# TYPE avalanche_gauge gauge\n",
            "avalanche_gauge{series_id=\"0\"} 3.5\n",
        );

        let mut decoder = ArrowDecoder::new();
        let scrape_ts_ms = 1_700_000_005_000_i64;
        let start_ts_ns = 1_700_000_000_000_000_000_i64;
        let opts = DecodeOptions::new().with_timestamp_ms(scrape_ts_ms);
        let decoded = decoder
            .decode(payload.as_bytes(), &Format::TEXT, &opts)
            .expect("decode succeeds");

        let target_url = Url::parse("http://10.52.2.15:9001/metrics").expect("valid url");
        let target_transform = build_target_resource_transform("avalanche", &target_url);
        let mut otap = records_to_otap_with_resource(
            &decoded,
            true,
            scrape_ts_ms,
            Some(start_ts_ns),
            Some(&target_transform),
        )
        .expect("records_to_otap_with_resource succeeds");

        let downstream_transform =
            AttributesTransform::default().with_upsert(UpsertTransform::new(BTreeMap::from([
                (
                    "gcp.project_id".into(),
                    LiteralValue::Str("gpe-test-1".into()),
                ),
                (
                    "k8s.namespace.name".into(),
                    LiteralValue::Str("otap-rust".into()),
                ),
            ])));
        let _ = apply_attribute_transform(
            &mut otap,
            ArrowPayloadType::ResourceAttrs,
            &downstream_transform,
            false,
        )
        .expect("downstream resource attribute upsert succeeds");

        let OtlpProtoMessage::Metrics(metrics_data) = otap_to_otlp(&otap) else {
            panic!("expected OtlpProtoMessage::Metrics");
        };
        assert_eq!(metrics_data.resource_metrics.len(), 1);
        let res = metrics_data.resource_metrics[0]
            .resource
            .as_ref()
            .expect("resource present");
        let attrs: BTreeMap<String, String> = res
            .attributes
            .iter()
            .filter_map(|kv| match kv.value.as_ref()?.value.as_ref()? {
                AnyVal::StringValue(s) => Some((kv.key.clone(), s.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            attrs.get("service.name").map(String::as_str),
            Some("avalanche")
        );
        assert_eq!(
            attrs.get("service.instance.id").map(String::as_str),
            Some("10.52.2.15:9001")
        );
        assert_eq!(
            attrs.get("gcp.project_id").map(String::as_str),
            Some("gpe-test-1")
        );
        assert_eq!(
            attrs.get("k8s.namespace.name").map(String::as_str),
            Some("otap-rust")
        );

        for metric in metrics_data.resource_metrics[0]
            .scope_metrics
            .iter()
            .flat_map(|sm| &sm.metrics)
        {
            match metric.data.as_ref().expect("metric data") {
                Data::Sum(sum) => {
                    assert_eq!(sum.data_points[0].start_time_unix_nano, start_ts_ns as u64);
                }
                Data::Gauge(gauge) => {
                    assert_eq!(gauge.data_points[0].start_time_unix_nano, 0);
                }
                other => panic!("unexpected metric data: {other:?}"),
            }
        }
    }

    /// Scenario: `CollectTelemetry` and `DrainIngress` arrive while an HTTP target scrape is
    /// stalled waiting for headers with a long `scrape_timeout`.
    /// Guarantees: `CollectTelemetry` is serviced without dropping the in-flight HTTP request, and
    /// `DrainIngress` cancels the in-flight HTTP request immediately without waiting for
    /// `scrape_timeout`.
    #[test]
    fn services_control_messages_during_slow_http_scrape() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local test listener");
            let addr = listener.local_addr().expect("listener address");
            let (conn_accepted_tx, conn_accepted_rx) = tokio::sync::oneshot::channel();
            let (_hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();

            let server = tokio::task::spawn_local(async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let _ = conn_accepted_tx.send(());
                    let _ = hold_rx.await;
                }
            });

            let receiver = PrometheusReceiver::new(Config {
                scrape_interval: Duration::from_secs(60),
                scrape_timeout: Duration::from_secs(30),
                initial_delay: Duration::ZERO,
                targets: vec![addr.to_string()],
                ..Config::default()
            })
            .expect("valid receiver config");

            let TestReceiverHarness {
                ctrl_chan,
                ctrl_tx,
                effect_handler,
                out_rx: _out_rx,
                mut runtime_ctrl_rx,
            } = build_test_harness(4);

            let handle = tokio::task::spawn_local(async move {
                Box::new(receiver).start(ctrl_chan, effect_handler).await
            });

            tokio::time::timeout(Duration::from_secs(2), conn_accepted_rx)
                .await
                .expect("HTTP request reaches server")
                .expect("server signals connection accepted");

            let (_telemetry_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(4);
            ctrl_tx
                .send(NodeControlMsg::CollectTelemetry { metrics_reporter })
                .expect("send CollectTelemetry while HTTP scrape is in flight");

            ctrl_tx
                .send(NodeControlMsg::DrainIngress {
                    deadline: StdInstant::now() + Duration::from_secs(1),
                    reason: "drain during slow scrape".to_owned(),
                })
                .expect("send DrainIngress while HTTP scrape is in flight");

            let _ = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("receiver exits without waiting for 30s scrape_timeout")
                .expect("receiver task joins")
                .expect("receiver exits cleanly");

            let ctrl_event = tokio::time::timeout(Duration::from_secs(1), runtime_ctrl_rx.recv())
                .await
                .expect("runtime control message arrives")
                .expect("runtime control channel open");
            assert!(matches!(
                ctrl_event,
                RuntimeControlMsg::ReceiverDrained { .. }
            ));
            server.abort();
        });
    }

    /// Scenario: scraper HTTP negotiation builds `Accept` headers and resolves response
    /// `Content-Type` headers across Prometheus text, OpenMetrics 1.0/2.0, protobuf, and
    /// missing/unknown headers.
    /// Guarantees: `build_accept_header` and `resolve_response_format` delegate to
    /// `prometheus_expfmt::format` without warnings for supported types and fall back to text
    /// `0.0.4` with a warning otherwise.
    #[test]
    fn negotiates_accept_and_resolves_scrape_formats() {
        use prometheus_expfmt::format::FormatType;

        let om_accept = build_accept_header(true);
        assert!(om_accept.contains("application/openmetrics-text;version=1.0.0"));
        assert!(om_accept.contains("text/plain;version=1.0.0"));
        assert!(om_accept.contains("*/*;q="));

        let text_accept = build_accept_header(false);
        assert!(!text_accept.contains("application/openmetrics-text"));
        assert!(text_accept.contains("text/plain;version=1.0.0"));
        assert!(text_accept.contains("text/plain;version=0.0.4"));

        for (header, expected_type) in [
            ("text/plain; version=0.0.4", FormatType::TextPlain),
            (
                "text/plain; version=1.0.0; escaping=allow-utf-8",
                FormatType::TextPlain,
            ),
            (
                "application/openmetrics-text; version=1.0.0",
                FormatType::OpenMetrics,
            ),
            (
                "application/openmetrics-text; version=2.0.0",
                FormatType::OpenMetrics,
            ),
            (
                "application/vnd.google.protobuf; proto=io.prometheus.client.MetricFamily; encoding=delimited",
                FormatType::ProtoDelim,
            ),
        ] {
            let resolved = resolve_response_format(Some(header));
            assert_eq!(
                resolved.format.format_type(),
                expected_type,
                "header={header}"
            );
            assert!(resolved.warning.is_none(), "header={header}");
        }

        for (missing_or_unknown, enable_om2, expected_category) in [
            (None, true, "blank_content_type"),
            (Some(""), true, "blank_content_type"),
            (
                Some("text/plain; badparam"),
                true,
                "unparsable_content_type",
            ),
            (
                Some("application/openmetrics-text; version=2.0.0; secret=tok"),
                false,
                "openmetrics2_disabled",
            ),
            (
                Some("application/json; secret=tok"),
                true,
                "unsupported_content_type",
            ),
        ] {
            let resolved = if enable_om2 {
                resolve_response_format(missing_or_unknown)
            } else {
                resolve_scrape_format(
                    missing_or_unknown,
                    Some(ScrapeProtocol::PrometheusText0_0_4),
                    false,
                )
                .expect("fallback protocol prevents errors")
            };
            assert_eq!(resolved.format, Format::TEXT);
            let warning = resolved
                .warning
                .as_ref()
                .unwrap_or_else(|| panic!("expected warning for header={missing_or_unknown:?}"));
            let category = scrape_format_warning_category(warning);
            assert_eq!(category, expected_category, "header={missing_or_unknown:?}");
            assert!(!category.contains("tok"));
        }

        let url_with_secret =
            Url::parse("https://user:pass@127.0.0.1:9090/metrics?token=secret").expect("valid url");
        assert_eq!(target_instance_id(&url_with_secret), "127.0.0.1:9090");
    }

    /// Scenario: a target serves an OpenMetrics 2.0 payload with a counter (`st@`) and an integer
    /// native histogram.
    /// Guarantees: `resolve_response_format` + `ArrowDecoder` + `records_to_otap` produces valid
    /// OTAP batches that round-trip into OTLP `Sum` and `ExponentialHistogram` metrics.
    #[test]
    fn decodes_openmetrics_2_0_native_histogram_to_otap_and_otlp() {
        use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::metric::Data;

        let payload = concat!(
            "# TYPE requests counter\n",
            "requests{method=\"GET\"} 42 st@1700000000\n",
            "# TYPE latency histogram\n",
            "latency{service=\"api\"} {schema:0,count:3,sum:2.5,zero_count:1,zero_threshold:0.001,positive_spans:[0:2],positive_buckets:[1,1]} st@1700000000\n",
            "# EOF\n",
        );

        let resolved = resolve_response_format(Some(
            "application/openmetrics-text; version=2.0.0; charset=utf-8",
        ));
        assert!(resolved.warning.is_none());

        let mut decoder = ArrowDecoder::new();
        let scrape_ts_ms = 1_700_000_005_000_i64;
        let opts = DecodeOptions::new().with_timestamp_ms(scrape_ts_ms);
        let decoded = decoder
            .decode(payload.as_bytes(), &resolved.format, &opts)
            .expect("OpenMetrics 2.0 decode succeeds");
        assert_eq!(decoded.num_metrics(), 2);
        assert_eq!(decoded.num_data_points(), 2);

        let otap = records_to_otap(&decoded, true, scrape_ts_ms).expect("records_to_otap succeeds");
        let OtlpProtoMessage::Metrics(metrics_data) = otap_to_otlp(&otap) else {
            panic!("expected OtlpProtoMessage::Metrics");
        };

        let mut saw_sum = false;
        let mut saw_exp_hist = false;
        for metric in metrics_data
            .resource_metrics
            .iter()
            .flat_map(|rm| &rm.scope_metrics)
            .flat_map(|sm| &sm.metrics)
        {
            match metric.data.as_ref().expect("metric data") {
                Data::Sum(sum) => {
                    saw_sum = true;
                    assert_eq!(sum.data_points.len(), 1);
                    assert_eq!(
                        sum.data_points[0].start_time_unix_nano,
                        1_700_000_000_000_000_000
                    );
                }
                Data::ExponentialHistogram(hist) => {
                    saw_exp_hist = true;
                    assert_eq!(hist.data_points.len(), 1);
                    assert_eq!(hist.data_points[0].count, 3);
                    assert_eq!(hist.data_points[0].zero_count, 1);
                }
                other => panic!("unexpected metric data variant: {other:?}"),
            }
        }
        assert!(saw_sum, "expected decoded Sum metric");
        assert!(saw_exp_hist, "expected decoded ExponentialHistogram metric");
    }

    /// Scenario: `PrometheusReceiver` scrapes an HTTP target returning OpenMetrics 2.0 via
    /// `ScrapeManager` and `OtelTargetFetcher`.
    /// Guarantees: the outgoing request carries `X-Prometheus-Scrape-Timeout-Seconds` and
    /// `Accept-Encoding: identity`, and the OpenMetrics 2.0 counter (`st@1700000000`) decodes
    /// end-to-end without falling back to text `0.0.4` or overwriting its explicit start time.
    #[test]
    fn scrapes_openmetrics_2_0_and_sends_timeout_header_over_http() {
        use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
            metric::Data, number_data_point::Value as NumberValue,
        };

        let rt = setup_test_runtime();
        rt.block_on(async move {
            let payload = concat!(
                "# TYPE om2_requests counter\n",
                "om2_requests 9 st@1700000000\n",
                "# EOF\n",
            );
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local test listener");
            let addr = listener.local_addr().expect("listener address");
            let (req_tx, req_rx) = tokio::sync::oneshot::channel();

            let server = tokio::task::spawn_local(async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let raw = read_http_request_headers(&mut socket, 4096).await;
                    let _ = req_tx.send(raw);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/openmetrics-text; version=2.0.0; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });

            let receiver = PrometheusReceiver::new(Config {
                scrape_interval: Duration::from_secs(60),
                scrape_timeout: Duration::from_millis(5_500),
                initial_delay: Duration::ZERO,
                targets: vec![addr.to_string()],
                ..Config::default()
            })
            .expect("valid receiver config");

            let TestReceiverHarness {
                ctrl_chan,
                ctrl_tx,
                effect_handler,
                out_rx,
                runtime_ctrl_rx: _runtime_ctrl_rx,
            } = build_test_harness(4);

            let handle = tokio::task::spawn_local(async move {
                Box::new(receiver).start(ctrl_chan, effect_handler).await
            });

            let raw_req = tokio::time::timeout(Duration::from_secs(2), req_rx)
                .await
                .expect("request arrives")
                .expect("request channel open");
            let lower_req = raw_req.to_ascii_lowercase();
            assert!(
                lower_req.contains("x-prometheus-scrape-timeout-seconds: 5.5\r\n"),
                "missing scrape timeout header in request:\n{raw_req}"
            );
            assert!(
                lower_req.contains("accept-encoding: identity\r\n"),
                "missing identity Accept-Encoding header in request:\n{raw_req}"
            );

            let mut pdata = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                .await
                .expect("OpenMetrics 2.0 batch arrives")
                .expect("downstream channel open");
            assert_eq!(pdata.num_items(), 1);
            let otap = pdata
                .payload_ref()
                .otap_ref()
                .expect("OTAP arrow records");
            let OtlpProtoMessage::Metrics(metrics_data) = otap_to_otlp(otap) else {
                panic!("expected OtlpProtoMessage::Metrics");
            };
            let metrics: Vec<_> = metrics_data
                .resource_metrics
                .iter()
                .flat_map(|rm| &rm.scope_metrics)
                .flat_map(|sm| &sm.metrics)
                .collect();
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics[0].name, "om2_requests");
            let Some(Data::Sum(sum)) = &metrics[0].data else {
                panic!("expected Sum metric, got {:?}", metrics[0].data);
            };
            assert_eq!(sum.data_points.len(), 1);
            assert_eq!(
                sum.data_points[0].start_time_unix_nano,
                1_700_000_000_000_000_000
            );
            match sum.data_points[0].value {
                Some(NumberValue::AsDouble(v)) => assert!((v - 9.0).abs() < f64::EPSILON),
                Some(NumberValue::AsInt(v)) => assert_eq!(v, 9),
                other => panic!("unexpected counter value: {other:?}"),
            }

            ctrl_tx
                .send(NodeControlMsg::Shutdown {
                    deadline: StdInstant::now() + Duration::from_secs(1),
                    reason: "done".to_owned(),
                })
                .expect("send shutdown");
            let _ = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("receiver stops")
                .expect("task joins")
                .expect("clean exit");
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .expect("server stops")
                .expect("server task joins");
        });
    }

    /// Scenario: `OtelTargetFetcher` receives a response body exceeding `max_body_bytes`.
    /// Guarantees: it returns `ScrapeError::BodyTooLarge` and records `fetch_logged_error`.
    #[test]
    fn fetcher_rejects_oversized_response_body() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let payload = "metric_name 12345678901234567890\n";
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local test listener");
            let addr = listener.local_addr().expect("listener address");

            let server = tokio::task::spawn_local(async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });

            let config = Config {
                scrape_interval: Duration::from_secs(60),
                scrape_timeout: Duration::from_secs(5),
                targets: vec![addr.to_string()],
                ..Config::default()
            };
            let scrape_config = ScrapeConfig::new("test").with_max_body_bytes(16);
            let state = Rc::new(RefCell::new(SharedReceiverState {
                metrics: None,
                attempts: HashMap::new(),
                admitted_scrapes: 0,
                drain_deadline: None,
            }));
            let node_id = NodeId {
                index: 0,
                name: "prometheus".into(),
            };
            let fetcher = OtelTargetFetcher::new(&config, &scrape_config, Rc::clone(&state), &node_id)
                .expect("fetcher builds");
            let pool = BodyBufferPool::new(std::num::NonZeroUsize::MIN, 1024);
            let target =
                ScrapeTarget::parse(&format!("http://{addr}/metrics")).expect("valid target");

            let err = fetcher
                .fetch(&target, &pool)
                .await
                .expect_err("oversized body must fail");
            assert!(
                matches!(err, ScrapeError::BodyTooLarge { limit_bytes: 16 }),
                "unexpected error: {err:?}"
            );
            assert!(
                state
                    .borrow()
                    .attempts
                    .get(target.url())
                    .is_some_and(|a| a.fetch_logged_error)
            );
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .expect("server stops")
                .expect("server joins");
        });
    }

    /// Scenario: `DrainIngress` arrives while the receiver is blocked sending chunk 2 of an
    /// admitted multi-chunk scrape onto a full downstream channel that never drains.
    /// Guarantees: the receiver stays alive until the drain deadline (verified via
    /// `CollectTelemetry` while blocked), honors a tightened subsequent `DrainIngress` deadline,
    /// emits `ReceiverDrained`, and records `scrapes_failed` and `scrape_duration_ns` in terminal
    /// telemetry for the interrupted scrape.
    #[test]
    fn exits_at_drain_deadline_when_downstream_stays_full() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let payload = concat!(
                "# TYPE drain_metric_0 counter\ndrain_metric_0 1\n",
                "# TYPE drain_metric_1 counter\ndrain_metric_1 2\n",
            );
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local test listener");
            let addr = listener.local_addr().expect("listener address");

            let server = tokio::task::spawn_local(async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let _ = read_http_request_headers(&mut socket, 4096).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });

            let mut receiver = PrometheusReceiver::new(Config {
                scrape_interval: Duration::from_secs(60),
                scrape_timeout: Duration::from_secs(5),
                initial_delay: Duration::ZERO,
                max_data_points_per_batch: 1,
                targets: vec![addr.to_string()],
                ..Config::default()
            })
            .expect("valid receiver config");
            let _registry = attach_test_metrics(&mut receiver);

            let TestReceiverHarness {
                ctrl_chan,
                ctrl_tx,
                effect_handler,
                out_rx,
                mut runtime_ctrl_rx,
            } = build_test_harness(1);

            let handle = tokio::task::spawn_local(async move {
                Box::new(receiver).start(ctrl_chan, effect_handler).await
            });

            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .expect("server completes response")
                .expect("server task joins");
            tokio::time::timeout(Duration::from_secs(2), async {
                while out_rx.is_empty() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("first chunk fills downstream channel");

            // Send a far drain deadline followed by `CollectTelemetry`; receiving the snapshot
            // proves `DrainIngress` was processed in FIFO order while the receiver stayed blocked
            // waiting to drain chunk 2 rather than exiting early.
            ctrl_tx
                .send(NodeControlMsg::DrainIngress {
                    deadline: StdInstant::now() + Duration::from_secs(10),
                    reason: "long drain deadline".to_owned(),
                })
                .expect("send initial drain ingress");

            let (reports_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(4);
            ctrl_tx
                .send(NodeControlMsg::CollectTelemetry { metrics_reporter })
                .expect("send collect telemetry while blocked on drain");
            let live_snap = tokio::time::timeout(Duration::from_secs(2), reports_rx.recv_async())
                .await
                .expect("telemetry report arrives while blocked on drain")
                .expect("telemetry channel open");
            let live = [live_snap];
            assert_eq!(counter_value(&live, "scrapes.started"), 1);
            assert_eq!(counter_value(&live, "batches.sent"), 1);
            assert_eq!(counter_value(&live, "scrapes.completed"), 0);
            assert_eq!(counter_value(&live, "scrapes.failed"), 0);

            // Tighten the drain deadline to now so the receiver exits deterministically.
            ctrl_tx
                .send(NodeControlMsg::DrainIngress {
                    deadline: StdInstant::now(),
                    reason: "tighten drain deadline".to_owned(),
                })
                .expect("send tightened drain ingress");

            let terminal = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("receiver exits at drain deadline")
                .expect("task joins")
                .expect("clean exit on drain timeout");

            let ctrl_event = tokio::time::timeout(Duration::from_secs(1), runtime_ctrl_rx.recv())
                .await
                .expect("runtime control message arrives")
                .expect("runtime control channel open");
            assert!(matches!(
                ctrl_event,
                RuntimeControlMsg::ReceiverDrained { .. }
            ));

            assert_eq!(counter_value(terminal.metrics(), "scrapes.failed"), 1);
            assert_eq!(counter_value(terminal.metrics(), "scrapes.completed"), 0);
            assert!(
                find_metric(terminal.metrics(), "scrape.duration.ns")
                    .is_some_and(|v| !v.is_zero()),
                "expected scrape.duration.ns recorded on drain deadline expiry"
            );

            assert!(out_rx.try_recv().is_ok(), "first chunk remains buffered");
            assert!(out_rx.try_recv().is_err(), "second chunk was not delivered");
        });
    }

    /// Scenario: `DrainIngress` arrives during a long `initial_delay` for both static `targets`
    /// and `dns_sd_targets`.
    /// Guarantees: the receiver exits immediately without connecting to the target and emits
    /// `ReceiverDrained`.
    #[test]
    fn cancels_initial_delay_on_drain_ingress_without_scraping() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            for use_dns_sd in [false, true] {
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind local test listener");
                let addr = listener.local_addr().expect("listener address");
                let accepted = Rc::new(std::cell::Cell::new(false));
                let accepted_srv = Rc::clone(&accepted);
                let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();

                let server = tokio::task::spawn_local(async move {
                    tokio::select! {
                        res = listener.accept() => {
                            if res.is_ok() {
                                accepted_srv.set(true);
                            }
                        }
                        _ = stop_rx => {}
                    }
                });

                let mut config = Config {
                    scrape_interval: Duration::from_secs(60),
                    scrape_timeout: Duration::from_secs(5),
                    initial_delay: Duration::from_secs(30),
                    ..Config::default()
                };
                if use_dns_sd {
                    config.dns_sd_targets = vec![addr.to_string()];
                } else {
                    config.targets = vec![addr.to_string()];
                }
                let receiver = PrometheusReceiver::new(config).expect("valid receiver config");

                let TestReceiverHarness {
                    ctrl_chan,
                    ctrl_tx,
                    effect_handler,
                    out_rx: _out_rx,
                    mut runtime_ctrl_rx,
                } = build_test_harness(2);

                let handle = tokio::task::spawn_local(async move {
                    Box::new(receiver).start(ctrl_chan, effect_handler).await
                });

                ctrl_tx
                    .send(NodeControlMsg::DrainIngress {
                        deadline: StdInstant::now() + Duration::from_secs(1),
                        reason: "drain during initial_delay".to_owned(),
                    })
                    .expect("send drain ingress");

                let _ = tokio::time::timeout(Duration::from_secs(2), handle)
                    .await
                    .expect("receiver exits without waiting for 30s initial_delay")
                    .expect("task joins")
                    .expect("clean exit");

                let ctrl_event =
                    tokio::time::timeout(Duration::from_secs(1), runtime_ctrl_rx.recv())
                        .await
                        .expect("runtime control message arrives")
                        .expect("runtime control channel open");
                assert!(
                    matches!(ctrl_event, RuntimeControlMsg::ReceiverDrained { .. }),
                    "use_dns_sd={use_dns_sd}"
                );
                let _ = stop_tx.send(());
                tokio::time::timeout(Duration::from_secs(2), server)
                    .await
                    .expect("server stops")
                    .expect("server joins");
                assert!(
                    !accepted.get(),
                    "target should not be scraped during initial_delay (use_dns_sd={use_dns_sd})"
                );
            }
        });
    }

    /// Scenario: `PrometheusReceiver` runs across multiple ticks with `dns_sd_targets` against a
    /// local loopback server returning HTTP 500 on tick 1 and HTTP 200 on subsequent ticks.
    /// Guarantees: the per-tick DNS refresh loop re-scrapes the target, clears failed attempt
    /// state between ticks, delivers tick 2's metrics downstream, and records accurate started,
    /// failed, and completed counters.
    #[test]
    fn scrapes_and_refreshes_dns_sd_targets() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let payload = "# TYPE dns_tick counter\ndns_tick 7\n";
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local test listener");
            let addr = listener.local_addr().expect("listener address");
            let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();

            // Real loopback TCP I/O cannot run under paused Tokio time; use a generous 5s failure
            // guard with no wall-clock lower-bound assertions.
            let server = tokio::task::spawn_local(async move {
                let mut count = 0usize;
                loop {
                    tokio::select! {
                        res = listener.accept() => {
                            let Ok((mut socket, _)) = res else { break };
                            let _ = read_http_request_headers(&mut socket, 4096).await;
                            count += 1;
                            let response = if count == 1 {
                                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    .to_owned()
                            } else {
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    payload.len(),
                                    payload
                                )
                            };
                            let _ = socket.write_all(response.as_bytes()).await;
                        }
                        _ = &mut stop_rx => break,
                    }
                }
            });

            let mut receiver = PrometheusReceiver::new(Config {
                scrape_interval: Duration::from_millis(100),
                scrape_timeout: Duration::from_millis(100),
                initial_delay: Duration::ZERO,
                dns_sd_targets: vec![addr.to_string()],
                ..Config::default()
            })
            .expect("valid receiver config");
            let _registry = attach_test_metrics(&mut receiver);

            let TestReceiverHarness {
                ctrl_chan,
                ctrl_tx,
                effect_handler,
                out_rx,
                runtime_ctrl_rx: _runtime_ctrl_rx,
            } = build_test_harness(4);

            let handle = tokio::task::spawn_local(async move {
                Box::new(receiver).start(ctrl_chan, effect_handler).await
            });

            let mut pdata = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
                .await
                .expect("second tick delivers metrics after first tick HTTP 500")
                .expect("downstream channel open");
            assert_eq!(pdata.num_items(), 1);

            ctrl_tx
                .send(NodeControlMsg::Shutdown {
                    deadline: StdInstant::now() + Duration::from_secs(1),
                    reason: "done".to_owned(),
                })
                .expect("send shutdown");
            let terminal = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("receiver stops")
                .expect("task joins")
                .expect("clean exit");
            let _ = stop_tx.send(());
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .expect("server stops")
                .expect("server joins");

            assert!(counter_value(terminal.metrics(), "scrapes.started") >= 2);
            assert_eq!(counter_value(terminal.metrics(), "scrapes.failed"), 1);
            assert!(counter_value(terminal.metrics(), "scrapes.completed") >= 1);
            assert!(counter_value(terminal.metrics(), "batches.sent") >= 1);
        });
    }

    /// Scenario: `OtelTargetFetcher` encounters an HTTP transport error on a target URL carrying
    /// basic-auth credentials and query parameters.
    /// Guarantees: the returned `ScrapeError` message does not leak the username, password, or
    /// query token.
    #[test]
    fn fetcher_redacts_url_credentials_and_query_on_http_error() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local test listener");
            let addr = listener.local_addr().expect("listener address");

            let server = tokio::task::spawn_local(async move {
                if let Ok((socket, _)) = listener.accept().await {
                    drop(socket);
                }
            });

            let config = Config {
                scrape_interval: Duration::from_secs(60),
                scrape_timeout: Duration::from_secs(5),
                targets: vec![addr.to_string()],
                ..Config::default()
            };
            let scrape_config = ScrapeConfig::new("test");
            let state = Rc::new(RefCell::new(SharedReceiverState {
                metrics: None,
                attempts: HashMap::new(),
                admitted_scrapes: 0,
                drain_deadline: None,
            }));
            let node_id = NodeId {
                index: 0,
                name: "prometheus".into(),
            };
            let fetcher = OtelTargetFetcher::new(&config, &scrape_config, state, &node_id)
                .expect("fetcher builds");
            let pool = BodyBufferPool::new(std::num::NonZeroUsize::MIN, 1024);
            let target = ScrapeTarget::parse(&format!(
                "http://secret_user:secret_pass@{addr}/metrics?token=secret_tok"
            ))
            .expect("valid target");

            let err = fetcher
                .fetch(&target, &pool)
                .await
                .expect_err("prematurely closed socket must fail");
            let msg = err.to_string();
            assert!(!msg.contains("secret_user"), "leaked username: {msg}");
            assert!(!msg.contains("secret_pass"), "leaked password: {msg}");
            assert!(!msg.contains("secret_tok"), "leaked query token: {msg}");
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .expect("server stops")
                .expect("server joins");
        });
    }

    /// Scenario: `OtelTargetFetcher` encounters HTTP 500, unsupported `Content-Encoding`,
    /// oversized `Content-Length` (before leasing a pool buffer), oversized streaming body
    /// without `Content-Length`, and a header timeout.
    /// Guarantees: each failure maps to the expected `ScrapeError` variant, sets
    /// `fetch_logged_error`, and leaves zero leased pool buffers.
    #[test]
    fn fetcher_handles_status_encoding_body_limit_and_timeout_errors() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let responses = [
                (
                    "http_500",
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ),
                (
                    "zstd_encoding",
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Encoding: zstd\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd",
                ),
                (
                    "content_length_precheck",
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: 32\r\nConnection: close\r\n\r\nmetric_name 12345678901234567890",
                ),
                (
                    "streaming_body_too_large",
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nConnection: close\r\n\r\nmetric_name 12345678901234567890\n",
                ),
            ];

            for (case, raw_response) in responses {
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind local test listener");
                let addr = listener.local_addr().expect("listener address");
                let raw_response = raw_response.to_owned();

                let server = tokio::task::spawn_local(async move {
                    if let Ok((mut socket, _)) = listener.accept().await {
                        let _ = read_http_request_headers(&mut socket, 4096).await;
                        let _ = socket.write_all(raw_response.as_bytes()).await;
                    }
                });

                let config = Config {
                    scrape_interval: Duration::from_secs(60),
                    scrape_timeout: Duration::from_secs(5),
                    targets: vec![addr.to_string()],
                    ..Config::default()
                };
                let scrape_config = ScrapeConfig::new("test").with_max_body_bytes(16);
                let state = Rc::new(RefCell::new(SharedReceiverState {
                    metrics: None,
                    attempts: HashMap::new(),
                    admitted_scrapes: 0,
                    drain_deadline: None,
                }));
                let node_id = NodeId {
                    index: 0,
                    name: "prometheus".into(),
                };
                let fetcher =
                    OtelTargetFetcher::new(&config, &scrape_config, Rc::clone(&state), &node_id)
                        .expect("fetcher builds");
                let pool = BodyBufferPool::new(std::num::NonZeroUsize::MIN, 1024);
                let target =
                    ScrapeTarget::parse(&format!("http://{addr}/metrics")).expect("valid target");

                let err = fetcher
                    .fetch(&target, &pool)
                    .await
                    .expect_err("expected fetch error");
                match case {
                    "http_500" => assert!(
                        matches!(err, ScrapeError::UnexpectedStatus { status: 500 }),
                        "case={case} err={err:?}"
                    ),
                    "zstd_encoding" => assert!(
                        matches!(err, ScrapeError::UnsupportedEncoding { .. }),
                        "case={case} err={err:?}"
                    ),
                    "content_length_precheck" => {
                        assert!(
                            matches!(err, ScrapeError::BodyTooLarge { limit_bytes: 16 }),
                            "case={case} err={err:?}"
                        );
                        assert_eq!(
                            pool.total_buffers_created(),
                            0,
                            "Content-Length pre-check must reject before pool.acquire"
                        );
                    }
                    "streaming_body_too_large" => assert!(
                        matches!(err, ScrapeError::BodyTooLarge { limit_bytes: 16 }),
                        "case={case} err={err:?}"
                    ),
                    other => panic!("unexpected case {other}"),
                }
                assert_eq!(pool.active_leases(), 0, "case={case}");
                assert!(
                    state
                        .borrow()
                        .attempts
                        .get(target.url())
                        .is_some_and(|a| a.fetch_logged_error),
                    "case={case}"
                );
                tokio::time::timeout(Duration::from_secs(2), server)
                    .await
                    .expect("server stops")
                    .expect("server joins");
            }

            // Header timeout case (real loopback TCP I/O with stalled server).
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local test listener");
            let addr = listener.local_addr().expect("listener address");
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let server = tokio::task::spawn_local(async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let _ = read_http_request_headers(&mut socket, 4096).await;
                    let _ = release_rx.await;
                }
            });

            let config = Config {
                scrape_interval: Duration::from_secs(60),
                scrape_timeout: Duration::from_millis(50),
                targets: vec![addr.to_string()],
                ..Config::default()
            };
            let scrape_config = ScrapeConfig::new("test")
                .with_scrape_interval(Duration::from_secs(60))
                .with_scrape_timeout(Duration::from_millis(50));
            let state = Rc::new(RefCell::new(SharedReceiverState {
                metrics: None,
                attempts: HashMap::new(),
                admitted_scrapes: 0,
                drain_deadline: None,
            }));
            let node_id = NodeId {
                index: 0,
                name: "prometheus".into(),
            };
            let fetcher =
                OtelTargetFetcher::new(&config, &scrape_config, Rc::clone(&state), &node_id)
                    .expect("fetcher builds");
            let pool = BodyBufferPool::new(std::num::NonZeroUsize::MIN, 1024);
            let target =
                ScrapeTarget::parse(&format!("http://{addr}/metrics")).expect("valid target");

            let err = tokio::time::timeout(Duration::from_secs(2), fetcher.fetch(&target, &pool))
                .await
                .expect("fetch times out before guard")
                .expect_err("stalled headers must time out");
            assert!(
                matches!(err, ScrapeError::TimedOut { .. }),
                "unexpected timeout error: {err:?}"
            );
            assert_eq!(pool.active_leases(), 0);
            assert!(
                state
                    .borrow()
                    .attempts
                    .get(target.url())
                    .is_some_and(|a| a.fetch_logged_error)
            );
            let _ = release_tx.send(());
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .expect("server stops")
                .expect("server joins");
        });
    }

    /// Scenario: `PrometheusReceiver` scrapes one healthy target and one target returning HTTP
    /// 200 with a malformed OpenMetrics payload missing `# EOF`.
    /// Guarantees: `PrometheusReceiverMetrics` records accurate `scrapes.started`,
    /// `scrapes.completed`, `scrapes.failed`, `data.points.decoded`, `batches.sent`, and
    /// `scrape.duration.ns` across both outcomes.
    #[test]
    fn records_metrics_for_successful_and_malformed_scrapes() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let good_payload = "# TYPE good_metric counter\ngood_metric 1\n";
            let bad_payload = "# TYPE broken_om counter\nbroken_om 1\n";

            let good_listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind good listener");
            let good_addr = good_listener.local_addr().expect("good addr");
            let bad_listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind bad listener");
            let bad_addr = bad_listener.local_addr().expect("bad addr");

            let good_server = tokio::task::spawn_local(async move {
                if let Ok((mut socket, _)) = good_listener.accept().await {
                    let _ = read_http_request_headers(&mut socket, 4096).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        good_payload.len(),
                        good_payload
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });
            let bad_server = tokio::task::spawn_local(async move {
                if let Ok((mut socket, _)) = bad_listener.accept().await {
                    let _ = read_http_request_headers(&mut socket, 4096).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/openmetrics-text; version=1.0.0; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        bad_payload.len(),
                        bad_payload
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });

            let mut receiver = PrometheusReceiver::new(Config {
                scrape_interval: Duration::from_secs(60),
                scrape_timeout: Duration::from_secs(5),
                initial_delay: Duration::ZERO,
                targets: vec![good_addr.to_string(), bad_addr.to_string()],
                ..Config::default()
            })
            .expect("valid receiver config");
            let _registry = attach_test_metrics(&mut receiver);

            let TestReceiverHarness {
                ctrl_chan,
                ctrl_tx,
                effect_handler,
                out_rx,
                runtime_ctrl_rx: _runtime_ctrl_rx,
            } = build_test_harness(4);

            let handle = tokio::task::spawn_local(async move {
                Box::new(receiver).start(ctrl_chan, effect_handler).await
            });

            let mut pdata = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                .await
                .expect("good batch arrives")
                .expect("downstream open");
            assert_eq!(pdata.num_items(), 1);
            tokio::time::timeout(Duration::from_secs(2), good_server)
                .await
                .expect("good server stops")
                .expect("good server joins");
            tokio::time::timeout(Duration::from_secs(2), bad_server)
                .await
                .expect("bad server stops")
                .expect("bad server joins");

            let mut started = 0;
            let mut completed = 0;
            let mut failed = 0;
            let mut decoded = 0;
            let mut sent = 0;
            let mut saw_duration = false;

            tokio::time::timeout(Duration::from_secs(2), async {
                while completed + failed < 2 {
                    let (reports_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(4);
                    ctrl_tx
                        .send(NodeControlMsg::CollectTelemetry { metrics_reporter })
                        .expect("send collect telemetry");
                    if let Ok(Ok(snap)) =
                        tokio::time::timeout(Duration::from_millis(50), reports_rx.recv_async())
                            .await
                    {
                        let slice = [snap];
                        started += counter_value(&slice, "scrapes.started");
                        completed += counter_value(&slice, "scrapes.completed");
                        failed += counter_value(&slice, "scrapes.failed");
                        decoded += counter_value(&slice, "data.points.decoded");
                        sent += counter_value(&slice, "batches.sent");
                        saw_duration |= find_metric(&slice, "scrape.duration.ns")
                            .is_some_and(|v| !v.is_zero());
                    }
                }
            })
            .await
            .expect("both scrapes complete before timeout");

            ctrl_tx
                .send(NodeControlMsg::Shutdown {
                    deadline: StdInstant::now() + Duration::from_secs(1),
                    reason: "done".to_owned(),
                })
                .expect("send shutdown");
            let terminal = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("receiver stops")
                .expect("task joins")
                .expect("clean exit");
            let rem = terminal.metrics();
            started += counter_value(rem, "scrapes.started");
            completed += counter_value(rem, "scrapes.completed");
            failed += counter_value(rem, "scrapes.failed");
            decoded += counter_value(rem, "data.points.decoded");
            sent += counter_value(rem, "batches.sent");
            saw_duration |= find_metric(rem, "scrape.duration.ns").is_some_and(|v| !v.is_zero());

            assert_eq!(started, 2);
            assert_eq!(completed, 1);
            assert_eq!(failed, 1);
            assert_eq!(decoded, 1);
            assert_eq!(sent, 1);
            assert!(saw_duration, "expected non-zero scrape.duration.ns");
        });
    }

    /// Scenario: the downstream channel is closed before a multi-chunk scrape (`2` metrics with
    /// `max_data_points_per_batch = 1`) emits its first batch.
    /// Guarantees: chunk 1 records one `send.failures` and one `data.points.decoded`, chunk 2 is
    /// short-circuited without incrementing either counter again, and `on_scrape_complete` counts
    /// the scrape as `scrapes.failed == 1` (`scrapes.completed == 0`).
    #[test]
    fn short_circuits_remaining_chunks_on_closed_downstream_channel() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let payload = concat!(
                "# TYPE closed_metric_0 counter\nclosed_metric_0 1\n",
                "# TYPE closed_metric_1 counter\nclosed_metric_1 2\n",
            );
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local test listener");
            let addr = listener.local_addr().expect("listener address");

            let server = tokio::task::spawn_local(async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let _ = read_http_request_headers(&mut socket, 4096).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });

            let mut receiver = PrometheusReceiver::new(Config {
                scrape_interval: Duration::from_secs(60),
                scrape_timeout: Duration::from_secs(5),
                initial_delay: Duration::ZERO,
                max_data_points_per_batch: 1,
                targets: vec![addr.to_string()],
                ..Config::default()
            })
            .expect("valid receiver config");
            let _registry = attach_test_metrics(&mut receiver);

            let TestReceiverHarness {
                ctrl_chan,
                ctrl_tx,
                effect_handler,
                out_rx,
                runtime_ctrl_rx: _runtime_ctrl_rx,
            } = build_test_harness(1);
            // Drop downstream receiver so sends fail with `SendError::Closed`.
            drop(out_rx);

            let handle = tokio::task::spawn_local(async move {
                Box::new(receiver).start(ctrl_chan, effect_handler).await
            });

            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .expect("server stops")
                .expect("server joins");

            let mut send_failures = 0;
            let mut decoded = 0;
            let mut batches_sent = 0;
            let mut failed = 0;
            let mut completed = 0;

            tokio::time::timeout(Duration::from_secs(2), async {
                while failed < 1 {
                    let (reports_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(4);
                    ctrl_tx
                        .send(NodeControlMsg::CollectTelemetry { metrics_reporter })
                        .expect("send collect telemetry");
                    if let Ok(Ok(snap)) =
                        tokio::time::timeout(Duration::from_millis(50), reports_rx.recv_async())
                            .await
                    {
                        let slice = [snap];
                        send_failures += counter_value(&slice, "send.failures");
                        decoded += counter_value(&slice, "data.points.decoded");
                        batches_sent += counter_value(&slice, "batches.sent");
                        failed += counter_value(&slice, "scrapes.failed");
                        completed += counter_value(&slice, "scrapes.completed");
                    }
                }
            })
            .await
            .expect("failed scrape completes before timeout");

            ctrl_tx
                .send(NodeControlMsg::Shutdown {
                    deadline: StdInstant::now() + Duration::from_secs(1),
                    reason: "done".to_owned(),
                })
                .expect("send shutdown");
            let terminal = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("receiver stops")
                .expect("task joins")
                .expect("clean exit");
            let rem = terminal.metrics();
            send_failures += counter_value(rem, "send.failures");
            decoded += counter_value(rem, "data.points.decoded");
            batches_sent += counter_value(rem, "batches.sent");
            failed += counter_value(rem, "scrapes.failed");
            completed += counter_value(rem, "scrapes.completed");

            assert_eq!(send_failures, 1);
            assert_eq!(decoded, 1);
            assert_eq!(batches_sent, 0);
            assert_eq!(failed, 1);
            assert_eq!(completed, 0);
        });
    }

    /// Scenario: `Shutdown` with a long deadline arrives while the receiver is parked awaiting
    /// downstream capacity on chunk 2 of a multi-chunk scrape.
    /// Guarantees: the receiver exits immediately without waiting for the shutdown deadline and
    /// does not emit `RuntimeControlMsg::ReceiverDrained`.
    #[test]
    fn shutdown_exits_immediately_under_backpressure_without_receiver_drained() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let payload = concat!(
                "# TYPE shutdown_metric_0 counter\nshutdown_metric_0 1\n",
                "# TYPE shutdown_metric_1 counter\nshutdown_metric_1 2\n",
            );
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind local test listener");
            let addr = listener.local_addr().expect("listener address");

            let server = tokio::task::spawn_local(async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let _ = read_http_request_headers(&mut socket, 4096).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });

            let receiver = PrometheusReceiver::new(Config {
                scrape_interval: Duration::from_secs(60),
                scrape_timeout: Duration::from_secs(5),
                initial_delay: Duration::ZERO,
                max_data_points_per_batch: 1,
                targets: vec![addr.to_string()],
                ..Config::default()
            })
            .expect("valid receiver config");

            let TestReceiverHarness {
                ctrl_chan,
                ctrl_tx,
                effect_handler,
                out_rx,
                mut runtime_ctrl_rx,
            } = build_test_harness(1);

            let handle = tokio::task::spawn_local(async move {
                Box::new(receiver).start(ctrl_chan, effect_handler).await
            });

            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .expect("server completes")
                .expect("server joins");
            tokio::time::timeout(Duration::from_secs(2), async {
                while out_rx.is_empty() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("first chunk fills downstream channel");

            ctrl_tx
                .send(NodeControlMsg::Shutdown {
                    deadline: StdInstant::now() + Duration::from_secs(30),
                    reason: "immediate shutdown under backpressure".to_owned(),
                })
                .expect("send shutdown");

            let _ = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("receiver exits immediately on Shutdown")
                .expect("task joins")
                .expect("clean exit");
            assert!(
                runtime_ctrl_rx.try_recv().is_err(),
                "Shutdown must not emit ReceiverDrained"
            );
        });
    }
}
