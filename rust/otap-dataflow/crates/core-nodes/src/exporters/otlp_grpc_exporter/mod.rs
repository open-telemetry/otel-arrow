// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Asynchronous OTLP exporter implementation.
//!
//! The exporter receives pipeline messages on a single-threaded Tokio runtime. Each payload is
//! encoded (when necessary) and handed off to a gRPC export RPC. We keep the gRPC futures in a
//! lightweight in-flight queue which enforces the configured concurrency limit. As soon as a
//! request finishes we forward the Ack/Nack to the pipeline runtime so the dataflow can make
//! progress.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = OTLP_EXPORTER_URN,
    target = "otel.exporter.otlp_grpc",
);

use async_trait::async_trait;
use bytes::Bytes;
use futures::future::FutureExt;
use http::{HeaderName, HeaderValue};
use linkme::distributed_slice;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_config::context::transport_headers::ValueKind;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_config::tls::TlsReloadPolicy;
use otel_arrow_dfe_engine::ConsumerEffectHandlerExtension;
use otel_arrow_dfe_engine::ExporterFactory;
use otel_arrow_dfe_engine::config::ExporterConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::control::{AckMsg, NackMsg, NodeControlMsg};
use otel_arrow_dfe_engine::entity_context::inherit_node_context;
use otel_arrow_dfe_engine::error::{Error, ExporterErrorKind, format_error_sources};
use otel_arrow_dfe_engine::exporter::ExporterWrapper;
use otel_arrow_dfe_engine::local::exporter::{EffectHandler, Exporter};
use otel_arrow_dfe_engine::message::{ExporterInbox, Message};
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::pdata_context::{ContextError, PropagatedValue};
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_otap::OTAP_EXPORTER_FACTORIES;
use otel_arrow_dfe_otap::client_tls_reload::{ClientTlsGeneration, ClientTlsProvider};
use otel_arrow_dfe_otap::grpc::otlp::client::{
    LogsServiceClient, MetricsServiceClient, TraceServiceClient,
};
use otel_arrow_dfe_otap::grpc::settings::{GrpcClientSettings, GrpcEndpointError};
use otel_arrow_dfe_otap::metrics::{CompletedExporterAttempt, ExporterAttempt};
use otel_arrow_dfe_otap::otlp::exporter::{InFlightExports, default_max_in_flight};
use otel_arrow_dfe_otap::pdata::{Context, OtapPdata, PdataDelivery, PdataEffectHandlerExtension};
#[cfg(test)]
use otel_arrow_dfe_pdata::OtlpProtoBytes;
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::ExportLogsServiceResponse;
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsServiceResponse;
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::trace::v1::ExportTraceServiceResponse;
#[cfg(test)]
use otel_arrow_dfe_pdata_codec::OtapPayload;
use otel_arrow_dfe_pdata_codec::{EncodePolicy, PdataEncoding};
use serde::Deserialize;
use std::collections::VecDeque;
use std::future::Future;
use std::future::poll_fn;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::Instant;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tonic::Code;
use tonic::codec::CompressionEncoding;
use tonic::metadata::{MetadataKey, MetadataMap, MetadataValue};
use tonic::transport::Channel;

use otel_arrow_dfe_otap::http_client_auth::*;

mod metrics;

use metrics::{OtlpGrpcExporterErrorType, OtlpGrpcExporterMetrics};

/// The URN for the OTLP gRPC exporter
pub const OTLP_EXPORTER_URN: &str = "urn:otel:exporter:otlp_grpc";

/// Raises the shared auth warnings under this exporter's event namespace.
const GRPC_AUTH_EVENTS: HttpClientAuthProviderEvents = HttpClientAuthProviderEvents {
    validate_header_name: |name| {
        otel_arrow_dfe_otap::grpc::settings::validate_grpc_metadata_key(name.as_str()).map(|_| ())
    },
    on_invalid: |source, error| {
        otel_warn!("otlp.exporter.grpc.auth.invalid", source = %source, error = %error);
    },
    on_stream_closed: |source| {
        otel_warn!(
            "otlp.exporter.grpc.auth.stream_closed",
            source = %source,
            message = "auth provider closed its stream; \
                no further auth refreshes will arrive"
        );
    },
};

/// Configuration for the OTLP Exporter
#[derive(Debug, Deserialize)]
#[serde(try_from = "ConfigInput")]
pub struct Config {
    /// Shared gRPC client settings reused across OTLP exports.
    pub grpc: GrpcClientSettings,
    /// Explicit polling interval, or none for startup/reconfiguration-only TLS.
    pub tls_reload_interval: Option<std::time::Duration>,
    /// Maximum number of concurrent in-flight export RPCs.
    pub max_in_flight: usize,
    /// Number of separate gRPC channels (TCP connections) to open to the
    /// endpoint. Multiple connections improve load distribution when the
    /// receiver uses `SO_REUSEPORT` across cores. Defaults to 1.
    pub num_connections: usize,
}

#[derive(Deserialize)]
struct ConfigInput {
    // Extract the exporter-only TLS policy before parsing shared transport
    // settings. Inspecting the input also distinguishes explicit legacy values
    // (including null) from their deserialization defaults.
    #[serde(flatten)]
    grpc: serde_json::Map<String, serde_json::Value>,
    #[serde(default = "default_max_in_flight")]
    max_in_flight: usize,
    #[serde(default = "default_num_connections")]
    num_connections: usize,
}

impl TryFrom<ConfigInput> for Config {
    type Error = String;

    fn try_from(mut input: ConfigInput) -> Result<Self, Self::Error> {
        let mut policy = TlsReloadPolicy::Disabled {};
        if let Some(tls) = input
            .grpc
            .get_mut("tls")
            .and_then(serde_json::Value::as_object_mut)
            && let Some(reload) = tls.remove("reload")
        {
            for legacy in ["reload_interval", "watch_client_ca"] {
                if tls.contains_key(legacy) {
                    return Err(format!(
                        "tls.reload cannot be combined with explicitly supplied tls.{legacy}"
                    ));
                }
            }
            policy = serde_json::from_value(reload)
                .map_err(|error| format!("invalid tls.reload: {error}"))?;
        }
        let tls_reload_interval = policy.poll_interval()?;
        let grpc: GrpcClientSettings =
            serde_json::from_value(serde_json::Value::Object(input.grpc))
                .map_err(|error| error.to_string())?;
        if tls_reload_interval.is_some()
            && grpc
                .grpc_endpoint
                .trim()
                .parse::<http::Uri>()
                .map_err(|error| error.to_string())?
                .scheme_str()
                != Some("https")
        {
            return Err("tls.reload.mode: poll requires an https:// grpc_endpoint".into());
        }
        Ok(Self {
            grpc,
            tls_reload_interval,
            max_in_flight: input.max_in_flight,
            num_connections: input.num_connections,
        })
    }
}

pub(crate) const fn default_num_connections() -> usize {
    1
}

/// Exporter that sends OTLP data via gRPC
pub struct OTLPExporter {
    config: Config,
    metrics: OtlpGrpcExporterMetrics,
    /// Optional auth provider resolved from capabilities. When bound,
    /// authentication is injected on every outgoing request; when absent, the
    /// exporter behaves exactly as before.
    auth_provider: Option<Box<dyn HttpClientAuthProvider>>,
}

/// Declare the OTLP Exporter as a local exporter factory
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Exporter)]
#[distributed_slice(OTAP_EXPORTER_FACTORIES)]
pub static OTLP_EXPORTER: ExporterFactory<OtapPdata> = ExporterFactory {
    name: OTLP_EXPORTER_URN,
    create: |pipeline: PipelineContext,
             node: NodeId,
             node_config: Arc<NodeUserConfig>,
             exporter_config: &ExporterConfig,
             capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities| {
        Ok(ExporterWrapper::local(
            OTLPExporter::from_config(pipeline, &node_config.config, capabilities)?,
            node,
            node_config,
            exporter_config,
        ))
    },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
    validate_config,
};

/// Validates the OTLP gRPC exporter configuration at config load time.
///
/// Runs before any node is started (initial load and live reconfigure), so bad
/// configuration is rejected fast and attributed to the offending node rather
/// than surfacing as an opaque client error at startup.
fn validate_config(config: &serde_json::Value) -> Result<(), otel_arrow_dfe_config::error::Error> {
    let cfg: Config = serde_json::from_value(config.clone()).map_err(|e| {
        otel_arrow_dfe_config::error::Error::InvalidUserConfig {
            error: e.to_string(),
        }
    })?;
    cfg.grpc
        .validate()
        .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
            error: e.to_string(),
        })?;
    Ok(())
}

impl OTLPExporter {
    /// create a new instance of the `[OTLPExporter]` from json config value
    pub(crate) fn from_config(
        pipeline_ctx: PipelineContext,
        config: &serde_json::Value,
        capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
    ) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let config: Config = serde_json::from_value(config.clone()).map_err(|e| {
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: e.to_string(),
            }
        })?;

        let auth_provider = new_http_client_auth_provider(
            capabilities,
            HttpClientAuthProviders::BEARER_TOKEN
                | HttpClientAuthProviders::API_KEY
                | HttpClientAuthProviders::BASIC,
        )?;

        let metrics = OtlpGrpcExporterMetrics::register(&pipeline_ctx, auth_provider.as_deref());

        Ok(Self {
            config,
            metrics,
            auth_provider,
        })
    }
}

struct LocalTlsReloadTask {
    cancel: CancellationToken,
    handle: Option<JoinHandle<()>>,
}

impl LocalTlsReloadTask {
    fn start(provider: Rc<ClientTlsProvider>) -> Self {
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let handle = tokio::task::spawn_local(inherit_node_context(async move {
            provider.run(task_cancel.cancelled()).await;
        }));
        Self {
            cancel,
            handle: Some(handle),
        }
    }

    async fn stop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take()
            && let Err(error) = handle.await
            && !error.is_cancelled()
        {
            otel_warn!(
                "otlp.exporter.grpc.tls_reload_task_failed",
                error = %error,
                message = "TLS reload task failed during shutdown"
            );
        }
    }
}

impl Drop for LocalTlsReloadTask {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Maps a client TLS initialization failure to an exporter error. The engine
/// renders `error` and `source_detail` back to back, so the cause goes in
/// `error` and `source_detail` carries only the `; source: ...` chain.
fn tls_init_error(exporter: NodeId, error: &(dyn std::error::Error + 'static)) -> Error {
    Error::ExporterError {
        exporter,
        kind: ExporterErrorKind::Configuration,
        error: format!("unable to initialize client TLS: {error}"),
        source_detail: format_error_sources(error),
    }
}

async fn build_grpc_client_pool(
    settings: &GrpcClientSettings,
    num_connections: usize,
    max_in_flight: usize,
    compression: Option<CompressionEncoding>,
    generation: Option<&ClientTlsGeneration>,
) -> Result<GrpcClientPool, GrpcEndpointError> {
    let channels = match generation {
        Some(generation) => {
            settings
                .connect_channels_lazy_with_tls_material(
                    None,
                    generation.material(),
                    num_connections,
                )
                .await?
        }
        None => {
            let mut channels = Vec::with_capacity(num_connections);
            for _ in 0..num_connections {
                channels.push(settings.connect_channel_lazy(None).await?);
            }
            channels
        }
    };

    let generation_number = generation.map_or(0, ClientTlsGeneration::number);
    let mut pool = GrpcClientPool::new(generation_number, max_in_flight, channels, compression);
    pool.prepopulate_clients();
    Ok(pool)
}

// TODO(#4165): rebuilding the pool is synchronous work on the pipeline thread
// (tonic parses the CA bundle and client key while building each endpoint), once
// per installed generation. It scales with the CA bundle size and may take
// longer on slower hardware. The engine-owned reload service should take over
// validation; consumers still build their own channels from its snapshots.
async fn install_tls_generation(
    settings: &GrpcClientSettings,
    num_connections: usize,
    max_in_flight: usize,
    compression: Option<CompressionEncoding>,
    generation: &ClientTlsGeneration,
    pool: &mut GrpcClientPool,
) -> Result<(), GrpcEndpointError> {
    let replacement = build_grpc_client_pool(
        settings,
        num_connections,
        max_in_flight,
        compression,
        Some(generation),
    )
    .await?;
    *pool = replacement;
    Ok(())
}

struct TlsPoolInstallation {
    last_attempted_generation: Option<u64>,
}

impl TlsPoolInstallation {
    fn new() -> Self {
        Self {
            last_attempted_generation: None,
        }
    }

    async fn install(
        &mut self,
        settings: &GrpcClientSettings,
        num_connections: usize,
        max_in_flight: usize,
        compression: Option<CompressionEncoding>,
        generation: Arc<ClientTlsGeneration>,
        pool: &mut GrpcClientPool,
    ) {
        if self
            .last_attempted_generation
            .is_some_and(|last| generation.number() <= last)
        {
            return;
        }
        // Lazy construction does not contact the backend. Settings, cached system
        // roots, and this snapshot cannot change, so retry only newer generations.
        // File reread/revalidation remains the provider's separate responsibility.
        self.last_attempted_generation = Some(generation.number());
        match install_tls_generation(
            settings,
            num_connections,
            max_in_flight,
            compression,
            &generation,
            pool,
        )
        .await
        {
            Ok(()) => {
                otel_info!(
                    "otlp.exporter.grpc.tls_generation_installed",
                    generation = generation.number()
                );
            }
            Err(error) => {
                otel_warn!(
                    "otlp.exporter.grpc.tls_generation_install_failed",
                    generation = generation.number(),
                    error = %error,
                    message = "keeping current gRPC channel pool; waiting for a newer TLS generation"
                );
            }
        }
    }
}

#[async_trait(?Send)]
impl Exporter<OtapPdata> for OTLPExporter {
    async fn start(
        mut self: Box<Self>,
        mut msg_chan: ExporterInbox<OtapPdata>,
        effect_handler: EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        otel_info!(
            "otlp.exporter.grpc.start",
            grpc_endpoint = self.config.grpc.grpc_endpoint.as_str()
        );

        self.config.grpc.log_proxy_info();

        let exporter_id = effect_handler.exporter_id();

        // Run the optional startup check (dns resolution or eager connect) before creating the
        // lazy channels used for normal runtime traffic.
        self.config.grpc.run_startup_check().await.map_err(|e| {
            let source_detail = format_error_sources(&e);
            Error::ExporterError {
                exporter: exporter_id.clone(),
                kind: ExporterErrorKind::Connect,
                error: format!("startup check failed: {e}"),
                source_detail,
            }
        })?;

        self.config
            .grpc
            .check_strict_proxy_identity()
            .await
            .map_err(|e| {
                let source_detail = format_error_sources(&e);
                Error::ExporterError {
                    exporter: exporter_id.clone(),
                    kind: ExporterErrorKind::Configuration,
                    error: format!("invalid proxy configuration: {e}"),
                    source_detail,
                }
            })?;

        let num_connections = self.config.num_connections.max(1);
        let compression = self.config.grpc.compression_encoding();
        let max_in_flight = self.config.max_in_flight.max(1);
        let tls_provider = ClientTlsProvider::new(
            self.config.grpc.tls.as_ref(),
            &self.config.grpc.grpc_endpoint,
            self.config.tls_reload_interval,
        )
        .await
        .map_err(|error| tls_init_error(exporter_id.clone(), &error))?
        .map(Rc::new);
        let initial_tls_generation = tls_provider.as_ref().map(|provider| provider.current());
        let mut grpc_clients = build_grpc_client_pool(
            &self.config.grpc,
            num_connections,
            max_in_flight,
            compression,
            initial_tls_generation.as_deref(),
        )
        .await
        .map_err(|error| {
            let source_detail = format_error_sources(&error);
            Error::ExporterError {
                exporter: exporter_id.clone(),
                kind: ExporterErrorKind::Connect,
                error: format!("grpc channel error {error}"),
                source_detail,
            }
        })?;
        drop(initial_tls_generation);

        // Only a file-backed provider with a reload interval needs to outlive
        // startup; otherwise the snapshot is dropped here.
        let reload_provider = tls_provider
            .filter(|provider| provider.is_file_backed() && provider.reload_interval().is_some());
        let reload_enabled = reload_provider.is_some();
        let mut tls_updates = reload_provider
            .as_ref()
            .map(|provider| (Rc::clone(provider), provider.subscribe()));
        let mut tls_reload_task = reload_provider.map(LocalTlsReloadTask::start);
        let mut tls_installation = TlsPoolInstallation::new();

        otel_info!(
            "otlp.exporter.grpc.channels",
            num_connections = num_connections,
            tls_reload_enabled = reload_enabled,
            endpoint = self.config.grpc.grpc_endpoint.as_str()
        );

        // Pre-build the static gRPC metadata template ONCE, outside the hot loop.
        // Returns `None` when no static headers are configured, which preserves
        // the zero-allocation fast path in `build_grpc_metadata`.
        let static_metadata = self.config.grpc.build_static_metadata();

        let encoding_plan =
            effect_handler.resolve_encoding_plan(&PdataEncoding::OTLP, EncodePolicy::default())?;

        let mut inflight_exports = InFlightExports::new();
        let mut pending_msg: Option<OtapPdata> = None;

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

        // Main loop: 1) finish ready completions, 2) biased wait for an auth
        // event, a completion, or the next message, 3) dispatch work while
        // respecting the in-flight budget.
        loop {
            // Backpressure guard: when full and a message is parked, only drain completions.
            if inflight_exports.len() >= max_in_flight && pending_msg.is_some() {
                if let Some(completed) = inflight_exports.next_completion().await {
                    let (client, rejected_generation) =
                        finalize_completed_export(completed, &effect_handler, &mut self.metrics)
                            .await;
                    apply_auth_rejection(&mut auth, rejected_generation);
                    grpc_clients.release(client);
                }
                continue;
            }

            // Opportunistically drain completions before we park on a recv.
            while let Some(completed) = inflight_exports.next_completion().now_or_never().flatten()
            {
                let (client, rejected_generation) =
                    finalize_completed_export(completed, &effect_handler, &mut self.metrics).await;
                apply_auth_rejection(&mut auth, rejected_generation);
                grpc_clients.release(client);
            }

            // Admit pdata only when auth is ready or no
            // provider is bound. While a bound provider has no usable auth we
            // stop pulling pdata, so it back-pressures upstream instead of being
            // accepted and NACK'd. A auth is guaranteed to eventually arrive --
            // the extension's readiness probe holds data-path startup until the
            // first publish, and its watch stream stays live while we hold the
            // provider handle -- so waiting (not dropping) is always correct here.
            let accepting_pdata = auth.as_ref().is_none_or(|a| a.is_ready());
            self.metrics.record_auth_readiness(accepting_pdata);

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

            // Apply ready TLS/auth updates and completions before dispatching a
            // parked batch. The capacity guard above also protects shutdown
            // draining, when recv_when(false) can still yield buffered pdata.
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
                            Some((_, updates)) => updates.changed().await,
                            None => std::future::pending().await,
                        }
                    }, if tls_updates.is_some() => {
                        match tls_update {
                            Ok(()) => {
                                if let Some((provider, _)) = tls_updates.as_ref() {
                                    let generation = provider.current();
                                    if generation.number() > grpc_clients.generation {
                                        tls_installation
                                            .install(
                                                &self.config.grpc,
                                                num_connections,
                                                max_in_flight,
                                                compression,
                                                generation,
                                                &mut grpc_clients,
                                            )
                                            .await;
                                    }
                                }
                            }
                            Err(_) => {
                                tls_updates = None;
                                otel_warn!(
                                    "otlp.exporter.grpc.tls_updates_closed",
                                    message = "TLS generation stream closed; keeping current gRPC channel pool"
                                );
                            }
                        }
                        continue;
                    }

                    // Pick up auth refreshes (initial + subsequent) even while pdata
                    // intake is gated, so a pending auth can arrive and unblock us.
                    _ = poll_fn(|cx| match auth.as_mut() {
                        Some(auth) => auth.poll_refresh(cx, &GRPC_AUTH_EVENTS),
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
                            let (client, rejected_generation) = finalize_completed_export(
                                completed,
                                &effect_handler,
                                &mut self.metrics,
                            )
                            .await;
                            // Server rejected the auth this request used
                            // (UNAUTHENTICATED); drop exactly that generation so intake
                            // back-pressures until provider delivers a fresh one,
                            // and the retry never reuses the rejected auth. A stale
                            // rejection (a newer auth was already cached) is ignored by
                            // the generation guard.
                            apply_auth_rejection(&mut auth, rejected_generation);
                            grpc_clients.release(client);
                        }
                        continue;
                    }

                    // A batch stays parked while auth is unusable. Shutdown
                    // force-drains and Nacks it if auth never becomes ready.
                    pdata = async { pending_msg.take().expect("parked batch") },
                        if accepting_pdata && pending_msg.is_some() => {
                        Message::PData(pdata)
                    }

                    // Inbound message. Control always flows; pdata is admitted only
                    // when `accepting_pdata` (and force-drained during shutdown).
                    msg = msg_chan.recv_when(accepting_pdata) => {
                        let msg = msg?;
                        otel_debug!("otlp.exporter.grpc.receive");
                        msg
                    }
            };

            match msg {
                Message::Control(NodeControlMsg::Shutdown { deadline, .. }) => {
                    otel_info!("otlp.exporter.grpc.shutdown");
                    if let Some(task) = tls_reload_task.as_mut() {
                        task.stop().await;
                    }
                    // A batch can only still be parked here because the auth gate
                    // was shut when it last came up for dispatch: un-parking is
                    // gated on `accepting_pdata`, and every other `select!` arm
                    // loops rather than falling through to this match, so reaching
                    // Shutdown with a parked batch implies a provider is bound and
                    // its auth is still unusable. Shutdown cannot wait for a
                    // refresh, so NACK it as retryable -- the same policy the
                    // force-drained batches get below. Without this the parked batch
                    // would be dropped silently.
                    if let Some(pdata) = pending_msg.take() {
                        debug_assert!(
                            auth.as_ref().is_some_and(|a| !a.is_ready()),
                            "a batch stays parked only while a bound auth is unusable"
                        );
                        let reason = auth
                            .as_ref()
                            .map_or("no usable auth", |a| a.not_ready_reason());
                        nack_without_usable_auth(pdata, reason, &effect_handler, &mut self.metrics)
                            .await;
                    }
                    while !inflight_exports.is_empty() {
                        if let Some(completed) = inflight_exports.next_completion().await {
                            let (client, rejected_generation) = finalize_completed_export(
                                completed,
                                &effect_handler,
                                &mut self.metrics,
                            )
                            .await;
                            // Honor a rejection even while draining, so a later
                            // force-drained request cannot reuse the rejected auth.
                            apply_auth_rejection(&mut auth, rejected_generation);
                            grpc_clients.release(client);
                        }
                    }
                    return Ok(TerminalState::new(
                        deadline,
                        self.metrics.terminal_snapshots(auth.as_deref()),
                    ));
                }
                Message::Control(NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                }) => {
                    _ = self.metrics.report(&mut metrics_reporter);
                }
                Message::PData(mut pdata) => {
                    if inflight_exports.len() >= max_in_flight {
                        // The guard at the top of the loop stops receiving while a
                        // batch is parked and the budget is full, so parking here
                        // can never overwrite (and lose) an earlier batch.
                        debug_assert!(
                            pending_msg.is_none(),
                            "a parked batch must be dispatched before another is parked"
                        );
                        pending_msg = Some(pdata);
                        continue;
                    }

                    // We only reach here with a usable auth: intake is gated on
                    // `accepting_pdata`, and a parked batch is un-parked only while
                    // that gate is open. The exception is shutdown, which
                    // force-drains buffered pdata even while auth is pending: with no
                    // usable auth we cannot send, so NACK it as retryable -- an auth
                    // may yet arrive, so nothing is dropped.
                    if let Some(a) = auth.as_ref()
                        && !a.is_ready()
                    {
                        let reason = a.not_ready_reason();
                        nack_without_usable_auth(pdata, reason, &effect_handler, &mut self.metrics)
                            .await;
                        continue;
                    }

                    let signal_type = pdata.signal_type();
                    let mut attempt = self.metrics.boundary.attempt(signal_type);
                    attempt.set_item_count_with(|| pdata.num_items() as u64);
                    let (context, mut payload) = pdata.into_parts();

                    // The cached bearer header, together with the generation of the
                    // auth it was built from. The generation is echoed back on
                    // completion so an UNAUTHENTICATED response can be matched to the
                    // exact auth used and a stale rejection ignored.
                    let (auth_header, auth_generation) = match auth
                        .as_ref()
                        .and_then(|a| a.header())
                    {
                        Some((name, value, generation)) => (Some((name, value)), Some(generation)),
                        None => (None, None),
                    };

                    // Build gRPC metadata from configured static headers, any
                    // propagated transport headers, and the refreshed auth.
                    // Computed once before signal dispatch; the static
                    // template is cloned only when present so the no-metadata
                    // case stays allocation-free.
                    let metadata = match build_grpc_metadata(
                        &effect_handler,
                        &context,
                        static_metadata.as_ref(),
                        auth_header,
                    ) {
                        Ok(metadata) => RequestMetadata {
                            metadata,
                            auth_generation,
                        },
                        Err(error) => {
                            let completed = attempt
                                .run(async |attempt| {
                                    Err::<(), _>(
                                        attempt.refused(OtlpGrpcExporterErrorType::Context),
                                    )
                                })
                                .await;
                            let error_type = self
                                .metrics
                                .boundary
                                .record(completed)
                                .expect_err("context propagation attempt must fail");
                            self.metrics.record_failure(signal_type, error_type);
                            // The context does not match this exporter's compiled
                            // propagation, so retrying cannot succeed.
                            if let Err(e) = effect_handler
                                .notify_nack(NackMsg::new_permanent(
                                    format!("context propagation failed: {error}"),
                                    OtapPdata::new(context, payload),
                                ))
                                .await
                            {
                                otel_warn!(
                                    "otlp.exporter.grpc.export_error",
                                    message = "error routing context rejection Nack",
                                    error = %e
                                );
                            }
                            continue;
                        }
                    };

                    let bytes = match effect_handler
                        .encode_owned(&mut payload, &encoding_plan)
                        .await
                    {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            let completed = attempt
                                .run(async |attempt| {
                                    Err::<(), _>(
                                        attempt.failed(OtlpGrpcExporterErrorType::Encoding),
                                    )
                                })
                                .await;
                            let error_type = self
                                .metrics
                                .boundary
                                .record(completed)
                                .expect_err("encoding attempt must fail");
                            self.metrics.record_failure(signal_type, error_type);
                            // Encoding failures are permanent; preserve the original payload
                            // for delivery ownership and any requested failure notification.
                            _ = effect_handler
                                .notify_nack(NackMsg::new_permanent(
                                    error.to_string(),
                                    OtapPdata::new(context, payload),
                                ))
                                .await;
                            continue;
                        }
                    };
                    let delivery = OtapPdata::new(context, payload).into_delivery();
                    let prepared = EncodedExport {
                        bytes,
                        delivery,
                        signal_type,
                        attempt,
                        metadata,
                    };
                    let client = match signal_type {
                        SignalType::Logs => grpc_clients.take_logs(),
                        SignalType::Metrics => grpc_clients.take_metrics(),
                        SignalType::Traces => grpc_clients.take_traces(),
                    };
                    inflight_exports.push(make_export_future(prepared, client));
                }
                _ => {
                    // ignore unhandled messages
                }
            }
        }
    }
}

