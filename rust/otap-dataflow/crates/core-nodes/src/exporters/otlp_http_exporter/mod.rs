// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! OTLP exporter via HTTP
//!
//! This exporter sends telemetry data to an OTLP server using the HTTP Protocol.
//!
//! ToDo:
//! - Proxy settings
//! - JSON encoding payloads (currently only proto is supported and it's not configurable)
//! - Unit test metrics reporting

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = OTLP_HTTP_EXPORTER_URN,
    target = "otel.exporter.otlp_http",
);

use std::future::poll_fn;
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use http::{HeaderMap, HeaderValue, StatusCode};
use linkme::distributed_slice;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_engine::config::ExporterConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::control::{AckMsg, NackMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::{Error as EngineError, ExporterErrorKind};
use otel_arrow_dfe_engine::exporter::ExporterWrapper;
use otel_arrow_dfe_engine::local::exporter::{EffectHandler, Exporter};
use otel_arrow_dfe_engine::message::{ExporterInbox, Message};
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_engine::wiring_contract::WiringContract;
use otel_arrow_dfe_engine::{ConsumerEffectHandlerExtension, ExporterFactory};
#[cfg(test)]
use otel_arrow_dfe_pdata::TryIntoWithOptions;
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::{
    ExportLogsPartialSuccess, ExportLogsServiceResponse,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::{
    ExportMetricsPartialSuccess, ExportMetricsServiceResponse,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::trace::v1::{
    ExportTracePartialSuccess, ExportTraceServiceResponse,
};
#[cfg(test)]
use otel_arrow_dfe_pdata_codec::OtapPayload;
use otel_arrow_dfe_pdata_codec::{EncodePolicy, PdataEncoding};
use otel_arrow_dfe_telemetry::diagnostics::DiagnosticErrorKind;
use prost::Message as _;
use reqwest::{Client, Response};
use secrecy::ExposeSecret;
use tokio_util::sync::CancellationToken;

use self::config::Config;
use self::diagnostics::{NotificationOperation, emit_notification, emit_preparation};
use super::tls_reload::LocalTlsReloadTask;
use otel_arrow_dfe_otap::OTAP_EXPORTER_FACTORIES;
use otel_arrow_dfe_otap::client_tls_reload::{ClientTlsGeneration, ClientTlsProvider};
use otel_arrow_dfe_otap::http::otlp::{
    LOGS_PATH, METRICS_PATH, PROTOBUF_CONTENT_TYPE, RpcStatus, TRACES_PATH,
};
use otel_arrow_dfe_otap::http::settings::{HttpClientError, HttpClientSettings};
use otel_arrow_dfe_otap::http_client_auth::*;
use otel_arrow_dfe_otap::metrics::CompletedExporterAttempt;
use otel_arrow_dfe_otap::otlp::exporter::InFlightExports;
use otel_arrow_dfe_otap::pdata::{OtapPdata, PdataDelivery, PdataEffectHandlerExtension};

mod config;
mod diagnostics;
mod metrics;

use self::metrics::{OtlpHttpExporterErrorType, OtlpHttpExporterMetrics};

/// The URN for the OTLP HTTP exporter
pub const OTLP_HTTP_EXPORTER_URN: &str = "urn:otel:exporter:otlp_http";

/// Raises the shared auth warnings under this exporter's event namespace.
const HTTP_AUTH_EVENTS: HttpClientAuthProviderEvents = HttpClientAuthProviderEvents {
    validate_header_name: otel_arrow_dfe_otap::http::settings::validate_http_header_name,
    on_invalid: |source, error| {
        otel_warn!("otlp.exporter.http.auth.invalid", source = %source, error = %error);
    },
    on_stream_closed: |source| {
        otel_warn!(
            "otlp.exporter.http.auth.stream_closed",
            source = %source,
            message = "auth provider closed its stream; \
                no further auth refreshes will arrive"
        );
    },
};

const TLS_INSTALL_RETRY_MIN: Duration = Duration::from_secs(5);
const TLS_INSTALL_RETRY_MAX: Duration = Duration::from_secs(60);

/// Exporter that sends OTLP data via HTTP
pub struct OtlpHttpExporter {
    config: Config,
    metrics: OtlpHttpExporterMetrics,
    /// Optional auth provider resolved from capabilities. When bound,
    /// authentication is injected on every outgoing request; when absent, the
    /// exporter behaves exactly as before.
    auth_provider: Option<Box<dyn HttpClientAuthProvider>>,
}

/// Declare the OTLP HTTP Exporter as a local exporter factory
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Exporter)]
#[distributed_slice(OTAP_EXPORTER_FACTORIES)]
pub static OTLP_HTTP_EXPORTER: ExporterFactory<OtapPdata> = ExporterFactory {
    name: OTLP_HTTP_EXPORTER_URN,
    create: factory_create,
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config,
};

/// Validates the OTLP HTTP exporter configuration at config load time.
///
/// Runs before any node is started (initial load and live reconfigure), so bad
/// configuration is rejected fast and attributed to the offending node rather
/// than surfacing as an opaque client error at startup.
fn validate_config(config: &serde_json::Value) -> Result<(), ConfigError> {
    let cfg: Config =
        serde_json::from_value(config.clone()).map_err(|e| ConfigError::InvalidUserConfig {
            error: e.to_string(),
        })?;
    cfg.http
        .validate()
        .map_err(|e| ConfigError::InvalidUserConfig {
            error: e.to_string(),
        })?;
    Ok(())
}

fn factory_create(
    pipeline: PipelineContext,
    node: NodeId,
    node_config: Arc<NodeUserConfig>,
    exporter_config: &ExporterConfig,
    capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ExporterWrapper<OtapPdata>, ConfigError> {
    Ok(ExporterWrapper::local(
        OtlpHttpExporter::from_config(pipeline, &node_config.config, capabilities)?,
        node,
        node_config,
        exporter_config,
    ))
}

impl OtlpHttpExporter {
    /// create a new instance of the `[OtlpHttpExporter]` from json config value
    pub(crate) fn from_config(
        pipeline_ctx: PipelineContext,
        config: &serde_json::Value,
        capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
    ) -> Result<Self, ConfigError> {
        let config: Config = serde_json::from_value(config.clone()).map_err(|e| {
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: e.to_string(),
            }
        })?;

        // validate the endpoint URL
        _ = reqwest::Url::parse(&config.endpoint).map_err(|e| ConfigError::InvalidUserConfig {
            error: format!("invalid endpoint URL: {e}"),
        })?;

        // validate the endpoint overrides if supplied
        if let Some(endpoint) = config.logs_endpoint.as_ref() {
            _ = reqwest::Url::parse(endpoint).map_err(|e| ConfigError::InvalidUserConfig {
                error: format!("invalid logs endpoint URL: {e}"),
            })?;
        }
        if let Some(endpoint) = config.metrics_endpoint.as_ref() {
            _ = reqwest::Url::parse(endpoint).map_err(|e| ConfigError::InvalidUserConfig {
                error: format!("invalid metrics endpoint URL: {e}"),
            })?;
        }
        if let Some(endpoint) = config.traces_endpoint.as_ref() {
            _ = reqwest::Url::parse(endpoint).map_err(|e| ConfigError::InvalidUserConfig {
                error: format!("invalid traces endpoint URL: {e}"),
            })?;
        }

        if let Some(tls) = &config.http.tls {
            // server_name not currently supported
            if let Some(_server_name) = &tls.server_name {
                return Err(ConfigError::InvalidUserConfig {
                    error: "TLS configuration error: server_name_override is not supported by \
                    the current Rust OTLP HTTP client implementation (reqwest/rustls) remove \
                    server_name_override."
                        .into(),
                });
            }

            if let Some(true) = tls.insecure {
                // Keeping with the same behaviour in the golang collector: if this is
                // configured, but the endpoints are start with https, we still send the
                // request using https. Just warn about the ignored config mismatch.
                let wants_https = config.endpoint.starts_with("https://")
                    || config
                        .logs_endpoint
                        .as_ref()
                        .map(|e| e.starts_with("https://"))
                        .unwrap_or(false)
                    || config
                        .metrics_endpoint
                        .as_ref()
                        .map(|e| e.starts_with("https://"))
                        .unwrap_or(false)
                    || config
                        .traces_endpoint
                        .as_ref()
                        .map(|e| e.starts_with("https://"))
                        .unwrap_or(false);
                if wants_https {
                    otel_warn!(
                        "otlp.exporter.http.validate_insecure_flag",
                        message = "config setting http.tls.insecure = true is ignored. \
                            requests will still be sent with TLS to endpoints configured \
                            with scheme https"
                    )
                }
            }
        }

        let auth_provider = new_http_client_auth_provider(
            capabilities,
            HttpClientAuthProviders::BEARER_TOKEN
                | HttpClientAuthProviders::API_KEY
                | HttpClientAuthProviders::BASIC,
        )?;

        let metrics = OtlpHttpExporterMetrics::register(&pipeline_ctx, auth_provider.as_deref());

        Ok(Self {
            config,
            metrics,
            auth_provider,
        })
    }
}

#[derive(Debug)]
struct CompletedExport {
    diagnostic_started_at: Instant,
    attempt: CompletedExporterAttempt<(), ServiceRequestError>,
    delivery: PdataDelivery,
    signal_type: SignalType,
    /// Generation of the auth stamped on this request (`None` when no
    /// provider is bound). Echoed back so a 401 invalidates exactly the auth
    /// that was used, not a newer one already cached (see
    /// [`HttpClientAuthProvider::invalidate`]).
    auth_generation: Option<u64>,
}

struct TlsPoolInstallation {
    pending: Option<Arc<ClientTlsGeneration>>,
    building: Option<(Arc<ClientTlsGeneration>, HttpClientPoolBuild)>,
    retry_at: tokio::time::Instant,
    retry_delay: Duration,
}

impl TlsPoolInstallation {
    fn new() -> Self {
        Self {
            pending: None,
            building: None,
            retry_at: tokio::time::Instant::now(),
            retry_delay: TLS_INSTALL_RETRY_MIN,
        }
    }

    fn queue(&mut self, generation: Arc<ClientTlsGeneration>) {
        if self
            .pending
            .as_ref()
            .is_none_or(|pending| pending.number() != generation.number())
        {
            self.retry_delay = TLS_INSTALL_RETRY_MIN;
        }
        self.pending = Some(generation);
        self.retry_at = tokio::time::Instant::now();
    }

    #[cfg(test)]
    fn start(&mut self, settings: &HttpClientSettings, pool_size: NonZeroUsize) {
        self.start_with(|generation| {
            HttpClientPool::start_tls_build(settings, pool_size, generation)
        });
    }

    fn start_with(
        &mut self,
        build: impl FnOnce(Arc<ClientTlsGeneration>) -> Result<HttpClientPoolBuild, HttpClientError>,
    ) {
        if self.building.is_some() {
            return;
        }
        let generation = self
            .pending
            .as_ref()
            .expect("pending TLS installation")
            .clone();
        match build(generation.clone()) {
            Ok(build) => self.building = Some((generation, build)),
            Err(error) => self.failed(generation, error),
        }
    }

    fn poll_install(
        &mut self,
        cx: &mut std::task::Context<'_>,
        mut retry: std::pin::Pin<&mut tokio::time::Sleep>,
        pool: &mut HttpClientPool,
        build: impl FnOnce(Arc<ClientTlsGeneration>) -> Result<HttpClientPoolBuild, HttpClientError>,
    ) -> Poll<()> {
        if let Some((_, building)) = self.building.as_mut() {
            if let Poll::Ready(result) = std::pin::Pin::new(building).poll(cx) {
                self.complete(result, pool);
                return Poll::Ready(());
            }
        } else if self.pending.is_some() {
            if retry.deadline() != self.retry_at {
                retry.as_mut().reset(self.retry_at);
            }
            if retry.poll(cx).is_ready() {
                self.start_with(build);
                return Poll::Ready(());
            }
        }
        Poll::Pending
    }

    fn complete(
        &mut self,
        result: Result<HttpClientPool, HttpClientError>,
        pool: &mut HttpClientPool,
    ) {
        let (generation, _build) = self.building.take().expect("completed TLS build");
        // A newer publication supersedes this job, but never starts a second job concurrently.
        if self
            .pending
            .as_ref()
            .is_none_or(|pending| pending.number() != generation.number())
        {
            return;
        }
        match result {
            Ok(replacement) => {
                *pool = replacement;
                self.pending = None;
                self.retry_delay = TLS_INSTALL_RETRY_MIN;
                otel_info!(
                    "otlp.exporter.http.tls_generation_installed",
                    generation = generation.number()
                );
            }
            Err(error) => self.failed(generation, error),
        }
    }

    fn failed(&mut self, generation: Arc<ClientTlsGeneration>, error: HttpClientError) {
        otel_warn!(
            "otlp.exporter.http.tls_generation_install_failed",
            generation = generation.number(),
            error = %error,
            message = "keeping current HTTP client pool and scheduling retry"
        );
        self.pending = Some(generation);
        self.retry_at = tokio::time::Instant::now() + self.retry_delay;
        self.retry_delay = self
            .retry_delay
            .saturating_mul(2)
            .min(TLS_INSTALL_RETRY_MAX);
    }

    #[cfg(test)]
    async fn install(
        &mut self,
        settings: &HttpClientSettings,
        pool_size: NonZeroUsize,
        generation: Arc<ClientTlsGeneration>,
        pool: &mut HttpClientPool,
    ) {
        // Tests retry an existing candidate without resetting its backoff.
        if self
            .pending
            .as_ref()
            .is_none_or(|pending| pending.number() != generation.number())
        {
            self.queue(generation);
        }
        self.start(settings, pool_size);
        if let Some((_, build)) = self.building.as_mut() {
            let result = build.await;
            self.complete(result, pool);
        }
    }
}

#[async_trait(?Send)]
impl Exporter<OtapPdata> for OtlpHttpExporter {
    async fn start(
        mut self: Box<Self>,
        mut msg_chan: ExporterInbox<OtapPdata>,
        effect_handler: EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, EngineError> {
        let logs_endpoint = Rc::new(
            self.config
                .logs_endpoint
                .clone()
                .unwrap_or(format!("{}{}", self.config.endpoint, LOGS_PATH)),
        );
        let metrics_endpoint = Rc::new(
            self.config
                .metrics_endpoint
                .clone()
                .unwrap_or(format!("{}{}", self.config.endpoint, METRICS_PATH)),
        );
        let traces_endpoint = Rc::new(
            self.config
                .traces_endpoint
                .clone()
                .unwrap_or(format!("{}{}", self.config.endpoint, TRACES_PATH)),
        );

        otel_info!(
            "otlp.exporter.http.start",
            logs_endpoint = logs_endpoint.as_str(),
            metrics_endpoint = metrics_endpoint.as_str(),
            traces_endpoint = traces_endpoint.as_str(),
        );

        let max_in_flight = self.config.max_in_flight.max(1);
        let tls_provider = ClientTlsProvider::new_http(
            self.config.http.tls.as_ref(),
            self.config.tls_reload_interval,
        )
        .await
        .map_err(|error| EngineError::ExporterError {
            exporter: effect_handler.exporter_id(),
            kind: ExporterErrorKind::Configuration,
            error: format!("unable to initialize client TLS: {error}"),
            source_detail: otel_arrow_dfe_engine::error::format_error_sources(&error),
        })?
        .map(Rc::new);
        let initial_tls_generation = tls_provider.as_ref().map(|provider| provider.current());
        let mut client_pool = HttpClientPool::try_new(
            &self.config.http,
            self.config.client_pool_size,
            initial_tls_generation,
        )
        .await
        .map_err(|error| EngineError::ExporterError {
            exporter: effect_handler.exporter_id(),
            kind: ExporterErrorKind::Configuration,
            error: "unable to initialize HTTP client pool".into(),
            source_detail: error.to_string(),
        })?;
        let tls_provider = tls_provider
            .filter(|provider| provider.is_file_backed() && provider.reload_interval().is_some());
        let reload_enabled = tls_provider.is_some();
        let mut tls_updates =
            reload_enabled.then(|| tls_provider.as_ref().expect("reload provider").subscribe());
        let mut tls_reload_task = reload_enabled.then(|| {
            LocalTlsReloadTask::start(Rc::clone(tls_provider.as_ref().expect("reload provider")))
        });
        let mut tls_installation = TlsPoolInstallation::new();
        let tls_install_retry = tokio::time::sleep_until(tls_installation.retry_at);
        tokio::pin!(tls_install_retry);

        let mut inflight_exports = InFlightExports::new();

        let encoding_plan =
            effect_handler.resolve_encoding_plan(&PdataEncoding::OTLP, EncodePolicy::default())?;

        let compression = self.config.http.compression();
        // Buffer to hold compressed bytes. We re-use this scratch space to place
        // the compressed bytes and then allocate an exact sized Bytes to copy
        // them into for exporting.
        //
        // The rationale is that this buffer will eventually settle on a size
        // that fits our requests and we won't have to constantly realloc while
        // compressing. So in theory we always do one alloc + copy.
        //
        // We could alternatively create a new buffer every time, but then
        // we'll do some number of reallocs + copy to find the right final
        // buffer size.
        let mut compressed_buffer: Vec<u8> = Vec::new();

        // Consumer-side auth adapter, if a provider is bound. It owns the auth
        // subscription, the cached `Authorization` header, and usability; the
        // loop below stays auth-agnostic -- it only asks whether it may send
        // and stamps the header the adapter hands back.
        let mut auth = self.auth_provider.take();

        // Timer that fires when the cached auth crosses its usability margin.
        // Hoisted out of the loop and re-armed only when the deadline actually
        // moves (i.e. when a refresh is cached), so a busy exporter does not pay
        // a timer-wheel registration per message. It starts already elapsed and
        // is only polled once armed, since the `select!` arm below is guarded on
        // a deadline being present.
        let margin_sleep = tokio::time::sleep_until(tokio::time::Instant::now());
        tokio::pin!(margin_sleep);
        let mut armed_margin_deadline: Option<Instant> = None;

        loop {
            // Admit pdata only when auth is ready or no
            // provider is bound and we are below the in-flight cap. While a bound
            // provider has no usable auth we stop pulling pdata, so it
            // back-pressures upstream instead of being accepted and NACK'd. An auth
            // is guaranteed to eventually arrive -- the extension's readiness probe
            // holds data-path startup until the first publish, and its watch stream
            // stays live while we hold the provider handle -- so waiting (not
            // dropping) is always correct here.
            let auth_ready = auth.as_ref().is_none_or(|a| a.is_ready());
            self.metrics.record_auth_readiness(auth_ready);
            let accepting_pdata = auth_ready && inflight_exports.len() < max_in_flight;

            // Instant at which a currently-usable auth crosses the usability
            // margin. Used to wake the loop so `accepting_pdata` re-evaluates
            // (and gates) before a near-expiry batch is admitted, since the recv
            // arm below may already be parked when the margin is reached.
            let auth_margin_deadline = auth.as_ref().and_then(|a| a.refresh_deadline());
            if auth_margin_deadline != armed_margin_deadline {
                if let Some(deadline) = auth_margin_deadline {
                    margin_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::from_std(deadline));
                }
                armed_margin_deadline = auth_margin_deadline;
            }

            let msg = tokio::select! {
                biased;

                // Wake when the cached auth reaches its usability margin so the
                // next loop iteration gates intake. Guarded because the timer is
                // left elapsed whenever nothing is armed; once it fires,
                // `refresh_deadline` returns `None`, which closes the guard and
                // keeps the arm from busy-looping.
                () = &mut margin_sleep, if auth_margin_deadline.is_some() => {
                    continue;
                }

                tls_update = async {
                    match tls_updates.as_mut() {
                        Some(updates) => updates.changed().await,
                        None => std::future::pending().await,
                    }
                }, if tls_updates.is_some() => {
                    match tls_update {
                        Ok(()) => {
                            let generation = tls_provider
                                .as_ref()
                                .expect("TLS updates require a provider")
                                .current();
                            if generation.number() > client_pool.generation {
                                tls_installation.queue(generation);
                            }
                        }
                        Err(_) => {
                            tls_updates = None;
                            otel_warn!(
                                "otlp.exporter.http.tls_updates_closed",
                                message = "TLS generation stream closed; keeping current HTTP client pool"
                            );
                        }
                    }
                    continue;
                }

                () = poll_fn(|cx| tls_installation.poll_install(
                    cx,
                    tls_install_retry.as_mut(),
                    &mut client_pool,
                    |generation| HttpClientPool::start_tls_build(
                        &self.config.http,
                        self.config.client_pool_size,
                        generation,
                    ),
                )) => {
                    continue;
                }

                // Pick up auth refreshes (initial + subsequent) even while pdata
                // intake is gated, so a pending auth can arrive and unblock us.
                _ = poll_fn(|cx| match auth.as_mut() {
                    Some(auth) => auth.poll_refresh(cx, &HTTP_AUTH_EVENTS),
                    None => Poll::Pending,
                }), if auth.as_ref().is_some_and(|auth| auth.is_active()) => {
                    // A refresh was drained (the adapter caches it and logs any
                    // anomaly); loop to re-evaluate intake readiness.
                    continue;
                }

                // Drain a finished export. Guarded because an empty in-flight set
                // is immediately ready (`FuturesUnordered::next` yields `None`),
                // which would otherwise busy-loop.
                completed = inflight_exports.next_completion(), if !inflight_exports.is_empty() => {
                    if let Some(completed) = completed {
                        let rejected_generation = finalize_completed_export(
                            completed,
                            &effect_handler,
                            &mut self.metrics,
                        )
                        .await;
                        // Server rejected the auth this request used (401); drop
                        // exactly that generation so intake back-pressures until
                        // provider delivers a fresh one, and the retry never
                        // reuses the rejected auth. A stale 401 (a newer auth was
                        // already cached) is ignored by the generation guard.
                        apply_auth_rejection(&mut auth, rejected_generation);
                    }
                    continue;
                }

                // Inbound message. Control always flows; pdata is admitted only
                // when `accepting_pdata` (and force-drained during shutdown).
                msg = msg_chan.recv_when(accepting_pdata) => {
                    let msg = msg?;
                    otel_debug!("otlp.exporter.http.receive");
                    msg
                }
            };

            match msg {
                Message::Control(NodeControlMsg::Shutdown { deadline, reason }) => {
                    otel_info!("otlp.exporter.http.shutdown", reason = reason);
                    if let Some(task) = tls_reload_task.as_mut()
                        && let Err(error) = task.stop().await
                    {
                        otel_warn!(
                            "otlp.exporter.http.tls_reload_task_failed",
                            error = %error,
                            message = "TLS reload task failed during shutdown"
                        );
                    }
                    drop(tls_installation);
                    while !inflight_exports.is_empty() {
                        if let Some(completed) = inflight_exports.next_completion().await {
                            let rejected_generation = finalize_completed_export(
                                completed,
                                &effect_handler,
                                &mut self.metrics,
                            )
                            .await;
                            // Honor a 401 even while draining, so a later
                            // force-drained request cannot reuse the rejected auth.
                            apply_auth_rejection(&mut auth, rejected_generation);
                        }
                    }
                    return Ok(TerminalState::new(
                        deadline,
                        self.metrics.terminal_snapshots(auth.as_deref()),
                    ));
                }
                Message::Control(NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                }) => _ = self.metrics.report(&mut metrics_reporter),
                Message::PData(mut pdata) => {
                    let signal_type = pdata.signal_type();
                    let mut attempt = self.metrics.boundary.attempt(signal_type);
                    attempt.set_item_count_with(|| pdata.num_items() as u64);
                    let (context, mut payload) = pdata.into_parts();

                    // We normally only reach here with a usable auth, since intake
                    // is gated on `accepting_pdata`. The exception is shutdown, which
                    // force-drains buffered pdata even while auth was pending: with no
                    // usable auth we cannot send, so NACK it as retryable -- an auth
                    // may yet arrive, so nothing is dropped.
                    if let Some(a) = auth.as_ref()
                        && !a.is_ready()
                    {
                        let completed = attempt
                            .run(async |attempt| {
                                Err::<(), _>(
                                    attempt.refused(OtlpHttpExporterErrorType::Authentication),
                                )
                            })
                            .await;
                        let error_type = self
                            .metrics
                            .boundary
                            .record(completed)
                            .expect_err("authentication attempt must fail");
                        self.metrics.record_failure(signal_type, error_type);
                        // `NackMsg::new` is retryable by construction.
                        let nack =
                            NackMsg::new(a.not_ready_reason(), OtapPdata::new(context, payload));
                        notify_nack_with_diagnostics(
                            &effect_handler,
                            &mut self.metrics,
                            signal_type,
                            nack,
                        )
                        .await;
                        continue;
                    }

                    // The cached auth header, together with the generation of the
                    // auth it was built from, cloned per request. It takes
                    // precedence over any statically configured `authorization`; the
                    // generation is echoed back on completion so a 401 can be matched
                    // to the exact auth used and a stale rejection ignored.
                    let (auth_header, auth_generation) = match auth
                        .as_ref()
                        .and_then(|a| a.header())
                    {
                        Some((name, value, generation)) => (Some((name, value)), Some(generation)),
                        None => (None, None),
                    };

                    // Compress directly from the codec's borrowed scratch buffer. Only
                    // detach owned bytes when the request crosses the async send boundary.
                    let (body, payload_size) = if let Some(method) = compression {
                        match effect_handler
                            .with_encoded(&mut payload, &encoding_plan, |encoded| {
                                let payload_size = encoded.len();
                                (
                                    method
                                        .encode(encoded, &mut compressed_buffer)
                                        .map(|()| Bytes::copy_from_slice(&compressed_buffer)),
                                    payload_size,
                                )
                            })
                            .await
                        {
                            Ok((Ok(body), payload_size)) => (body, payload_size),
                            Ok((Err(error), payload_size)) => {
                                let completed = attempt
                                    .run(async |attempt| {
                                        attempt.set_payload_size_with(|| payload_size);
                                        Err::<(), _>(
                                            attempt.failed(OtlpHttpExporterErrorType::Compression),
                                        )
                                    })
                                    .await;
                                let error_type = self
                                    .metrics
                                    .boundary
                                    .record(completed)
                                    .expect_err("preparation attempt must fail");
                                self.metrics.record_failure(signal_type, error_type);
                                emit_preparation(
                                    self.metrics.preparation.signal(signal_type).failure(
                                        Instant::now(),
                                        error_type,
                                        || &error,
                                    ),
                                    signal_type,
                                );
                                notify_nack_with_diagnostics(
                                    &effect_handler,
                                    &mut self.metrics,
                                    signal_type,
                                    NackMsg::new_permanent(
                                        error.to_string(),
                                        OtapPdata::new(context, payload),
                                    ),
                                )
                                .await;
                                continue;
                            }
                            Err(error) => {
                                let completed = attempt
                                    .run(async |attempt| {
                                        Err::<(), _>(
                                            attempt.failed(OtlpHttpExporterErrorType::Encoding),
                                        )
                                    })
                                    .await;
                                let error_type = self
                                    .metrics
                                    .boundary
                                    .record(completed)
                                    .expect_err("preparation attempt must fail");
                                self.metrics.record_failure(signal_type, error_type);
                                emit_preparation(
                                    self.metrics.preparation.signal(signal_type).failure(
                                        Instant::now(),
                                        error_type,
                                        || &error,
                                    ),
                                    signal_type,
                                );
                                notify_nack_with_diagnostics(
                                    &effect_handler,
                                    &mut self.metrics,
                                    signal_type,
                                    NackMsg::new_permanent(
                                        error.to_string(),
                                        OtapPdata::new(context, payload),
                                    ),
                                )
                                .await;
                                continue;
                            }
                        }
                    } else {
                        match effect_handler
                            .encode_owned(&mut payload, &encoding_plan)
                            .await
                        {
                            Ok(body) => {
                                let payload_size = body.len();
                                (body, payload_size)
                            }
                            Err(error) => {
                                let completed = attempt
                                    .run(async |attempt| {
                                        Err::<(), _>(
                                            attempt.failed(OtlpHttpExporterErrorType::Encoding),
                                        )
                                    })
                                    .await;
                                let error_type = self
                                    .metrics
                                    .boundary
                                    .record(completed)
                                    .expect_err("preparation attempt must fail");
                                self.metrics.record_failure(signal_type, error_type);
                                emit_preparation(
                                    self.metrics.preparation.signal(signal_type).failure(
                                        Instant::now(),
                                        error_type,
                                        || &error,
                                    ),
                                    signal_type,
                                );
                                notify_nack_with_diagnostics(
                                    &effect_handler,
                                    &mut self.metrics,
                                    signal_type,
                                    NackMsg::new_permanent(
                                        error.to_string(),
                                        OtapPdata::new(context, payload),
                                    ),
                                )
                                .await;
                                continue;
                            }
                        }
                    };
                    let delivery = OtapPdata::new(context, payload).into_delivery();

                    let endpoint: Rc<String> = Rc::clone(match signal_type {
                        SignalType::Logs => &logs_endpoint,
                        SignalType::Metrics => &metrics_endpoint,
                        SignalType::Traces => &traces_endpoint,
                    });

                    let max_response_body_len = self.config.max_response_body_length;

                    // Enforce the in-flight cap on the send path too. Normal
                    // intake is gated by `accepting_pdata`, but shutdown
                    // force-drains buffered pdata past that gate, so bound
                    // concurrency here as well by draining a completion first.
                    while inflight_exports.len() >= max_in_flight {
                        match inflight_exports.next_completion().await {
                            Some(completed) => {
                                let rejected_generation = finalize_completed_export(
                                    completed,
                                    &effect_handler,
                                    &mut self.metrics,
                                )
                                .await;
                                // Honor a 401 here too, so the next force-drained
                                // request does not reuse the rejected auth.
                                apply_auth_rejection(&mut auth, rejected_generation);
                            }
                            None => break,
                        }
                    }

                    let client = client_pool.get_client();
                    inflight_exports.push(async move {
                        let diagnostic_started_at = Instant::now();
                        let attempt = attempt
                            .run(async |attempt| {
                                attempt.set_payload_size_with(|| payload_size);
                                let result = query_result_to_service_response(
                                    &signal_type,
                                    max_response_body_len,
                                    {
                                        let mut req = client.post(endpoint.as_str()).body(body);
                                        if let Some(auth) = auth_header {
                                            // A per-request header takes precedence over the
                                            // client's default headers, so the refreshed bearer
                                            // auth overrides any statically configured
                                            // `authorization` credential.
                                            req = req.header(auth.0, auth.1);
                                        }
                                        if let Some(method) = compression {
                                            req = req.header(
                                                http::header::CONTENT_ENCODING,
                                                method.as_http_content_encoding(),
                                            );
                                        }
                                        req.send().await
                                    },
                                )
                                .await;
                                match result {
                                    Ok(service_response) => {
                                        match service_response.partial_success {
                                            Some(partial_success)
                                                if partial_success.rejected == 0 =>
                                            {
                                                otel_debug!(
                                                    "otlp.exporter.http.zero_partial_rejected",
                                                    details = partial_success.error_message
                                                );
                                                Ok(())
                                            }
                                            Some(partial_success) => Err(attempt.refused(
                                                ServiceRequestError::PartialRejection {
                                                    rejected: partial_success.rejected,
                                                    error_message: partial_success.error_message,
                                                },
                                            )),
                                            None => Ok(()),
                                        }
                                    }
                                    Err(error) if error.error_type().is_refusal() => {
                                        Err(attempt.refused(error))
                                    }
                                    Err(error) => Err(attempt.failed(error)),
                                }
                            })
                            .await;
                        CompletedExport {
                            diagnostic_started_at,
                            attempt,
                            delivery,
                            signal_type,
                            auth_generation,
                        }
                    })
                }
                _ => {
                    // ignore unhandled messages
                }
            }
        }
    }
}