/// Helper function to handle export result and send Ack/Nack accordingly.
///
/// `auth_failure` marks a rejection of the auth this request carried; it
/// forces the NACK to be retryable even though `UNAUTHENTICATED` is otherwise a
/// permanent status.
///
/// This returns Ok(()) if the result Ack/Nack was successfully routed regardless of
/// whether the request actually succeeded. E.g. it does not return `Err` for an
/// unsuccessful request.
async fn route_export_result<T>(
    result: &Result<T, GrpcAttemptError>,
    delivery: PdataDelivery,
    effect_handler: &EffectHandler<OtapPdata>,
    auth_failure: bool,
) -> Result<(), Error> {
    match result {
        Ok(_) => {
            effect_handler
                .notify_ack(AckMsg::new(delivery.into_pdata()))
                .await?;
        }
        Err((error_type, status)) => {
            // OTLP forbids retrying a partial-success response, whatever its status.
            let retryable = *error_type != OtlpGrpcExporterErrorType::PartialRejection
                && (is_retryable_grpc_status(status) || auth_failure);
            let error_msg = status.to_string();

            // TODO(https://github.com/open-telemetry/otel-arrow/issues/3404):
            // NackMsg has no structured retry-after field yet, so we fold the
            // server's advisory RetryInfo delay into the human-readable reason.
            // Replace this with a structured field once #3404 lands.
            let mut reason = error_msg.clone();
            if let Some(delay) = retry_after(status) {
                reason.push_str(&format!(" (retry after {})", format_retry_delay(&delay)));
            }

            let mut nack = NackMsg::new(&reason, delivery.into_pdata());
            nack.permanent = !retryable;
            effect_handler.notify_nack(nack).await?;
        }
    }

    Ok(())
}

/// Prost-generated struct for `google.rpc.Status`.
///
/// See: <https://github.com/googleapis/googleapis/blob/master/google/rpc/status.proto>
///
/// According to the OTLP spec, servers may attach `google.rpc.Status` details for certain
/// failures. In particular, `RESOURCE_EXHAUSTED` may include a `google.rpc.RetryInfo` entry.
///
/// See: <https://opentelemetry.io/docs/specs/otlp/#failures>
#[derive(Clone, PartialEq, ::prost::Message)]
struct RpcStatus {
    #[prost(int32, tag = "1")]
    pub code: i32,
    #[prost(string, tag = "2")]
    pub message: String,
    #[prost(message, repeated, tag = "3")]
    pub details: Vec<prost_types::Any>,
}

/// The `type.googleapis.com` URL for `google.rpc.RetryInfo`.
const RETRY_INFO_TYPE_URL: &str = "type.googleapis.com/google.rpc.RetryInfo";

/// Prost-generated struct for `google.rpc.RetryInfo` (subset).
///
/// Servers may attach this detail to signal how long the client should wait
/// before retrying. The hint is advisory.
///
/// See: <https://github.com/googleapis/googleapis/blob/master/google/rpc/error_details.proto>
#[derive(Clone, PartialEq, ::prost::Message)]
struct RetryInfo {
    #[prost(message, optional, tag = "1")]
    pub retry_delay: Option<prost_types::Duration>,
}

/// Determines whether a gRPC status represents a retryable error according to
/// the OTLP specification.
///
/// The retryability mapping follows the table at
/// <https://opentelemetry.io/docs/specs/otlp/#otlpgrpc-response>.
///
/// `RESOURCE_EXHAUSTED` is always treated as retryable. The `google.rpc.RetryInfo`
/// detail the server may attach is advisory only, so callers are not required to
/// honor it and its absence must not turn the failure permanent. See
/// [`retry_after`], which surfaces that advisory delay to callers.
///
/// `UNKNOWN` is treated as retryable because the generated gRPC client maps
/// temporary client-side readiness and transport failures, such as a channel
/// that is still reconnecting, to `UNKNOWN` before the RPC is sent. Treating
/// that as permanent would drop payloads that could succeed on retry.
fn is_retryable_grpc_status(status: &tonic::Status) -> bool {
    match status.code() {
        // Retryable per the OTLP spec, plus RESOURCE_EXHAUSTED (advisory
        // RetryInfo) and UNKNOWN (client-side readiness/transport failures).
        Code::Cancelled
        | Code::DeadlineExceeded
        | Code::Aborted
        | Code::OutOfRange
        | Code::Unavailable
        | Code::DataLoss
        | Code::ResourceExhausted
        | Code::Unknown => true,

        // All other codes (INVALID_ARGUMENT, NOT_FOUND, ALREADY_EXISTS,
        // PERMISSION_DENIED, UNAUTHENTICATED, FAILED_PRECONDITION,
        // UNIMPLEMENTED, INTERNAL, OK) are not retryable.
        _ => false,
    }
}

type GrpcAttemptError = (OtlpGrpcExporterErrorType, tonic::Status);

/// The partial-success field of an OTLP export response, as a rejected item
/// count and the server's message.
trait PartialSuccessResponse {
    fn into_partial_success(self) -> Option<(i64, String)>;
}

impl PartialSuccessResponse for ExportLogsServiceResponse {
    fn into_partial_success(self) -> Option<(i64, String)> {
        self.partial_success
            .map(|partial| (partial.rejected_log_records, partial.error_message))
    }
}

impl PartialSuccessResponse for ExportMetricsServiceResponse {
    fn into_partial_success(self) -> Option<(i64, String)> {
        self.partial_success
            .map(|partial| (partial.rejected_data_points, partial.error_message))
    }
}

impl PartialSuccessResponse for ExportTraceServiceResponse {
    fn into_partial_success(self) -> Option<(i64, String)> {
        self.partial_success
            .map(|partial| (partial.rejected_spans, partial.error_message))
    }
}

/// Classifies the result of an OTLP gRPC export call.
///
/// A successful response whose partial-success field reports rejected items is
/// a [`OtlpGrpcExporterErrorType::PartialRejection`]: the destination dropped
/// part of the request, so the request must not be acknowledged as delivered.
/// The OTLP specification forbids retrying partial success, so the resulting
/// NACK is permanent. A partial-success field with zero rejected items only
/// carries a warning and is treated as success.
fn export_outcome<R: PartialSuccessResponse>(
    result: Result<tonic::Response<R>, tonic::Status>,
) -> Result<(), GrpcAttemptError> {
    let response =
        result.map_err(|status| (OtlpGrpcExporterErrorType::from_status(&status), status))?;
    match response.into_inner().into_partial_success() {
        Some((0, error_message)) => {
            otel_debug!(
                "otlp.exporter.grpc.zero_partial_rejected",
                details = error_message
            );
            Ok(())
        }
        Some((rejected, error_message)) => Err((
            OtlpGrpcExporterErrorType::PartialRejection,
            tonic::Status::new(Code::Ok, format!("{error_message} ({rejected} rejected)")),
        )),
        None => Ok(()),
    }
}

/// Extracts the server-suggested retry delay from a `google.rpc.RetryInfo`
/// detail carried in the status `grpc-status-details-bin` trailer, if present.
///
/// The details bytes are a serialized `google.rpc.Status` message whose
/// `details` field is a `repeated google.protobuf.Any`. We decode this, locate
/// the `RetryInfo` entry, and return its `retry_delay`.
///
/// This advisory hint is not consulted for the retry/permanent decision, which
/// is driven solely by the status code in [`is_retryable_grpc_status`].
fn retry_after(status: &tonic::Status) -> Option<prost_types::Duration> {
    use prost::Message;

    let detail_bytes = status.details();
    if detail_bytes.is_empty() {
        return None;
    }

    let rpc_status = RpcStatus::decode(detail_bytes).ok()?;
    rpc_status
        .details
        .iter()
        .find(|any| any.type_url == RETRY_INFO_TYPE_URL)
        .and_then(|any| RetryInfo::decode(any.value.as_slice()).ok())
        .and_then(|info| info.retry_delay)
}

/// Formats a `google.rpc.RetryInfo` retry delay as a compact, human-readable
/// duration for inclusion in a NACK reason string.
fn format_retry_delay(delay: &prost_types::Duration) -> String {
    // Normalize to whole seconds plus fractional milliseconds; RetryInfo delays
    // are advisory and typically coarse, so millisecond precision is sufficient.
    let millis = delay.seconds * 1_000 + (delay.nanos as i64) / 1_000_000;
    format!("{}ms", millis)
}

struct EncodedExport {
    bytes: Bytes,
    delivery: PdataDelivery,
    signal_type: SignalType,
    attempt: ExporterAttempt,
    /// Per-request metadata plus the auth generation it carries.
    metadata: RequestMetadata,
}

/// Per-request gRPC metadata paired with the auth generation stamped
/// into it, so a later `UNAUTHENTICATED` can be matched to the exact auth used.
struct RequestMetadata {
    /// gRPC metadata built from static headers, the propagation policy, and the
    /// auth. `None` when there is nothing to send (zero overhead).
    metadata: Option<MetadataMap>,
    /// Generation of the auth stamped into `metadata`. `None` when no
    /// provider is bound.
    auth_generation: Option<u64>,
}

/// Whether a completed export failed because the server rejected the auth it carried.
///
/// With an auth provider bound, `UNAUTHENTICATED` usually means the
/// cached auth lapsed or a refresh raced, so the batch can succeed once the
/// provider publishes its next auth; callers therefore treat it as retryable and
/// invalidate the auth generation that was used. Recovery waits for that
/// provider's own refresh schedule - invalidating only drops the exporter's
/// cached copy, it does not make the provider refresh early. `PERMISSION_DENIED`
/// is intentionally excluded: it signals a scope or permission problem that a
/// refresh will not fix. Always false when no provider is bound, since a
/// statically configured credential cannot be refreshed.
fn is_auth_failure(result: &Result<(), GrpcAttemptError>, auth_bound: bool) -> bool {
    auth_bound
        && matches!(
            result,
            Err((_, status)) if status.code() == Code::Unauthenticated
        )
}

/// Returns the bounded diagnostic category for a failed backend export.
fn export_error_type(result: &Result<(), GrpcAttemptError>) -> Option<OtlpGrpcExporterErrorType> {
    result.as_ref().err().map(|(error_type, _)| *error_type)
}

/// NACKs `pdata` because no usable auth is available, and records the
/// failure.
///
/// Only for the paths that cannot wait for auth: shutdown force-draining
/// buffered pdata, and a batch left parked for in-flight capacity when the
/// cached auth went unusable. Everywhere else the exporter back-pressures
/// instead. The NACK is retryable ([`NackMsg::new`] is non-permanent by default)
/// because a refreshed auth may still arrive, so the batch is deferred rather
/// than dropped.
async fn nack_without_usable_auth(
    mut pdata: OtapPdata,
    reason: &'static str,
    effect_handler: &EffectHandler<OtapPdata>,
    metrics: &mut OtlpGrpcExporterMetrics,
) {
    let signal_type = pdata.signal_type();
    let mut attempt = metrics.boundary.attempt(signal_type);
    attempt.set_item_count_with(|| pdata.num_items() as u64);
    let completed = attempt
        .run(async |attempt| {
            Err::<(), _>(attempt.refused(OtlpGrpcExporterErrorType::Authentication))
        })
        .await;
    let error_type = metrics
        .boundary
        .record(completed)
        .expect_err("authentication attempt must fail");
    metrics.record_failure(signal_type, error_type);
    _ = effect_handler
        .notify_nack(NackMsg::new(reason, pdata))
        .await;
}