#[derive(Debug)]
struct ServiceResponse {
    partial_success: Option<PartialSuccess>,
}

#[derive(Debug)]
struct PartialSuccess {
    rejected: i64,
    error_message: String,
}

impl From<ExportLogsPartialSuccess> for PartialSuccess {
    fn from(value: ExportLogsPartialSuccess) -> Self {
        Self {
            rejected: value.rejected_log_records,
            error_message: value.error_message,
        }
    }
}

impl From<ExportMetricsPartialSuccess> for PartialSuccess {
    fn from(value: ExportMetricsPartialSuccess) -> Self {
        Self {
            rejected: value.rejected_data_points,
            error_message: value.error_message,
        }
    }
}

impl From<ExportTracePartialSuccess> for PartialSuccess {
    fn from(value: ExportTracePartialSuccess) -> Self {
        Self {
            rejected: value.rejected_spans,
            error_message: value.error_message,
        }
    }
}

impl From<ExportLogsServiceResponse> for ServiceResponse {
    fn from(value: ExportLogsServiceResponse) -> Self {
        Self {
            partial_success: value.partial_success.map(Into::into),
        }
    }
}

impl From<ExportMetricsServiceResponse> for ServiceResponse {
    fn from(value: ExportMetricsServiceResponse) -> Self {
        Self {
            partial_success: value.partial_success.map(Into::into),
        }
    }
}

impl From<ExportTraceServiceResponse> for ServiceResponse {
    fn from(value: ExportTraceServiceResponse) -> Self {
        Self {
            partial_success: value.partial_success.map(Into::into),
        }
    }
}

#[derive(thiserror::Error, Debug)]
enum ServiceRequestError {
    #[error(
        "An error occurred sending HTTP request: {err}{}{}",
        format_source(err),
        format_error_body(detail)
    )]
    RequestError { err: reqwest::Error, detail: String },

    #[error("An error occurred decoding response body: {0}")]
    DecodeError(#[from] prost::DecodeError),

    #[error("Response body size {body_size} exceeds maximum allowed size of {max_size} bytes")]
    BodyTooLarge { body_size: usize, max_size: usize },

    #[error("{error_message} ({rejected} rejected)")]
    PartialRejection {
        rejected: i64,
        error_message: String,
    },
}

impl From<reqwest::Error> for ServiceRequestError {
    fn from(err: reqwest::Error) -> Self {
        Self::RequestError {
            err,
            detail: String::new(),
        }
    }
}

impl ServiceRequestError {
    /// Classifies this terminal request failure for bounded diagnostic metrics.
    fn error_type(&self) -> OtlpHttpExporterErrorType {
        match self {
            Self::RequestError { err, .. } => {
                if err.is_timeout() {
                    OtlpHttpExporterErrorType::Timeout
                } else if let Some(status) = err.status() {
                    OtlpHttpExporterErrorType::from_status(status)
                } else {
                    OtlpHttpExporterErrorType::Transport
                }
            }
            Self::DecodeError(_) => OtlpHttpExporterErrorType::ResponseDecode,
            Self::BodyTooLarge { .. } => OtlpHttpExporterErrorType::ResponseTooLarge,
            Self::PartialRejection { .. } => OtlpHttpExporterErrorType::PartialRejection,
        }
    }

    fn is_retryable(&self) -> bool {
        match self {
            Self::RequestError { err: req_err, .. } => {
                // For requests that received an HTTP response, reqwest retains
                // the response status in the error returned by
                // `error_for_status_ref`. Other errors are failures sending the
                // request, such as connection refused, server disconnect, or a
                // non-HTTP timeout.
                //
                // The OTLP spec isn't entirely clear on what to do here, but it does
                // instruct to adhere to HTTP spec and explicitly states to retry on
                // server disconnects
                // https://opentelemetry.io/docs/specs/otlp/#all-other-responses
                //
                // We'll retry transient transport failures and the status codes
                // OTLP permits clients to retry.
                req_err.is_connect()
                    || req_err.is_timeout()
                    || matches!(
                        req_err.status(),
                        Some(
                            StatusCode::TOO_MANY_REQUESTS
                                | StatusCode::BAD_GATEWAY
                                | StatusCode::SERVICE_UNAVAILABLE
                                | StatusCode::GATEWAY_TIMEOUT
                        )
                    )
            }

            Self::BodyTooLarge { .. } | Self::DecodeError(_) => {
                // The backend returned success, but the response could not be
                // consumed safely. Retrying may duplicate data already accepted.
                false
            }
            Self::PartialRejection { .. } => {
                // OTLP explicitly forbids retrying partial-success responses.
                // https://opentelemetry.io/docs/specs/otlp/#partial-success-1
                false
            }
        }
    }

    /// Whether this is an HTTP 401 Unauthorized response. When an auth
    /// provider is bound this is treated as retryable, because it usually means
    /// the cached auth lapsed or a refresh raced; the batch can succeed once the
    /// provider publishes its next auth. Recovery waits for that provider's own
    /// refresh schedule - rejecting an auth only drops the exporter's cached
    /// copy, it does not make the provider refresh early. 403 Forbidden is
    /// intentionally excluded: it signals a scope or permission problem that a
    /// auth refresh will not fix.
    fn is_auth_failure(&self) -> bool {
        matches!(
            self,
            Self::RequestError { err, .. } if err.status() == Some(StatusCode::UNAUTHORIZED)
        )
    }
}

fn format_source(e: &reqwest::Error) -> String {
    use std::error::Error;
    match e.source() {
        Some(src) => match src.source() {
            Some(inner_src) => {
                format!(": {src}: {inner_src}")
            }
            None => {
                format!(": {src}")
            }
        },
        None => String::new(),
    }
}

/// Formats captured HTTP error detail for inclusion in a request error's display
/// message, so a backend rejection includes its explanation alongside reqwest's
/// status and URL diagnostic.
fn format_error_body(body: &str) -> String {
    if body.is_empty() {
        String::new()
    } else {
        format!(": {body}")
    }
}

const MAX_ERROR_BODY_LOG_LENGTH: usize = 4096;
const ERROR_BODY_READ_TIMEOUT: Duration = Duration::from_secs(1);

fn error_body_summary(body: &Bytes, truncated: bool) -> String {
    let summary = if truncated {
        String::from_utf8_lossy(body).into_owned()
    } else {
        RpcStatus::decode(body.clone())
            .ok()
            .filter(|status| !status.message.is_empty())
            .map(|status| format!("{} (RPC code {})", status.message, status.code))
            .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned())
    };

    if truncated {
        format!("{summary}... <truncated>")
    } else {
        summary
    }
}

/// Reads a bounded prefix of a failed HTTP response body for diagnostics. The
/// timeout prevents an indefinitely streaming error response from occupying an
/// export slot when the configured HTTP request timeout is unset. Returns a
/// boolean that indicates when truncation occurs.
async fn collect_error_body_prefix(response: Response) -> Result<(Bytes, bool), reqwest::Error> {
    let mut buf = BytesMut::with_capacity(MAX_ERROR_BODY_LOG_LENGTH);
    let mut stream = response.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let remaining = MAX_ERROR_BODY_LOG_LENGTH - buf.len();
        let prefix_len = remaining.min(chunk.len());
        buf.extend_from_slice(&chunk[..prefix_len]);
        if prefix_len < chunk.len() {
            return Ok((buf.freeze(), true));
        }
    }

    Ok((buf.freeze(), false))
}