/// Applies the Ack/Nack side effects for a completed gRPC export and returns the
/// reusable client, plus the auth generation the server rejected (if any).
async fn finalize_completed_export(
    completed: CompletedExport,
    effect_handler: &EffectHandler<OtapPdata>,
    metrics: &mut OtlpGrpcExporterMetrics,
) -> (PooledSignalClient, Option<u64>) {
    let CompletedExport {
        attempt,
        delivery,
        signal_type,
        auth_generation,
    } = completed;
    let result = metrics.boundary.record(attempt);
    let (export_result, client) = match result {
        Ok(client) => (Ok(()), client),
        Err((error, client)) => (Err(error), client),
    };

    // Record the rejected generation so the caller invalidates exactly the auth
    // that was used, before the batch is retried. A stamped generation is what
    // "a provider is bound" means for this request: the dispatch path only
    // reaches a send with a usable auth cached, so the generation is `Some`
    // exactly when the request carried a refreshable credential.
    let auth_failure = is_auth_failure(&export_result, auth_generation.is_some());
    let rejected_generation = if auth_failure { auth_generation } else { None };

    // The shared outcome describes the backend RPC, independently of whether
    // its Ack/Nack notification can be delivered to the upstream subscriber.
    if let Some(error_type) = export_error_type(&export_result) {
        metrics.record_failure(signal_type, error_type);
    }

    if let Err(e) =
        route_export_result(&export_result, delivery, effect_handler, auth_failure).await
    {
        otel_warn!(
            "otlp.exporter.grpc.export_error",
            message = "error routing export Ack/Nack",
            error = %e
        );
    } else if let Err((_, status)) = &export_result {
        otel_warn!(
            "otlp.exporter.grpc.export_error",
            message = "service request error",
            code = %status.code(),
            error_msg = status.message(),
            source = format_error_sources(status)
        );
    }

    (client, rejected_generation)
}

/// Builds the per-request gRPC metadata by merging the pre-built static
/// `static_metadata` template with any headers propagated from the incoming
/// transport context and the refreshed auth, if one is cached.
///
/// Hot path: when there is neither static metadata, nor a propagation source,
/// nor an auth this returns `None` without allocating. The static
/// template is cloned only when present (each tonic request needs its own owned
/// metadata); propagated headers are appended on top so static and propagated
/// headers coexist.
///
/// Precedence, strongest first: a bound auth, then static config, then
/// propagated transport headers. So a propagated header whose key matches a
/// statically configured one is dropped -- a configured backend credential
/// (e.g. `authorization`) can never be overridden or duplicated by inbound
/// transport headers -- and a refreshed auth in turn replaces any
/// `authorization` from either source.
fn build_grpc_metadata(
    effect_handler: &EffectHandler<OtapPdata>,
    context: &Context,
    static_metadata: Option<&MetadataMap>,
    auth_header: Option<(HeaderName, HeaderValue)>,
) -> Result<Option<MetadataMap>, ContextError> {
    // The static template is cloned only when present; an empty map does not
    // allocate, so the common case allocates nothing.
    let mut metadata = static_metadata.cloned().unwrap_or_default();

    if let Some(sink) = effect_handler.sink() {
        sink.propagate(context.metadata(), |value| {
            append_propagated_grpc_header(&mut metadata, static_metadata, value);
        })?;
    }

    // The refreshed auth replaces any `authorization` from static config
    // or propagation. Going through the backing `HeaderMap` keeps the value's
    // `sensitive` flag, which excludes the credential from HPACK indexing, and
    // avoids re-validating and copying the auth bytes on every request.
    if let Some(auth_header) = auth_header {
        let mut headers = metadata.into_headers();
        let _ = headers.insert(auth_header.0, auth_header.1);
        metadata = MetadataMap::from_headers(headers);
    }

    Ok((!metadata.is_empty()).then_some(metadata))
}

fn append_propagated_grpc_header(
    metadata: &mut MetadataMap,
    static_metadata: Option<&MetadataMap>,
    header: PropagatedValue<'_>,
) {
    match header.kind {
        ValueKind::Text => {
            let Ok(key) = header
                .wire_name
                .parse::<MetadataKey<tonic::metadata::Ascii>>()
            else {
                otel_debug!(
                    "otlp.exporter.grpc.header_skip",
                    reason = "invalid ascii metadata key",
                    header_name = %header.wire_name
                );
                return;
            };
            let Ok(value) = MetadataValue::try_from(header.bytes) else {
                otel_debug!(
                    "otlp.exporter.grpc.header_skip",
                    reason = "invalid ascii metadata value",
                    header_name = %header.wire_name
                );
                return;
            };
            if static_metadata.is_some_and(|configured| configured.contains_key(key.as_str())) {
                otel_debug!(
                    "otlp.exporter.grpc.header_skip",
                    reason = "static header takes precedence over propagated header",
                    header_name = %header.wire_name
                );
                return;
            }
            let _ = metadata.append(key, value);
        }
        ValueKind::Binary => {
            let key_name = if header.wire_name.ends_with("-bin") {
                header.wire_name.to_string()
            } else {
                format!("{}-bin", header.wire_name)
            };
            let Ok(key) = key_name.parse::<MetadataKey<tonic::metadata::Binary>>() else {
                otel_debug!(
                    "otlp.exporter.grpc.header_skip",
                    reason = "invalid binary metadata key",
                    header_name = %header.wire_name
                );
                return;
            };
            let value = MetadataValue::from_bytes(header.bytes);
            let _ = metadata.append_bin(key, value);
        }
    }
}

/// Builds an export future for the provided payload, borrowing a signal-specific client from the pool.
///
/// When `metadata` is present in the [`EncodedExport`], the outbound gRPC
/// request carries those entries as request metadata (HTTP/2 headers).
/// Otherwise the request is sent with an empty metadata map (zero overhead).
fn make_export_future(
    prepared: EncodedExport,
    client: PooledSignalClient,
) -> impl Future<Output = CompletedExport> {
    let EncodedExport {
        bytes,
        delivery,
        signal_type,
        attempt,
        metadata: RequestMetadata {
            metadata,
            auth_generation,
        },
    } = prepared;

    // Build a tonic::Request that carries the propagated metadata.
    let request = match metadata {
        Some(md) => tonic::Request::from_parts(md, tonic::Extensions::new(), bytes),
        None => tonic::Request::new(bytes),
    };
    let payload_size = request.get_ref().len();
    let PooledSignalClient { generation, client } = client;

    async move {
        let completed = attempt
            .run(async |attempt| {
                attempt.set_payload_size_with(|| payload_size);
                let (outcome, client) = match client {
                    SignalClient::Logs(mut client) => (
                        export_outcome(client.export(request).await),
                        SignalClient::Logs(client),
                    ),
                    SignalClient::Metrics(mut client) => (
                        export_outcome(client.export(request).await),
                        SignalClient::Metrics(client),
                    ),
                    SignalClient::Traces(mut client) => (
                        export_outcome(client.export(request).await),
                        SignalClient::Traces(client),
                    ),
                };
                let client = PooledSignalClient { generation, client };
                let result = match outcome {
                    Ok(()) => Ok(client),
                    Err(error) => Err((error, client)),
                };
                match result {
                    Ok(client) => Ok(client),
                    Err(error) if (error.0).0.is_refusal() => Err(attempt.refused(error)),
                    Err(error) => Err(attempt.failed(error)),
                }
            })
            .await;
        CompletedExport {
            attempt: completed,
            delivery,
            signal_type,
            auth_generation,
        }
    }
}

/// Keeps a small stash of gRPC clients so each export can reuse an existing connection.
/// When multiple channels are configured, clients are distributed across them in
/// round-robin order so that exports spread evenly across TCP connections.
struct GrpcClientPool {
    generation: u64,
    channels: Vec<Channel>,
    compression: Option<CompressionEncoding>,
    logs: VecDeque<LogsServiceClient<Channel>>,
    metrics: VecDeque<MetricsServiceClient<Channel>>,
    traces: VecDeque<TraceServiceClient<Channel>>,
}

impl GrpcClientPool {
    fn new(
        generation: u64,
        max_in_flight: usize,
        channels: Vec<Channel>,
        compression: Option<CompressionEncoding>,
    ) -> Self {
        // Pool must hold at least one client per channel so every TCP connection
        // gets exercised, even when max_in_flight is smaller than the channel count.
        let pool_size = max_in_flight.max(channels.len());
        Self {
            generation,
            channels,
            compression,
            logs: VecDeque::with_capacity(pool_size),
            metrics: VecDeque::with_capacity(pool_size),
            traces: VecDeque::with_capacity(pool_size),
        }
    }

    /// Eagerly build up to `max_in_flight` clients per signal, distributing them
    /// round-robin across the available channels.
    fn prepopulate_clients(&mut self) {
        let logs_cap = self.logs.capacity();
        for i in 0..logs_cap {
            let channel = self.channels[i % self.channels.len()].clone();
            self.logs.push_back(self.make_logs_client_with(channel));
        }

        let metrics_cap = self.metrics.capacity();
        for i in 0..metrics_cap {
            let channel = self.channels[i % self.channels.len()].clone();
            self.metrics
                .push_back(self.make_metrics_client_with(channel));
        }

        let traces_cap = self.traces.capacity();
        for i in 0..traces_cap {
            let channel = self.channels[i % self.channels.len()].clone();
            self.traces.push_back(self.make_traces_client_with(channel));
        }
    }

    #[inline(always)]
    fn take_logs(&mut self) -> PooledSignalClient {
        let client = self
            .logs
            .pop_front()
            .expect("client pool underflow: take_logs called with empty pool");
        PooledSignalClient {
            generation: self.generation,
            client: SignalClient::Logs(client),
        }
    }

    #[inline(always)]
    fn take_metrics(&mut self) -> PooledSignalClient {
        let client = self
            .metrics
            .pop_front()
            .expect("client pool underflow: take_metrics called with empty pool");
        PooledSignalClient {
            generation: self.generation,
            client: SignalClient::Metrics(client),
        }
    }

    #[inline(always)]
    fn take_traces(&mut self) -> PooledSignalClient {
        let client = self
            .traces
            .pop_front()
            .expect("client pool underflow: take_traces called with empty pool");
        PooledSignalClient {
            generation: self.generation,
            client: SignalClient::Traces(client),
        }
    }

    fn release(&mut self, client: PooledSignalClient) {
        if client.generation != self.generation {
            return;
        }
        match client.client {
            SignalClient::Logs(client) => self.logs.push_back(client),
            SignalClient::Metrics(client) => self.metrics.push_back(client),
            SignalClient::Traces(client) => self.traces.push_back(client),
        }
    }

    fn make_logs_client_with(&self, channel: Channel) -> LogsServiceClient<Channel> {
        let mut client = LogsServiceClient::new(channel);
        if let Some(encoding) = self.compression {
            client = client.send_compressed(encoding);
            client = client.accept_compressed(encoding);
        }
        client
    }

    fn make_metrics_client_with(&self, channel: Channel) -> MetricsServiceClient<Channel> {
        let mut client = MetricsServiceClient::new(channel);
        if let Some(encoding) = self.compression {
            client = client.send_compressed(encoding);
            client = client.accept_compressed(encoding);
        }
        client
    }

    fn make_traces_client_with(&self, channel: Channel) -> TraceServiceClient<Channel> {
        let mut client = TraceServiceClient::new(channel);
        if let Some(encoding) = self.compression {
            client = client.send_compressed(encoding);
            client = client.accept_compressed(encoding);
        }
        client
    }
}

enum SignalClient {
    Logs(LogsServiceClient<Channel>),
    Metrics(MetricsServiceClient<Channel>),
    Traces(TraceServiceClient<Channel>),
}

struct PooledSignalClient {
    generation: u64,
    client: SignalClient,
}

/// Captures everything we need once a single export RPC has completed.
struct CompletedExport {
    attempt: CompletedExporterAttempt<PooledSignalClient, (GrpcAttemptError, PooledSignalClient)>,
    delivery: PdataDelivery,
    signal_type: SignalType,
    /// Generation of the auth this request carried, echoed back so an
    /// `UNAUTHENTICATED` response invalidates exactly that auth and a stale
    /// rejection is ignored. `None` when no auth provider is bound.
    auth_generation: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    mod tls_reload;

    /// Scenario: client TLS initialization fails with the `io::Error` that
    /// `ClientTlsProvider::new` returns, and the engine renders the exporter error.
    /// Guarantees: the cause is separated from the engine's `source_detail`
    /// suffix and the message carries no reload-specific wording that would
    /// mislead inline-PEM or reload-disabled configurations.
    #[test]
    fn tls_init_error_includes_the_cause_in_the_main_message() {
        let cause = std::io::Error::new(std::io::ErrorKind::NotFound, "failed to read CA file");
        let rendered = tls_init_error(test_node("tls-init"), &cause).to_string();
        assert!(
            rendered.ends_with(": unable to initialize client TLS: failed to read CA file"),
            "unexpected rendering: {rendered}"
        );
        assert!(!rendered.contains("reload"));
    }

    use http::header;
    use otel_arrow_dfe_config::ContextEntryName;
    use otel_arrow_dfe_config::node::NodeUserConfig;
    use otel_arrow_dfe_config::tls::{TlsClientConfig, TlsConfig};
    use otel_arrow_dfe_otap::http_client_auth::test_support::MockHttpClientAuthProvider;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;

    use otel_arrow_dfe_config::context::transport_headers::{
        TransportHeader, TransportHeaders, ValueKind,
    };
    use otel_arrow_dfe_config::context::transport_policy::PropagationSelectorType;
    use otel_arrow_dfe_config::context::transport_policy::{
        HeaderPropagationPolicy as HeaderPropagationConfig, PropagationAction, PropagationDefault, PropagationMatch,
        PropagationOverride, PropagationSelector,
    };
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_engine::testing::context::{ContextFixture, headers_metadata};
    use otel_arrow_dfe_engine::control::PipelineCompletionMsg;
    use otel_arrow_dfe_engine::control::{
        Controllable, PipelineCompletionMsgSender, RuntimeCtrlMsgSender,
        pipeline_completion_msg_channel, runtime_ctrl_msg_channel,
    };
    use otel_arrow_dfe_engine::error::Error;
    use otel_arrow_dfe_engine::exporter::ExporterWrapper;
    use otel_arrow_dfe_engine::local::message::{LocalReceiver, LocalSender};
    use otel_arrow_dfe_engine::message::{Receiver, Sender};
    use otel_arrow_dfe_engine::node::NodeWithPDataReceiver;
    use otel_arrow_dfe_engine::testing::create_not_send_channel;
    use otel_arrow_dfe_engine::testing::{
        exporter::{TestContext, TestRuntime},
        test_node, test_pipeline_ctx_with_interests,
    };
    use otel_arrow_dfe_otap::grpc::otlp::typed::OTLPData;
    use otel_arrow_dfe_otap::otlp_mock::{LogsServiceMock, MetricsServiceMock, TraceServiceMock};
    use otel_arrow_dfe_otap::pdata::OtapPdata;
    use otel_arrow_dfe_otap::testing::{TestCallData, next_ack, next_nack};
    use otel_arrow_dfe_test_tls_certs::{ExtendedKeyUsage, GeneratedCa, generate_ca};
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::ExportLogsServiceRequest;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::logs_service_server::LogsServiceServer;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsServiceRequest;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::metrics_service_server::MetricsServiceServer;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::trace::v1::ExportTraceServiceRequest;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::trace::v1::trace_service_server::TraceServiceServer;
    use otel_arrow_dfe_telemetry::metrics::MetricSetSnapshot;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
    use prost::Message;
    use std::net::SocketAddr;
    use std::path::Path;
    use std::pin::Pin;
    use std::time::Instant;
    use tokio::net::TcpListener;
    use tokio::runtime::Runtime;
    use tokio::time::{Duration, timeout};
    use tonic::codegen::tokio_stream::wrappers::TcpListenerStream;
    use tempfile::TempDir;
    use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
    use tracing_subscriber::prelude::*;

    struct ReloadEvents {
        name: &'static str,
        events: tokio::sync::mpsc::Sender<()>,
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ReloadEvents {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _context: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().name() == self.name {
                self.events.try_send(()).expect("bounded reload observer");
            }
        }
    }

    fn context_name(raw: &str) -> ContextEntryName {
        ContextEntryName::try_from(raw).expect("valid test context entry name")
    }

    fn text_header(normal: &str, wire_name: &str, value: impl Into<Vec<u8>>) -> TransportHeader {
        TransportHeader::captured(
            context_name(normal),
            wire_name,
            true,
            ValueKind::Text,
            value.into(),
        )
    }

    fn binary_header(normal: &str, wire_name: &str, value: impl Into<Vec<u8>>) -> TransportHeader {
        TransportHeader::captured(
            context_name(normal),
            wire_name,
            true,
            ValueKind::Binary,
            value.into(),
        )
    }

    /// Scenario: an in-flight client from generation 1 completes after the pool
    /// has already installed generation 2.
    /// Guarantees: returning the stale client does not add an old TLS channel to
    /// the current pool, while current-generation clients remain reusable.
    #[test]
    fn grpc_client_pool_drops_clients_from_retired_tls_generations() {
        let runtime = Runtime::new().expect("runtime");
        let channel = runtime
            .block_on(async { Channel::from_static("http://127.0.0.1:4317").connect_lazy() });
        let mut old_pool = GrpcClientPool::new(1, 1, vec![channel.clone()], None);
        old_pool.prepopulate_clients();
        let stale = old_pool.take_logs();

        let mut current_pool = GrpcClientPool::new(2, 1, vec![channel], None);
        current_pool.prepopulate_clients();
        assert_eq!(current_pool.logs.len(), 1);

        current_pool.release(stale);
        assert_eq!(current_pool.logs.len(), 1);

        let current = current_pool.take_logs();
        assert_eq!(current_pool.logs.len(), 0);
        current_pool.release(current);
        assert_eq!(current_pool.logs.len(), 1);
    }

    fn write_client_identity(dir: &Path, ca: &GeneratedCa, client_name: &str) {
        let client = ca.issue_leaf(
            client_name,
            Some(client_name),
            Some(ExtendedKeyUsage::ClientAuth),
        );
        std::fs::write(dir.join("client.crt"), &client.cert_pem).expect("write client cert");
        std::fs::write(dir.join("client.key"), &client.key_pem).expect("write client key");
    }

    fn write_client_tls_material(dir: &Path, ca: &GeneratedCa, client_name: &str) {
        std::fs::write(dir.join("ca.crt"), &ca.cert_pem).expect("write CA");
        write_client_identity(dir, ca, client_name);
    }

    fn mtls_server_config(ca: &GeneratedCa, server_name: &str) -> ServerTlsConfig {
        let server = ca.issue_leaf(
            server_name,
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        ServerTlsConfig::new()
            .identity(Identity::from_pem(
                server.cert_pem.as_bytes(),
                server.key_pem.as_bytes(),
            ))
            .client_ca_root(Certificate::from_pem(ca.cert_pem.as_bytes()))
    }

    async fn start_mtls_logs_server(
        listener: TcpListener,
        tls: ServerTlsConfig,
        requests: tokio::sync::mpsc::Sender<OTLPData>,
        shutdown: tokio::sync::oneshot::Receiver<()>,
    ) {
        let incoming = TcpListenerStream::new(listener);
        Server::builder()
            .tls_config(tls)
            .expect("valid server TLS")
            .add_service(LogsServiceServer::new(LogsServiceMock::new(requests)))
            .serve_with_incoming_shutdown(incoming, async {
                let _ = shutdown.await;
            })
            .await
            .expect("mTLS logs server");
    }

    fn subscribed_empty_logs() -> OtapPdata {
        let request = ExportLogsServiceRequest::default();
        let mut bytes = Vec::new();
        request.encode(&mut bytes).expect("encode logs request");
        OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(Bytes::from(bytes)).into())
            .test_subscribe_to(
                Interests::ACKS | Interests::NACKS,
                TestCallData::default().into(),
                123,
            )
    }

    /// Scenario: a running file-backed mTLS exporter observes a Kubernetes
    /// projected-volume swap while the backend restarts with matching TLS
    /// material.
    /// Guarantees: the exporter's reload task publishes and installs the new
    /// generation, exports before and after rotation are acknowledged, and
    /// shutdown stops the live reload task.
    #[cfg(unix)]
    #[test]
    fn grpc_exporter_hot_reloads_projected_mtls_generation() {
        use std::os::unix::fs::symlink;

        run_grpc_exporter_mtls_rotation(
            true,
            |root, generation| {
                symlink(generation, root.join("..data")).expect("link initial generation");
                for name in ["ca.crt", "client.crt", "client.key"] {
                    symlink(Path::new("..data").join(name), root.join(name))
                        .expect("link projected TLS file");
                }
            },
            |root, generation| {
                let replacement = root.join("..data_tmp");
                symlink(generation, &replacement).expect("link replacement generation");
                std::fs::rename(&replacement, root.join("..data"))
                    .expect("swap projected generation");
            },
        );
    }

    /// When `rotate_ca` is false, both generations ship one CA bundle trusting
    /// both issuers and only the client identity rotates. Separate file writes
    /// are not atomic, so a rotated CA could otherwise be installed with the
    /// previous identity and be rejected by the restarted backend.
    fn run_grpc_exporter_mtls_rotation(
        rotate_ca: bool,
        prepare: impl FnOnce(&Path, &Path),
        rotate: impl FnOnce(&Path, &Path) + 'static,
    ) {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let dir = TempDir::new().expect("temp dir");
        let ca1 = generate_ca("CA 1");
        let ca2 = generate_ca("CA 2");
        let generation1 = dir.path().join("..generation-1");
        let generation2 = dir.path().join("..generation-2");
        std::fs::create_dir(&generation1).expect("create generation 1");
        std::fs::create_dir(&generation2).expect("create generation 2");
        if rotate_ca {
            write_client_tls_material(&generation1, &ca1, "client-1");
            write_client_tls_material(&generation2, &ca2, "client-2");
        } else {
            let bundle = format!("{}{}", ca1.cert_pem, ca2.cert_pem);
            for generation in [&generation1, &generation2] {
                std::fs::write(generation.join("ca.crt"), &bundle).expect("write CA bundle");
            }
            write_client_identity(&generation1, &ca1, "client-1");
            write_client_identity(&generation2, &ca2, "client-2");
        }
        prepare(dir.path(), &generation1);

        let server_runtime = Runtime::new().expect("server runtime");
        let listener = server_runtime
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("bind server");
        let addr = listener.local_addr().expect("server address");
        let (requests_tx, mut requests_rx) = tokio::sync::mpsc::channel::<OTLPData>(4);
        let (rotate_tx, rotate_rx) = tokio::sync::oneshot::channel::<()>();
        let (rotated_ready_tx, rotated_ready_rx) = tokio::sync::oneshot::channel::<()>();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_manager = server_runtime.spawn(async move {
            let (_shutdown1_tx, shutdown1_rx) = tokio::sync::oneshot::channel();
            let server1 = tokio::spawn(start_mtls_logs_server(
                listener,
                mtls_server_config(&ca1, "server-1"),
                requests_tx.clone(),
                shutdown1_rx,
            ));
            let _ = rotate_rx.await;
            server1.abort();
            let _ = server1.await;

            let listener = TcpListener::bind(addr).await.expect("rebind server");
            let (_shutdown2_tx, shutdown2_rx) = tokio::sync::oneshot::channel();
            let server2 = tokio::spawn(start_mtls_logs_server(
                listener,
                mtls_server_config(&ca2, "server-2"),
                requests_tx,
                shutdown2_rx,
            ));
            let _ = rotated_ready_tx.send(());
            let _ = stop_rx.await;
            server2.abort();
            let _ = server2.await;
        });

        let test_runtime = TestRuntime::new();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(OTLP_EXPORTER_URN));
        let controller_ctx = ControllerContext::new(test_runtime.metrics_registry());
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let exporter = ExporterWrapper::local(
            OTLPExporter {
                config: Config {
                    tls_reload_interval: Some(Duration::from_millis(20)),
                    grpc: GrpcClientSettings {
                        grpc_endpoint: format!("https://localhost:{}", addr.port()),
                        tls: Some(TlsClientConfig {
                            config: TlsConfig {
                                cert_file: Some(dir.path().join("client.crt")),
                                key_file: Some(dir.path().join("client.key")),
                                ..TlsConfig::default()
                            },
                            ca_file: Some(dir.path().join("ca.crt")),
                            include_system_ca_certs_pool: Some(false),
                            server_name: Some("localhost".to_string()),
                            ..TlsClientConfig::default()
                        }),
                        ..GrpcClientSettings::default()
                    },
                    max_in_flight: 1,
                    num_connections: 1,
                },
                metrics: OtlpGrpcExporterMetrics::register(&pipeline_ctx, None),
                auth_provider: None,
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let root = dir.path().to_path_buf();
        let (installed_tx, mut installed_rx) = tokio::sync::mpsc::channel(4);
        let subscriber = tracing_subscriber::registry().with(ReloadEvents {
            name: "otlp.exporter.grpc.tls_generation_installed",
            events: installed_tx,
        });
        let _subscriber = tracing::subscriber::set_default(subscriber);
        test_runtime
            .set_exporter(exporter)
            .run_test(move |ctx| async move {
                ctx.send_pdata(subscribed_empty_logs())
                    .await
                    .expect("send initial logs");
                let _initial_request = timeout(Duration::from_secs(2), requests_rx.recv())
                    .await
                    .expect("initial request timeout")
                    .expect("initial request");

                rotate_tx.send(()).expect("request server rotation");
                rotated_ready_rx.await.expect("rotated server ready");
                rotate(&root, &generation2);
                timeout(Duration::from_secs(5), installed_rx.recv())
                    .await
                    .expect("TLS generation installation timeout")
                    .expect("TLS generation installed");

                ctx.send_pdata(subscribed_empty_logs())
                    .await
                    .expect("send rotated logs");
                let _rotated_request = timeout(Duration::from_secs(2), requests_rx.recv())
                    .await
                    .expect("rotated request timeout")
                    .expect("rotated request");

                ctx.send_shutdown(Instant::now() + Duration::from_secs(1), "test complete")
                    .await
                    .expect("send exporter shutdown");
                let _ = stop_tx.send(());
            })
            .run_validation(|mut ctx, result| async move {
                result.expect("exporter result");
                let mut completions = ctx
                    .take_pipeline_completion_receiver()
                    .expect("completion receiver");
                for index in 0..2 {
                    wait_for_ack_or_nack(
                        &mut completions,
                        true,
                        123,
                        &format!("for TLS generation {}", index + 1),
                    )
                    .await
                    .expect("successful export ack");
                }
            });

        server_runtime
            .block_on(server_manager)
            .expect("server manager");
    }

    /// Helper function to wait for and validate an Ack or Nack message with the expected node_id
    async fn wait_for_ack_or_nack(
        pipeline_completion_rx: &mut otel_arrow_dfe_engine::control::PipelineCompletionMsgReceiver<
            OtapPdata,
        >,
        expect_ack: bool,
        expected_node_id: usize,
        context: &str,
    ) -> Result<(), String> {
        let result = timeout(Duration::from_secs(1), async {
            match pipeline_completion_rx.recv().await {
                Ok(PipelineCompletionMsg::DeliverAck { ack }) => {
                    if !expect_ack {
                        return Err(format!("Got Ack but expected Nack {}", context));
                    }
                    let (node_id, _ack) = next_ack(ack)
                        .ok_or_else(|| format!("No ack subscriber found {}", context))?;
                    if node_id != expected_node_id {
                        return Err(format!(
                            "Expected node_id {} but got {} {}",
                            expected_node_id, node_id, context
                        ));
                    }
                    Ok(())
                }
                Ok(PipelineCompletionMsg::DeliverNack { nack }) => {
                    if expect_ack {
                        return Err(format!("Got Nack but expected Ack {}", context));
                    }
                    let (node_id, _nack) = next_nack(nack)
                        .ok_or_else(|| format!("No nack subscriber found {}", context))?;
                    if node_id != expected_node_id {
                        return Err(format!(
                            "Expected node_id {} but got {} {}",
                            expected_node_id, node_id, context
                        ));
                    }
                    Ok(())
                }
                Err(_) => Err(format!("Channel closed {}", context)),
            }
        })
        .await;

        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(format!("Timeout waiting for Ack/Nack {}", context)),
        }
    }