async fn query_result_to_service_response(
    signal_type: &SignalType,
    max_response_body_len: usize,
    result: Result<Response, reqwest::Error>,
) -> Result<ServiceResponse, ServiceRequestError> {
    let resp = result?;
    if let Err(err) = resp.error_for_status_ref() {
        // `error_for_status_ref` preserves the response, while its error keeps
        // reqwest's status and URL classification used below. Read only a small,
        // time-bounded prefix because diagnostics must not hold an export slot on
        // an unbounded or indefinitely streaming error response.
        let detail =
            match tokio::time::timeout(ERROR_BODY_READ_TIMEOUT, collect_error_body_prefix(resp))
                .await
            {
                Ok(Ok((body, truncated))) => error_body_summary(&body, truncated),
                Ok(Err(error)) => format!("<failed to read response body: {error}>"),
                Err(_) => "<timed out reading response body>".to_string(),
            };
        return Err(ServiceRequestError::RequestError { err, detail });
    }
    let mut body = collect_body(resp, max_response_body_len).await?;

    let service_resp = match signal_type {
        SignalType::Logs => ExportLogsServiceResponse::decode(&mut body).map(Into::into),
        SignalType::Metrics => ExportMetricsServiceResponse::decode(&mut body).map(Into::into),
        SignalType::Traces => ExportTraceServiceResponse::decode(&mut body).map(Into::into),
    };

    Ok(service_resp?)
}

async fn collect_body(response: Response, max_len: usize) -> Result<Bytes, ServiceRequestError> {
    let content_length = response.content_length().unwrap_or(0) as usize;
    if content_length > max_len {
        return Err(ServiceRequestError::BodyTooLarge {
            body_size: content_length,
            max_size: max_len,
        });
    }
    let mut buf = BytesMut::with_capacity(content_length);
    let mut stream = response.bytes_stream();

    let mut remaining = max_len;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;

        if chunk.len() > remaining {
            return Err(ServiceRequestError::BodyTooLarge {
                body_size: max_len - remaining + chunk.len(),
                max_size: max_len,
            });
        }

        remaining -= chunk.len();
        buf.extend_from_slice(&chunk);
    }

    Ok(buf.freeze())
}

/// Finalizes one backend export and routes its terminal pipeline notification.
///
/// Backend metrics and delivery diagnostics are recorded before Ack/Nack routing.
/// Notification failures therefore cannot redefine the export outcome. A rejected
/// dynamic-auth generation is returned so the caller can invalidate it before retrying.
async fn finalize_completed_export(
    completed: CompletedExport,
    effect_handler: &EffectHandler<OtapPdata>,
    metrics: &mut OtlpHttpExporterMetrics,
) -> Option<u64> {
    let CompletedExport {
        diagnostic_started_at,
        attempt,
        delivery,
        signal_type,
        auth_generation,
    } = completed;
    let result = metrics.boundary.record(attempt);
    let pdata = delivery.into_pdata();

    // A delivery episode is scoped to backend completion, not the later Ack/Nack.
    // Keep both attempt start and completion times so an older in-flight success
    // cannot declare recovery from a failure observed after that attempt started.
    let now = Instant::now();

    // Compute the dynamic-auth rejection once so invalidation, the retained
    // diagnostic sample, and the terminal Nack cannot diverge.
    let auth_failure = result
        .as_ref()
        .is_err_and(|error| auth_generation.is_some() && error.is_auth_failure());
    let retryable = result
        .as_ref()
        .is_err_and(|error| error.is_retryable() || auth_failure);

    // Success is normally silent and only selects a summary or confirmed recovery.
    // Failure detail is formatted only when the first warning or a summary is due.
    let delivery_diagnostic = metrics.diagnostics.signal(signal_type);
    let report = match &result {
        Ok(()) => delivery_diagnostic.success(diagnostic_started_at, now),
        Err(error) => delivery_diagnostic.failure(now, error.error_type(), retryable, || error),
    };
    // Emit immediately while the selected report and retained retryability sample
    // still describe the same completed export.
    delivery_diagnostic.emit(report, signal_type);

    // Set to the rejected auth's generation when the server rejected the auth
    // this request used (401), so the caller can invalidate exactly that
    // generation before the batch is retried.
    let mut rejected_generation = None;
    let err = match result {
        Ok(()) => None,
        Err(error) => {
            if auth_failure {
                rejected_generation = auth_generation;
            }
            Some((error.to_string(), retryable, error.error_type()))
        }
    };

    // The boundary result is recorded before Ack/Nack routing. Notification
    // delivery is a separate pipeline concern and cannot redefine the attempt.
    match err {
        None => {
            if let Err(error) = effect_handler.notify_ack(AckMsg::new(pdata)).await {
                emit_notification(
                    metrics.notifications.signal(signal_type).failure(
                        Instant::now(),
                        DiagnosticErrorKind::Notification,
                        || &error,
                    ),
                    signal_type,
                    NotificationOperation::Ack,
                );
            }
        }
        Some((message, retryable, error_type)) => {
            metrics.record_failure(signal_type, error_type);

            let mut nack = NackMsg::new(&message, pdata);
            nack.permanent = !retryable;
            notify_nack_with_diagnostics(effect_handler, metrics, signal_type, nack).await;
        }
    }

    rejected_generation
}

/// Routes a terminal Nack and records a bounded diagnostic if routing fails.
///
/// Preparation, authentication, and backend failures all use this path so a
/// closed upstream notification channel is observable regardless of where the
/// export attempt stopped. Notification failure does not alter attempt metrics
/// or delivery diagnostics.
async fn notify_nack_with_diagnostics(
    effect_handler: &EffectHandler<OtapPdata>,
    metrics: &mut OtlpHttpExporterMetrics,
    signal_type: SignalType,
    nack: NackMsg<OtapPdata>,
) {
    if let Err(error) = effect_handler.notify_nack(nack).await {
        emit_notification(
            metrics.notifications.signal(signal_type).failure(
                Instant::now(),
                DiagnosticErrorKind::Notification,
                || &error,
            ),
            signal_type,
            NotificationOperation::Nack,
        );
    }
}

/// A simple pool of HTTP clients to allow for concurrent exports.
///
/// Then intention here is to force requests to be distributed across multiple TCP connections to
/// the OTLP server. In the case of our OTLP Receiver, there may be many instances each running on
/// different threads, but all listening on the same port (using SO_REUSEPORT). Having multiple
/// connections helps to balance requests across any receiver instances.
///
/// Note that internally, reqwest's Client already manages a pool of connections, so the number of
/// connections is not guaranteed to be equal to the number of clients.
struct HttpClientPool {
    generation: u64,
    next_client: usize,
    pool: Vec<Client>,
}

struct HttpClientPoolBuild {
    handle: tokio::task::JoinHandle<Result<Vec<Client>, HttpClientError>>,
    cancel: CancellationToken,
    generation: u64,
}

impl Future for HttpClientPoolBuild {
    type Output = Result<HttpClientPool, HttpClientError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Self::Output> {
        match std::pin::Pin::new(&mut self.handle).poll(cx) {
            Poll::Ready(result) => {
                Poll::Ready(result.map_err(HttpClientError::from).and_then(|pool| {
                    pool.map(|pool| HttpClientPool {
                        generation: self.generation,
                        next_client: 0,
                        pool,
                    })
                }))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for HttpClientPoolBuild {
    fn drop(&mut self) {
        self.cancel.cancel();
        // Abort queued work; an already-running native call finishes, then observes cancellation.
        self.handle.abort();
    }
}

impl HttpClientPool {
    /// Builds the user-configured static request headers, marking every value
    /// sensitive so it is redacted in any `HeaderMap` `Debug` output and
    /// excluded from HTTP/2 HPACK indexing. This mirrors the OTLP/gRPC
    /// `GrpcClientSettings::build_static_metadata` path, which marks its
    /// metadata values sensitive for the same reasons.
    ///
    /// `reserve_extra` pre-sizes the returned map for additional headers the
    /// caller will insert afterwards (e.g. the protocol `Content-Type` /
    /// `Accept` headers), so construction stays single-allocation.
    ///
    /// Header names/values are validated up front by
    /// [`HttpClientSettings::validate`], so for a validated config the per-entry
    /// parse below cannot fail; the fallible path defends against a programmatic
    /// caller that bypassed validation.
    fn build_static_headers(
        client_settings: &HttpClientSettings,
        reserve_extra: usize,
    ) -> Result<HeaderMap, HttpClientError> {
        let mut headers = HeaderMap::with_capacity(client_settings.headers.len() + reserve_extra);
        for (name, value) in &client_settings.headers {
            let header_name = http::HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
                HttpClientError::InvalidConfig(format!("invalid header name \"{name}\": {e}"))
            })?;
            let mut header_value = HeaderValue::from_str(value.expose_secret()).map_err(|e| {
                HttpClientError::InvalidConfig(format!("invalid value for header \"{name}\": {e}"))
            })?;
            // Mark the value sensitive so it is redacted in any `HeaderMap`
            // `Debug` output and excluded from HTTP/2 HPACK indexing.
            header_value.set_sensitive(true);
            _ = headers.insert(header_name, header_value);
        }
        Ok(headers)
    }

    async fn try_new(
        client_settings: &HttpClientSettings,
        pool_size: NonZeroUsize,
        generation: Option<Arc<ClientTlsGeneration>>,
    ) -> Result<Self, HttpClientError> {
        if let Some(generation) = generation {
            return Self::start_tls_build(client_settings, pool_size, generation)?.await;
        }
        let default_headers = Self::default_headers(client_settings)?;
        let pool_size: usize = pool_size.into();
        let mut pool = Vec::with_capacity(pool_size);
        for _ in 0..pool_size {
            pool.push(
                client_settings
                    .client_builder()
                    .await?
                    .default_headers(default_headers.clone())
                    .build()?,
            );
        }
        Ok(Self {
            generation: 0,
            pool,
            next_client: 0,
        })
    }

    fn default_headers(client_settings: &HttpClientSettings) -> Result<HeaderMap, HttpClientError> {
        // Build the user-configured static headers first (pre-sized for the two
        // protocol headers added below) so the protocol headers always win on
        // any (already validated against) collision.
        let mut default_headers = Self::build_static_headers(client_settings, 2)?;

        // TODO eventually this header value should be dynamic once we support JSON OTLP payloads
        _ = default_headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static(PROTOBUF_CONTENT_TYPE),
        );
        _ = default_headers.insert(
            http::header::ACCEPT,
            HeaderValue::from_static(PROTOBUF_CONTENT_TYPE),
        );

        Ok(default_headers)
    }

    fn start_tls_build(
        client_settings: &HttpClientSettings,
        pool_size: NonZeroUsize,
        generation: Arc<ClientTlsGeneration>,
    ) -> Result<HttpClientPoolBuild, HttpClientError> {
        let default_headers = Self::default_headers(client_settings)?;
        let pool_size: usize = pool_size.into();
        let generation_number = generation.number();
        let client_settings = client_settings.clone();
        let cancel = CancellationToken::new();
        let stopped = cancel.clone();
        // reqwest's platform verifier may read the native trust store.
        // Keep that blocking I/O off the pipeline thread, with only one
        // bounded pool-construction job active per exporter.
        let handle =
            tokio::task::spawn_blocking(move || -> Result<Vec<Client>, HttpClientError> {
                let mut pool = Vec::with_capacity(pool_size);
                for _ in 0..pool_size {
                    if stopped.is_cancelled() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "TLS pool build cancelled",
                        )
                        .into());
                    }
                    pool.push(
                        client_settings
                            .client_builder_with_tls_material(generation.material())?
                            .default_headers(default_headers.clone())
                            .build()?,
                    );
                }
                Ok(pool)
            });
        Ok(HttpClientPoolBuild {
            handle,
            cancel,
            generation: generation_number,
        })
    }

    fn get_client(&mut self) -> Client {
        let client = self.pool[self.next_client].clone(); // clones Arc
        self.next_client += 1;
        if self.next_client >= self.pool.len() {
            self.next_client = 0;
        }

        client
    }
}

#[cfg(test)]
mod test {
    mod tls_reload;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use arrow::array::Int32Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use http::header;
    use http_body_util::Full;
    use hyper::Response;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use otel_arrow_dfe_config::PortName;
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::capability::registry::Capabilities;
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_engine::control::{PipelineCompletionMsg, runtime_ctrl_msg_channel};
    use otel_arrow_dfe_engine::shared::message::SharedSender;
    use otel_arrow_dfe_engine::testing::exporter::TestRuntime;
    use otel_arrow_dfe_engine::testing::node::test_node;
    use otel_arrow_dfe_engine::testing::test_pipeline_ctx_with_interests;
    use otel_arrow_dfe_otap::metrics::ErrorWithOutcome;
    use otel_arrow_dfe_pdata::OtapArrowRecords;
    use otel_arrow_dfe_pdata::OtlpProtoBytes;
    use otel_arrow_dfe_pdata::otap::Logs;
    use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
    use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
    use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::{
        LogRecord, LogsData, ResourceLogs, ScopeLogs,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
        Metric, MetricsData, ResourceMetrics, ScopeMetrics,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::{ResourceSpans, TracesData};
    use otel_arrow_dfe_pdata::testing::equiv::assert_equivalent;
    use otel_arrow_dfe_pdata::testing::round_trip::otlp_to_otap;
    use otel_arrow_dfe_telemetry::reporter::MetricsReporter;

    use parking_lot::lock_api::Mutex;
    use prost::Message;
    use tokio::runtime::Runtime;
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::TaskTracker;

    use {
        otel_arrow_dfe_config::tls::{TlsClientConfig, TlsConfig, TlsServerConfig},
        otel_arrow_dfe_test_tls_certs::{ExtendedKeyUsage, generate_ca},
        tempfile::TempDir,
    };

    use super::*;

    use otel_arrow_dfe_otap::http::otlp::server::serve;
    use otel_arrow_dfe_otap::http::settings::HttpClientSettings;
    use otel_arrow_dfe_otap::http::settings::{HttpServerSettings, tune_max_concurrent_requests};
    use otel_arrow_dfe_otap::http_client_auth::test_support::MockHttpClientAuthProvider;
    use otel_arrow_dfe_otap::otlp::metrics::OtlpReceiverMetrics;
    use otel_arrow_dfe_otap::receiver::ack::AckRegistry;
    use otel_arrow_dfe_otap::testing::TestCallData;

    /// run test HTTP server serving OTLP HTTP API. Internally, this uses the OTLP HTTP server that
    /// is used in OTLP Receiver. This returns a cancellation token (to shutdown the server when
    /// the test is finished), and a receiver that will emit any pdata that the server produces.
    fn run_server(
        tokio_rt: &Runtime,
        pipeline_ctx: &PipelineContext,
        endpoint_addr: &str,
    ) -> (tokio::sync::mpsc::Receiver<OtapPdata>, CancellationToken) {
        let server_node_id = test_node("test-server");
        let port_name = PortName::from("server_out");
        let mut msg_senders = HashMap::new();
        let (pdata_tx, pdata_rx) = tokio::sync::mpsc::channel(10);
        _ = msg_senders.insert(port_name.clone(), SharedSender::mpsc(pdata_tx));

        let (runtime_ctrl_msg_tx, _runtime_ctrl_msg_rx) = runtime_ctrl_msg_channel(10);
        let (_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(5);
        let server_effect_handler = otel_arrow_dfe_engine::testing::receiver::with_arrival_binding(
            otel_arrow_dfe_engine::shared::receiver::EffectHandler::<OtapPdata>::new(
                server_node_id,
                msg_senders,
                Some(port_name),
                runtime_ctrl_msg_tx,
                metrics_reporter,
                otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
            ),
        );

        let mut server_settings = HttpServerSettings {
            listening_addr: endpoint_addr.parse().unwrap(),
            ..Default::default()
        };
        tune_max_concurrent_requests(&mut server_settings, 1);

        let ack_registry = AckRegistry::new(None, None, None);
        let server_metrics = OtlpReceiverMetrics::register(pipeline_ctx);
        let server_cancellation_token = CancellationToken::new();
        let server_cancellation_token2 = server_cancellation_token.clone();

        _ = tokio_rt.spawn(async move {
            serve(
                server_effect_handler,
                server_settings,
                ack_registry,
                Arc::new(Mutex::new(server_metrics)),
                otel_arrow_dfe_engine::memory_limiter::SharedReceiverAdmissionState::default(),
                None,
                None,
                None,
                server_cancellation_token,
            )
            .await
        });

        // Wait for the server to be ready to accept connections. Without this,
        // the exporter may attempt to connect before the server has bound,
        // leading to a retryable NACK and the test hanging in validation.
        wait_for_port_ready(endpoint_addr);

        (pdata_rx, server_cancellation_token2)
    }

    /// run an http server that returns error for any request
    ///
    /// if `status_err` is Some, server will return this status code with an error body
    /// if `status_err` is None, server will return 200 status code with body that
    /// indicates only a partial success
    fn run_error_server(
        tokio_rt: &Runtime,
        endpoint_addr: &str,
        status_err: Option<u16>,
    ) -> CancellationToken {
        run_error_server_with_body(
            tokio_rt,
            endpoint_addr,
            status_err,
            Bytes::from_static(b"test backend rejected payload"),
        )
    }

    /// Same as [`run_error_server`] but with a caller-supplied error response body, so
    /// tests can exercise a valid `RpcStatus` payload, plain text, an empty body, or
    /// invalid UTF-8 bytes.
    fn run_error_server_with_body(
        tokio_rt: &Runtime,
        endpoint_addr: &str,
        status_err: Option<u16>,
        error_body: Bytes,
    ) -> CancellationToken {
        let server_cancellation_token = CancellationToken::new();
        let server_cancellation_token2 = server_cancellation_token.clone();
        let endpoint_addr = endpoint_addr.to_string();
        _ = tokio_rt.spawn(async move {
            serve_errors(
                endpoint_addr,
                server_cancellation_token,
                status_err,
                error_body,
            )
            .await
        });

        server_cancellation_token2
    }

    async fn serve_errors(
        endpoint_addr: String,
        shutdown_token: CancellationToken,
        status_err: Option<u16>,
        error_body: Bytes,
    ) {
        let listener = tokio::net::TcpListener::bind(endpoint_addr).await.unwrap();
        let tracker = TaskTracker::new();
        loop {
            tokio::select! {
                _ = shutdown_token.cancelled() => break,
                accept_result = listener.accept() => {
                    let (stream, peer_addr) = accept_result.unwrap();
                    let shutdown_token = shutdown_token.clone();
                    let error_body = error_body.clone();
                    drop(tracker.spawn(async move {
                        let io = TokioIo::new(stream);
                        let conn = http1::Builder::new().serve_connection(io, service_fn(move |req| {
                            let error_body = error_body.clone();
                            async move {
                            if let Some(status) = status_err {

                                Ok::<_, hyper::Error>(Response::builder()
                                    .status(status)
                                    .body(Full::new(error_body.clone()))
                                    .unwrap())
                            } else {
                                let mut body = Vec::new();
                                let uri = req.uri();
                                match uri.path() {
                                    LOGS_PATH => {
                                        let service_resp = ExportLogsServiceResponse {
                                            partial_success: Some(ExportLogsPartialSuccess {
                                                rejected_log_records: 1,
                                                error_message: "partial success error".into(),
                                            }),
                                        };
                                        service_resp.encode(&mut body).unwrap();
                                    }
                                    METRICS_PATH => {
                                        let service_resp = ExportMetricsServiceResponse {
                                            partial_success: Some(ExportMetricsPartialSuccess {
                                                rejected_data_points: 1,
                                                error_message: "partial success error".into(),
                                            }),
                                        };
                                        service_resp.encode(&mut body).unwrap();
                                    }
                                    TRACES_PATH => {
                                        let service_resp = ExportTraceServiceResponse {
                                            partial_success: Some(ExportTracePartialSuccess {
                                                rejected_spans: 1,
                                                error_message: "partial success error".into(),
                                            }),
                                        };
                                        service_resp.encode(&mut body).unwrap();
                                    }
                                    _ => {
                                        panic!("unexpected path: {uri}");
                                    }
                                }
                                Ok(Response::builder()
                                    .status(200)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap())
                            }
                        }
                        }));
                        let mut conn = std::pin::pin!(conn);

                        tokio::select!{
                            _ = shutdown_token.cancelled() => {
                                conn.as_mut().graceful_shutdown();
                                let _ = conn.await;
                            },
                            conn_result = &mut conn => {
                                if let Err(e) = conn_result {
                                    eprintln!("Error serving connection from {peer_addr}: {e}");
                                }
                            }
                         }
                    }));
                }
            }
        }

        let _ = tracker.close();
    }

    /// Polls a TCP port until it accepts connections, or panics after 5 seconds.
    fn wait_for_port_ready(addr: &str) {
        let addr: std::net::SocketAddr = addr.parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if Instant::now() >= deadline {
                panic!("Server did not become ready within 5 seconds on {addr}");
            }
            match std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(50)) {
                Ok(_) => return,
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    /// Runs a minimal HTTP server that records the headers of the first request
    /// it receives into `captured` and always replies `200 OK`. Used to assert
    /// what the exporter actually puts on the wire.
    fn run_header_capture_server(
        tokio_rt: &Runtime,
        endpoint_addr: &str,
        captured: Arc<parking_lot::Mutex<Option<HeaderMap>>>,
    ) -> CancellationToken {
        let server_cancellation_token = CancellationToken::new();
        let server_cancellation_token2 = server_cancellation_token.clone();
        let endpoint_addr = endpoint_addr.to_string();
        _ = tokio_rt.spawn(async move {
            let listener = tokio::net::TcpListener::bind(endpoint_addr).await.unwrap();
            let tracker = TaskTracker::new();
            loop {
                tokio::select! {
                    _ = server_cancellation_token.cancelled() => break,
                    accept_result = listener.accept() => {
                        let (stream, _peer_addr) = accept_result.unwrap();
                        let captured = captured.clone();
                        let shutdown_token = server_cancellation_token.clone();
                        drop(tracker.spawn(async move {
                            let io = TokioIo::new(stream);
                            let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                                let captured = captured.clone();
                                async move {
                                    *captured.lock() = Some(req.headers().clone());
                                    Ok::<_, hyper::Error>(Response::builder()
                                        .status(200)
                                        .body(Full::new(Bytes::from(Vec::new())))
                                        .unwrap())
                                }
                            });
                            let conn = http1::Builder::new().serve_connection(io, service);
                            let mut conn = std::pin::pin!(conn);
                            tokio::select! {
                                _ = shutdown_token.cancelled() => {
                                    conn.as_mut().graceful_shutdown();
                                    let _ = conn.await;
                                },
                                conn_result = &mut conn => {
                                    let _ = conn_result;
                                }
                            }
                        }));
                    }
                }
            }
            let _ = tracker.close();
        });

        server_cancellation_token2
    }

    /// Runs a server that answers every request with a fixed HTTP status and an
    /// empty body. Used to drive the auth-failure (401/403) handling paths.
    fn run_fixed_status_server(
        tokio_rt: &Runtime,
        endpoint_addr: &str,
        status: u16,
    ) -> CancellationToken {
        let server_cancellation_token = CancellationToken::new();
        let server_cancellation_token2 = server_cancellation_token.clone();
        let endpoint_addr = endpoint_addr.to_string();
        _ = tokio_rt.spawn(async move {
            let listener = tokio::net::TcpListener::bind(endpoint_addr).await.unwrap();
            let tracker = TaskTracker::new();
            loop {
                tokio::select! {
                    _ = server_cancellation_token.cancelled() => break,
                    accept_result = listener.accept() => {
                        let (stream, _peer_addr) = accept_result.unwrap();
                        let shutdown_token = server_cancellation_token.clone();
                        drop(tracker.spawn(async move {
                            let io = TokioIo::new(stream);
                            let service = service_fn(move |_req: hyper::Request<hyper::body::Incoming>| async move {
                                Ok::<_, hyper::Error>(
                                    Response::builder()
                                        .status(status)
                                        .body(Full::new(Bytes::from(Vec::new())))
                                        .unwrap(),
                                )
                            });
                            let conn = http1::Builder::new().serve_connection(io, service);
                            let mut conn = std::pin::pin!(conn);
                            tokio::select! {
                                _ = shutdown_token.cancelled() => {
                                    conn.as_mut().graceful_shutdown();
                                    let _ = conn.await;
                                },
                                conn_result = &mut conn => {
                                    let _ = conn_result;
                                }
                            }
                        }));
                    }
                }
            }
            let _ = tracker.close();
        });

        server_cancellation_token2
    }

    #[test]
    fn test_auth_failure_is_retryable_when_provider_bound() {
        // With a bearer token provider bound, a 401 from the backend (e.g. the
        // cached token lapsed) must be NACK'd as retryable, not permanently
        // dropped, so the batch can succeed once the provider publishes again.
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let tokio_rt = Runtime::new().unwrap();
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{port}");
        let endpoint = format!("http://{endpoint_addr}");

        let cancel = run_fixed_status_server(&tokio_rt, &endpoint_addr, 401);
        wait_for_port_ready(&endpoint_addr);

        let config = default_test_config(endpoint);
        let test_runtime = TestRuntime::<OtapPdata>::new();
        // A valid (non-expiring) auth so the request is actually sent and the
        // server's 401 drives the auth-failure path.
        let exporter = exporter_with_provider(
            &test_runtime,
            config,
            MockHttpClientAuthProvider::new(
                header::AUTHORIZATION,
                vec![("Bearer token".into(), None)],
            ),
        );

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();
        let mut bytes = Vec::new();
        logs_batch.encode(&mut bytes).unwrap();
        let pdatas = subscribe_pdatas(
            vec![OtapPdata::new_default(OtapPayload::from(
                OtlpProtoBytes::ExportLogsRequest(Bytes::from(bytes)),
            ))],
            false,
        );

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }
                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    result.unwrap();
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    let msg = pipeline_completion_rx
                        .recv()
                        .await
                        .expect("expected a pipeline completion message");
                    match msg {
                        PipelineCompletionMsg::DeliverNack { nack } => {
                            assert!(
                                !nack.permanent,
                                "a 401 with a bound provider must be retryable, not dropped"
                            );
                        }
                        PipelineCompletionMsg::DeliverAck { .. } => {
                            panic!("a 401 response must not Ack")
                        }
                    }
                })
            });

        cancel.cancel();
    }

    fn finalize_unauthorized_generation(
        runtime: &Runtime,
        metrics: &mut OtlpHttpExporterMetrics,
        effect_handler: &EffectHandler<OtapPdata>,
        auth_generation: u64,
    ) -> Option<u64> {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{port}");
        let cancel = run_fixed_status_server(runtime, &endpoint_addr, 401);
        wait_for_port_ready(&endpoint_addr);
        let response = runtime
            .block_on(Client::new().post(format!("http://{endpoint_addr}")).send())
            .expect("test server must respond");
        let error = response
            .error_for_status_ref()
            .expect_err("test server must reject the request");
        cancel.cancel();

        let attempt = runtime.block_on(metrics.boundary.attempt(SignalType::Logs).run(
            async |attempt| {
                Err(attempt.refused(ServiceRequestError::RequestError {
                    err: error,
                    detail: String::new(),
                }))
            },
        ));
        let completed = CompletedExport {
            diagnostic_started_at: Instant::now(),
            attempt,
            delivery: OtapPdata::new_default(
                OtlpProtoBytes::ExportLogsRequest(Bytes::new()).into(),
            )
            .into_delivery(),
            signal_type: SignalType::Logs,
            auth_generation: Some(auth_generation),
        };

        runtime.block_on(finalize_completed_export(
            completed,
            effect_handler,
            metrics,
        ))
    }

    fn http_rejection_test_context() -> (
        Runtime,
        OtlpHttpExporterMetrics,
        EffectHandler<OtapPdata>,
        Option<Box<dyn HttpClientAuthProvider>>,
    ) {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let runtime = Runtime::new().unwrap();
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        let metrics = OtlpHttpExporterMetrics::register(&pipeline_ctx, None);
        let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(1);
        let effect_handler = EffectHandler::new(
            test_node("test-exporter"),
            metrics_reporter,
            otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
        );
        let auth: Option<Box<dyn HttpClientAuthProvider>> =
            Some(Box::new(MockHttpClientAuthProvider::new(
                header::AUTHORIZATION,
                vec![
                    ("Bearer rejected".into(), None),
                    ("Bearer replacement".into(), None),
                ],
            )));

        (runtime, metrics, effect_handler, auth)
    }

    /// Scenario: the HTTP backend rejects the currently cached auth generation,
    /// then the provider publishes a replacement.
    /// Guarantees: finalization invalidates the rejected auth and the later
    /// publication restores readiness with a new generation.
    #[test]
    fn unauthorized_generation_recovers_after_provider_refresh() {
        let (runtime, mut metrics, effect_handler, mut auth) = http_rejection_test_context();
        runtime.block_on(poll_fn(|cx| {
            auth.as_mut().unwrap().poll_refresh(cx, &HTTP_AUTH_EVENTS)
        }));
        let rejected_generation = auth.as_ref().unwrap().header().unwrap().2;

        let rejected_generation = finalize_unauthorized_generation(
            &runtime,
            &mut metrics,
            &effect_handler,
            rejected_generation,
        );
        apply_auth_rejection(&mut auth, rejected_generation);
        assert!(!auth.as_ref().unwrap().is_ready());

        runtime.block_on(poll_fn(|cx| {
            auth.as_mut().unwrap().poll_refresh(cx, &HTTP_AUTH_EVENTS)
        }));
        let (_, value, generation) = auth.as_ref().unwrap().header().unwrap();
        assert_eq!(value, "Bearer replacement");
        assert_eq!(generation, 2);
    }

    /// Scenario: a replacement auth is cached while an older HTTP request is in
    /// flight, then that request completes with `401 Unauthorized`.
    /// Guarantees: applying the stale rejected generation leaves the replacement
    /// cached and ready for subsequent exports.
    #[test]
    fn stale_unauthorized_generation_keeps_newer_auth() {
        let (runtime, mut metrics, effect_handler, mut auth) = http_rejection_test_context();
        runtime.block_on(poll_fn(|cx| {
            auth.as_mut().unwrap().poll_refresh(cx, &HTTP_AUTH_EVENTS)
        }));
        let rejected_generation = auth.as_ref().unwrap().header().unwrap().2;

        let rejected_generation = finalize_unauthorized_generation(
            &runtime,
            &mut metrics,
            &effect_handler,
            rejected_generation,
        );
        runtime.block_on(poll_fn(|cx| {
            auth.as_mut().unwrap().poll_refresh(cx, &HTTP_AUTH_EVENTS)
        }));
        apply_auth_rejection(&mut auth, rejected_generation);

        assert!(auth.as_ref().unwrap().is_ready());
        let (_, value, generation) = auth.as_ref().unwrap().header().unwrap();
        assert_eq!(value, "Bearer replacement");
        assert_eq!(generation, 2);
    }

    // Scenario: A bound auth provider is present and the backend answers 403 Forbidden.
    // Guarantees: 403 is NACK'd as permanent (not retryable), because a scope or
    // permission problem is not fixed by refreshing the token.
    #[test]
    fn test_forbidden_is_permanent_even_when_provider_bound() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let tokio_rt = Runtime::new().unwrap();
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{port}");
        let endpoint = format!("http://{endpoint_addr}");

        let cancel = run_fixed_status_server(&tokio_rt, &endpoint_addr, 403);
        wait_for_port_ready(&endpoint_addr);

        let config = default_test_config(endpoint);
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let exporter = exporter_with_provider(
            &test_runtime,
            config,
            MockHttpClientAuthProvider::new(
                header::AUTHORIZATION,
                vec![("Bearer token".into(), None)],
            ),
        );

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();
        let mut bytes = Vec::new();
        logs_batch.encode(&mut bytes).unwrap();
        let pdatas = subscribe_pdatas(
            vec![OtapPdata::new_default(OtapPayload::from(
                OtlpProtoBytes::ExportLogsRequest(Bytes::from(bytes)),
            ))],
            false,
        );

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }
                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    result.unwrap();
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    let msg = pipeline_completion_rx
                        .recv()
                        .await
                        .expect("expected a pipeline completion message");
                    match msg {
                        PipelineCompletionMsg::DeliverNack { nack } => {
                            assert!(
                                nack.permanent,
                                "a 403 must be permanent even with a bound provider"
                            );
                        }
                        PipelineCompletionMsg::DeliverAck { .. } => {
                            panic!("a 403 response must not Ack")
                        }
                    }
                })
            });

        cancel.cancel();
    }

    #[test]
    fn test_configured_headers_sent_on_wire() {
        use std::collections::HashMap;

        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let tokio_rt = Runtime::new().unwrap();
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{port}");

        let captured: Arc<parking_lot::Mutex<Option<HeaderMap>>> =
            Arc::new(parking_lot::Mutex::new(None));
        let cancel = run_header_capture_server(&tokio_rt, &endpoint_addr, captured.clone());
        wait_for_port_ready(&endpoint_addr);

        let mut headers = HashMap::new();
        _ = headers.insert("authorization".to_string(), "Basic dXNlcjpwYXNz".into());
        _ = headers.insert("x-test".to_string(), "abc".into());
        let settings = HttpClientSettings {
            headers,
            ..Default::default()
        };

        tokio_rt.block_on(async {
            let mut pool = HttpClientPool::try_new(&settings, NonZeroUsize::new(1).unwrap(), None)
                .await
                .expect("failed to build client pool");
            let client = pool.get_client();
            let resp = client
                .post(format!("http://{endpoint_addr}/v1/logs"))
                .body(Vec::new())
                .send()
                .await
                .expect("request failed");
            assert!(resp.status().is_success());
        });

        cancel.cancel();

        let headers = captured
            .lock()
            .clone()
            .expect("server did not capture any request headers");
        assert_eq!(
            headers.get("authorization").unwrap().to_str().unwrap(),
            "Basic dXNlcjpwYXNz"
        );
        assert_eq!(headers.get("x-test").unwrap().to_str().unwrap(), "abc");
        // Protocol headers are still applied and take precedence.
        assert_eq!(
            headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap(),
            PROTOBUF_CONTENT_TYPE
        );
    }

    /// Build an `OtlpHttpExporter` wrapped for the test runtime with a bound
    /// auth provider.
    fn exporter_with_provider(
        test_runtime: &TestRuntime<OtapPdata>,
        config: Config,
        provider: MockHttpClientAuthProvider,
    ) -> ExporterWrapper<OtapPdata> {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(OTLP_HTTP_EXPORTER_URN));
        let telemetry_registry_handle = test_runtime.metrics_registry();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
        let node_id = test_node(test_runtime.config().name.clone());
        let pipeline_ctx = controller_ctx.pipeline_context_with(
            "test_group".into(),
            "test_pipeline".into(),
            0,
            1,
            0,
        );
        ExporterWrapper::local(
            OtlpHttpExporter {
                config,
                metrics: OtlpHttpExporterMetrics::register(&pipeline_ctx, None),
                auth_provider: Some(Box::new(provider)),
            },
            node_id,
            node_config,
            test_runtime.config(),
        )
    }

    #[test]
    fn test_auth_injected_on_wire() {
        // End-to-end proof that a bound auth provider injects auth on the
        // outbound request, and that the token takes precedence over a
        // statically configured header.
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let tokio_rt = Runtime::new().unwrap();
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{port}");
        let endpoint = format!("http://{endpoint_addr}");

        let captured: Arc<parking_lot::Mutex<Option<HeaderMap>>> =
            Arc::new(parking_lot::Mutex::new(None));
        let cancel = run_header_capture_server(&tokio_rt, &endpoint_addr, captured.clone());
        wait_for_port_ready(&endpoint_addr);

        // Static authorization header the bearer token must override.
        let mut headers = HashMap::new();
        _ = headers.insert("authorization".to_string(), "Basic static".into());
        let config = Config {
            http: HttpClientSettings {
                headers,
                ..Default::default()
            },
            ..default_test_config(endpoint)
        };

        let test_runtime = TestRuntime::<OtapPdata>::new();
        let exporter = exporter_with_provider(
            &test_runtime,
            config,
            MockHttpClientAuthProvider::new(
                header::AUTHORIZATION,
                vec![("Bearer provider-token".into(), None)],
            ),
        );

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();
        let mut bytes = Vec::new();
        logs_batch.encode(&mut bytes).unwrap();
        let pdatas = subscribe_pdatas(
            vec![OtapPdata::new_default(OtapPayload::from(
                OtlpProtoBytes::ExportLogsRequest(Bytes::from(bytes)),
            ))],
            false,
        );

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }
                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|_ctx, result| {
                Box::pin(async move {
                    result.unwrap();
                })
            });

        cancel.cancel();

        let headers = captured
            .lock()
            .clone()
            .expect("server did not capture any request headers");
        assert_eq!(
            headers.get("authorization").unwrap().to_str().unwrap(),
            "Bearer provider-token",
            "the bearer token must reach the HTTP server and override the static header"
        );
    }

    #[test]
    fn test_auth_unavailable_nacks_and_sends_nothing() {
        // Provider is bound but never publishes an auth: batches must be NACK'd
        // as retryable and no request may reach the server.
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let tokio_rt = Runtime::new().unwrap();
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{port}");
        let endpoint = format!("http://{endpoint_addr}");

        let captured: Arc<parking_lot::Mutex<Option<HeaderMap>>> =
            Arc::new(parking_lot::Mutex::new(None));
        let cancel = run_header_capture_server(&tokio_rt, &endpoint_addr, captured.clone());
        wait_for_port_ready(&endpoint_addr);

        let config = default_test_config(endpoint);
        let test_runtime = TestRuntime::<OtapPdata>::new();
        // Stream stays open but never yields an auth.
        let exporter = exporter_with_provider(
            &test_runtime,
            config,
            MockHttpClientAuthProvider::never_publishes(),
        );

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();
        let mut bytes = Vec::new();
        logs_batch.encode(&mut bytes).unwrap();
        let pdatas = subscribe_pdatas(
            vec![OtapPdata::new_default(OtapPayload::from(
                OtlpProtoBytes::ExportLogsRequest(Bytes::from(bytes)),
            ))],
            false,
        );

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }
                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    result.unwrap();
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    // The single batch must be NACK'd (retryable), never Ack'd.
                    let msg = pipeline_completion_rx
                        .recv()
                        .await
                        .expect("expected a pipeline completion message");
                    match msg {
                        PipelineCompletionMsg::DeliverNack { nack } => {
                            assert!(!nack.permanent, "unavailable-token NACK must be retryable");
                            assert!(
                                nack.reason.contains("auth unavailable"),
                                "unexpected NACK reason: {}",
                                nack.reason
                            );
                        }
                        PipelineCompletionMsg::DeliverAck { .. } => {
                            panic!("unexpected Ack: no request should have been sent")
                        }
                    }
                })
            });

        cancel.cancel();
        assert!(
            captured.lock().is_none(),
            "no request must reach the server when no token is available"
        );
    }

    #[test]
    fn test_expired_auth_nacks_retryable_while_stream_open() {
        // The provider publishes an auth already within the usability margin of
        // expiry and keeps its stream open. The exporter must refuse to send it (a
        // request could outlive the auth), NACK retryably (a refresh may still
        // arrive), and send nothing to the server.
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let tokio_rt = Runtime::new().unwrap();
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{port}");
        let endpoint = format!("http://{endpoint_addr}");

        let captured: Arc<parking_lot::Mutex<Option<HeaderMap>>> =
            Arc::new(parking_lot::Mutex::new(None));
        let cancel = run_header_capture_server(&tokio_rt, &endpoint_addr, captured.clone());
        wait_for_port_ready(&endpoint_addr);

        let config = default_test_config(endpoint);
        let test_runtime = TestRuntime::<OtapPdata>::new();
        // Auth already expired (expiry in the past, so within the usability margin).
        let exporter = exporter_with_provider(
            &test_runtime,
            config,
            MockHttpClientAuthProvider::new(
                header::AUTHORIZATION,
                vec![(
                    "Bearer stale-token".to_string(),
                    Some(Duration::from_secs(0)),
                )],
            ),
        );

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();
        let mut bytes = Vec::new();
        logs_batch.encode(&mut bytes).unwrap();
        let pdatas = subscribe_pdatas(
            vec![OtapPdata::new_default(OtapPayload::from(
                OtlpProtoBytes::ExportLogsRequest(Bytes::from(bytes)),
            ))],
            false,
        );

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }
                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    result.unwrap();
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    let msg = pipeline_completion_rx
                        .recv()
                        .await
                        .expect("expected a pipeline completion message");
                    match msg {
                        PipelineCompletionMsg::DeliverNack { nack } => {
                            assert!(
                                !nack.permanent,
                                "expired-token NACK must be retryable while the stream is open"
                            );
                            assert!(
                                nack.reason.contains("expiry"),
                                "unexpected NACK reason: {}",
                                nack.reason
                            );
                        }
                        PipelineCompletionMsg::DeliverAck { .. } => {
                            panic!("unexpected Ack: an expired token must not be sent")
                        }
                    }
                })
            });

        cancel.cancel();
        assert!(
            captured.lock().is_none(),
            "no request must reach the server when the only token is expired"
        );
    }

    #[test]
    fn test_invalid_aith_is_skipped_and_valid_used() {
        // A malformed auth (header-invalid bytes) is dropped via the error arm
        // (incrementing `auth_token_errors`); the subsequent valid auth is what
        // reaches the wire.
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let tokio_rt = Runtime::new().unwrap();
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{port}");
        let endpoint = format!("http://{endpoint_addr}");

        let captured: Arc<parking_lot::Mutex<Option<HeaderMap>>> =
            Arc::new(parking_lot::Mutex::new(None));
        let cancel = run_header_capture_server(&tokio_rt, &endpoint_addr, captured.clone());
        wait_for_port_ready(&endpoint_addr);

        let config = default_test_config(endpoint);
        let test_runtime = TestRuntime::<OtapPdata>::new();
        // First auth is header-invalid (embedded newline), second is valid.
        let exporter = exporter_with_provider(
            &test_runtime,
            config,
            MockHttpClientAuthProvider::new(
                header::AUTHORIZATION,
                vec![
                    ("Bearer bad\ntoken".to_string(), None),
                    ("Bearer good-token".to_string(), None),
                ],
            ),
        );

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();
        let mut bytes = Vec::new();
        logs_batch.encode(&mut bytes).unwrap();
        let pdatas = subscribe_pdatas(
            vec![OtapPdata::new_default(OtapPayload::from(
                OtlpProtoBytes::ExportLogsRequest(Bytes::from(bytes)),
            ))],
            false,
        );

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }
                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|_ctx, result| {
                Box::pin(async move {
                    result.unwrap();
                })
            });

        cancel.cancel();
        let headers = captured
            .lock()
            .clone()
            .expect("server did not capture any request headers");
        assert_eq!(
            headers.get("authorization").unwrap().to_str().unwrap(),
            "Bearer good-token",
            "the malformed token must be skipped and the valid token used"
        );
    }

    #[test]
    fn test_last_auth_reused_after_stream_closes() {
        // The provider publishes one auth then closes its stream; subsequent
        // batches must keep using the cached auth.
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let tokio_rt = Runtime::new().unwrap();
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{port}");
        let endpoint = format!("http://{endpoint_addr}");

        let captured: Arc<parking_lot::Mutex<Option<HeaderMap>>> =
            Arc::new(parking_lot::Mutex::new(None));
        let cancel = run_header_capture_server(&tokio_rt, &endpoint_addr, captured.clone());
        wait_for_port_ready(&endpoint_addr);

        let config = default_test_config(endpoint);
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let closed = Arc::new(AtomicBool::new(false));
        // One auth, then the stream ends.
        let exporter = exporter_with_provider(
            &test_runtime,
            config,
            MockHttpClientAuthProvider::closing(
                header::AUTHORIZATION,
                vec![("Bearer provider-token".to_string(), None)],
                closed.clone(),
            ),
        );

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();
        let mut bytes = Vec::new();
        logs_batch.encode(&mut bytes).unwrap();
        // Two batches: the first caches the token and observes the stream close;
        // the second must reuse the cached token.
        let pdatas = subscribe_pdatas(
            vec![
                OtapPdata::new_default(OtapPayload::from(OtlpProtoBytes::ExportLogsRequest(
                    Bytes::from(bytes.clone()),
                ))),
                OtapPdata::new_default(OtapPayload::from(OtlpProtoBytes::ExportLogsRequest(
                    Bytes::from(bytes),
                ))),
            ],
            false,
        );

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }
                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|_ctx, result| {
                Box::pin(async move {
                    result.unwrap();
                })
            });

        cancel.cancel();
        let headers = captured
            .lock()
            .clone()
            .expect("server did not capture any request headers");
        assert_eq!(
            headers.get("authorization").unwrap().to_str().unwrap(),
            "Bearer provider-token",
            "the cached token must keep being used after the provider closes its stream"
        );
        assert!(closed.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn build_static_headers_marks_values_sensitive() {
        // Symmetric with the OTLP/gRPC `build_static_metadata_builds_map` test:
        // every static header value the exporter puts on the wire must be marked
        // sensitive so it is excluded from HTTP/2 HPACK indexing and redacted in
        // any `HeaderMap` `Debug` output. (The wire-capture test above cannot
        // assert this: the sensitive flag is a client-side `HeaderValue`
        // property that is not transmitted to the server.)
        let mut headers = HashMap::new();
        _ = headers.insert("authorization".to_string(), "Basic abc123".into());
        _ = headers.insert("x-scope-orgid".to_string(), "tenant-1".into());
        let settings = HttpClientSettings {
            headers,
            ..Default::default()
        };

        let built =
            HttpClientPool::build_static_headers(&settings, 0).expect("should build headers");
        assert_eq!(built.len(), 2);
        assert_eq!(
            built.get("authorization").unwrap().to_str().unwrap(),
            "Basic abc123"
        );
        assert_eq!(
            built.get("x-scope-orgid").unwrap().to_str().unwrap(),
            "tenant-1"
        );
        assert!(
            built.get("authorization").unwrap().is_sensitive(),
            "static header values must be marked sensitive so they are excluded from HPACK \
             indexing and redacted in HeaderMap Debug output"
        );
        assert!(
            built.get("x-scope-orgid").unwrap().is_sensitive(),
            "every static header value must be marked sensitive, not just the first"
        );
    }

    /// run test HTTP server serving OTLP HTTP API. Internally, this uses the OTLP HTTP server that
    /// is used in OTLP Receiver. This returns a cancellation token (to shutdown the server when
    /// the test is finished), and a receiver that will emit any pdata that the server produces.
    fn run_tls_server(
        tokio_rt: &Runtime,
        pipeline_ctx: &PipelineContext,
        endpoint_addr: &str,
        tls_server_config: TlsServerConfig,
    ) -> (tokio::sync::mpsc::Receiver<OtapPdata>, CancellationToken) {
        let server_node_id = test_node("test-server");
        let port_name = PortName::from("server_out");
        let mut msg_senders = HashMap::new();
        let (pdata_tx, pdata_rx) = tokio::sync::mpsc::channel(10);
        _ = msg_senders.insert(port_name.clone(), SharedSender::mpsc(pdata_tx));

        let (runtime_ctrl_msg_tx, _runtime_ctrl_msg_rx) = runtime_ctrl_msg_channel(10);
        let (_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(5);
        let server_effect_handler = otel_arrow_dfe_engine::testing::receiver::with_arrival_binding(
            otel_arrow_dfe_engine::shared::receiver::EffectHandler::<OtapPdata>::new(
                server_node_id,
                msg_senders,
                Some(port_name),
                runtime_ctrl_msg_tx,
                metrics_reporter,
                otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
            ),
        );

        let mut server_settings = HttpServerSettings {
            listening_addr: endpoint_addr.parse().unwrap(),
            tls: Some(tls_server_config),
            ..Default::default()
        };
        tune_max_concurrent_requests(&mut server_settings, 1);

        let ack_registry = AckRegistry::new(None, None, None);
        let server_metrics = OtlpReceiverMetrics::register(pipeline_ctx);
        let server_cancellation_token = CancellationToken::new();
        let server_cancellation_token2 = server_cancellation_token.clone();

        _ = tokio_rt.spawn(async move {
            let _ = serve(
                server_effect_handler,
                server_settings,
                ack_registry,
                Arc::new(Mutex::new(server_metrics)),
                otel_arrow_dfe_engine::memory_limiter::SharedReceiverAdmissionState::default(),
                None,
                None,
                None,
                server_cancellation_token,
            )
            .await;
        });

        // Wait for the server to be ready to accept connections. Without this,
        // the exporter may attempt to connect before the server has bound,
        // leading to a retryable NACK and the test hanging in validation.
        wait_for_port_ready(endpoint_addr);

        (pdata_rx, server_cancellation_token2)
    }

    fn setup_exporter(
        test_runtime: &TestRuntime<OtapPdata>,
        config: Config,
    ) -> (PipelineContext, ExporterWrapper<OtapPdata>) {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(OTLP_HTTP_EXPORTER_URN));
        let telemetry_registry_handle = test_runtime.metrics_registry();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
        let test_runtime_name = test_runtime.config().name.clone();
        let node_id = test_node(test_runtime_name.clone());
        let pipeline_ctx = controller_ctx.pipeline_context_with(
            "test_group".into(),
            "test_pipeline".into(),
            0,
            1,
            0,
        );

        let exporter = ExporterWrapper::local(
            OtlpHttpExporter {
                config,
                metrics: OtlpHttpExporterMetrics::register(&pipeline_ctx, None),
                auth_provider: None,
            },
            node_id.clone(),
            node_config,
            test_runtime.config(),
        );

        (pipeline_ctx, exporter)
    }

    fn gen_batches_for_each_signal_type() -> (LogsData, MetricsData, TracesData) {
        let logs_batch = LogsData {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![LogRecord {
                        event_name: "Hello".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let metrics_batch = MetricsData::new(vec![ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric::build().name("metric").finish()],
                ..Default::default()
            }],
            ..Default::default()
        }]);

        let traces_batch = TracesData::new(vec![ResourceSpans {
            scope_spans: vec![
                otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::ScopeSpans {
                    spans: vec![
                        otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::Span {
                            name: "span".into(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
            ],
            ..Default::default()
        }]);

        (logs_batch, metrics_batch, traces_batch)
    }

    fn subscribe_pdatas(pdatas: Vec<OtapPdata>, return_payload: bool) -> Vec<OtapPdata> {
        let interests = if return_payload {
            Interests::ACKS | Interests::NACKS | Interests::RETURN_DATA
        } else {
            Interests::ACKS | Interests::NACKS
        };
        pdatas
            .into_iter()
            .map(|pdata| pdata.test_subscribe_to(interests, TestCallData::default().into(), 123))
            .collect()
    }

    fn default_test_config(endpoint: String) -> Config {
        Config {
            http: HttpClientSettings::default(),
            tls_reload_interval: None,
            endpoint,
            client_pool_size: NonZeroUsize::try_from(2).unwrap(),
            max_response_body_length: 1024,
            max_in_flight: 10,
            traces_endpoint: None,
            metrics_endpoint: None,
            logs_endpoint: None,
        }
    }

    #[test]
    fn test_from_config_validates_endpoint() {
        let invalid_config = serde_json::json!({
            "endpoint": "not a valid url",
            "http": {},
            "client_pool_size": 5
        });

        let test_runtime = TestRuntime::<OtapPdata>::new();
        let telemetry_registry_handle = test_runtime.metrics_registry();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
        let pipeline_ctx = controller_ctx.pipeline_context_with(
            "test_group".into(),
            "test_pipeline".into(),
            0,
            1,
            0,
        );

        let result =
            OtlpHttpExporter::from_config(pipeline_ctx, &invalid_config, &Capabilities::empty());
        assert!(result.is_err());
        let err = result.err().unwrap();
        assert!(matches!(err, ConfigError::InvalidUserConfig { .. }));
        assert!(err.to_string().contains("invalid endpoint URL"))
    }

    #[test]
    fn test_from_config_validates_endpoint_overrides() {
        let test_cases = [
            (
                serde_json::json!({
                    "endpoint": "http://127.0.0.1",
                    "http": {},
                    "client_pool_size": 5,
                    "logs_endpoint": "invalid endpoint"
                }),
                "logs",
            ),
            (
                serde_json::json!({
                    "endpoint": "http://127.0.0.1",
                    "http": {},
                    "client_pool_size": 5,
                    "metrics_endpoint": "invalid endpoint"
                }),
                "metrics",
            ),
            (
                serde_json::json!({
                    "endpoint": "http://127.0.0.1",
                    "http": {},
                    "client_pool_size": 5,
                    "traces_endpoint": "invalid endpoint"
                }),
                "traces",
            ),
        ];
        for (invalid_config, signal_name) in test_cases {
            let test_runtime = TestRuntime::<OtapPdata>::new();
            let telemetry_registry_handle = test_runtime.metrics_registry();
            let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
            let pipeline_ctx = controller_ctx.pipeline_context_with(
                "test_group".into(),
                "test_pipeline".into(),
                0,
                1,
                0,
            );

            let result = OtlpHttpExporter::from_config(
                pipeline_ctx,
                &invalid_config,
                &Capabilities::empty(),
            );
            assert!(result.is_err());
            let err = result.err().unwrap();
            assert!(matches!(err, ConfigError::InvalidUserConfig { .. }));
            assert!(
                err.to_string()
                    .contains(&format!("invalid {signal_name} endpoint URL"))
            )
        }
    }

    #[test]
    fn test_exports_otlp_signals() {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{}", port);
        let endpoint = format!("http://{endpoint_addr}");

        let config = default_test_config(endpoint);

        let tokio_rt = Runtime::new().unwrap();
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (pipeline_ctx, exporter) = setup_exporter(&test_runtime, config);
        let (mut pdata_rx, server_cancellation_token) =
            run_server(&tokio_rt, &pipeline_ctx, &endpoint_addr);

        let (logs_batch, metrics_batch, traces_batch) = gen_batches_for_each_signal_type();

        let mut pdatas = vec![];

        let mut bytes = Vec::new();
        logs_batch.encode(&mut bytes).unwrap();
        pdatas.push(OtapPdata::new_default(OtapPayload::from(
            OtlpProtoBytes::ExportLogsRequest(Bytes::from(bytes)),
        )));

        let mut bytes = Vec::new();
        metrics_batch.encode(&mut bytes).unwrap();
        pdatas.push(OtapPdata::new_default(OtapPayload::from(
            OtlpProtoBytes::ExportMetricsRequest(Bytes::from(bytes)),
        )));

        let mut bytes = Vec::new();
        traces_batch.encode(&mut bytes).unwrap();
        pdatas.push(OtapPdata::new_default(OtapPayload::from(
            OtlpProtoBytes::ExportTracesRequest(Bytes::from(bytes)),
        )));

        let pdatas = subscribe_pdatas(pdatas, false);

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }

                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    result.unwrap();

                    // ensure we got back all the signals we expected ...
                    let num_expected_pdatas = 3;
                    let mut pdatas_received = Vec::new();
                    while let Some(pdata) = pdata_rx.recv().await {
                        pdatas_received.push(pdata);
                        if pdatas_received.len() >= num_expected_pdatas {
                            break;
                        }
                    }

                    for mut pdata in pdatas_received {
                        match pdata.signal_type() {
                            SignalType::Logs => {
                                let pdata: OtlpProtoBytes =
                                    pdata.take_payload().try_into_with_default().unwrap();
                                let pdata_decoded = LogsData::decode(pdata.as_bytes()).unwrap();
                                assert_equivalent(
                                    &[OtlpProtoMessage::Logs(pdata_decoded)],
                                    &[OtlpProtoMessage::Logs(logs_batch.clone())],
                                );
                            }
                            SignalType::Metrics => {
                                let pdata: OtlpProtoBytes =
                                    pdata.take_payload().try_into_with_default().unwrap();
                                let pdata_decoded = MetricsData::decode(pdata.as_bytes()).unwrap();
                                assert_equivalent(
                                    &[OtlpProtoMessage::Metrics(pdata_decoded)],
                                    &[OtlpProtoMessage::Metrics(metrics_batch.clone())],
                                );
                            }
                            SignalType::Traces => {
                                let pdata: OtlpProtoBytes =
                                    pdata.take_payload().try_into_with_default().unwrap();
                                let pdata_decoded = TracesData::decode(pdata.as_bytes()).unwrap();
                                assert_equivalent(
                                    &[OtlpProtoMessage::Traces(pdata_decoded)],
                                    &[OtlpProtoMessage::Traces(traces_batch.clone())],
                                );
                            }
                        }
                    }

                    let mut ack_count = 0;
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    loop {
                        let msg = match pipeline_completion_rx.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break, // channel closed, no more messages will be received
                        };

                        match msg {
                            PipelineCompletionMsg::DeliverAck { .. } => {
                                ack_count += 1;
                                if ack_count >= num_expected_pdatas {
                                    break;
                                }
                            }
                            PipelineCompletionMsg::DeliverNack { .. } => {
                                panic!("unexpected Nack message")
                            }
                        }
                    }
                    assert_eq!(ack_count, num_expected_pdatas);

                    server_cancellation_token.cancel();
                })
            })
    }

    fn run_error_status_code_test(status: u16, retryable: bool) {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{}", port);
        let endpoint = format!("http://{endpoint_addr}");

        let config = default_test_config(endpoint);

        let tokio_rt = Runtime::new().unwrap();
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (_, exporter) = setup_exporter(&test_runtime, config);
        let server_cancellation_token = run_error_server(&tokio_rt, &endpoint_addr, Some(status));

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();

        let pdatas = vec![OtapPdata::new_default(OtapPayload::from(otlp_to_otap(
            &OtlpProtoMessage::Logs(logs_batch.clone()),
        )))];
        let pdatas = subscribe_pdatas(pdatas, false);

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }

                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    // ensure exit success
                    result.unwrap();

                    server_cancellation_token.cancel();

                    let mut ack_count = 0;
                    let num_expected_nacks = 1;
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    loop {
                        let msg = match pipeline_completion_rx.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break, // channel closed, no more messages will be received
                        };

                        match msg {
                            PipelineCompletionMsg::DeliverNack { nack } => {
                                ack_count += 1;

                                assert!(
                                    nack.reason.contains("HTTP status")
                                        && nack.reason.contains(&status.to_string())
                                        && nack.reason.contains("test backend rejected payload"),
                                    "unexpected error message in Nack: {}",
                                    nack.reason
                                );

                                assert_eq!(
                                    nack.permanent, !retryable,
                                    "invalid retryable nack decision for status {status}"
                                );

                                if ack_count >= num_expected_nacks {
                                    break;
                                }
                            }
                            PipelineCompletionMsg::DeliverAck { .. } => {
                                panic!("unexpected Nack message")
                            }
                        }
                    }
                    assert_eq!(ack_count, num_expected_nacks);
                })
            })
    }

    /// Scenario: The OTLP HTTP server returns retryable and permanent statuses with an error body.
    /// Guarantees: Each Nack includes the response body and records exactly one failed outcome.
    #[test]
    fn test_handles_non_200_response_status() {
        let test_cases = [(500, false), (429, true), (503, true), (504, true)];

        for (status, retryable) in test_cases {
            run_error_status_code_test(status, retryable);
        }
    }

    /// Scenario: A non-2xx HTTP response body is a valid `RpcStatus` protobuf message,
    /// plain text, empty, or invalid UTF-8.
    /// Guarantees: the response body is read exactly once (no double-consume), the
    /// NACK reason is deterministic and never panics regardless of body shape, and a
    /// decodable `RpcStatus` message surfaces its human-readable message and code;
    /// a larger body is capped at the diagnostic prefix limit.
    #[test]
    fn test_handles_non_200_response_body_variants() {
        // Wire-compatible stand-in for `otel_arrow_dfe_otap::http::otlp::RpcStatus`: same field
        // numbers/types for `code` (tag 1) and `message` (tag 2), which is all this test
        // needs to produce bytes the exporter's real `RpcStatus::decode` understands. The
        // real type's `details` field is private to its crate and irrelevant here (proto3
        // repeated fields default to empty when absent from the wire).
        #[derive(Clone, PartialEq, ::prost::Message)]
        struct TestRpcStatus {
            #[prost(int32, tag = "1")]
            code: i32,
            #[prost(string, tag = "2")]
            message: String,
        }

        let rpc_status_body = {
            let status = TestRpcStatus {
                code: 3,
                message: "invalid resource attribute".to_string(),
            };
            let mut buf = Vec::new();
            status.encode(&mut buf).unwrap();
            Bytes::from(buf)
        };

        let test_cases: [(Bytes, Option<&str>); 5] = [
            // A valid RpcStatus body surfaces its decoded message and code.
            (
                rpc_status_body,
                Some("invalid resource attribute (RPC code 3)"),
            ),
            // Plain (non-protobuf) text is passed through verbatim.
            (
                Bytes::from_static(b"plain text rejection reason"),
                Some("plain text rejection reason"),
            ),
            // An empty body must not panic and yields no appended detail.
            (Bytes::new(), None),
            // Invalid UTF-8 (and not a valid RpcStatus) must not panic; it falls back
            // to a lossy string conversion.
            (Bytes::from_static(&[0xff, 0xfe, 0xfd]), None),
            // Diagnostic capture stops after the bounded 4 KiB prefix rather than
            // waiting for or retaining the whole backend error response.
            (
                Bytes::from(vec![b'x'; MAX_ERROR_BODY_LOG_LENGTH + 1]),
                Some("... <truncated>"),
            ),
        ];

        for (error_body, expected_fragment) in test_cases {
            let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
            let endpoint_addr = format!("127.0.0.1:{}", port);
            let endpoint = format!("http://{endpoint_addr}");

            let config = default_test_config(endpoint);

            let tokio_rt = Runtime::new().unwrap();
            let test_runtime = TestRuntime::<OtapPdata>::new();
            let (_, exporter) = setup_exporter(&test_runtime, config);
            let server_cancellation_token =
                run_error_server_with_body(&tokio_rt, &endpoint_addr, Some(400), error_body);

            let (logs_batch, _, _) = gen_batches_for_each_signal_type();

            let pdatas = vec![OtapPdata::new_default(OtapPayload::from_otap(
                otlp_to_otap(&OtlpProtoMessage::Logs(logs_batch.clone())),
            ))];
            let pdatas = subscribe_pdatas(pdatas, false);

            test_runtime
                .set_exporter(exporter)
                .run_test(|ctx| {
                    Box::pin(async move {
                        for pdata in pdatas {
                            ctx.send_pdata(pdata).await.unwrap();
                        }

                        ctx.send_shutdown(
                            Instant::now() + Duration::from_millis(200),
                            "test complete",
                        )
                        .await
                        .unwrap();
                    })
                })
                .run_validation(|mut ctx, result| {
                    Box::pin(async move {
                        result.unwrap();

                        server_cancellation_token.cancel();

                        let mut pipeline_completion_rx =
                            ctx.take_pipeline_completion_receiver().unwrap();
                        let msg = pipeline_completion_rx
                            .recv()
                            .await
                            .expect("expected a pipeline completion message");

                        match msg {
                            PipelineCompletionMsg::DeliverNack { nack } => {
                                assert!(
                                    nack.reason.contains("HTTP status")
                                        && nack.reason.contains("400"),
                                    "unexpected error message in Nack: {}",
                                    nack.reason
                                );
                                assert!(
                                    nack.permanent,
                                    "400 must be a permanent (non-retryable) failure"
                                );
                                if let Some(expected_fragment) = expected_fragment {
                                    assert!(
                                        nack.reason.contains(expected_fragment),
                                        "Nack reason `{}` did not contain expected fragment `{}`",
                                        nack.reason,
                                        expected_fragment
                                    );
                                }
                            }
                            PipelineCompletionMsg::DeliverAck { .. } => {
                                panic!("unexpected Ack message")
                            }
                        }
                    })
                });
        }
    }

    /// Scenario: An OTLP HTTP export finishes with a terminal service-request error.
    /// Guarantees: Finalization records one paired failure count and duration for the signal.
    #[test]
    fn failed_export_finalization_records_one_terminal_outcome() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        let mut metrics = OtlpHttpExporterMetrics::register(&pipeline_ctx, None);

        let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(1);
        let effect_handler = EffectHandler::new(
            test_node("test-exporter"),
            metrics_reporter,
            otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
        );
        let runtime = Runtime::new().unwrap();
        let attempt = runtime.block_on(metrics.boundary.attempt(SignalType::Logs).run(
            async |attempt| {
                Err(attempt.failed(ServiceRequestError::BodyTooLarge {
                    body_size: 2,
                    max_size: 1,
                }))
            },
        ));
        let completed = CompletedExport {
            diagnostic_started_at: Instant::now(),
            attempt,
            delivery: OtapPdata::new_default(
                OtlpProtoBytes::ExportLogsRequest(Bytes::new()).into(),
            )
            .into_delivery(),
            signal_type: SignalType::Logs,
            auth_generation: None,
        };

        let _ = runtime.block_on(finalize_completed_export(
            completed,
            &effect_handler,
            &mut metrics,
        ));

        let snapshots = metrics.terminal_snapshots(None);
        assert!(snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "exporter.attempted"
                && snapshot.measurement_attribute_value("signal") == Some("logs")
                && snapshot.measurement_attribute_value("outcome") == Some("failure")
                && snapshot
                    .descriptor()
                    .metrics
                    .iter()
                    .position(|metric| metric.name == "messages")
                    .is_some_and(|index| snapshot.get_metrics()[index].to_u64_lossy() == 1)
        }));
        assert!(!snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "exporter.attempted"
                && snapshot.measurement_attribute_value("signal") == Some("logs")
                && snapshot.measurement_attribute_value("outcome") == Some("success")
        }));
        assert!(snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "exporter.otlp_http.failures"
                && snapshot.measurement_attribute_value("signal") == Some("logs")
                && snapshot.measurement_attribute_value("error.type") == Some("response_too_large")
                && snapshot.get_metrics()[0].to_u64_lossy() == 1
        }));
    }

    /// Scenario: A successful HTTP response rejects part of an OTLP logs request.
    /// Guarantees: The existing permanent Nack is preserved while shared metrics record one refused attempt and the bounded partial-rejection diagnostic.
    #[test]
    fn partial_rejection_preserves_nack_and_records_refused_attempt() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        let mut metrics = OtlpHttpExporterMetrics::register(&pipeline_ctx, None);

        let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(1);
        let mut effect_handler = EffectHandler::new(
            test_node("test-exporter"),
            metrics_reporter,
            otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
        );
        let (completion_tx, mut completion_rx) =
            otel_arrow_dfe_engine::control::pipeline_completion_msg_channel(1);
        effect_handler.set_pipeline_completion_msg_sender(completion_tx);
        let pdata = OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(Bytes::new()).into())
            .test_subscribe_to(
                Interests::ACKS | Interests::NACKS,
                TestCallData::default().into(),
                123,
            );
        let delivery = pdata.into_delivery();
        let runtime = Runtime::new().unwrap();
        let attempt = runtime.block_on(metrics.boundary.attempt(SignalType::Logs).run(
            async |attempt| {
                Err(attempt.refused(ServiceRequestError::PartialRejection {
                    rejected: 1,
                    error_message: "partial success error".to_owned(),
                }))
            },
        ));
        let completed = CompletedExport {
            diagnostic_started_at: Instant::now(),
            attempt,
            delivery,
            signal_type: SignalType::Logs,
            auth_generation: None,
        };

        let rejected_auth = runtime.block_on(finalize_completed_export(
            completed,
            &effect_handler,
            &mut metrics,
        ));
        assert!(rejected_auth.is_none());

        let completion = runtime
            .block_on(completion_rx.recv())
            .expect("partial rejection must route a completion");
        match completion {
            PipelineCompletionMsg::DeliverNack { nack } => {
                assert!(nack.permanent, "partial rejection must remain permanent");
                assert!(nack.reason.contains("partial success error (1 rejected)"));
            }
            PipelineCompletionMsg::DeliverAck { .. } => {
                panic!("partial rejection must not route an Ack")
            }
        }

        let snapshots = metrics.terminal_snapshots(None);
        assert!(snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "exporter.attempted"
                && snapshot.measurement_attribute_value("signal") == Some("logs")
                && snapshot.measurement_attribute_value("outcome") == Some("refused")
                && snapshot
                    .descriptor()
                    .metrics
                    .iter()
                    .position(|metric| metric.name == "messages")
                    .is_some_and(|index| snapshot.get_metrics()[index].to_u64_lossy() == 1)
        }));
        assert!(snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "exporter.otlp_http.failures"
                && snapshot.measurement_attribute_value("signal") == Some("logs")
                && snapshot.measurement_attribute_value("error.type") == Some("partial_rejection")
                && snapshot.get_metrics()[0].to_u64_lossy() == 1
        }));
    }

    /// Scenario: Repeated partial rejections are suppressed by delivery diagnostics.
    /// Guarantees: Suppression works without metric interests and preserves every permanent Nack and enabled metric.
    #[test]
    fn suppressed_failures_preserve_metrics_and_nacks() {
        for interests in [Interests::empty(), Interests::NODE_INPUT_METRICS] {
            let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(interests);
            let mut metrics = OtlpHttpExporterMetrics::register(&pipeline_ctx, None);
            let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(1);
            let mut effect_handler = EffectHandler::new(
                test_node("test-exporter"),
                metrics_reporter,
                otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
            );
            let (completion_tx, mut completion_rx) =
                otel_arrow_dfe_engine::control::pipeline_completion_msg_channel(1);
            effect_handler.set_pipeline_completion_msg_sender(completion_tx);
            let runtime = Runtime::new().unwrap();
            runtime.block_on(async {
                for _ in 0..1000 {
                    let pdata = OtapPdata::new_default(
                        OtlpProtoBytes::ExportLogsRequest(Bytes::new()).into(),
                    )
                    .test_subscribe_to(
                        Interests::NACKS,
                        TestCallData::default().into(),
                        123,
                    );
                    let delivery = pdata.into_delivery();
                    let diagnostic_started_at = Instant::now();
                    let attempt = metrics
                        .boundary
                        .attempt(SignalType::Logs)
                        .run(async |attempt| {
                            Err(attempt.refused(ServiceRequestError::PartialRejection {
                                rejected: 1,
                                error_message: "refused record".to_owned(),
                            }))
                        })
                        .await;
                    let completed = CompletedExport {
                        diagnostic_started_at,
                        attempt,
                        delivery,
                        signal_type: SignalType::Logs,
                        auth_generation: None,
                    };
                    let _ =
                        finalize_completed_export(completed, &effect_handler, &mut metrics).await;
                    match completion_rx.recv().await.unwrap() {
                        PipelineCompletionMsg::DeliverNack { nack } => {
                            assert!(nack.permanent);
                            assert!(nack.reason.contains("refused record"));
                        }
                        _ => panic!("every rejected attempt must route a Nack"),
                    }
                }
            });
            let report = metrics
                .diagnostics
                .signal(SignalType::Logs)
                .failure(
                    Instant::now() + Duration::from_secs(60),
                    OtlpHttpExporterErrorType::PartialRejection,
                    false,
                    || "test summary",
                )
                .unwrap();
            assert_eq!(report.total.failures, 1001);
            assert_eq!(report.total.suppressed, 999);
            let snapshots = metrics.terminal_snapshots(None);
            assert!(snapshots.iter().any(|snapshot| {
                snapshot.descriptor().name == "exporter.otlp_http.failures"
                    && snapshot.measurement_attribute_value("error.type")
                        == Some("partial_rejection")
                    && snapshot.get_metrics()[0].to_u64_lossy() == 1000
            }));
            assert_eq!(
                snapshots
                    .iter()
                    .any(|snapshot| snapshot.descriptor().name == "exporter.attempted"),
                interests.contains(Interests::NODE_INPUT_METRICS)
            );
        }
    }

    /// Scenario: A successful backend export cannot deliver its upstream Ack notification.
    /// Guarantees: Delivery stays successful while notification diagnostics track the separate failure.
    #[test]
    fn successful_export_is_recorded_when_ack_notification_fails() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        let mut metrics = OtlpHttpExporterMetrics::register(&pipeline_ctx, None);

        let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(1);
        let mut effect_handler = EffectHandler::new(
            test_node("test-exporter"),
            metrics_reporter,
            otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
        );
        let (completion_tx, completion_rx) =
            otel_arrow_dfe_engine::control::pipeline_completion_msg_channel(1);
        drop(completion_rx);
        effect_handler.set_pipeline_completion_msg_sender(completion_tx);
        let pdata = OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(Bytes::new()).into())
            .test_subscribe_to(Interests::ACKS, TestCallData::default().into(), 123);
        let delivery = pdata.into_delivery();
        let runtime = Runtime::new().unwrap();
        let attempt = runtime.block_on(
            metrics
                .boundary
                .attempt(SignalType::Logs)
                .run(async |_| Ok::<_, ErrorWithOutcome<ServiceRequestError>>(())),
        );
        let completed = CompletedExport {
            diagnostic_started_at: Instant::now(),
            attempt,
            delivery,
            signal_type: SignalType::Logs,
            auth_generation: None,
        };

        let _ = runtime.block_on(finalize_completed_export(
            completed,
            &effect_handler,
            &mut metrics,
        ));

        let snapshots = metrics.terminal_snapshots(None);
        assert!(snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "exporter.attempted"
                && snapshot.measurement_attribute_value("signal") == Some("logs")
                && snapshot.measurement_attribute_value("outcome") == Some("success")
                && snapshot
                    .descriptor()
                    .metrics
                    .iter()
                    .position(|metric| metric.name == "messages")
                    .is_some_and(|index| snapshot.get_metrics()[index].to_u64_lossy() == 1)
        }));
        assert!(!snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "exporter.attempted"
                && snapshot.measurement_attribute_value("signal") == Some("logs")
                && snapshot.measurement_attribute_value("outcome") == Some("failure")
        }));
        assert!(
            snapshots
                .iter()
                .all(|snapshot| snapshot.descriptor().name != "exporter.otlp_http.failures")
        );
        let later = Instant::now() + Duration::from_secs(60);
        assert!(
            metrics
                .diagnostics
                .signal(SignalType::Logs)
                .success(later, later)
                .is_none()
        );
        let report = metrics
            .notifications
            .signal(SignalType::Logs)
            .failure(later, DiagnosticErrorKind::Notification, || "still closed")
            .unwrap();
        assert_eq!(
            report.kind,
            otel_arrow_dfe_telemetry::diagnostics::ReportKind::Summary
        );
        assert_eq!(report.total.failures, 2);
    }

    #[test]
    fn test_handles_connection_refused_errors() {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{}", port);
        let endpoint = format!("http://{endpoint_addr}");

        let config = default_test_config(endpoint);

        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (_, exporter) = setup_exporter(&test_runtime, config);

        // Note - no server is running

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();

        let pdatas = vec![OtapPdata::new_default(OtapPayload::from(otlp_to_otap(
            &OtlpProtoMessage::Logs(logs_batch.clone()),
        )))];
        let pdatas = subscribe_pdatas(pdatas, false);

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }

                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    // ensure exit success
                    result.unwrap();

                    let mut ack_count = 0;
                    let num_expected_nacks = 1;
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    loop {
                        let msg = match pipeline_completion_rx.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break, // channel closed, no more messages will be received
                        };

                        match msg {
                            PipelineCompletionMsg::DeliverNack { nack } => {
                                ack_count += 1;

                                assert!(
                                    nack.reason.contains("client error (Connect)"),
                                    "unexpected error message in Nack: {}",
                                    nack.reason
                                );

                                assert!(
                                    !nack.permanent,
                                    "expected connection error to be retryable nack"
                                );

                                if ack_count >= num_expected_nacks {
                                    break;
                                }
                            }
                            PipelineCompletionMsg::DeliverAck { .. } => {
                                panic!("unexpected Nack message")
                            }
                        }
                    }
                    assert_eq!(ack_count, num_expected_nacks);
                })
            })
    }

    #[test]
    fn test_handles_partial_success() {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{}", port);
        let endpoint = format!("http://{endpoint_addr}");

        let config = default_test_config(endpoint);

        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (_, exporter) = setup_exporter(&test_runtime, config);

        let tokio_rt = Runtime::new().unwrap();
        let server_cancellation_token = run_error_server(&tokio_rt, &endpoint_addr, None);

        let (logs_batch, metrics_batch, traces_batch) = gen_batches_for_each_signal_type();

        let mut pdatas = vec![];
        let mut bytes = Vec::new();
        logs_batch.encode(&mut bytes).unwrap();
        pdatas.push(OtapPdata::new_default(OtapPayload::from(
            OtlpProtoBytes::ExportLogsRequest(Bytes::from(bytes)),
        )));

        let mut bytes = Vec::new();
        metrics_batch.encode(&mut bytes).unwrap();
        pdatas.push(OtapPdata::new_default(OtapPayload::from(
            OtlpProtoBytes::ExportMetricsRequest(Bytes::from(bytes)),
        )));

        let mut bytes = Vec::new();
        traces_batch.encode(&mut bytes).unwrap();
        pdatas.push(OtapPdata::new_default(OtapPayload::from(
            OtlpProtoBytes::ExportTracesRequest(Bytes::from(bytes)),
        )));

        let pdatas = subscribe_pdatas(pdatas, false);

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }

                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    // ensure exit success
                    result.unwrap();

                    let mut ack_count = 0;
                    let num_expected_nacks = 3;
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    loop {
                        let msg = match pipeline_completion_rx.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break, // channel closed, no more messages will be received
                        };

                        match msg {
                            PipelineCompletionMsg::DeliverNack { nack } => {
                                ack_count += 1;

                                assert!(
                                    nack.reason.contains("partial success error (1 rejected)"),
                                    "unexpected error message in Nack: {}",
                                    nack.reason
                                );

                                assert!(
                                    nack.permanent,
                                    "expected partial success to be permanent nack"
                                );

                                if ack_count >= num_expected_nacks {
                                    break;
                                }
                            }
                            PipelineCompletionMsg::DeliverAck { .. } => {
                                panic!("unexpected Nack message")
                            }
                        }
                    }
                    assert_eq!(ack_count, num_expected_nacks);

                    server_cancellation_token.cancel();
                })
            })
    }

    #[test]
    fn test_handles_response_body_too_large() {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{}", port);
        let endpoint = format!("http://{endpoint_addr}");

        let config = Config {
            // smaller than expected response body
            max_response_body_length: 2,
            ..default_test_config(endpoint)
        };

        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (_, exporter) = setup_exporter(&test_runtime, config);

        let tokio_rt = Runtime::new().unwrap();
        let server_cancellation_token = run_error_server(&tokio_rt, &endpoint_addr, None);

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();

        let mut pdatas = vec![];
        let mut bytes = Vec::new();
        logs_batch.encode(&mut bytes).unwrap();
        pdatas.push(OtapPdata::new_default(OtapPayload::from(
            OtlpProtoBytes::ExportLogsRequest(Bytes::from(bytes)),
        )));

        let pdatas = subscribe_pdatas(pdatas, false);

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }

                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    // ensure exit success
                    result.unwrap();

                    let mut ack_count = 0;
                    let num_expected_nacks = 1;
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    loop {
                        let msg = match pipeline_completion_rx.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break, // channel closed, no more messages will be received
                        };

                        match msg {
                            PipelineCompletionMsg::DeliverNack { nack } => {
                                ack_count += 1;

                                assert!(
                                    nack.reason.contains("exceeds maximum allowed size"),
                                    "unexpected error message in Nack: {}",
                                    nack.reason
                                );

                                assert!(
                                    nack.permanent,
                                    "expected too large body to be permanent nack"
                                );

                                if ack_count >= num_expected_nacks {
                                    break;
                                }
                            }
                            PipelineCompletionMsg::DeliverAck { .. } => {
                                panic!("unexpected Nack message")
                            }
                        }
                    }
                    assert_eq!(ack_count, num_expected_nacks);

                    server_cancellation_token.cancel();
                })
            })
    }

    #[test]
    fn test_handles_invalid_otap_payloads() {
        // Malformed structured OTAP payloads are rejected when inserted into `OtapArrowRecords`,
        // so the exporter never receives this invalid batch shape.
        let invalid_record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "resource",
                DataType::Int32,
                false,
            )])),
            vec![Arc::new(Int32Array::from(vec![1, 2, 3]))],
        )
        .unwrap();
        let mut otap_batch = OtapArrowRecords::Logs(Logs::default());
        let err = otap_batch
            .set(ArrowPayloadType::Logs, invalid_record_batch)
            .expect_err("invalid OTAP batch should be rejected before export");

        assert!(
            err.to_string().contains("Invalid schema for payload Logs")
                && err.to_string().contains("Column `resource`"),
            "unexpected validation error: {err}"
        );
    }

    #[test]
    fn test_nacks_for_otap_payloads_when_context_indicates_no_payload_return() {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{}", port);
        let endpoint = format!("http://{endpoint_addr}");

        let config = default_test_config(endpoint);

        let tokio_rt = Runtime::new().unwrap();
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (_, exporter) = setup_exporter(&test_runtime, config);
        let server_cancellation_token = run_error_server(&tokio_rt, &endpoint_addr, Some(500));

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();

        let pdatas = vec![OtapPdata::new_default(OtapPayload::from(otlp_to_otap(
            &OtlpProtoMessage::Logs(logs_batch.clone()),
        )))];

        let pdatas = subscribe_pdatas(pdatas, true);

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }

                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    // ensure exit success
                    result.unwrap();

                    server_cancellation_token.cancel();

                    let mut ack_count = 0;
                    let num_expected_nacks = 1;
                    let mut pipeline_completion_rx = ctx.take_pipeline_completion_receiver().unwrap();
                    loop {
                        let msg = match pipeline_completion_rx.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break, // channel closed, no more messages will be received
                        };

                        match msg {
                            PipelineCompletionMsg::DeliverNack { nack } => {
                                ack_count += 1;

                                let payload = nack.refused.payload();
                                let otap_batch = payload
                                    .otap_ref()
                                    .expect("expected native OTAP payload in Nack");
                                let logs_batch = otap_batch.get(ArrowPayloadType::Logs).unwrap();
                                assert!(
                                    logs_batch.num_rows() > 0,
                                    "expected record batches to be returned in Nack, but it was empty"
                                );

                                if ack_count >= num_expected_nacks {
                                    break;
                                }
                            }
                            PipelineCompletionMsg::DeliverAck { .. } => {
                                panic!("unexpected Nack message")
                            }
                        }
                    }
                    assert_eq!(ack_count, num_expected_nacks);
                })
            })
    }

    /// Scenario: An HTTP export failure returns a subscribed OTLP logs payload.
    /// Guarantees: The Nack retains nonempty bytes with the original encoding and signal.
    #[test]
    fn test_nacks_for_otlp_payloads_when_context_indicates_no_payload_return() {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{}", port);
        let endpoint = format!("http://{endpoint_addr}");

        let config = default_test_config(endpoint);

        let tokio_rt = Runtime::new().unwrap();
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (_, exporter) = setup_exporter(&test_runtime, config);
        let server_cancellation_token = run_error_server(&tokio_rt, &endpoint_addr, Some(500));

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();

        let mut pdatas = vec![];
        let mut bytes = Vec::new();
        logs_batch.encode(&mut bytes).unwrap();
        pdatas.push(OtapPdata::new_default(OtapPayload::from(
            OtlpProtoBytes::ExportLogsRequest(Bytes::from(bytes)),
        )));

        let pdatas = subscribe_pdatas(pdatas, true);

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }

                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    // ensure exit success
                    result.unwrap();

                    server_cancellation_token.cancel();

                    let mut ack_count = 0;
                    let num_expected_nacks = 1;
                    let mut pipeline_completion_rx = ctx.take_pipeline_completion_receiver().unwrap();
                    loop {
                        let msg = match pipeline_completion_rx.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break, // channel closed, no more messages will be received
                        };

                        match msg {
                            PipelineCompletionMsg::DeliverNack { nack } => {
                                ack_count += 1;

                                let payload = nack.refused.payload();
                                let view = payload
                                    .encoded_view()
                                    .expect("expected encoded payload in Nack");
                                assert_eq!(view.encoding(), &PdataEncoding::OTLP);
                                assert_eq!(view.signal_type(), SignalType::Logs);
                                assert!(
                                    !view.bytes().is_empty(),
                                    "expected payload bytes to be returned in Nack, but it was empty"
                                );

                                if ack_count >= num_expected_nacks {
                                    break;
                                }
                            }
                            PipelineCompletionMsg::DeliverAck { .. } => {
                                panic!("unexpected Nack message")
                            }
                        }
                    }
                    assert_eq!(ack_count, num_expected_nacks);
                })
            })
    }

    #[test]
    fn test_export_otap_signals() {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{}", port);
        let endpoint = format!("http://{endpoint_addr}");

        let config = default_test_config(endpoint);

        let tokio_rt = Runtime::new().unwrap();
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (pipeline_ctx, exporter) = setup_exporter(&test_runtime, config);
        let (mut pdata_rx, server_cancellation_token) =
            run_server(&tokio_rt, &pipeline_ctx, &endpoint_addr);

        let (logs_batch, metrics_batch, traces_batch) = gen_batches_for_each_signal_type();

        let pdatas = vec![
            OtapPdata::new_default(OtapPayload::from(otlp_to_otap(&OtlpProtoMessage::Logs(
                logs_batch.clone(),
            )))),
            OtapPdata::new_default(OtapPayload::from(otlp_to_otap(&OtlpProtoMessage::Metrics(
                metrics_batch.clone(),
            )))),
            OtapPdata::new_default(OtapPayload::from(otlp_to_otap(&OtlpProtoMessage::Traces(
                traces_batch.clone(),
            )))),
        ];
        let pdatas = subscribe_pdatas(pdatas, false);

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }

                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    // ensure exit success
                    result.unwrap();

                    let num_expected_pdatas = 3;
                    let mut pdatas_received = Vec::new();
                    while let Some(pdata) = pdata_rx.recv().await {
                        pdatas_received.push(pdata);
                        if pdatas_received.len() >= num_expected_pdatas {
                            break;
                        }
                    }
                    server_cancellation_token.cancel();

                    for mut pdata in pdatas_received {
                        match pdata.signal_type() {
                            SignalType::Logs => {
                                let pdata: OtlpProtoBytes =
                                    pdata.take_payload().try_into_with_default().unwrap();
                                let pdata_decoded = LogsData::decode(pdata.as_bytes()).unwrap();
                                assert_equivalent(
                                    &[OtlpProtoMessage::Logs(pdata_decoded)],
                                    &[OtlpProtoMessage::Logs(logs_batch.clone())],
                                );
                            }
                            SignalType::Metrics => {
                                let pdata: OtlpProtoBytes =
                                    pdata.take_payload().try_into_with_default().unwrap();
                                let pdata_decoded = MetricsData::decode(pdata.as_bytes()).unwrap();
                                assert_equivalent(
                                    &[OtlpProtoMessage::Metrics(pdata_decoded)],
                                    &[OtlpProtoMessage::Metrics(metrics_batch.clone())],
                                );
                            }
                            SignalType::Traces => {
                                let pdata: OtlpProtoBytes =
                                    pdata.take_payload().try_into_with_default().unwrap();
                                let pdata_decoded = TracesData::decode(pdata.as_bytes()).unwrap();
                                assert_equivalent(
                                    &[OtlpProtoMessage::Traces(pdata_decoded)],
                                    &[OtlpProtoMessage::Traces(traces_batch.clone())],
                                );
                            }
                        }
                    }

                    let mut ack_count = 0;
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    loop {
                        let msg = match pipeline_completion_rx.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break, // channel closed, no more messages will be received
                        };

                        match msg {
                            PipelineCompletionMsg::DeliverAck { .. } => {
                                ack_count += 1;
                                if ack_count >= num_expected_pdatas {
                                    break;
                                }
                            }
                            PipelineCompletionMsg::DeliverNack { .. } => {
                                panic!("unexpected Nack message")
                            }
                        }
                    }
                    assert_eq!(ack_count, num_expected_pdatas);
                })
            })
    }

    #[test]
    pub fn test_uses_endpoint_overrides_if_provided() {
        let logs_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let logs_endpoint_addr = format!("127.0.0.1:{}", logs_port);
        let logs_endpoint = format!("http://{logs_endpoint_addr}/v1/logs");

        let metrics_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let metrics_endpoint_addr = format!("127.0.0.1:{}", metrics_port);
        let metrics_endpoint = format!("http://{metrics_endpoint_addr}/v1/metrics");

        let traces_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let traces_endpoint_addr = format!("127.0.0.1:{}", traces_port);
        let traces_endpoint = format!("http://{traces_endpoint_addr}/v1/traces");

        let config = Config {
            logs_endpoint: Some(logs_endpoint),
            metrics_endpoint: Some(metrics_endpoint),
            traces_endpoint: Some(traces_endpoint),
            ..default_test_config("http://placeholder".to_string())
        };

        let tokio_rt = Runtime::new().unwrap();
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (pipeline_ctx, exporter) = setup_exporter(&test_runtime, config);

        let (mut logs_pdata_rx, logs_server_cancellation_token) =
            run_server(&tokio_rt, &pipeline_ctx, &logs_endpoint_addr);
        let (mut metrics_pdata_rx, metrics_server_cancellation_token) =
            run_server(&tokio_rt, &pipeline_ctx, &metrics_endpoint_addr);
        let (mut traces_pdata_rx, traces_server_cancellation_token) =
            run_server(&tokio_rt, &pipeline_ctx, &traces_endpoint_addr);

        let (logs_batch, metrics_batch, traces_batch) = gen_batches_for_each_signal_type();

        let pdatas = vec![
            OtapPdata::new_default(OtapPayload::from(otlp_to_otap(&OtlpProtoMessage::Logs(
                logs_batch.clone(),
            )))),
            OtapPdata::new_default(OtapPayload::from(otlp_to_otap(&OtlpProtoMessage::Metrics(
                metrics_batch.clone(),
            )))),
            OtapPdata::new_default(OtapPayload::from(otlp_to_otap(&OtlpProtoMessage::Traces(
                traces_batch.clone(),
            )))),
        ];

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }
                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|_ctx, result| {
                Box::pin(async move {
                    // ensure exit success
                    result.unwrap();

                    // ensure we got back all the signals we expected, from the correct servers.

                    let mut pdata = logs_pdata_rx.recv().await.unwrap();
                    let otlp_bytes: OtlpProtoBytes =
                        pdata.take_payload().try_into_with_default().unwrap();
                    let pdata_decoded = LogsData::decode(otlp_bytes.as_bytes()).unwrap();
                    assert_equivalent(
                        &[OtlpProtoMessage::Logs(pdata_decoded)],
                        &[OtlpProtoMessage::Logs(logs_batch.clone())],
                    );

                    let mut pdata = metrics_pdata_rx.recv().await.unwrap();
                    let otlp_bytes: OtlpProtoBytes =
                        pdata.take_payload().try_into_with_default().unwrap();
                    let pdata_decoded = MetricsData::decode(otlp_bytes.as_bytes()).unwrap();
                    assert_equivalent(
                        &[OtlpProtoMessage::Metrics(pdata_decoded)],
                        &[OtlpProtoMessage::Metrics(metrics_batch.clone())],
                    );

                    let mut pdata = traces_pdata_rx.recv().await.unwrap();
                    let otlp_bytes: OtlpProtoBytes =
                        pdata.take_payload().try_into_with_default().unwrap();
                    let pdata_decoded = TracesData::decode(otlp_bytes.as_bytes()).unwrap();
                    assert_equivalent(
                        &[OtlpProtoMessage::Traces(pdata_decoded)],
                        &[OtlpProtoMessage::Traces(traces_batch.clone())],
                    );

                    logs_server_cancellation_token.cancel();
                    metrics_server_cancellation_token.cancel();
                    traces_server_cancellation_token.cancel();
                })
            })
    }

    fn run_tls_success_test(
        client_tls_config: TlsClientConfig,
        server_tls_config: TlsServerConfig,
    ) {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{}", port);
        let endpoint = format!("https://localhost:{port}");

        let config = Config {
            http: HttpClientSettings {
                tls: Some(client_tls_config),
                ..Default::default()
            },
            ..default_test_config(endpoint)
        };

        let tokio_rt = Runtime::new().unwrap();
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (pipeline_ctx, exporter) = setup_exporter(&test_runtime, config);

        let (mut pdata_rx, server_cancellation_token) =
            run_tls_server(&tokio_rt, &pipeline_ctx, &endpoint_addr, server_tls_config);
        let (received_tx, received_rx) = tokio::sync::oneshot::channel();

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();

        let pdatas = vec![OtapPdata::new_default(OtapPayload::from(otlp_to_otap(
            &OtlpProtoMessage::Logs(logs_batch.clone()),
        )))];
        let pdatas = subscribe_pdatas(pdatas, false);

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }
                    let received = tokio::time::timeout(Duration::from_secs(10), pdata_rx.recv())
                        .await
                        .expect("timed out waiting for the TLS server to receive pdata")
                        .expect("TLS server pdata channel closed");
                    received_tx.send(received).expect("validation receiver");
                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    // ensure exit success
                    result.unwrap();

                    let num_expected_pdatas = 1;
                    let mut received = received_rx.await.expect("TLS server received pdata");

                    server_cancellation_token.cancel();

                    // assert the pdata sent was the pdata received
                    let pdata: OtlpProtoBytes =
                        received.take_payload().try_into_with_default().unwrap();
                    let pdata_decoded = LogsData::decode(pdata.as_bytes()).unwrap();
                    assert_equivalent(
                        &[OtlpProtoMessage::Logs(pdata_decoded)],
                        &[OtlpProtoMessage::Logs(logs_batch.clone())],
                    );

                    let mut ack_count = 0;
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    loop {
                        let msg = match pipeline_completion_rx.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break, // channel closed, no more messages will be received
                        };

                        match msg {
                            PipelineCompletionMsg::DeliverAck { .. } => {
                                ack_count += 1;
                                if ack_count >= num_expected_pdatas {
                                    break;
                                }
                            }
                            PipelineCompletionMsg::DeliverNack { .. } => {
                                panic!("unexpected Nack message")
                            }
                        }
                    }
                    assert_eq!(ack_count, num_expected_pdatas);
                })
            })
    }

    fn run_tls_failure_test(
        client_tls_config: TlsClientConfig,
        server_tls_config: TlsServerConfig,
        expected_err_content: &'static str,
        expect_permanent_nack: bool,
    ) {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{}", port);
        let endpoint = format!("https://localhost:{port}");

        let config = Config {
            http: HttpClientSettings {
                tls: Some(client_tls_config),
                ..Default::default()
            },
            ..default_test_config(endpoint)
        };

        let tokio_rt = Runtime::new().unwrap();
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);

        let (_, server_cancellation_token) =
            run_tls_server(&tokio_rt, &pipeline_ctx, &endpoint_addr, server_tls_config);

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();

        let pdatas = vec![OtapPdata::new_default(OtapPayload::from(otlp_to_otap(
            &OtlpProtoMessage::Logs(logs_batch.clone()),
        )))];
        let pdatas = subscribe_pdatas(pdatas, false);

        tokio_rt.block_on(tokio::task::LocalSet::new().run_until(async move {
            let mut exporter = tls_reload::RunningExporter::start(config, &pipeline_ctx);
            for pdata in pdatas {
                exporter.send(pdata).await;
                let completed =
                    tokio::time::timeout(Duration::from_secs(10), exporter.completions.recv())
                        .await
                        .expect("TLS failure completion deadline")
                        .unwrap();
                let PipelineCompletionMsg::DeliverNack { nack } = completed else {
                    panic!("invalid TLS must Nack");
                };
                assert!(
                    nack.reason.contains(expected_err_content),
                    "unexpected error message in Nack: {}",
                    nack.reason
                );
                assert_eq!(nack.permanent, expect_permanent_nack);
            }
            exporter.stop().await;
            server_cancellation_token.cancel();
        }));
    }

    #[test]
    fn test_from_config_validates_server_name_override_set() {
        let invalid_config = serde_json::json!({
            "endpoint": "https://localhost",
            "http": {
                "tls": {
                    "server_name_override": "localhost123"
                }
            },
            "client_pool_size": 5
        });

        let test_runtime = TestRuntime::<OtapPdata>::new();
        let telemetry_registry_handle = test_runtime.metrics_registry();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
        let pipeline_ctx = controller_ctx.pipeline_context_with(
            "test_group".into(),
            "test_pipeline".into(),
            0,
            1,
            0,
        );

        let result =
            OtlpHttpExporter::from_config(pipeline_ctx, &invalid_config, &Capabilities::empty());
        assert!(result.is_err());
        let err = result.err().unwrap();
        assert!(matches!(err, ConfigError::InvalidUserConfig { .. }));
        assert!(
            err.to_string()
                .contains("server_name_override is not supported")
        )
    }

    #[test]
    fn test_tls_server_only_ca_pem_from_str() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();
        let ca = generate_ca("Test CA");
        let server = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server.write_to_dir(path, "server");

        run_tls_success_test(
            TlsClientConfig {
                config: TlsConfig {
                    cert_file: None,
                    cert_pem: None,
                    key_file: None,
                    key_pem: None,
                    reload_interval: None,
                },
                ca_file: None,
                ca_pem: Some(ca.cert_pem.clone()),
                include_system_ca_certs_pool: None,
                server_name: None,
                insecure: None,
                insecure_skip_verify: None,
            },
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    cert_pem: None,
                    key_pem: None,
                    reload_interval: None,
                },
                client_ca_file: None,
                client_ca_pem: None,
                include_system_ca_certs_pool: None,
                watch_client_ca: false,
                handshake_timeout: Some(Duration::from_secs(10)),
            },
        );
    }

    #[test]
    fn test_tls_server_only_ca_pem_from_file() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();
        let ca = generate_ca("Test CA");
        ca.write_cert_to_dir(path, "ca");
        let server = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server.write_to_dir(path, "server");

        run_tls_success_test(
            TlsClientConfig {
                config: TlsConfig {
                    cert_file: None,
                    cert_pem: None,
                    key_file: None,
                    key_pem: None,
                    reload_interval: None,
                },
                ca_file: Some(path.join("ca.crt")),
                ca_pem: None,
                include_system_ca_certs_pool: None,
                server_name: None,
                insecure: None,
                insecure_skip_verify: None,
            },
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    cert_pem: None,
                    key_pem: None,
                    reload_interval: None,
                },
                client_ca_file: None,
                client_ca_pem: None,
                include_system_ca_certs_pool: None,
                watch_client_ca: false,
                handshake_timeout: Some(Duration::from_secs(10)),
            },
        );
    }

    #[test]
    fn test_tls_server_insecure_skip_verify_true() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();
        let ca = generate_ca("Test CA");
        ca.write_cert_to_dir(path, "ca");
        let server = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server.write_to_dir(path, "server");

        run_tls_success_test(
            TlsClientConfig {
                config: TlsConfig {
                    cert_file: None,
                    cert_pem: None,
                    key_file: None,
                    key_pem: None,
                    reload_interval: None,
                },
                ca_file: None,
                ca_pem: None,
                include_system_ca_certs_pool: None,
                server_name: None,
                insecure: None,
                insecure_skip_verify: Some(true),
            },
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    cert_pem: None,
                    key_pem: None,
                    reload_interval: None,
                },
                client_ca_file: None,
                client_ca_pem: None,
                include_system_ca_certs_pool: None,
                watch_client_ca: false,
                handshake_timeout: Some(Duration::from_secs(10)),
            },
        );
    }

    #[test]
    fn test_tls_server_failure_no_ca_configured() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();
        let ca = generate_ca("Test CA");
        ca.write_cert_to_dir(path, "ca");
        let server = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server.write_to_dir(path, "server");

        run_tls_failure_test(
            TlsClientConfig {
                config: TlsConfig {
                    cert_file: None,
                    cert_pem: None,
                    key_file: None,
                    key_pem: None,
                    reload_interval: None,
                },
                ca_file: None,
                ca_pem: None,
                include_system_ca_certs_pool: None,
                server_name: None,
                insecure: None,
                insecure_skip_verify: None,
            },
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    cert_pem: None,
                    key_pem: None,
                    reload_interval: None,
                },
                client_ca_file: None,
                client_ca_pem: None,
                include_system_ca_certs_pool: None,
                watch_client_ca: false,
                handshake_timeout: Some(Duration::from_secs(10)),
            },
            "client error (Connect): invalid peer certificate: UnknownIssuer",
            false,
        );
    }

    #[test]
    fn test_tls_server_failure_invalid_ca_configured() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();
        let ca = generate_ca("Test CA");
        let server = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server.write_to_dir(path, "server");

        let ca2 = generate_ca("Test CA 2");

        run_tls_failure_test(
            TlsClientConfig {
                config: TlsConfig {
                    cert_file: None,
                    cert_pem: None,
                    key_file: None,
                    key_pem: None,
                    reload_interval: None,
                },
                ca_file: None,
                ca_pem: Some(ca2.cert_pem.to_string()),
                include_system_ca_certs_pool: None,
                server_name: None,
                insecure: None,
                insecure_skip_verify: None,
            },
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    cert_pem: None,
                    key_pem: None,
                    reload_interval: None,
                },
                client_ca_file: None,
                client_ca_pem: None,
                include_system_ca_certs_pool: None,
                watch_client_ca: false,
                handshake_timeout: Some(Duration::from_secs(10)),
            },
            "client error (Connect): invalid peer certificate: UnknownIssuer",
            false,
        );
    }

    #[test]
    fn test_tls_server_failure_server_name_mismatch() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();
        let ca = generate_ca("Test CA");
        let server = ca.issue_leaf(
            "localhost123",
            Some("localhost123"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server.write_to_dir(path, "server");

        run_tls_failure_test(
            TlsClientConfig {
                config: TlsConfig {
                    cert_file: None,
                    cert_pem: None,
                    key_file: None,
                    key_pem: None,
                    reload_interval: None,
                },
                ca_file: None,
                ca_pem: Some(ca.cert_pem.to_string()),
                include_system_ca_certs_pool: None,
                server_name: None, // the test runner func will use hostname "localhost"
                insecure: None,
                insecure_skip_verify: None,
            },
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    cert_pem: None,
                    key_pem: None,
                    reload_interval: None,
                },
                client_ca_file: None,
                client_ca_pem: None,
                include_system_ca_certs_pool: None,
                watch_client_ca: false,
                handshake_timeout: Some(Duration::from_secs(10)),
            },
            "client error (Connect): invalid peer certificate",
            false,
        );
    }

    #[test]
    fn test_tls_mtls_success_cert_pem() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        // Generate CA and certificates
        let ca = generate_ca("Test CA");
        let server = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        let client = ca.issue_leaf("Test Client", None, Some(ExtendedKeyUsage::ClientAuth));

        server.write_to_dir(path, "server");
        client.write_to_dir(path, "client");

        run_tls_success_test(
            TlsClientConfig {
                config: TlsConfig {
                    cert_file: None,
                    cert_pem: Some(client.cert_pem.clone()),
                    key_file: None,
                    key_pem: Some(client.key_pem.clone()),
                    reload_interval: None,
                },
                ca_file: None,
                ca_pem: Some(ca.cert_pem.clone()),
                include_system_ca_certs_pool: Some(false),
                server_name: None,
                insecure: None,
                insecure_skip_verify: None,
            },
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    cert_pem: None,
                    key_pem: None,
                    reload_interval: None,
                },
                client_ca_file: None,
                client_ca_pem: Some(ca.cert_pem.to_string()),
                include_system_ca_certs_pool: Some(false),
                watch_client_ca: false,
                handshake_timeout: Some(Duration::from_secs(10)),
            },
        );
    }

    #[test]
    fn test_tls_mtls_success_cert_file() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        // Generate CA and certificates
        let ca = generate_ca("Test CA");
        let server = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        let client = ca.issue_leaf("Test Client", None, Some(ExtendedKeyUsage::ClientAuth));

        server.write_to_dir(path, "server");
        client.write_to_dir(path, "client");
        ca.write_cert_to_dir(path, "ca");

        run_tls_success_test(
            TlsClientConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("client.crt")),
                    cert_pem: None,
                    key_file: Some(path.join("client.key")),
                    key_pem: None,
                    reload_interval: None,
                },
                ca_file: Some(path.join("ca.crt")),
                ca_pem: None,
                include_system_ca_certs_pool: Some(false),
                server_name: None,
                insecure: None,
                insecure_skip_verify: None,
            },
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    cert_pem: None,
                    key_pem: None,
                    reload_interval: None,
                },
                client_ca_file: None,
                client_ca_pem: Some(ca.cert_pem.to_string()),
                include_system_ca_certs_pool: None,
                watch_client_ca: false,
                handshake_timeout: Some(Duration::from_secs(10)),
            },
        );
    }

    #[test]
    fn test_tls_mtls_failure_wrong_client_cert() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        // Generate CA and certificates
        let ca = generate_ca("Test CA");
        let server = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        let trusted_client =
            ca.issue_leaf("Trusted Client", None, Some(ExtendedKeyUsage::ClientAuth));

        // Wrong client cert from different CA
        let other_ca = generate_ca("Other CA");
        let wrong_client =
            other_ca.issue_leaf("Wrong Client", None, Some(ExtendedKeyUsage::ClientAuth));

        server.write_to_dir(path, "server");
        trusted_client.write_to_dir(path, "trusted_client");
        wrong_client.write_to_dir(path, "wrong_client");

        run_tls_failure_test(
            TlsClientConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("wrong_client.crt")),
                    cert_pem: None,
                    key_file: Some(path.join("wrong_client.key")),
                    key_pem: None,
                    reload_interval: None,
                },
                ca_file: None,
                ca_pem: Some(ca.cert_pem.clone()),
                include_system_ca_certs_pool: Some(false),
                server_name: None,
                insecure: None,
                insecure_skip_verify: None,
            },
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    cert_pem: None,
                    key_pem: None,
                    reload_interval: None,
                },
                client_ca_file: Some(path.join("trusted_client.crt")),
                client_ca_pem: None,
                include_system_ca_certs_pool: Some(false),
                watch_client_ca: false,
                handshake_timeout: Some(Duration::from_secs(10)),
            },
            "client error",
            true,
        );
    }

    /// Scenario: HTTP mTLS specifies a client certificate but no private key.
    /// Guarantees: exporter startup rejects the incomplete identity before sending.
    #[test]
    fn test_start_returns_error_if_mtls_cert_without_key() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        let ca = generate_ca("Test CA");
        let client = ca.issue_leaf("Test Client", None, Some(ExtendedKeyUsage::ClientAuth));
        client.write_to_dir(path, "client");

        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint = format!("https://localhost:{port}");

        let config = Config {
            http: HttpClientSettings {
                tls: Some(TlsClientConfig {
                    config: TlsConfig {
                        cert_file: Some(path.join("client.crt")),
                        cert_pem: None,
                        key_file: None, // Missing key
                        key_pem: None,
                        reload_interval: None,
                    },
                    ca_file: None,
                    ca_pem: Some(ca.cert_pem.clone()),
                    include_system_ca_certs_pool: Some(false),
                    server_name: None,
                    insecure: None,
                    insecure_skip_verify: None,
                }),
                ..Default::default()
            },
            ..default_test_config(endpoint)
        };

        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (_, exporter) = setup_exporter(&test_runtime, config);

        test_runtime
            .set_exporter(exporter)
            .run_test(|_ctx| Box::pin(async move {}))
            .run_validation(|_ctx, result| {
                Box::pin(async move {
                    let err = result.unwrap_err();
                    let err_message = err.to_string();
                    assert!(
                        err_message.contains("both client certificate and key must be provided"),
                        "unexpected error: {}",
                        err_message
                    )
                })
            });
    }

    /// Scenario: HTTP mTLS specifies a private key but no client certificate.
    /// Guarantees: exporter startup rejects the incomplete identity before sending.
    #[test]
    fn test_start_returns_error_if_mtls_key_without_cert() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        let ca = generate_ca("Test CA");
        let client = ca.issue_leaf("Test Client", None, Some(ExtendedKeyUsage::ClientAuth));
        client.write_to_dir(path, "client");

        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint = format!("https://localhost:{port}");

        let config = Config {
            http: HttpClientSettings {
                tls: Some(TlsClientConfig {
                    config: TlsConfig {
                        cert_file: None, // Missing cert
                        cert_pem: None,
                        key_file: Some(path.join("client.key")),
                        key_pem: None,
                        reload_interval: None,
                    },
                    ca_file: None,
                    ca_pem: Some(ca.cert_pem.clone()),
                    include_system_ca_certs_pool: Some(false),
                    server_name: None,
                    insecure: None,
                    insecure_skip_verify: None,
                }),
                ..Default::default()
            },
            ..default_test_config(endpoint)
        };

        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (_, exporter) = setup_exporter(&test_runtime, config);

        test_runtime
            .set_exporter(exporter)
            .run_test(|_ctx| Box::pin(async move {}))
            .run_validation(|_ctx, result| {
                Box::pin(async move {
                    let err = result.unwrap_err();
                    let err_message = err.to_string();
                    assert!(
                        err_message.contains("both client certificate and key must be provided"),
                        "unexpected error: {}",
                        err_message
                    )
                })
            });
    }

    /// Captured snapshot of a single HTTP request received by the compression test server.
    #[derive(Debug)]
    struct CapturedRequest {
        content_encoding: Option<String>,
        body: Vec<u8>,
    }

    fn decode_with(encoding: Option<&str>, body: &[u8]) -> Vec<u8> {
        use std::io::Read;
        match encoding {
            None => body.to_vec(),
            Some("gzip") => {
                let mut out = Vec::new();
                _ = flate2::read::GzDecoder::new(body)
                    .read_to_end(&mut out)
                    .unwrap();
                out
            }
            Some("deflate") => {
                // Match the OTLP/HTTP receiver: zlib-wrapped DEFLATE, not raw.
                let mut out = Vec::new();
                _ = flate2::read::ZlibDecoder::new(body)
                    .read_to_end(&mut out)
                    .unwrap();
                out
            }
            Some("zstd") => {
                let mut out = Vec::new();
                zstd::stream::copy_decode(body, &mut out).unwrap();
                out
            }
            Some(other) => panic!("unexpected content-encoding: {other}"),
        }
    }

    fn run_compression_round_trip(
        compression: Option<otel_arrow_dfe_otap::compression::CompressionMethod>,
        expected_encoding: Option<&'static str>,
    ) {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let endpoint_addr = format!("127.0.0.1:{port}");
        let endpoint = format!("http://{endpoint_addr}");

        let mut config = default_test_config(endpoint);
        config.http.compression = compression;

        let tokio_rt = Runtime::new().unwrap();
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let (_, exporter) = setup_exporter(&test_runtime, config);

        // Bind the capture server. We do not use the run_capture_server helper above
        // because we need to hand the precise bound address to the wait_for_port_ready
        // helper - simpler to inline.
        let (tx, mut captured_rx) = tokio::sync::mpsc::channel::<CapturedRequest>(8);
        let server_cancellation_token = CancellationToken::new();
        let server_cancellation_token2 = server_cancellation_token.clone();
        let bind_addr = endpoint_addr.clone();
        _ = tokio_rt.spawn(async move {
            use http_body_util::BodyExt;
            let listener = tokio::net::TcpListener::bind(bind_addr).await.unwrap();
            let tracker = TaskTracker::new();
            loop {
                tokio::select! {
                    _ = server_cancellation_token.cancelled() => break,
                    accept_result = listener.accept() => {
                        let (stream, _peer_addr) = accept_result.unwrap();
                        let shutdown_token = server_cancellation_token.clone();
                        let tx = tx.clone();
                        drop(tracker.spawn(async move {
                            let io = TokioIo::new(stream);
                            let conn = http1::Builder::new().serve_connection(io, service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                                let tx = tx.clone();
                                async move {
                                    let content_encoding = req
                                        .headers()
                                        .get(header::CONTENT_ENCODING)
                                        .and_then(|v| v.to_str().ok())
                                        .map(|s| s.to_string());
                                    let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
                                    _ = tx.send(CapturedRequest {
                                        content_encoding,
                                        body: body_bytes.to_vec(),
                                    }).await;

                                    let resp = ExportLogsServiceResponse::default();
                                    let mut body = Vec::new();
                                    resp.encode(&mut body).unwrap();
                                    Ok::<_, hyper::Error>(Response::builder()
                                        .status(200)
                                        .body(Full::new(Bytes::from(body)))
                                        .unwrap())
                                }
                            }));
                            let mut conn = std::pin::pin!(conn);
                            tokio::select! {
                                _ = shutdown_token.cancelled() => {
                                    conn.as_mut().graceful_shutdown();
                                    let _ = conn.await;
                                }
                                conn_result = &mut conn => {
                                    if let Err(e) = conn_result {
                                        eprintln!("capture server error: {e}");
                                    }
                                }
                            }
                        }));
                    }
                }
            }
            let _ = tracker.close();
        });
        wait_for_port_ready(&endpoint_addr);

        let (logs_batch, _, _) = gen_batches_for_each_signal_type();
        let pdatas = vec![OtapPdata::new_default(OtapPayload::from(otlp_to_otap(
            &OtlpProtoMessage::Logs(logs_batch.clone()),
        )))];
        let pdatas = subscribe_pdatas(pdatas, false);

        test_runtime
            .set_exporter(exporter)
            .run_test(|ctx| {
                Box::pin(async move {
                    for pdata in pdatas {
                        ctx.send_pdata(pdata).await.unwrap();
                    }
                    ctx.send_shutdown(Instant::now() + Duration::from_millis(500), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(|_ctx, result| {
                Box::pin(async move {
                    result.unwrap();
                    let captured = captured_rx.recv().await.expect("no request captured");
                    assert_eq!(
                        captured.content_encoding.as_deref(),
                        expected_encoding,
                        "unexpected content-encoding header"
                    );
                    let decoded = decode_with(captured.content_encoding.as_deref(), &captured.body);
                    let decoded_req = otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::ExportLogsServiceRequest::decode(decoded.as_slice())
                        .expect("body did not decode as ExportLogsServiceRequest");
                    let received_logs = LogsData {
                        resource_logs: decoded_req.resource_logs,
                    };
                    assert_equivalent(
                        &[OtlpProtoMessage::Logs(received_logs)],
                        &[OtlpProtoMessage::Logs(logs_batch.clone())],
                    );

                    server_cancellation_token2.cancel();
                })
            });
    }

    #[test]
    fn test_export_with_gzip_compression() {
        run_compression_round_trip(
            Some(otel_arrow_dfe_otap::compression::CompressionMethod::Gzip),
            Some("gzip"),
        );
    }

    #[test]
    fn test_export_with_zstd_compression() {
        run_compression_round_trip(
            Some(otel_arrow_dfe_otap::compression::CompressionMethod::Zstd),
            Some("zstd"),
        );
    }

    #[test]
    fn test_export_with_deflate_compression() {
        run_compression_round_trip(
            Some(otel_arrow_dfe_otap::compression::CompressionMethod::Deflate),
            Some("deflate"),
        );
    }

    #[test]
    fn test_export_without_compression_omits_content_encoding() {
        run_compression_round_trip(None, None);
    }
}