    /// Test closure that simulates a typical test scenario by sending timer ticks, config,
    /// data message, and shutdown control messages.
    fn scenario() -> impl FnOnce(TestContext<OtapPdata>) -> Pin<Box<dyn Future<Output = ()>>> {
        |ctx| {
            Box::pin(async move {
                // Send a data message
                let req = ExportLogsServiceRequest::default();
                let mut req_bytes = vec![];
                req.encode(&mut req_bytes).unwrap();
                let logs_pdata = OtapPdata::new_default(
                    OtlpProtoBytes::ExportLogsRequest(Bytes::from(req_bytes)).into(),
                )
                .test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    123,
                );
                ctx.send_pdata(logs_pdata)
                    .await
                    .expect("Failed to send log message");

                let req = ExportMetricsServiceRequest::default();
                let mut req_bytes = vec![];
                req.encode(&mut req_bytes).unwrap();
                let metrics_pdata = OtapPdata::new_default(
                    OtlpProtoBytes::ExportMetricsRequest(Bytes::from(req_bytes)).into(),
                )
                .test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    123,
                );
                ctx.send_pdata(metrics_pdata)
                    .await
                    .expect("Failed to send metric message");

                let req = ExportTraceServiceRequest::default();
                let mut req_bytes = vec![];
                req.encode(&mut req_bytes).unwrap();
                let traces_pdata = OtapPdata::new_default(
                    OtlpProtoBytes::ExportTracesRequest(Bytes::from(req_bytes)).into(),
                )
                .test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    123,
                );
                ctx.send_pdata(traces_pdata)
                    .await
                    .expect("Failed to send metric message");

                // Send shutdown
                ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                    .await
                    .expect("Failed to send Shutdown");
            })
        }
    }

    /// Validation closure that checks the expected counter values
    fn validation_procedure(
        mut receiver: tokio::sync::mpsc::Receiver<OTLPData>,
    ) -> impl FnOnce(TestContext<OtapPdata>, Result<(), Error>) -> Pin<Box<dyn Future<Output = ()>>>
    {
        |_, exporter_result| {
            Box::pin(async move {
                exporter_result.unwrap();

                // check that the message was properly sent from the exporter
                let logs_received = timeout(Duration::from_secs(3), receiver.recv())
                    .await
                    .expect("Timed out waiting for message");
                // Assert that the message received is what the exporter sent
                let _expected_logs_message = ExportLogsServiceRequest::default();
                assert!(matches!(logs_received, _expected_logs_message));

                let metrics_received = timeout(Duration::from_secs(3), receiver.recv())
                    .await
                    .expect("Timed out waiting for message")
                    .expect("No message received");

                let _expected_metrics_message = ExportMetricsServiceRequest::default();
                assert!(matches!(metrics_received, _expected_metrics_message));

                let traces_received = timeout(Duration::from_secs(3), receiver.recv())
                    .await
                    .expect("Timed out waiting for message")
                    .expect("No message received");
                let _expected_trace_message = ExportTraceServiceRequest::default();
                assert!(matches!(traces_received, _expected_trace_message));
            })
        }
    }

    #[test]
    fn test_otlp_exporter() {
        let test_runtime = TestRuntime::new();
        let (sender, receiver) = tokio::sync::mpsc::channel(32);
        let (shutdown_sender, shutdown_signal) = tokio::sync::oneshot::channel();
        let (ready_sender, ready_receiver) = tokio::sync::oneshot::channel();
        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let listening_addr: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();
        // tokio runtime to run grpc server in the background
        let tokio_rt = Runtime::new().unwrap();

        // run a gRPC concurrently to receive data from the exporter
        _ = tokio_rt.spawn(async move {
            let tcp_listener = TcpListener::bind(listening_addr).await.unwrap();
            // Signal that the server is ready to accept connections
            let _ = ready_sender.send(());
            let tcp_stream = TcpListenerStream::new(tcp_listener);
            let mock_logs_service = LogsServiceServer::new(LogsServiceMock::new(sender.clone()));
            let mock_metrics_service =
                MetricsServiceServer::new(MetricsServiceMock::new(sender.clone()));
            let mock_trace_service = TraceServiceServer::new(TraceServiceMock::new(sender.clone()));
            Server::builder()
                .add_service(mock_logs_service)
                .add_service(mock_metrics_service)
                .add_service(mock_trace_service)
                .serve_with_incoming_shutdown(tcp_stream, async {
                    // Wait for the shutdown signal
                    let _ = shutdown_signal.await;
                })
                .await
                .expect("Test gRPC server has failed");
        });

        // Wait for the server to be ready before creating the exporter
        tokio_rt
            .block_on(ready_receiver)
            .expect("Server failed to start");

        let node_config = Arc::new(NodeUserConfig::new_exporter_config(OTLP_EXPORTER_URN));

        // Create a proper pipeline context for the test
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let exporter = ExporterWrapper::local(
            OTLPExporter {
                config: Config {
                    tls_reload_interval: None,
                    grpc: GrpcClientSettings {
                        grpc_endpoint: grpc_endpoint.clone(),
                        ..Default::default()
                    },
                    max_in_flight: 32,
                    num_connections: default_num_connections(),
                },
                metrics: OtlpGrpcExporterMetrics::register(&pipeline_ctx, None),
                auth_provider: None,
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        test_runtime
            .set_exporter(exporter)
            .run_test(scenario())
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    // Validate that we received 3 Acks
                    let mut ack_count = 0;
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();

                    // Validate that we received 3 Acks with correct node_id
                    for i in 0..3 {
                        wait_for_ack_or_nack(
                            &mut pipeline_completion_rx,
                            true,
                            123,
                            &format!("for export #{}", i + 1),
                        )
                        .await
                        .expect("Failed to receive Ack");
                        ack_count += 1;
                    }

                    assert_eq!(ack_count, 3, "Expected 3 Acks for 3 successful exports");
                    validation_procedure(receiver)(ctx, result).await;
                })
            });

        _ = shutdown_sender.send("Shutdown");
    }

    #[test]
    fn test_otlp_exporter_sends_configured_static_headers() {
        // End-to-end proof that a configured static header (here an
        // `authorization` token) is actually transmitted as gRPC metadata on
        // every outbound export, driving the real `OTLPExporter`.
        let test_runtime = TestRuntime::new();
        let (sender, receiver) = tokio::sync::mpsc::channel(32);
        let (shutdown_sender, shutdown_signal) = tokio::sync::oneshot::channel();
        let (ready_sender, ready_receiver) = tokio::sync::oneshot::channel();
        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let listening_addr: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();
        let tokio_rt = Runtime::new().unwrap();

        // The server-side interceptor records the inbound `authorization`
        // metadata so the test can assert the configured header reached the wire.
        let captured_auth: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        let captured_auth_srv = captured_auth.clone();

        _ = tokio_rt.spawn(async move {
            let tcp_listener = TcpListener::bind(listening_addr).await.unwrap();
            let _ = ready_sender.send(());
            let tcp_stream = TcpListenerStream::new(tcp_listener);

            let interceptor =
                move |req: tonic::Request<()>| -> Result<tonic::Request<()>, tonic::Status> {
                    if let Some(value) = req.metadata().get("authorization")
                        && let Ok(value) = value.to_str()
                    {
                        *captured_auth_srv.lock().unwrap() = Some(value.to_string());
                    }
                    Ok(req)
                };

            let mock_logs_service = LogsServiceServer::with_interceptor(
                LogsServiceMock::new(sender.clone()),
                interceptor.clone(),
            );
            let mock_metrics_service = MetricsServiceServer::with_interceptor(
                MetricsServiceMock::new(sender.clone()),
                interceptor.clone(),
            );
            let mock_trace_service = TraceServiceServer::with_interceptor(
                TraceServiceMock::new(sender.clone()),
                interceptor,
            );
            Server::builder()
                .add_service(mock_logs_service)
                .add_service(mock_metrics_service)
                .add_service(mock_trace_service)
                .serve_with_incoming_shutdown(tcp_stream, async {
                    let _ = shutdown_signal.await;
                })
                .await
                .expect("Test gRPC server has failed");
        });

        tokio_rt
            .block_on(ready_receiver)
            .expect("Server failed to start");

        let node_config = Arc::new(NodeUserConfig::new_exporter_config(OTLP_EXPORTER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut headers = HashMap::new();
        _ = headers.insert(
            "authorization".to_string(),
            "Bearer secret-token-123".into(),
        );

        let exporter = ExporterWrapper::local(
            OTLPExporter {
                config: Config {
                    tls_reload_interval: None,
                    grpc: GrpcClientSettings {
                        grpc_endpoint: grpc_endpoint.clone(),
                        headers,
                        ..Default::default()
                    },
                    max_in_flight: 32,
                    num_connections: default_num_connections(),
                },
                metrics: OtlpGrpcExporterMetrics::register(&pipeline_ctx, None),
                auth_provider: None,
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        test_runtime
            .set_exporter(exporter)
            .run_test(scenario())
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    for i in 0..3 {
                        wait_for_ack_or_nack(
                            &mut pipeline_completion_rx,
                            true,
                            123,
                            &format!("for export #{}", i + 1),
                        )
                        .await
                        .expect("Failed to receive Ack");
                    }
                    validation_procedure(receiver)(ctx, result).await;
                })
            });

        _ = shutdown_sender.send("Shutdown");

        let captured = captured_auth.lock().unwrap().clone();
        assert_eq!(
            captured.as_deref(),
            Some("Bearer secret-token-123"),
            "the configured authorization header must reach the gRPC server"
        );
    }

    /// Drives the real `OTLPExporter` end to end against a mock gRPC server with
    /// `provider` bound and `static_headers` configured, running the standard
    /// three-export-then-shutdown scenario and asserting every export is Ack'd.
    /// Returns every `authorization` metadata value the server observed, in
    /// arrival order, so a test can assert both which credential arrived and
    /// that exactly one did per request.
    fn run_auth_wire_test(
        provider: MockHttpClientAuthProvider,
        static_headers: &[(&str, &str)],
    ) -> Vec<String> {
        let test_runtime = TestRuntime::new();
        let (sender, receiver) = tokio::sync::mpsc::channel(32);
        let (shutdown_sender, shutdown_signal) = tokio::sync::oneshot::channel();
        let (ready_sender, ready_receiver) = tokio::sync::oneshot::channel();
        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let listening_addr: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();
        let tokio_rt = Runtime::new().unwrap();

        let captured_auth: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_auth_srv = captured_auth.clone();

        _ = tokio_rt.spawn(async move {
            let tcp_listener = TcpListener::bind(listening_addr).await.unwrap();
            let _ = ready_sender.send(());
            let tcp_stream = TcpListenerStream::new(tcp_listener);

            let interceptor =
                move |req: tonic::Request<()>| -> Result<tonic::Request<()>, tonic::Status> {
                    let values: Vec<String> = req
                        .metadata()
                        .get_all("authorization")
                        .iter()
                        .filter_map(|v| v.to_str().ok().map(str::to_string))
                        .collect();
                    captured_auth_srv.lock().unwrap().extend(values);
                    Ok(req)
                };

            let mock_logs_service = LogsServiceServer::with_interceptor(
                LogsServiceMock::new(sender.clone()),
                interceptor.clone(),
            );
            let mock_metrics_service = MetricsServiceServer::with_interceptor(
                MetricsServiceMock::new(sender.clone()),
                interceptor.clone(),
            );
            let mock_trace_service = TraceServiceServer::with_interceptor(
                TraceServiceMock::new(sender.clone()),
                interceptor,
            );
            Server::builder()
                .add_service(mock_logs_service)
                .add_service(mock_metrics_service)
                .add_service(mock_trace_service)
                .serve_with_incoming_shutdown(tcp_stream, async {
                    let _ = shutdown_signal.await;
                })
                .await
                .expect("Test gRPC server has failed");
        });

        tokio_rt
            .block_on(ready_receiver)
            .expect("Server failed to start");

        let node_config = Arc::new(NodeUserConfig::new_exporter_config(OTLP_EXPORTER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let headers: HashMap<String, _> = static_headers
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).into()))
            .collect();

        let exporter = ExporterWrapper::local(
            OTLPExporter {
                config: Config {
                    tls_reload_interval: None,
                    grpc: GrpcClientSettings {
                        grpc_endpoint: grpc_endpoint.clone(),
                        headers,
                        ..Default::default()
                    },
                    max_in_flight: 32,
                    num_connections: default_num_connections(),
                },
                metrics: OtlpGrpcExporterMetrics::register(&pipeline_ctx, None),
                auth_provider: Some(Box::new(provider)),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        test_runtime
            .set_exporter(exporter)
            .run_test(scenario())
            .run_validation(|mut ctx, result| {
                Box::pin(async move {
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    for i in 0..3 {
                        wait_for_ack_or_nack(
                            &mut pipeline_completion_rx,
                            true,
                            123,
                            &format!("for export #{}", i + 1),
                        )
                        .await
                        .expect("Failed to receive Ack");
                    }
                    validation_procedure(receiver)(ctx, result).await;
                })
            });

        _ = shutdown_sender.send("Shutdown");

        captured_auth.lock().unwrap().clone()
    }

    /// Scenario: an auth provider is bound and has published a header,
    /// while the config also carries a static `authorization` header.
    /// Guarantees: every outbound export carries the provider's refreshed auth
    /// as its only `authorization` metadata, so a stale configured credential
    /// can neither override the live auth nor be sent alongside it.
    #[test]
    fn auth_reaches_the_grpc_server_and_overrides_a_static_header() {
        let captured = run_auth_wire_test(
            MockHttpClientAuthProvider::new(
                header::AUTHORIZATION,
                vec![("Bearer provider-token".into(), None)],
            ),
            &[("authorization", "Basic static")],
        );

        assert_eq!(
            captured,
            vec!["Bearer provider-token".to_string(); 3],
            "each export must carry the provider's token as its only authorization"
        );
    }

    /// Scenario: the provider's first publication cannot form a header value
    /// (it contains a newline) and a valid auth follows on the same stream.
    /// Guarantees: the malformed auth is skipped rather than aborting the
    /// exporter or being sent, and exports proceed with the next valid auth, so
    /// one bad publication costs a refresh rather than the pipeline.
    #[test]
    fn an_invalid_auth_is_skipped_and_the_next_valid_one_is_used() {
        let captured = run_auth_wire_test(
            MockHttpClientAuthProvider::new(
                header::AUTHORIZATION,
                vec![
                    ("Bearer bad\nvalue".to_string(), None),
                    ("Bearer good-token".to_string(), None),
                ],
            ),
            &[],
        );

        assert_eq!(
            captured,
            vec!["Bearer good-token".to_string(); 3],
            "the malformed token must be skipped and the next valid one used"
        );
    }

    /// Scenario: the provider publishes one auth and then closes its stream, so
    /// no further refreshes can arrive.
    /// Guarantees: the exporter keeps using the last auth instead of treating
    /// the closure as a loss of credentials, so a provider that stops refreshing
    /// degrades to a static credential rather than stalling the pipeline.
    #[test]
    fn the_last_auth_is_reused_after_the_provider_closes_its_stream() {
        let closed = Arc::new(AtomicBool::new(false));

        let captured = run_auth_wire_test(
            MockHttpClientAuthProvider::closing(
                header::AUTHORIZATION,
                vec![("Bearer final-token".to_string(), None)],
                closed.clone(),
            ),
            &[],
        );

        assert_eq!(
            captured,
            vec!["Bearer final-token".to_string(); 3],
            "the last token must keep being used after the stream closes"
        );
        assert!(closed.load(std::sync::atomic::Ordering::Acquire));
    }

    /// Scenario: a provider is bound but never publishes an auth,
    /// then the pipeline shuts down with a batch still buffered.
    /// Guarantees: nothing is sent unauthenticated -- intake stays gated so the
    /// server sees no request at all -- and the batch shutdown force-drains is
    /// NACK'd retryably with its payload intact, so it is deferred rather than
    /// dropped.
    #[test]
    fn an_unavailable_auth_gates_intake_and_shutdown_nacks_retryably() {
        let test_runtime = TestRuntime::new();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(32);
        let (shutdown_sender, shutdown_signal) = tokio::sync::oneshot::channel();
        let (ready_sender, ready_receiver) = tokio::sync::oneshot::channel();
        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let listening_addr: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();
        let tokio_rt = Runtime::new().unwrap();

        _ = tokio_rt.spawn(async move {
            let tcp_listener = TcpListener::bind(listening_addr).await.unwrap();
            let _ = ready_sender.send(());
            let tcp_stream = TcpListenerStream::new(tcp_listener);
            Server::builder()
                .add_service(LogsServiceServer::new(LogsServiceMock::new(sender)))
                .serve_with_incoming_shutdown(tcp_stream, async {
                    let _ = shutdown_signal.await;
                })
                .await
                .expect("Test gRPC server has failed");
        });

        tokio_rt
            .block_on(ready_receiver)
            .expect("Server failed to start");

        let node_config = Arc::new(NodeUserConfig::new_exporter_config(OTLP_EXPORTER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let exporter = ExporterWrapper::local(
            OTLPExporter {
                config: Config {
                    tls_reload_interval: None,
                    grpc: GrpcClientSettings {
                        grpc_endpoint: grpc_endpoint.clone(),
                        ..Default::default()
                    },
                    max_in_flight: 32,
                    num_connections: default_num_connections(),
                },
                metrics: OtlpGrpcExporterMetrics::register(&pipeline_ctx, None),
                auth_provider: Some(Box::new(MockHttpClientAuthProvider::never_publishes())),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        // A non-empty request so the NACK'd payload is distinguishable from an
        // empty one.
        let req = ExportLogsServiceRequest {
            resource_logs: vec![Default::default()],
        };
        let mut req_bytes = vec![];
        req.encode(&mut req_bytes).unwrap();
        let sent_bytes = Bytes::from(req_bytes);
        let expected_bytes = sent_bytes.clone();

        test_runtime
            .set_exporter(exporter)
            .run_test(move |ctx| {
                Box::pin(async move {
                    let logs_pdata = OtapPdata::new_default(
                        OtlpProtoBytes::ExportLogsRequest(sent_bytes).into(),
                    )
                    .test_subscribe_to(
                        Interests::ACKS | Interests::NACKS,
                        TestCallData::default().into(),
                        123,
                    );
                    ctx.send_pdata(logs_pdata)
                        .await
                        .expect("Failed to send log message");
                    ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "test complete")
                        .await
                        .expect("Failed to send Shutdown");
                })
            })
            .run_validation(move |mut ctx, result| {
                Box::pin(async move {
                    result.unwrap();
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    let msg = timeout(Duration::from_secs(3), pipeline_completion_rx.recv())
                        .await
                        .expect("timed out waiting for a completion")
                        .expect("completion channel closed");
                    match msg {
                        PipelineCompletionMsg::DeliverNack { nack } => {
                            assert!(
                                !nack.permanent,
                                "a batch refused for a missing token must stay retryable"
                            );
                            assert!(
                                nack.reason.contains("auth unavailable"),
                                "unexpected NACK reason: {}",
                                nack.reason
                            );
                            let (_context, payload) = (*nack.refused).into_parts();
                            let view = payload
                                .encoded_view()
                                .expect("expected encoded refused payload");
                            assert_eq!(view.encoding(), &PdataEncoding::OTLP);
                            assert_eq!(view.signal_type(), SignalType::Logs);
                            assert_eq!(
                                view.bytes(),
                                expected_bytes.as_ref(),
                                "the refused batch must be returned intact so it can be retried"
                            );
                        }
                        PipelineCompletionMsg::DeliverAck { .. } => {
                            panic!("unexpected Ack: no request should have been sent")
                        }
                    }
                })
            });

        _ = shutdown_sender.send("Shutdown");

        assert!(
            receiver.try_recv().is_err(),
            "no export may reach the server while no usable token is cached"
        );
    }

    /// Scenario: the exporter's sink selects composite members and receives a
    /// request whose composite was materialized from a different declaration of
    /// the same name.
    /// Guarantees: the request is permanently nacked with a context propagation
    /// reason and its payload intact, and nothing reaches the server, so a
    /// mismatched context is rejected instead of being sent without its headers.
    #[test]
    fn a_mismatched_context_is_permanently_nacked() {
        let test_runtime = TestRuntime::new();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(32);
        let (shutdown_sender, shutdown_signal) = tokio::sync::oneshot::channel();
        let tokio_rt = Runtime::new().unwrap();

        // The listener stays bound from here on, so no other test can claim its port.
        let tcp_listener = tokio_rt
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("bind test gRPC listener");
        let grpc_endpoint = format!(
            "http://{}",
            tcp_listener.local_addr().expect("listener address")
        );
        let server_task = tokio_rt.spawn(async move {
            Server::builder()
                .add_service(LogsServiceServer::new(LogsServiceMock::new(sender)))
                .serve_with_incoming_shutdown(TcpListenerStream::new(tcp_listener), async {
                    let _ = shutdown_signal.await;
                })
                .await
                .expect("Test gRPC server has failed");
        });

        let node_config = Arc::new(NodeUserConfig::new_exporter_config(OTLP_EXPORTER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let exporter = ExporterWrapper::local(
            OTLPExporter {
                config: Config {
                    tls_reload_interval: None,
                    grpc: GrpcClientSettings {
                        grpc_endpoint,
                        ..Default::default()
                    },
                    max_in_flight: 32,
                    num_connections: default_num_connections(),
                },
                metrics: OtlpGrpcExporterMetrics::register(&pipeline_ctx, None),
                auth_provider: None,
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );
        let exporter = otel_arrow_dfe_engine::testing::exporter::with_node_bindings(
            exporter,
            generated_member_fixture().node_bindings(EXPORTER_NODE),
        );
        let stale_metadata = generated_member_fixture_with_route("stale-route").form_empty();

        let req = ExportLogsServiceRequest {
            resource_logs: vec![Default::default()],
        };
        let mut req_bytes = vec![];
        req.encode(&mut req_bytes).unwrap();
        let sent_bytes = Bytes::from(req_bytes);
        let expected_bytes = sent_bytes.clone();

        test_runtime
            .set_exporter(exporter)
            .run_test(move |ctx| {
                Box::pin(async move {
                    let context = context_without_headers().with_metadata(stale_metadata);
                    let logs_pdata = OtapPdata::new(
                        context,
                        OtlpProtoBytes::ExportLogsRequest(sent_bytes).into(),
                    )
                    .test_subscribe_to(
                        Interests::ACKS | Interests::NACKS,
                        TestCallData::default().into(),
                        123,
                    );
                    ctx.send_pdata(logs_pdata)
                        .await
                        .expect("Failed to send log message");
                    // Shutdown drains the buffered request before it completes.
                    ctx.send_shutdown(Instant::now() + Duration::from_secs(5), "test complete")
                        .await
                        .expect("Failed to send Shutdown");
                })
            })
            .run_validation(move |mut ctx, result| {
                Box::pin(async move {
                    result.unwrap();
                    let mut pipeline_completion_rx =
                        ctx.take_pipeline_completion_receiver().unwrap();
                    let msg = pipeline_completion_rx
                        .recv()
                        .await
                        .expect("completion channel closed");
                    match msg {
                        PipelineCompletionMsg::DeliverNack { nack } => {
                            assert!(nack.permanent, "a context mismatch cannot be retried");
                            assert!(
                                nack.reason.contains("context propagation failed"),
                                "unexpected NACK reason: {}",
                                nack.reason
                            );
                            let (_context, payload) = (*nack.refused).into_parts();
                            let view = payload
                                .encoded_view()
                                .expect("expected encoded refused payload");
                            assert_eq!(view.signal_type(), SignalType::Logs);
                            assert_eq!(view.bytes(), expected_bytes.as_ref());
                        }
                        PipelineCompletionMsg::DeliverAck { .. } => {
                            panic!("unexpected Ack: a mismatched context must not be exported")
                        }
                    }
                })
            });

        _ = shutdown_sender.send("Shutdown");
        tokio_rt.block_on(server_task).expect("server task failed");

        assert!(
            receiver.try_recv().is_err(),
            "a request with a mismatched context must not reach the server"
        );
    }

    /// Scenario: The OTLP gRPC endpoint repeatedly stops and restarts while exporting logs.
    /// Guarantees: The exporter reconnects and reports one terminal outcome per export operation.
    #[test]
    fn test_receiver_not_ready_on_start_and_reconnect() {
        // the purpose of this test is to that the exporter behaves as expected in the face of
        // server that may start and stop asynchronously of the exporter. it ensures the exporter
        // doesn't exit early if it can't make the initial connection, and also that the grpc
        // client will reconnect in the event of a server shutdown

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");

        let tokio_rt = Runtime::new().unwrap();

        let test_runtime = TestRuntime::<OtapPdata>::new();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(OTLP_EXPORTER_URN));

        let node_id = test_node(test_runtime.config().name.clone());
        let (pipeline_ctx, _telemetry_registry_handle) =
            test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        let mut exporter = ExporterWrapper::local(
            OTLPExporter {
                config: Config {
                    tls_reload_interval: None,
                    grpc: GrpcClientSettings {
                        grpc_endpoint: grpc_endpoint.clone(),
                        connect_timeout: Duration::from_millis(500),
                        ..Default::default()
                    },
                    max_in_flight: 32,
                    num_connections: default_num_connections(),
                },
                metrics: OtlpGrpcExporterMetrics::register(&pipeline_ctx, None),
                auth_provider: None,
            },
            node_id.clone(),
            node_config,
            test_runtime.config(),
        );

        let control_sender = exporter.control_sender();
        let (pdata_tx, pdata_rx) = create_not_send_channel::<OtapPdata>(1);
        let pdata_tx = Sender::Local(LocalSender::mpsc(pdata_tx));
        let pdata_rx = Receiver::Local(LocalReceiver::mpsc(pdata_rx));
        let (runtime_ctrl_msg_tx, _runtime_ctrl_msg_rx) = runtime_ctrl_msg_channel(2);
        let (pipeline_completion_msg_tx, pipeline_completion_msg_rx) =
            pipeline_completion_msg_channel(2);
        exporter
            .set_pdata_receiver(node_id.clone(), pdata_rx)
            .expect("Failed to set PData Receiver");

        // channels for coordinating the test
        let (server_startup_sender, mut server_startup_receiver) = tokio::sync::mpsc::channel(1);
        let (server_start_ack_sender, server_start_ack_receiver) = tokio::sync::mpsc::channel(1);
        let (shutdown_sender1, shutdown_signal1) = tokio::sync::oneshot::channel();
        let (shutdown_sender2, shutdown_signal2) = tokio::sync::oneshot::channel();
        let (server_shutdown_ack_sender, server_shutdown_ack_receiver) =
            tokio::sync::mpsc::channel(1);
        let (req_sender, req_receiver) = tokio::sync::mpsc::channel(32);

        async fn start_exporter(
            exporter: ExporterWrapper<OtapPdata>,
            runtime_ctrl_msg_tx: RuntimeCtrlMsgSender<OtapPdata>,
            pipeline_completion_msg_tx: PipelineCompletionMsgSender<OtapPdata>,
            metrics_reporter: MetricsReporter,
        ) -> Result<(), Error> {
            exporter
                .start(
                    runtime_ctrl_msg_tx,
                    pipeline_completion_msg_tx,
                    metrics_reporter,
                    Interests::empty(),
                    otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                )
                .await
                .map(|_| ())
        }

        async fn drive_test(
            server_startup_sender: tokio::sync::mpsc::Sender<bool>,
            mut server_startup_ack_receiver: tokio::sync::mpsc::Receiver<bool>,
            mut server_shutdown_ack_receiver: tokio::sync::mpsc::Receiver<bool>,
            server_shutdown_signal1: tokio::sync::oneshot::Sender<bool>,
            server_shutdown_signal2: tokio::sync::oneshot::Sender<bool>,
            pdata_tx: Sender<OtapPdata>,
            control_sender: Sender<NodeControlMsg<OtapPdata>>,
            mut pipeline_completion_msg_rx: otel_arrow_dfe_engine::control::PipelineCompletionMsgReceiver<
                OtapPdata,
            >,
            mut req_receiver: tokio::sync::mpsc::Receiver<OTLPData>,
            metrics_receiver: flume::Receiver<MetricSetSnapshot>,
            metrics_reporter: MetricsReporter,
        ) -> Result<(), Error> {
            // pdata
            let req = ExportLogsServiceRequest::default();
            let mut req_bytes = vec![];
            req.encode(&mut req_bytes).unwrap();

            // send a request while the server isn't running and check how we handle it
            let pdata = OtapPdata::new_default(OtapPayload::from(
                OtlpProtoBytes::ExportLogsRequest(req_bytes.clone().into()),
            ))
            .test_subscribe_to(
                Interests::ACKS | Interests::NACKS,
                TestCallData::default().into(),
                123,
            );
            pdata_tx.send(pdata).await.unwrap();
            // Wait for NACK since server is down
            wait_for_ack_or_nack(
                &mut pipeline_completion_msg_rx,
                false,
                123,
                "when server is down",
            )
            .await
            .expect("Expected Nack when server down");

            // wait a bit before starting the server. This will ensure the exporter no-longer exits
            // when start is called if the endpoint can't be reached
            tokio::time::sleep(Duration::from_millis(100)).await;
            server_startup_sender.send(true).await.unwrap();
            _ = server_startup_ack_receiver.recv().await.unwrap();

            // send a pdata
            let pdata = OtapPdata::new_default(OtapPayload::from(
                OtlpProtoBytes::ExportLogsRequest(req_bytes.clone().into()),
            ))
            .test_subscribe_to(
                Interests::ACKS | Interests::NACKS,
                TestCallData::default().into(),
                123,
            );
            pdata_tx.send(pdata).await.unwrap();
            // ensure server got request
            _ = req_receiver.recv().await.unwrap();
            // Wait for ACK since server is up
            wait_for_ack_or_nack(
                &mut pipeline_completion_msg_rx,
                true,
                123,
                "when server is up",
            )
            .await
            .expect("Expected Ack when server up");

            // stop the server
            server_shutdown_signal1.send(true).unwrap();
            _ = server_shutdown_ack_receiver.recv().await.unwrap();

            // send a request while the server isn't running and check that we still handle it correctly
            let pdata = OtapPdata::new_default(OtapPayload::from(
                OtlpProtoBytes::ExportLogsRequest(req_bytes.clone().into()),
            ))
            .test_subscribe_to(
                Interests::ACKS | Interests::NACKS,
                TestCallData::default().into(),
                123,
            );
            pdata_tx.send(pdata).await.unwrap();
            // Wait for NACK since server is down again
            wait_for_ack_or_nack(
                &mut pipeline_completion_msg_rx,
                false,
                123,
                "when server is down again",
            )
            .await
            .expect("Expected Nack when server down again");

            // restart the server
            server_startup_sender.send(true).await.unwrap();
            _ = server_startup_ack_receiver.recv().await.unwrap();

            // send another pdata. This ensures the client can reconnect after it was shut down
            let pdata = OtapPdata::new_default(OtapPayload::from(
                OtlpProtoBytes::ExportLogsRequest(req_bytes.clone().into()),
            ))
            .test_subscribe_to(
                Interests::ACKS | Interests::NACKS,
                TestCallData::default().into(),
                123,
            );
            pdata_tx.send(pdata).await.unwrap();
            _ = req_receiver.recv().await.unwrap();
            // Wait for ACK after reconnect
            wait_for_ack_or_nack(
                &mut pipeline_completion_msg_rx,
                true,
                123,
                "after reconnect",
            )
            .await
            .expect("Expected Ack after reconnect");

            // check the metrics:
            control_sender
                .send(NodeControlMsg::CollectTelemetry {
                    metrics_reporter: metrics_reporter.clone(),
                })
                .await
                .unwrap();
            let mut logs_exported_count = 0;
            let mut logs_failed_count = 0;
            for _ in 0..2 {
                let metrics = metrics_receiver.recv_async().await.unwrap();
                if metrics.descriptor().name == "exporter.attempted"
                    && metrics.measurement_attribute_value("signal") == Some("logs")
                {
                    match metrics.measurement_attribute_value("outcome") {
                        Some("success") => {
                            logs_exported_count = metrics.get_metrics()[0].to_u64_lossy();
                        }
                        Some("failure") => {
                            logs_failed_count = metrics.get_metrics()[0].to_u64_lossy();
                        }
                        _ => {}
                    }
                }
            }
            assert_eq!(logs_exported_count, 2);
            assert_eq!(logs_failed_count, 2);

            control_sender
                .send(NodeControlMsg::Shutdown {
                    deadline: Instant::now() + Duration::from_millis(10),
                    reason: "shutting down".into(),
                })
                .await
                .unwrap();

            server_shutdown_signal2.send(true).unwrap();

            Ok(())
        }

        async fn run_server(
            listening_addr: String,
            startup_ack_sender: tokio::sync::mpsc::Sender<bool>,
            shutdown_signal: tokio::sync::oneshot::Receiver<bool>,
            req_sender: tokio::sync::mpsc::Sender<OTLPData>,
        ) {
            let listening_addr: SocketAddr = listening_addr.to_string().parse().unwrap();
            let tcp_listener = TcpListener::bind(listening_addr).await.unwrap();
            let tcp_stream = TcpListenerStream::new(tcp_listener);

            let logs_service = LogsServiceServer::new(LogsServiceMock::new(req_sender));

            Server::builder()
                .add_service(logs_service)
                .serve_with_incoming_shutdown(tcp_stream, async {
                    startup_ack_sender.send(true).await.unwrap();
                    let _ = shutdown_signal.await;
                })
                .await
                .expect("uh oh server failed");
        }

        let server_handle = tokio_rt.spawn(async move {
            // start the server when the signal is received
            let listening_addr = format!("{grpc_addr}:{grpc_port}");
            _ = server_startup_receiver.recv().await.unwrap();
            run_server(
                listening_addr.clone(),
                server_start_ack_sender.clone(),
                shutdown_signal1,
                req_sender.clone(),
            )
            .await;

            // ack server shutdown for first time
            server_shutdown_ack_sender.send(true).await.unwrap();

            // when the server shuts down, wait until it should restart & restart it
            _ = server_startup_receiver.recv().await.unwrap();
            run_server(
                listening_addr.clone(),
                server_start_ack_sender.clone(),
                shutdown_signal2,
                req_sender.clone(),
            )
            .await;
        });

        let (metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(3);

        let (exporter_result, test_drive_result) = tokio_rt.block_on(async move {
            tokio::join!(
                start_exporter(
                    exporter,
                    runtime_ctrl_msg_tx,
                    pipeline_completion_msg_tx,
                    metrics_reporter.clone(),
                ),
                drive_test(
                    server_startup_sender,
                    server_start_ack_receiver,
                    server_shutdown_ack_receiver,
                    shutdown_sender1,
                    shutdown_sender2,
                    pdata_tx,
                    control_sender,
                    pipeline_completion_msg_rx,
                    req_receiver,
                    metrics_rx,
                    metrics_reporter
                )
            )
        });

        // assert no error
        exporter_result.unwrap();
        test_drive_result.unwrap();

        tokio_rt
            .block_on(server_handle)
            .expect("server shutdown success");
    }

    /// Helper builds a [`tonic::Status`] with the given code, no details.
    fn status_with_code(code: Code) -> tonic::Status {
        tonic::Status::new(code, "test error")
    }

    /// Scenario: A dispatched OTLP gRPC request returns either success or a backend status error.
    /// Guarantees: Only the RPC error produces a diagnostic type, independently of notification delivery.
    #[test]
    fn export_error_type_is_derived_from_the_rpc_result() {
        assert_eq!(export_error_type(&Ok(())), None);
        let status = status_with_code(Code::Unavailable);
        assert_eq!(
            export_error_type(&Err((
                OtlpGrpcExporterErrorType::from_status(&status),
                status,
            ))),
            Some(OtlpGrpcExporterErrorType::Unavailable)
        );
    }

    /// Helper builds a [`tonic::Status`] carrying a `RetryInfo` in its
    /// `grpc-status-details-bin` trailer, as a real server would.
    fn status_with_retry_info(code: Code) -> tonic::Status {
        let retry_info = RetryInfo {
            retry_delay: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
        };
        let mut retry_info_bytes = Vec::new();
        retry_info
            .encode(&mut retry_info_bytes)
            .expect("encode RetryInfo");

        let any = prost_types::Any {
            type_url: RETRY_INFO_TYPE_URL.to_string(),
            value: retry_info_bytes,
        };
        let rpc_status = RpcStatus {
            code: code as i32,
            message: "resource exhausted".to_string(),
            details: vec![any],
        };
        let mut detail_bytes = Vec::new();
        rpc_status
            .encode(&mut detail_bytes)
            .expect("encode RpcStatus");

        tonic::Status::with_details(code, "resource exhausted", detail_bytes.into())
    }

    #[test]
    fn test_retryable_grpc_codes() {
        // These codes MUST be retryable per the OTLP spec table, plus
        // RESOURCE_EXHAUSTED (advisory RetryInfo) and UNKNOWN (client-side
        // readiness/transport failures).
        let retryable_codes = [
            Code::Cancelled,
            Code::DeadlineExceeded,
            Code::Aborted,
            Code::OutOfRange,
            Code::Unavailable,
            Code::DataLoss,
            Code::ResourceExhausted,
            Code::Unknown,
        ];

        for code in retryable_codes {
            let status = status_with_code(code);
            assert!(
                is_retryable_grpc_status(&status),
                "expected code {code:?} to be retryable"
            );
        }
    }

    #[test]
    fn test_non_retryable_grpc_codes() {
        // These codes MUST NOT be retryable per the OTLP spec table.
        let non_retryable_codes = [
            Code::InvalidArgument,
            Code::NotFound,
            Code::AlreadyExists,
            Code::PermissionDenied,
            Code::Unauthenticated,
            Code::FailedPrecondition,
            Code::Unimplemented,
            Code::Internal,
        ];

        for code in non_retryable_codes {
            let status = status_with_code(code);
            assert!(
                !is_retryable_grpc_status(&status),
                "expected code {code:?} to be non-retryable"
            );
        }
    }

    #[test]
    fn test_resource_exhausted_is_retryable_without_retry_info() {
        // RESOURCE_EXHAUSTED is always retryable; the RetryInfo detail is only
        // advisory, so its absence must not make the failure permanent.
        let status = status_with_code(Code::ResourceExhausted);
        assert!(
            retry_after(&status).is_none(),
            "status carries no RetryInfo detail"
        );
        assert!(
            is_retryable_grpc_status(&status),
            "RESOURCE_EXHAUSTED without RetryInfo should still be retryable"
        );
    }

    #[test]
    fn test_resource_exhausted_is_retryable_with_retry_info() {
        let status = status_with_retry_info(Code::ResourceExhausted);
        assert_eq!(
            retry_after(&status),
            Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
            "status carries a RetryInfo detail with the expected delay"
        );
        assert!(
            is_retryable_grpc_status(&status),
            "RESOURCE_EXHAUSTED with RetryInfo should be retryable"
        );
    }

    #[test]
    fn test_retry_after_none_for_empty_details() {
        // Details bytes present but contain an RpcStatus with no Any entries.
        let rpc_status = RpcStatus {
            code: Code::ResourceExhausted as i32,
            message: "exhausted".to_string(),
            details: vec![],
        };
        let mut detail_bytes = Vec::new();
        rpc_status
            .encode(&mut detail_bytes)
            .expect("encode RpcStatus");

        let status =
            tonic::Status::with_details(Code::ResourceExhausted, "exhausted", detail_bytes.into());
        assert!(
            retry_after(&status).is_none(),
            "empty details should not report a RetryInfo hint"
        );
    }

    #[test]
    fn test_retry_after_none_for_non_retry_info_detail() {
        use prost::Message;

        // Details bytes contain an Any with a different type URL.
        let any = prost_types::Any {
            type_url: "type.googleapis.com/google.rpc.BadRequest".to_string(),
            value: vec![],
        };
        let rpc_status = RpcStatus {
            code: Code::ResourceExhausted as i32,
            message: "exhausted".to_string(),
            details: vec![any],
        };
        let mut detail_bytes = Vec::new();
        rpc_status
            .encode(&mut detail_bytes)
            .expect("encode RpcStatus");

        let status =
            tonic::Status::with_details(Code::ResourceExhausted, "exhausted", detail_bytes.into());
        assert!(
            retry_after(&status).is_none(),
            "a non-RetryInfo detail should not report a RetryInfo hint"
        );
    }

    #[test]
    fn test_retry_after_none_for_malformed_details() {
        // Feed garbage bytes as details - should not crash, should report no hint.
        let status = tonic::Status::with_details(
            Code::ResourceExhausted,
            "exhausted",
            Bytes::from_static(b"not valid protobuf"),
        );
        assert!(
            retry_after(&status).is_none(),
            "malformed details should not report a RetryInfo hint"
        );
    }

    #[test]
    fn test_ok_code_is_not_retryable() {
        let status = status_with_code(Code::Ok);
        assert!(
            !is_retryable_grpc_status(&status),
            "OK should not be retryable"
        );
    }

    #[test]
    fn test_format_retry_delay() {
        assert_eq!(
            format_retry_delay(&prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
            "5000ms"
        );
        assert_eq!(
            format_retry_delay(&prost_types::Duration {
                seconds: 0,
                nanos: 250_000_000,
            }),
            "250ms"
        );
        assert_eq!(
            format_retry_delay(&prost_types::Duration {
                seconds: 1,
                nanos: 500_000_000,
            }),
            "1500ms"
        );
    }

    /// A mock `LogsService` that always returns the configured gRPC error.
    struct ErrorLogsServiceMock {
        code: Code,
        message: String,
        /// Optional serialized `google.rpc.Status` details bytes for
        /// `grpc-status-details-bin`.
        detail_bytes: Option<Bytes>,
    }

    #[tonic::async_trait]
    impl otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::logs_service_server::LogsService
        for ErrorLogsServiceMock
    {
        async fn export(
            &self,
            _request: tonic::Request<ExportLogsServiceRequest>,
        ) -> Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> {
            if let Some(details) = &self.detail_bytes {
                Err(tonic::Status::with_details(
                    self.code,
                    &self.message,
                    details.clone(),
                ))
            } else {
                Err(tonic::Status::new(self.code, &self.message))
            }
        }
    }

    /// Runs an integration test that sends a logs payload to the gRPC exporter
    /// backed by a mock server returning the given status code. Returns the
    /// `NackMsg.permanent` value observed.
    fn run_grpc_error_status_test(code: Code, detail_bytes: Option<Bytes>) -> bool {
        run_grpc_error_status_test_with_provider(code, detail_bytes, None)
    }

    /// As [`run_grpc_error_status_test`], but with an optional bound auth
    /// provider, so a status code whose classification depends on whether the
    /// credential is refreshable can be exercised both ways.
    fn run_grpc_error_status_test_with_provider(
        code: Code,
        detail_bytes: Option<Bytes>,
        auth_provider: Option<MockHttpClientAuthProvider>,
    ) -> bool {
        let mock_service = ErrorLogsServiceMock {
            code,
            message: format!("mock error: {code:?}"),
            detail_bytes,
        };
        match run_logs_export_test(mock_service, auth_provider) {
            ExportOutcome::Nack { permanent, .. } => permanent,
            ExportOutcome::Ack => panic!("expected NACK but got ACK"),
        }
    }

    /// The Ack or Nack the exporter delivered for one logs payload.
    enum ExportOutcome {
        Ack,
        Nack { permanent: bool, reason: String },
    }

    /// A mock `LogsService` that accepts every request and answers with the
    /// configured partial-success field.
    struct PartialSuccessLogsServiceMock {
        partial_success: Option<
            otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::ExportLogsPartialSuccess,
        >,
    }

    #[tonic::async_trait]
    impl otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::logs_service_server::LogsService
        for PartialSuccessLogsServiceMock
    {
        async fn export(
            &self,
            _request: tonic::Request<ExportLogsServiceRequest>,
        ) -> Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> {
            Ok(tonic::Response::new(ExportLogsServiceResponse {
                partial_success: self.partial_success.clone(),
            }))
        }
    }

    /// Sends one logs payload through the gRPC exporter to a mock server running
    /// `mock_service`, and returns the Ack or Nack the exporter delivered.
    fn run_logs_export_test<S>(
        mock_service: S,
        auth_provider: Option<MockHttpClientAuthProvider>,
    ) -> ExportOutcome
    where
        S: otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::logs_service_server::LogsService,
    {
        use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::logs_service_server::LogsServiceServer;

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");

        let tokio_rt = Runtime::new().unwrap();

        let test_runtime = TestRuntime::<OtapPdata>::new();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(OTLP_EXPORTER_URN));

        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
        let node_id = test_node(test_runtime.config().name.clone());
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let auth_provider = auth_provider.map(|provider| {
            let a: Box<dyn HttpClientAuthProvider> = Box::new(provider);
            a
        });
        let mut exporter = ExporterWrapper::local(
            OTLPExporter {
                config: Config {
                    tls_reload_interval: None,
                    grpc: GrpcClientSettings {
                        grpc_endpoint: grpc_endpoint.clone(),
                        connect_timeout: Duration::from_millis(500),
                        ..Default::default()
                    },
                    max_in_flight: 1,
                    num_connections: default_num_connections(),
                },
                metrics: OtlpGrpcExporterMetrics::register(&pipeline_ctx, None),
                auth_provider,
            },
            node_id.clone(),
            node_config,
            test_runtime.config(),
        );

        let control_sender = exporter.control_sender();
        let (pdata_tx, pdata_rx) = create_not_send_channel::<OtapPdata>(1);
        let pdata_tx = Sender::Local(LocalSender::mpsc(pdata_tx));
        let pdata_rx = Receiver::Local(LocalReceiver::mpsc(pdata_rx));
        let (runtime_ctrl_msg_tx, _runtime_ctrl_msg_rx) = runtime_ctrl_msg_channel(2);
        let (pipeline_completion_msg_tx, pipeline_completion_msg_rx) =
            pipeline_completion_msg_channel(2);
        exporter
            .set_pdata_receiver(node_id.clone(), pdata_rx)
            .expect("Failed to set PData Receiver");

        let (metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(1);
        let _ = metrics_rx; // not inspected in this test

        // Start the mock server. The listener is bound before the exporter
        // sends anything, so the first export always finds the server.
        let listening_addr: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();
        let tcp_listener = tokio_rt
            .block_on(TcpListener::bind(listening_addr))
            .expect("failed to bind mock server");
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let server_handle = tokio_rt.spawn(async move {
            let tcp_stream = TcpListenerStream::new(tcp_listener);
            Server::builder()
                .add_service(LogsServiceServer::new(mock_service))
                .serve_with_incoming_shutdown(tcp_stream, async {
                    let _ = shutdown_rx.await;
                })
                .await
                .expect("server failed");
        });

        async fn start_exporter(
            exporter: ExporterWrapper<OtapPdata>,
            runtime_ctrl_msg_tx: RuntimeCtrlMsgSender<OtapPdata>,
            pipeline_completion_msg_tx: PipelineCompletionMsgSender<OtapPdata>,
            metrics_reporter: MetricsReporter,
        ) -> Result<(), Error> {
            exporter
                .start(
                    runtime_ctrl_msg_tx,
                    pipeline_completion_msg_tx,
                    metrics_reporter,
                    Interests::empty(),
                    otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                )
                .await
                .map(|_| ())
        }

        async fn drive_test(
            pdata_tx: Sender<OtapPdata>,
            control_sender: Sender<NodeControlMsg<OtapPdata>>,
            mut pipeline_completion_msg_rx: otel_arrow_dfe_engine::control::PipelineCompletionMsgReceiver<
                OtapPdata,
            >,
            shutdown_tx: tokio::sync::oneshot::Sender<()>,
        ) -> ExportOutcome {
            use prost::Message;

            // Send a logs payload.
            let req = ExportLogsServiceRequest::default();
            let mut req_bytes = vec![];
            req.encode(&mut req_bytes).unwrap();
            let pdata = OtapPdata::new_default(OtapPayload::from(
                OtlpProtoBytes::ExportLogsRequest(Bytes::from(req_bytes)),
            ))
            .test_subscribe_to(
                Interests::ACKS | Interests::NACKS,
                TestCallData::default().into(),
                123,
            );
            pdata_tx.send(pdata).await.unwrap();

            // Wait for the Ack or Nack.
            let outcome = timeout(Duration::from_secs(5), async {
                match pipeline_completion_msg_rx.recv().await {
                    Ok(PipelineCompletionMsg::DeliverNack { nack }) => ExportOutcome::Nack {
                        permanent: nack.permanent,
                        reason: nack.reason.clone(),
                    },
                    Ok(PipelineCompletionMsg::DeliverAck { .. }) => ExportOutcome::Ack,
                    Err(_) => panic!("pipeline completion channel closed"),
                }
            })
            .await
            .expect("timed out waiting for Ack or Nack");

            // Shut everything down.
            control_sender
                .send(NodeControlMsg::Shutdown {
                    deadline: Instant::now() + Duration::from_millis(100),
                    reason: "test done".into(),
                })
                .await
                .unwrap();
            shutdown_tx.send(()).unwrap();

            outcome
        }

        let (_, outcome) = tokio_rt.block_on(async move {
            tokio::join!(
                start_exporter(
                    exporter,
                    runtime_ctrl_msg_tx,
                    pipeline_completion_msg_tx,
                    metrics_reporter,
                ),
                drive_test(
                    pdata_tx,
                    control_sender,
                    pipeline_completion_msg_rx,
                    shutdown_tx,
                )
            )
        });

        tokio_rt.block_on(server_handle).expect("server join");
        outcome
    }

    fn logs_response(
        partial: Option<(i64, &str)>,
    ) -> Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> {
        use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::ExportLogsPartialSuccess;
        Ok(tonic::Response::new(ExportLogsServiceResponse {
            partial_success: partial.map(|(rejected, message)| ExportLogsPartialSuccess {
                rejected_log_records: rejected,
                error_message: message.into(),
            }),
        }))
    }

    fn metrics_response(
        partial: Option<(i64, &str)>,
    ) -> Result<tonic::Response<ExportMetricsServiceResponse>, tonic::Status> {
        use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsPartialSuccess;
        Ok(tonic::Response::new(ExportMetricsServiceResponse {
            partial_success: partial.map(|(rejected, message)| ExportMetricsPartialSuccess {
                rejected_data_points: rejected,
                error_message: message.into(),
            }),
        }))
    }

    fn traces_response(
        partial: Option<(i64, &str)>,
    ) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
        use otel_arrow_dfe_pdata::proto::opentelemetry::collector::trace::v1::ExportTracePartialSuccess;
        Ok(tonic::Response::new(ExportTraceServiceResponse {
            partial_success: partial.map(|(rejected, message)| ExportTracePartialSuccess {
                rejected_spans: rejected,
                error_message: message.into(),
            }),
        }))
    }

    /// Asserts that `outcome` is a partial rejection whose status carries the
    /// server message and the rejected count.
    fn assert_partial_rejection(outcome: Result<(), GrpcAttemptError>, expected_message: &str) {
        match outcome {
            Err((error_type, status)) => {
                assert_eq!(error_type, OtlpGrpcExporterErrorType::PartialRejection);
                assert!(error_type.is_refusal());
                assert_eq!(status.message(), expected_message);
            }
            Ok(()) => panic!("a partial rejection must not be reported as success"),
        }
    }

    /// Scenario: logs, metrics, and traces return successful responses with
    /// nonzero rejected-item counts and server messages.
    /// Guarantees: each signal produces a partial rejection using its own
    /// rejected-count field and preserves the server message.
    #[test]
    fn export_outcome_reports_rejected_items_as_partial_rejection() {
        assert_partial_rejection(
            export_outcome(logs_response(Some((3, "bad logs")))),
            "bad logs (3 rejected)",
        );
        assert_partial_rejection(
            export_outcome(metrics_response(Some((5, "bad points")))),
            "bad points (5 rejected)",
        );
        assert_partial_rejection(
            export_outcome(traces_response(Some((7, "bad spans")))),
            "bad spans (7 rejected)",
        );
    }

    /// Scenario: logs, metrics, and traces return successful responses that
    /// either omit the partial-success field or report zero rejected items.
    /// Guarantees: each response is classified as a full success.
    #[test]
    fn export_outcome_treats_zero_or_absent_rejections_as_success() {
        assert!(export_outcome(logs_response(None)).is_ok());
        assert!(export_outcome(metrics_response(None)).is_ok());
        assert!(export_outcome(traces_response(None)).is_ok());
        assert!(export_outcome(logs_response(Some((0, "warning")))).is_ok());
        assert!(export_outcome(metrics_response(Some((0, "warning")))).is_ok());
        assert!(export_outcome(traces_response(Some((0, "warning")))).is_ok());
    }

    /// Scenario: the export call fails with an `UNAVAILABLE` status.
    /// Guarantees: the failure keeps its status-based error type and status
    /// code, rather than being treated as a partial rejection.
    #[test]
    fn export_outcome_classifies_failed_calls_by_status() {
        let result: Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> =
            Err(tonic::Status::unavailable("down"));
        match export_outcome(result) {
            Err((error_type, status)) => {
                assert_eq!(error_type, OtlpGrpcExporterErrorType::Unavailable);
                assert_eq!(status.code(), Code::Unavailable);
            }
            Ok(()) => panic!("a failed call must not be reported as success"),
        }
    }

    /// Scenario: a mock logs backend accepts the export but reports two
    /// rejected log records with a server message.
    /// Guarantees: the exporter does not acknowledge the request. It sends a
    /// permanent NACK, because OTLP forbids retrying partial success, and the
    /// reason carries the server message and the rejected count.
    #[test]
    fn test_partial_rejection_produces_permanent_nack() {
        use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::ExportLogsPartialSuccess;
        let mock_service = PartialSuccessLogsServiceMock {
            partial_success: Some(ExportLogsPartialSuccess {
                rejected_log_records: 2,
                error_message: "invalid attributes".into(),
            }),
        };
        match run_logs_export_test(mock_service, None) {
            ExportOutcome::Nack { permanent, reason } => {
                assert!(permanent, "a partial rejection must not be retried");
                assert!(
                    reason.contains("invalid attributes (2 rejected)"),
                    "unexpected NACK reason: {reason}"
                );
            }
            ExportOutcome::Ack => panic!("a partial rejection must not be acknowledged"),
        }
    }

    /// Scenario: a mock logs backend accepts the export and returns a
    /// partial-success field with zero rejected items and a warning message.
    /// Guarantees: the exporter acknowledges the request.
    #[test]
    fn test_zero_rejected_partial_success_is_acked() {
        use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::ExportLogsPartialSuccess;
        let mock_service = PartialSuccessLogsServiceMock {
            partial_success: Some(ExportLogsPartialSuccess {
                rejected_log_records: 0,
                error_message: "deprecated field".into(),
            }),
        };
        assert!(matches!(
            run_logs_export_test(mock_service, None),
            ExportOutcome::Ack
        ));
    }

    #[test]
    fn test_unavailable_produces_non_permanent_nack() {
        let permanent = run_grpc_error_status_test(Code::Unavailable, None);
        assert!(
            !permanent,
            "UNAVAILABLE should produce a non-permanent (retryable) NACK"
        );
    }

    #[test]
    fn test_invalid_argument_produces_permanent_nack() {
        let permanent = run_grpc_error_status_test(Code::InvalidArgument, None);
        assert!(
            permanent,
            "INVALID_ARGUMENT should produce a permanent NACK"
        );
    }

    #[test]
    fn test_internal_produces_permanent_nack() {
        let permanent = run_grpc_error_status_test(Code::Internal, None);
        assert!(permanent, "INTERNAL should produce a permanent NACK");
    }

    #[test]
    fn test_cancelled_produces_non_permanent_nack() {
        let permanent = run_grpc_error_status_test(Code::Cancelled, None);
        assert!(
            !permanent,
            "CANCELLED should produce a non-permanent (retryable) NACK"
        );
    }

    #[test]
    fn test_resource_exhausted_without_retry_info_produces_non_permanent_nack() {
        let permanent = run_grpc_error_status_test(Code::ResourceExhausted, None);
        assert!(
            !permanent,
            "RESOURCE_EXHAUSTED without RetryInfo should still produce a non-permanent (retryable) NACK"
        );
    }

    #[test]
    fn test_resource_exhausted_with_retry_info_produces_non_permanent_nack() {
        let retry_info = RetryInfo {
            retry_delay: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
        };
        let mut retry_info_bytes = Vec::new();
        retry_info
            .encode(&mut retry_info_bytes)
            .expect("encode RetryInfo");

        let any = prost_types::Any {
            type_url: RETRY_INFO_TYPE_URL.to_string(),
            value: retry_info_bytes,
        };
        let rpc_status = RpcStatus {
            code: Code::ResourceExhausted as i32,
            message: "resource exhausted".to_string(),
            details: vec![any],
        };
        let mut detail_bytes = Vec::new();
        rpc_status
            .encode(&mut detail_bytes)
            .expect("encode RpcStatus");

        let permanent =
            run_grpc_error_status_test(Code::ResourceExhausted, Some(detail_bytes.into()));
        assert!(
            !permanent,
            "RESOURCE_EXHAUSTED with RetryInfo should produce a non-permanent (retryable) NACK"
        );
    }

    /// Scenario: the server rejects an export with `UNAUTHENTICATED` while no
    /// auth provider is bound, so the credential is static config.
    /// Guarantees: the NACK is permanent, because no refresh can occur and
    /// retrying would replay the same rejected credential forever.
    #[test]
    fn unauthenticated_without_a_bound_provider_produces_permanent_nack() {
        let permanent = run_grpc_error_status_test(Code::Unauthenticated, None);
        assert!(
            permanent,
            "UNAUTHENTICATED with a static credential should produce a permanent NACK"
        );
    }

    /// Scenario: the server rejects an export with `UNAUTHENTICATED` while an
    /// auth provider is bound and has published an auth.
    /// Guarantees: the auth generation stamped into the request metadata
    /// survives all the way to the completion, so the failure is classified as
    /// refreshable and the batch is NACK'd retryably instead of being dropped
    /// because an auth lapsed or a refresh raced.
    #[test]
    fn unauthenticated_with_a_bound_provider_produces_retryable_nack() {
        let permanent = run_grpc_error_status_test_with_provider(
            Code::Unauthenticated,
            None,
            Some(MockHttpClientAuthProvider::new(
                header::AUTHORIZATION,
                vec![("Bearer provider-token".into(), None)],
            )),
        );
        assert!(
            !permanent,
            "UNAUTHENTICATED with a refreshable token should produce a retryable NACK"
        );
    }

    fn finalize_unauthenticated_generation(
        runtime: &Runtime,
        metrics: &mut OtlpGrpcExporterMetrics,
        effect_handler: &EffectHandler<OtapPdata>,
        auth_generation: u64,
    ) -> Option<u64> {
        let channel = runtime
            .block_on(async { Channel::from_static("http://127.0.0.1:4317").connect_lazy() });
        let client = PooledSignalClient {
            generation: 0,
            client: SignalClient::Logs(LogsServiceClient::new(channel)),
        };
        let attempt = runtime.block_on(metrics.boundary.attempt(SignalType::Logs).run(
            async |attempt| {
                Err(attempt.refused((
                    (
                        OtlpGrpcExporterErrorType::Authentication,
                        tonic::Status::unauthenticated("token rejected"),
                    ),
                    client,
                )))
            },
        ));
        let completed = CompletedExport {
            attempt,
            delivery: OtapPdata::new_default(
                OtlpProtoBytes::ExportLogsRequest(Bytes::new()).into(),
            )
            .into_delivery(),
            signal_type: SignalType::Logs,
            auth_generation: Some(auth_generation),
        };

        runtime
            .block_on(finalize_completed_export(
                completed,
                effect_handler,
                metrics,
            ))
            .1
    }

    fn rejection_test_context() -> (
        Runtime,
        OtlpGrpcExporterMetrics,
        EffectHandler<OtapPdata>,
        Option<Box<dyn HttpClientAuthProvider>>,
    ) {
        let runtime = Runtime::new().unwrap();
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        let metrics = OtlpGrpcExporterMetrics::register(&pipeline_ctx, None);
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

    /// Scenario: the backend rejects the currently cached auth generation, then
    /// the provider publishes a replacement.
    /// Guarantees: finalization invalidates the rejected auth and the later
    /// publication restores readiness with a new generation.
    #[test]
    fn unauthenticated_generation_recovers_after_provider_refresh() {
        let (runtime, mut metrics, effect_handler, mut auth) = rejection_test_context();
        runtime.block_on(poll_fn(|cx| {
            auth.as_mut().unwrap().poll_refresh(cx, &GRPC_AUTH_EVENTS)
        }));
        let rejected_generation = auth.as_ref().unwrap().header().unwrap().2;

        let rejected_generation = finalize_unauthenticated_generation(
            &runtime,
            &mut metrics,
            &effect_handler,
            rejected_generation,
        );
        apply_auth_rejection(&mut auth, rejected_generation);
        assert!(!auth.as_ref().unwrap().is_ready());

        runtime.block_on(poll_fn(|cx| {
            auth.as_mut().unwrap().poll_refresh(cx, &GRPC_AUTH_EVENTS)
        }));
        let (_, value, generation) = auth.as_ref().unwrap().header().unwrap();
        assert_eq!(value, "Bearer replacement");
        assert_eq!(generation, 2);
    }

    /// Scenario: a replacement auth is cached while an older request is in
    /// flight, then that request completes with `UNAUTHENTICATED`.
    /// Guarantees: applying the stale rejected generation leaves the replacement
    /// cached and ready for subsequent exports.
    #[test]
    fn stale_unauthenticated_generation_keeps_newer_auth() {
        let (runtime, mut metrics, effect_handler, mut auth) = rejection_test_context();
        runtime.block_on(poll_fn(|cx| {
            auth.as_mut().unwrap().poll_refresh(cx, &GRPC_AUTH_EVENTS)
        }));
        let rejected_generation = auth.as_ref().unwrap().header().unwrap().2;

        let rejected_generation = finalize_unauthenticated_generation(
            &runtime,
            &mut metrics,
            &effect_handler,
            rejected_generation,
        );
        runtime.block_on(poll_fn(|cx| {
            auth.as_mut().unwrap().poll_refresh(cx, &GRPC_AUTH_EVENTS)
        }));
        apply_auth_rejection(&mut auth, rejected_generation);

        assert!(auth.as_ref().unwrap().is_ready());
        let (_, value, generation) = auth.as_ref().unwrap().header().unwrap();
        assert_eq!(value, "Bearer replacement");
        assert_eq!(generation, 2);
    }

    // ---- build_grpc_metadata unit tests ----------------------------------------

    /// Helper: Builds request metadata for a context that matches the exporter's propagation.
    fn grpc_metadata(
        effect_handler: &EffectHandler<OtapPdata>,
        context: &Context,
        static_metadata: Option<&MetadataMap>,
        auth_header: Option<(HeaderName, HeaderValue)>,
    ) -> Option<MetadataMap> {
        build_grpc_metadata(effect_handler, context, static_metadata, auth_header)
            .expect("context matches the propagation binding")
    }

    /// Exporter node id in propagation fixtures.
    const EXPORTER_NODE: &str = "exporter";

    /// Helper: Creates an [`EffectHandler`] without a propagation binding.
    fn make_effect_handler() -> EffectHandler<OtapPdata> {
        let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(1);
        let node_id = test_node("test-exporter");
        EffectHandler::new(
            node_id,
            metrics_reporter,
            otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
        )
    }

    /// Helper: Creates an [`EffectHandler`] bound to the exporter node of `fixture`.
    fn make_effect_handler_for(fixture: &ContextFixture) -> EffectHandler<OtapPdata> {
        otel_arrow_dfe_engine::testing::exporter::with_local_handler_bindings(
            make_effect_handler(),
            fixture.node_bindings(EXPORTER_NODE),
        )
    }

    /// Helper: Compiles a fixture that captures `headers` at arrival, declares
    /// the optional pipeline `context` policy, and adds an exporter node that
    /// propagates with `propagation`.
    fn propagation_fixture(
        propagation: impl serde::Serialize,
        context_policy: Option<serde_json::Value>,
        headers: &TransportHeaders,
    ) -> ContextFixture {
        let mut builder = ContextFixture::builder().capture(headers);
        if let Some(context_policy) = context_policy {
            builder = builder.policy("context", context_policy);
        }
        builder
            .sink(EXPORTER_NODE, propagation)
            .compile_standalone()
    }

    /// Helper: Creates a [`Context`] formed by `fixture` from `headers`.
    fn formed_context(fixture: &ContextFixture, headers: &TransportHeaders) -> Context {
        Context::default().with_metadata(fixture.form_captured(headers, None))
    }

    /// Helper: Creates a [`Context`] that carries the given transport headers.
    fn context_with_headers(headers: &TransportHeaders) -> Context {
        Context::default().with_metadata(headers_metadata(headers))
    }

    /// Helper: Creates a [`Context`] without any transport headers.
    fn context_without_headers() -> Context {
        let pdata = OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(Bytes::new()).into());
        let (context, _) = pdata.into_parts();
        context
    }

    /// Helper: Propagation policy that propagates all captured headers.
    fn propagate_all_policy() -> HeaderPropagationConfig {
        HeaderPropagationConfig::new(
            PropagationDefault {
                selector: PropagationSelector {
                    selector_type: PropagationSelectorType::AllCaptured,
                    named: None,
                },
                ..PropagationDefault::default()
            },
            vec![],
        )
    }

    /// Helper: Fixture that captures `headers` and propagates all of them.
    fn propagate_all_fixture(headers: &TransportHeaders) -> ContextFixture {
        propagation_fixture(propagate_all_policy(), None, headers)
    }

    /// Helper: Fixture whose `tenant` composite stores `workspace` only in
    /// production and whose exporter propagates it under its original name.
    fn conditional_workspace_fixture(headers: &TransportHeaders) -> ContextFixture {
        let context = serde_json::json!({
            "entries": {
                "tenant": [
                    {
                        "type": "transport_header",
                        "name": "workspace",
                        "store_as": "workspace_id"
                    },
                    {
                        "type": "transport_header_match",
                        "name": "environment",
                        "value": "production"
                    }
                ]
            }
        });
        let policy = serde_json::json!({
            "default": {
                "selector": {
                    "type": "named",
                    "named": ["tenant:workspace_id"]
                },
                "name": "preserve"
            }
        });
        propagation_fixture(&policy, Some(context), headers)
    }

    /// Helper: Fixture whose exporter propagates generated `outbound` members.
    fn generated_member_fixture() -> ContextFixture {
        generated_member_fixture_with_route("otlp-grpc")
    }

    /// Helper: Fixture whose `outbound` composite holds the constant `route`
    /// and a UUID-v7 `correlation`, both propagated by the exporter.
    fn generated_member_fixture_with_route(route: &str) -> ContextFixture {
        let context = serde_json::json!({
            "entries": {
                "outbound": [
                    {
                        "type": "constant",
                        "name": "route",
                        "value": route
                    },
                    {
                        "type": "randomness",
                        "name": "correlation",
                        "value": "uuid7"
                    }
                ]
            }
        });
        let policy = serde_json::json!({
            "default": {
                "selector": {
                    "type": "named",
                    "named": ["outbound:route", "outbound:correlation"]
                },
                "name": "stored_name"
            }
        });
        propagation_fixture(&policy, Some(context), &TransportHeaders::new())
    }

    /// Scenario: the exporter has no propagation binding and the context carries captured headers.
    /// Guarantees: no outgoing metadata is produced.
    #[test]
    fn test_build_grpc_metadata_returns_none_without_policy() {
        let handler = make_effect_handler();
        let mut headers = TransportHeaders::new();
        headers.push(text_header("x-tenant-id", "x-tenant-id", b"acme"));
        let context = context_with_headers(&headers);

        let result = grpc_metadata(&handler, &context, None, None);
        assert!(result.is_none(), "should return None when no policy is set");
    }

    /// Scenario: the exporter propagates all captured headers and the context captured none.
    /// Guarantees: no outgoing metadata is produced.
    #[test]
    fn test_build_grpc_metadata_returns_none_without_headers() {
        let fixture = propagate_all_fixture(&TransportHeaders::new());
        let handler = make_effect_handler_for(&fixture);
        let context = Context::default().with_metadata(fixture.form_empty());

        let result = grpc_metadata(&handler, &context, None, None);
        assert!(
            result.is_none(),
            "should return None when context has no transport headers"
        );
    }

    /// Scenario: the exporter propagates all captured headers and the context captured two text headers.
    /// Guarantees: both header values are emitted as text metadata under their names.
    #[test]
    fn test_build_grpc_metadata_propagates_text_headers() {
        let mut headers = TransportHeaders::new();
        headers.push(text_header("x-tenant-id", "X-Tenant-Id", b"tenant-abc-123"));
        headers.push(text_header("x-request-id", "X-Request-Id", b"req-xyz-789"));
        let fixture = propagate_all_fixture(&headers);
        let handler = make_effect_handler_for(&fixture);
        let context = formed_context(&fixture, &headers);

        let metadata = grpc_metadata(&handler, &context, None, None)
            .expect("should produce metadata for text headers");

        let tenant = metadata
            .get("x-tenant-id")
            .expect("x-tenant-id should be present");
        assert_eq!(tenant.to_str().unwrap(), "tenant-abc-123");

        let request_id = metadata
            .get("x-request-id")
            .expect("x-request-id should be present");
        assert_eq!(request_id.to_str().unwrap(), "req-xyz-789");
    }

    /// Scenario: OTLP metadata is built for a conditional composite header with a retained wire name.
    /// Guarantees: failed conditions omit the header, while a match emits the original name and value.
    #[test]
    fn build_grpc_metadata_applies_conditional_composite_propagation() {
        let mut failing_headers = TransportHeaders::new();
        failing_headers.push(text_header("workspace", "x-workspace-original", b"acme"));
        failing_headers.push(text_header("environment", "environment", b"staging"));
        let mut matching_headers = TransportHeaders::new();
        matching_headers.push(text_header("workspace", "x-workspace-original", b"acme"));
        matching_headers.push(text_header("environment", "environment", b"production"));
        let fixture = conditional_workspace_fixture(&matching_headers);
        let handler = make_effect_handler_for(&fixture);
        let failing_context = formed_context(&fixture, &failing_headers);

        assert!(grpc_metadata(&handler, &failing_context, None, None).is_none());

        let matching_context = formed_context(&fixture, &matching_headers);

        let matching = grpc_metadata(&handler, &matching_context, None, None)
            .expect("matching composite produces metadata");
        assert_eq!(
            matching
                .get("x-workspace-original")
                .expect("original wire name is retained")
                .to_str()
                .expect("text metadata"),
            "acme"
        );
        assert!(matching.get("workspace").is_none());
        assert!(matching.get("workspace_id").is_none());
    }

    /// Scenario: a context whose composite entry was materialized from a different declaration
    /// of the same name reaches an exporter whose propagation selects that entry's members.
    /// Guarantees: metadata building fails with a context mismatch instead of silently
    /// omitting the composite headers, so the exporter can reject the request.
    #[test]
    fn build_grpc_metadata_rejects_mismatched_context() {
        let handler = make_effect_handler_for(&generated_member_fixture());
        let context = Context::default()
            .with_metadata(generated_member_fixture_with_route("stale-route").form_empty());

        assert!(matches!(
            build_grpc_metadata(&handler, &context, None, None),
            Err(ContextError::ContextMismatch)
        ));
    }

    /// Scenario: outbound propagation selects constant and UUID-v7 members without captured headers.
    /// Guarantees: both materialized values are emitted using their configured member names.
    #[test]
    fn build_grpc_metadata_propagates_generated_members_without_captured_headers() {
        let fixture = generated_member_fixture();
        let handler = make_effect_handler_for(&fixture);
        let context = Context::default().with_metadata(fixture.form_empty());

        let metadata = grpc_metadata(&handler, &context, None, None)
            .expect("generated members produce metadata");
        assert_eq!(
            metadata
                .get("route")
                .expect("constant header")
                .to_str()
                .expect("constant is text"),
            "otlp-grpc"
        );
        let correlation = metadata
            .get("correlation")
            .expect("random header")
            .to_str()
            .expect("UUID is text");
        assert_eq!(correlation.len(), 36);
        assert_eq!(correlation.as_bytes()[14], b'7');
    }

    /// Scenario: propagation selects all captured headers with an authorization drop override.
    /// Guarantees: outgoing metadata contains the tenant header but no authorization header.
    #[test]
    fn test_build_grpc_metadata_drops_filtered_headers() {
        let policy = HeaderPropagationConfig::new(
            PropagationDefault {
                selector: PropagationSelector {
                    selector_type: PropagationSelectorType::AllCaptured,
                    named: None,
                },
                ..PropagationDefault::default()
            },
            vec![PropagationOverride {
                match_rule: PropagationMatch {
                    stored_names: vec![context_name("authorization")],
                },
                action: PropagationAction::Drop,
                name: None,
                on_error: None,
            }],
        );

        let mut headers = TransportHeaders::new();
        headers.push(text_header("x-tenant-id", "X-Tenant-Id", b"acme"));
        headers.push(text_header(
            "authorization",
            "Authorization",
            b"Bearer secret-token",
        ));
        let fixture = propagation_fixture(&policy, None, &headers);
        let handler = make_effect_handler_for(&fixture);
        let context = formed_context(&fixture, &headers);

        let metadata = grpc_metadata(&handler, &context, None, None)
            .expect("should produce metadata (authorization dropped, x-tenant-id remains)");

        assert!(
            metadata.get("x-tenant-id").is_some(),
            "x-tenant-id should be propagated"
        );
        assert!(
            metadata.get("authorization").is_none(),
            "authorization should be dropped by the override"
        );
    }

    /// Scenario: the exporter propagates all captured headers and the context captured a binary `-bin` header.
    /// Guarantees: the header is emitted as binary metadata with its bytes unchanged.
    #[test]
    fn test_build_grpc_metadata_propagates_binary_headers() {
        let binary_value: Vec<u8> = vec![0x00, 0x01, 0xFF, 0xFE, 0x80, 0x7F];
        let mut headers = TransportHeaders::new();
        headers.push(binary_header(
            "trace-context-bin",
            "trace-context-bin",
            binary_value.clone(),
        ));
        let fixture = propagate_all_fixture(&headers);
        let handler = make_effect_handler_for(&fixture);
        let context = formed_context(&fixture, &headers);

        let metadata = grpc_metadata(&handler, &context, None, None)
            .expect("should produce metadata for binary headers");

        let bin_val = metadata
            .get_bin("trace-context-bin")
            .expect("trace-context-bin should be present as binary metadata");
        assert_eq!(
            bin_val.to_bytes().unwrap(),
            binary_value.as_slice(),
            "binary value should be preserved"
        );
    }

    /// Scenario: a captured binary header whose wire name lacks the `-bin` suffix is propagated.
    /// Guarantees: the header is emitted as binary metadata under the name with `-bin` appended.
    #[test]
    fn test_build_grpc_metadata_appends_bin_suffix_for_binary_headers() {
        let binary_value: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let mut headers = TransportHeaders::new();
        // Wire name does NOT end with -bin; build_grpc_metadata should add the suffix.
        headers.push(binary_header(
            "custom-binary",
            "custom-binary",
            binary_value.clone(),
        ));
        let fixture = propagate_all_fixture(&headers);
        let handler = make_effect_handler_for(&fixture);
        let context = formed_context(&fixture, &headers);

        let metadata = grpc_metadata(&handler, &context, None, None)
            .expect("should produce metadata for binary header without -bin suffix");

        let bin_val = metadata
            .get_bin("custom-binary-bin")
            .expect("custom-binary-bin should be present (suffix appended)");
        assert_eq!(bin_val.to_bytes().unwrap(), binary_value.as_slice());
    }

    /// Scenario: the context captured three values for the same header and all are propagated.
    /// Guarantees: every value is emitted under that name in capture order.
    #[test]
    fn test_build_grpc_metadata_preserves_duplicate_headers() {
        let mut headers = TransportHeaders::new();
        headers.push(text_header(
            "x-forwarded-for",
            "X-Forwarded-For",
            b"10.0.0.1",
        ));
        headers.push(text_header(
            "x-forwarded-for",
            "X-Forwarded-For",
            b"192.168.1.1",
        ));
        headers.push(text_header(
            "x-forwarded-for",
            "X-Forwarded-For",
            b"172.16.0.1",
        ));
        let fixture = propagate_all_fixture(&headers);
        let handler = make_effect_handler_for(&fixture);
        let context = formed_context(&fixture, &headers);

        let metadata = grpc_metadata(&handler, &context, None, None)
            .expect("should produce metadata with duplicate headers");

        let values: Vec<&str> = metadata
            .get_all("x-forwarded-for")
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(
            values,
            vec!["10.0.0.1", "192.168.1.1", "172.16.0.1"],
            "all duplicate header values should be preserved in order"
        );
    }

    /// Scenario: captured headers are present but the propagation selector is `none`.
    /// Guarantees: no outgoing metadata is produced.
    #[test]
    fn test_build_grpc_metadata_returns_none_when_all_dropped() {
        // Policy that drops everything (selector = None means no headers are selected).
        let policy = HeaderPropagationConfig::new(
            PropagationDefault {
                selector: PropagationSelector {
                    selector_type: PropagationSelectorType::None,
                    named: None,
                },
                ..PropagationDefault::default()
            },
            vec![],
        );

        let mut headers = TransportHeaders::new();
        headers.push(text_header("x-tenant-id", "X-Tenant-Id", b"acme"));
        let fixture = propagation_fixture(&policy, None, &headers);
        let handler = make_effect_handler_for(&fixture);
        let context = formed_context(&fixture, &headers);

        let result = grpc_metadata(&handler, &context, None, None);
        assert!(
            result.is_none(),
            "should return None when policy drops all headers"
        );
    }

    /// Scenario: static headers are configured and the exporter has no propagation binding.
    /// Guarantees: the static headers alone are emitted.
    #[test]
    fn test_build_grpc_metadata_static_only() {
        // No propagation policy, but static headers are configured: the static
        // template alone must be applied to the request.
        let handler = make_effect_handler();
        let context = context_without_headers();

        let mut headers = HashMap::new();
        _ = headers.insert("authorization".to_string(), "Basic abc123".into());
        let static_metadata = GrpcClientSettings {
            headers,
            ..Default::default()
        }
        .build_static_metadata()
        .expect("static metadata should be present");

        let metadata = grpc_metadata(&handler, &context, Some(&static_metadata), None)
            .expect("should produce metadata from static headers alone");
        assert_eq!(
            metadata.get("authorization").unwrap().to_str().unwrap(),
            "Basic abc123"
        );
    }

    /// Scenario: static headers are configured and a distinct captured header is propagated.
    /// Guarantees: both the static and the propagated header are emitted.
    #[test]
    fn test_build_grpc_metadata_static_and_propagation_coexist() {
        // Static headers and propagated transport headers must both appear.
        let mut transport = TransportHeaders::new();
        transport.push(text_header("x-tenant-id", "X-Tenant-Id", b"tenant-abc"));
        let fixture = propagate_all_fixture(&transport);
        let handler = make_effect_handler_for(&fixture);
        let context = formed_context(&fixture, &transport);

        let mut static_headers = HashMap::new();
        _ = static_headers.insert("authorization".to_string(), "Basic abc123".into());
        let static_metadata = GrpcClientSettings {
            headers: static_headers,
            ..Default::default()
        }
        .build_static_metadata()
        .expect("static metadata should be present");

        let metadata = grpc_metadata(&handler, &context, Some(&static_metadata), None)
            .expect("should merge static and propagated headers");
        assert_eq!(
            metadata.get("authorization").unwrap().to_str().unwrap(),
            "Basic abc123",
            "static header must be present"
        );
        assert_eq!(
            metadata.get("x-tenant-id").unwrap().to_str().unwrap(),
            "tenant-abc",
            "propagated header must be present"
        );
    }

    /// Scenario: a propagated captured header has the same name as a static header.
    /// Guarantees: only the static value is emitted for that name.
    #[test]
    fn test_build_grpc_metadata_static_wins_over_propagated_collision() {
        // When a propagated header collides with a statically configured one,
        // the static value must win and the propagated duplicate must be dropped
        // so we never send two `authorization` values on the wire.
        let mut transport = TransportHeaders::new();
        transport.push(text_header(
            "authorization",
            "Authorization",
            b"Bearer propagated",
        ));
        let fixture = propagate_all_fixture(&transport);
        let handler = make_effect_handler_for(&fixture);
        let context = formed_context(&fixture, &transport);

        let mut static_headers = HashMap::new();
        _ = static_headers.insert("authorization".to_string(), "Basic static".into());
        let static_metadata = GrpcClientSettings {
            headers: static_headers,
            ..Default::default()
        }
        .build_static_metadata()
        .expect("static metadata should be present");

        let metadata = grpc_metadata(&handler, &context, Some(&static_metadata), None)
            .expect("should produce metadata");

        let values: Vec<&str> = metadata
            .get_all("authorization")
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(
            values,
            vec!["Basic static"],
            "static header must win and the propagated duplicate must be dropped"
        );
    }

    /// Scenario: a bearer token is cached but neither static headers nor a
    /// propagation policy are configured.
    /// Guarantees: the exporter still builds request metadata carrying the
    /// `authorization` header, so the zero-alloc fast path cannot silently drop
    /// the credential and send an unauthenticated request.
    #[test]
    fn build_grpc_metadata_carries_the_bearer_token_alone() {
        let handler = make_effect_handler();
        let context = context_without_headers();

        let metadata = grpc_metadata(
            &handler,
            &context,
            None,
            Some((
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer refreshed"),
            )),
        )
        .expect("a cached bearer token must produce request metadata");

        assert_eq!(
            metadata.get("authorization").unwrap().to_str().unwrap(),
            "Bearer refreshed"
        );
    }

    /// Scenario: a bearer token provider is bound while the config also carries
    /// a static `authorization` header and an inbound `authorization` is
    /// propagated.
    /// Guarantees: exactly one `authorization` is sent and it is the refreshed
    /// token, so a stale configured credential can neither override nor be
    /// duplicated alongside the token the provider is actively refreshing.
    #[test]
    fn build_grpc_metadata_bearer_token_replaces_other_authorization_headers() {
        let mut transport = TransportHeaders::new();
        transport.push(text_header(
            "authorization",
            "Authorization",
            b"Bearer propagated",
        ));
        let fixture = propagate_all_fixture(&transport);
        let handler = make_effect_handler_for(&fixture);
        let context = formed_context(&fixture, &transport);

        let mut static_headers = HashMap::new();
        _ = static_headers.insert("authorization".to_string(), "Basic static".into());
        let static_metadata = GrpcClientSettings {
            headers: static_headers,
            ..Default::default()
        }
        .build_static_metadata()
        .expect("static metadata should be present");

        let metadata = grpc_metadata(
            &handler,
            &context,
            Some(&static_metadata),
            Some((
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer refreshed"),
            )),
        )
        .expect("should produce metadata");

        let values: Vec<&str> = metadata
            .get_all("authorization")
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(
            values,
            vec!["Bearer refreshed"],
            "the refreshed bearer token must be the only authorization sent"
        );
    }

    /// Scenario: the cached bearer header (which the adapter marks sensitive) is
    /// carried into gRPC request metadata, which is built by round-tripping an
    /// `http::HeaderMap` through `MetadataMap::from_headers`.
    /// Guarantees: the sensitivity flag survives that round-trip, so tonic keeps
    /// the credential out of the HPACK dynamic table and out of `Debug` output
    /// instead of silently indexing it on every request.
    #[test]
    fn build_grpc_metadata_keeps_the_bearer_token_sensitive() {
        let fixture = propagate_all_fixture(&TransportHeaders::new());
        let handler = make_effect_handler_for(&fixture);
        let context = Context::default().with_metadata(fixture.form_empty());

        let mut token = HeaderValue::from_static("Bearer refreshed");
        token.set_sensitive(true);

        let metadata = grpc_metadata(
            &handler,
            &context,
            None,
            Some((header::AUTHORIZATION, token)),
        )
        .expect("a cached bearer token must produce request metadata");

        assert!(
            metadata
                .get("authorization")
                .expect("the token must be present")
                .is_sensitive(),
            "the bearer token must stay sensitive so it is never HPACK-indexed"
        );
    }

    /// Scenario: a bearer token provider is bound and the server answers an
    /// export with `UNAUTHENTICATED`.
    /// Guarantees: the failure is classified as an auth failure, which is what
    /// makes the NACK retryable and invalidates the token generation, so a
    /// lapsed or raced token costs a retry rather than dropping the batch.
    #[test]
    fn unauthenticated_is_an_auth_failure_when_a_provider_is_bound() {
        let status = tonic::Status::unauthenticated("token expired");
        let result = Err((OtlpGrpcExporterErrorType::from_status(&status), status));

        assert!(is_auth_failure(&result, true));
    }

    /// Scenario: the server answers `UNAUTHENTICATED` but no bearer token
    /// provider is bound, so the credential is static configuration.
    /// Guarantees: the failure stays permanent, because no refresh can occur and
    /// retrying would loop on the same rejected credential.
    #[test]
    fn unauthenticated_is_permanent_without_a_bound_provider() {
        let status = tonic::Status::unauthenticated("token expired");
        let result = Err((OtlpGrpcExporterErrorType::from_status(&status), status));

        assert!(!is_auth_failure(&result, false));
    }

    /// Scenario: a bearer token provider is bound and the server answers
    /// `PERMISSION_DENIED`.
    /// Guarantees: the failure is not treated as an auth failure, so the batch
    /// is NACK'd permanently and a valid token is not needlessly discarded for a
    /// scope or permission problem a refresh cannot fix.
    #[test]
    fn permission_denied_is_not_an_auth_failure() {
        let status = tonic::Status::permission_denied("scope missing");
        let result = Err((OtlpGrpcExporterErrorType::from_status(&status), status));

        assert!(!is_auth_failure(&result, true));
    }

    /// Scenario: an export succeeds while a bearer token provider is bound.
    /// Guarantees: no token generation is reported as rejected, so a healthy
    /// export never invalidates the cached token and stalls intake.
    #[test]
    fn a_successful_export_is_not_an_auth_failure() {
        assert!(!is_auth_failure(&Ok(()), true));
    }
}
