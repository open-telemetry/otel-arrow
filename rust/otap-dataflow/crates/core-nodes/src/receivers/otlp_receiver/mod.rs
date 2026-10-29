// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! # OTLP receiver architecture
//!
//! Once the TCP listener is bound the receiver builds three OTLP-specific gRPC servers (logs,
//! metrics, traces). Each server is backed by the shared codecs in `grpc::otlp::server`,
//! producing lazily-decoded [`OtapPdata`](otel_arrow_dfe_otap::pdata::OtapPdata) that are pushed straight into
//! the pipeline. The `AckRegistry` aggregates the per-signal subscription maps that connect
//! incoming requests with their ACK/NACK responses when `wait_for_result` is enabled.
//!
//! A `tokio::select!` drives two responsibilities concurrently:
//! - poll control messages from the engine (shutdown, telemetry collection, ACK/NACK forwarding)
//! - serve the gRPC endpoints with the tuned concurrency settings derived from downstream channel
//!   capacity.
//!
//! Periodic telemetry snapshots partition request lifecycle, rejection, acknowledgement, and
//! transport counters by bounded signal, protocol, outcome, and error-type attributes.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = OTLP_RECEIVER_URN,
    target = "otel.receiver.otlp",
);

use otel_arrow_dfe_otap::OTAP_RECEIVER_FACTORIES;
use otel_arrow_dfe_otap::grpc::otlp::server::{
    AuthorizationLayer, LogsServiceServer, MetricsServiceServer, OtlpServerSettings,
    TraceServiceServer,
};
use otel_arrow_dfe_otap::pdata::OtapPdata;
use otel_arrow_dfe_otap::tls_utils::{build_tls_acceptor, create_tls_stream};

use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_engine::ReceiverFactory;
use otel_arrow_dfe_engine::admission::{AdmissionDimension, SharedAdmissionGate};
use otel_arrow_dfe_engine::capability::auth::bearer_token_authorizer::BearerTokenAuthorizer as BearerTokenAuthorizerCapability;
use otel_arrow_dfe_engine::clock;
use otel_arrow_dfe_engine::config::ReceiverConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::control::{AckMsg, NackMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::{Error, ReceiverErrorKind, format_error_sources};
use otel_arrow_dfe_engine::memory_limiter::SharedReceiverAdmissionState;
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::pdata_context::{ArrivalBinding, ContextDeclarationProvider};
use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
use otel_arrow_dfe_engine::shared::capability::auth::bearer_token_authorizer::BearerTokenAuthorizer;
use otel_arrow_dfe_engine::shared::receiver as shared;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_otap::grpc;
use otel_arrow_dfe_otap::grpc::settings::GrpcServerSettings;
use otel_arrow_dfe_otap::http::settings::HttpServerSettings;
use otel_arrow_dfe_otap::memory_pressure_layer::MemoryPressureLayer;
use otel_arrow_dfe_otap::otlp::metrics::{OtlpProtocol, OtlpReceiverMetrics};
use otel_arrow_dfe_otap::rate_limit_layer::RateLimitLayer;
use otel_arrow_dfe_otap::receiver::ack;
use otel_arrow_dfe_otap::receiver::ack::{AckRegistry, RouteResponse};
use otel_arrow_dfe_otap::shared_concurrency::SharedConcurrencyLayer;
use otel_arrow_dfe_telemetry::common_attributes::Outcome;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::Value;
use std::future::Future;
use std::ops::Add;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tonic::transport::Server;
use tower::ServiceBuilder;
use tower::limit::GlobalConcurrencyLimitLayer;
use tower::util::Either;

/// URN for the OTLP Receiver
pub const OTLP_RECEIVER_URN: &str = "urn:otel:receiver:otlp";

const DEFAULT_AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(10);

/// Configuration for OTLP Receiver.
///
/// The receiver supports three deployment modes matching the Go collector's `otlpreceiver`:
/// - **gRPC only**: Configure only `protocols.grpc`
/// - **HTTP only**: Configure only `protocols.http`
/// - **Both**: Configure both protocols (per-protocol limits + optional global cap)
///
/// # Example configurations
///
/// ## gRPC only (default port 4317)
/// ```yaml
/// config:
///   protocols:
///     grpc:
///       listening_addr: "0.0.0.0:4317"
/// ```
///
/// ## HTTP only (default port 4318)
/// ```yaml
/// config:
///   protocols:
///     http:
///       listening_addr: "0.0.0.0:4318"
/// ```
///
/// ## Both protocols
/// ```yaml
/// config:
///   protocols:
///     grpc:
///       listening_addr: "0.0.0.0:4317"
///     http:
///       listening_addr: "0.0.0.0:4318"
/// ```
///
/// ## With TLS (each protocol has its own TLS config)
/// ```yaml
/// config:
///   protocols:
///     grpc:
///       listening_addr: "0.0.0.0:4317"
///       tls:
///         cert_file: "/path/to/server.crt"
///         key_file: "/path/to/server.key"
///     http:
///       listening_addr: "0.0.0.0:4318"
///       tls:
///         cert_file: "/path/to/server.crt"
///         key_file: "/path/to/server.key"
/// ```
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Protocol configurations.
    ///
    /// At least one protocol (gRPC or HTTP) must be configured.
    /// Each protocol can have its own TLS configuration.
    pub protocols: Protocols,
}

/// Protocol configurations for the OTLP receiver.
///
/// This struct allows flexible deployment: gRPC-only, HTTP-only, or both.
/// At least one protocol must be configured; the receiver validates this at startup.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Protocols {
    /// Optional gRPC server settings.
    ///
    /// When configured, the receiver listens for OTLP/gRPC on the specified address.
    #[serde(default)]
    pub grpc: Option<GrpcServerSettings>,

    /// Optional HTTP server settings.
    ///
    /// When configured, the receiver listens for OTLP/HTTP on the specified address,
    /// implementing `POST /v1/logs`, `POST /v1/metrics`, and `POST /v1/traces`.
    #[serde(default)]
    pub http: Option<HttpServerSettings>,
}

impl Protocols {
    /// Returns `true` if at least one protocol is configured.
    #[inline]
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.grpc.is_some() || self.http.is_some()
    }

    /// Returns `true` if both protocols are configured.
    #[inline]
    #[must_use]
    pub const fn has_both(&self) -> bool {
        self.grpc.is_some() && self.http.is_some()
    }
}

/// gRPC receiver that ingests OTLP signals and forwards them into the OTAP pipeline.
///
/// The implementation mirrors the OTAP Arrow receiver layout: a shared [`GrpcServerSettings`]
/// drives listener creation, per-signal tonic services are registered on a single server, and the
/// receiver is wrapped in a [`ReceiverFactory`] so the dataflow engine can build it from
/// configuration.
///
/// Several optimisations keep the hot path inexpensive:
/// - Incoming request bodies stay in their serialized OTLP form thanks to the custom
///   `OtlpBytesCodec`, allowing downstream stages
///   to decode lazily.
/// - `AckRegistry` maintains per-signal ACK subscription slots so `wait_for_result` lookups avoid
///   extra bookkeeping and route responses directly back to callers.
/// - Metrics use bounded enum attributes, letting periodic snapshots report only combinations
///   observed during the collection interval.
pub struct OTLPReceiver {
    config: Config,
    // Arc<Mutex<...>> so we can share metrics with the gRPC services which are `Send` due to
    // tonic requirements.
    metrics: Arc<Mutex<OtlpReceiverMetrics>>,
    rate_limiter: Option<SharedAdmissionGate>,
    admission_state: SharedReceiverAdmissionState,
    // Global concurrency cap derived from downstream capacity. When both gRPC and HTTP are
    // enabled, this prevents combined ingress from exceeding what the pipeline can absorb.
    global_max_concurrent_requests: Option<usize>,
    authorizer: Option<Box<dyn BearerTokenAuthorizer>>,
}

/// Declares the OTLP receiver as a shared receiver factory.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Receiver)]
#[distributed_slice(OTAP_RECEIVER_FACTORIES)]
pub static OTLP_RECEIVER: ReceiverFactory<OtapPdata> = ReceiverFactory {
    name: OTLP_RECEIVER_URN,
    create: |pipeline: PipelineContext,
             node: NodeId,
             node_config: Arc<NodeUserConfig>,
             receiver_config: &ReceiverConfig,
             capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities| {
        let admission = pipeline.admission().clone();
        let mut receiver = OTLPReceiver::from_config(pipeline, &node_config.config)?;
        receiver.authorizer = capabilities
            .optional_shared::<BearerTokenAuthorizerCapability>()
            .map_err(
                |error| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: error.to_string(),
                },
            )?;
        receiver.rate_limiter = admission
            .bind_shared(AdmissionDimension::Bytes, receiver.admission_state.clone())
            .map_err(
                |error| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: error.to_string(),
                },
            )?;
        receiver.tune_max_concurrent_requests(receiver_config.output_pdata_channel.capacity);

        Ok(
            ReceiverWrapper::shared(receiver, node, node_config, receiver_config)
                .with_startup_readiness(),
        )
    },
    work_coordinators: None,
    context_declarations: Some(ContextDeclarationProvider::arriving()),
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
    validate_config: otel_arrow_dfe_config::validation::validate_typed_config::<Config>,
};

impl OTLPReceiver {
    /// Creates a new OTLPReceiver from a configuration object.
    ///
    /// Returns an error if:
    /// - The configuration cannot be deserialized
    /// - No protocols are configured (at least one of gRPC or HTTP is required)
    pub fn from_config(
        pipeline_ctx: PipelineContext,
        config: &Value,
    ) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let config: Config = serde_json::from_value(config.clone()).map_err(|e| {
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: e.to_string(),
            }
        })?;

        // Validate that at least one protocol is configured.
        if !config.protocols.is_valid() {
            return Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: "At least one protocol (grpc or http) must be configured under 'protocols'"
                    .to_string(),
            });
        }
        // Validate that gRPC and HTTP do not have conflicting listening addresses.
        // Conflicts occur when:
        // - Same port with either IP being unspecified (0.0.0.0 or ::), since unspecified binds all interfaces
        // - Same port with identical specific IPs
        // Different specific IPs on the same port are allowed (different network interfaces).
        if let (Some(grpc), Some(http)) = (&config.protocols.grpc, &config.protocols.http)
            && grpc.listening_addr.port() == http.listening_addr.port()
        {
            let g_ip = grpc.listening_addr.ip();
            let h_ip = http.listening_addr.ip();
            if g_ip.is_unspecified() || h_ip.is_unspecified() || g_ip == h_ip {
                return Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: format!(
                        "gRPC and HTTP protocols have conflicting listening addresses ({} and {})",
                        grpc.listening_addr, http.listening_addr
                    ),
                });
            }
        }

        // Register OTLP receiver metrics for this node.
        let metrics = Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx)));

        Ok(Self {
            config,
            metrics,
            admission_state: SharedReceiverAdmissionState::from_process_state(
                &pipeline_ctx.memory_pressure_state(),
            ),
            rate_limiter: None,
            global_max_concurrent_requests: None,
            authorizer: None,
        })
    }

    fn tune_max_concurrent_requests(&mut self, downstream_capacity: usize) {
        // Derive a receiver-wide ceiling from the downstream channel capacity.
        // This is used as a global cap when both protocols are enabled.
        self.global_max_concurrent_requests = Some(downstream_capacity.max(1));

        // Tune per-protocol limits relative to downstream capacity.
        if let Some(grpc) = self.config.protocols.grpc.as_mut() {
            grpc::settings::tune_max_concurrent_requests(grpc, downstream_capacity);
        }
        if let Some(http) = self.config.protocols.http.as_mut() {
            otel_arrow_dfe_otap::http::settings::tune_max_concurrent_requests(
                http,
                downstream_capacity,
            );
        }
    }

    /// Builds signal services for gRPC and/or HTTP.
    ///
    /// When `grpc_settings` is `None` (HTTP-only mode), no gRPC service servers are
    /// constructed and the three service return values will be `None`. The `AckRegistry`
    /// is still built based on which protocols (HTTP and/or gRPC) have `wait_for_result`
    /// enabled.
    fn build_signal_services(
        &self,
        effect_handler: &shared::EffectHandler<OtapPdata>,
        grpc_settings: Option<&OtlpServerSettings>,
        max_concurrent_requests: usize,
    ) -> (
        Option<LogsServiceServer>,
        Option<MetricsServiceServer>,
        Option<TraceServiceServer>,
        AckRegistry,
    ) {
        let http_wait = self
            .config
            .protocols
            .http
            .as_ref()
            .is_some_and(|http| http.wait_for_result);
        let grpc_wait = grpc_settings.is_some_and(|s| s.wait_for_result);
        let wait_for_result_any = grpc_wait || http_wait;

        // This capacity bounds concurrent wait-for-result subscriptions across all enabled
        // protocols.
        let shared_ack_slot_capacity = if wait_for_result_any {
            max_concurrent_requests.max(1)
        } else {
            0
        };

        let logs_slot = wait_for_result_any.then(|| ack::AckSlot::new(shared_ack_slot_capacity));
        let metrics_slot = wait_for_result_any.then(|| ack::AckSlot::new(shared_ack_slot_capacity));
        let traces_slot = wait_for_result_any.then(|| ack::AckSlot::new(shared_ack_slot_capacity));

        // Build gRPC service servers only if gRPC is enabled.
        let (logs_server, metrics_server, traces_server) = if let Some(settings) = grpc_settings {
            (
                Some(LogsServiceServer::new(
                    effect_handler.clone(),
                    settings,
                    self.metrics.clone(),
                    self.rate_limiter.clone(),
                    grpc_wait.then(|| logs_slot.clone()).flatten(),
                )),
                Some(MetricsServiceServer::new(
                    effect_handler.clone(),
                    settings,
                    self.metrics.clone(),
                    self.rate_limiter.clone(),
                    grpc_wait.then(|| metrics_slot.clone()).flatten(),
                )),
                Some(TraceServiceServer::new(
                    effect_handler.clone(),
                    settings,
                    self.metrics.clone(),
                    self.rate_limiter.clone(),
                    grpc_wait.then(|| traces_slot.clone()).flatten(),
                )),
            )
        } else {
            (None, None, None)
        };

        let ack_registry = AckRegistry::new(logs_slot, metrics_slot, traces_slot);

        (logs_server, metrics_server, traces_server, ack_registry)
    }

    fn handle_ack(&mut self, registry: &AckRegistry, ack: AckMsg<OtapPdata>) {
        let signal = ack.accepted.signal_type();
        let resp = ack::route_ack_response(registry, ack);
        let mut metrics = self.metrics.lock();
        match resp {
            RouteResponse::Sent => metrics.record_acknowledgement(signal, Outcome::Success),
            RouteResponse::Expired | RouteResponse::Invalid => {
                metrics.record_acknowledgement(signal, Outcome::Failure);
            }
            RouteResponse::None => {}
        }
    }

    fn handle_nack(&mut self, registry: &AckRegistry, nack: NackMsg<OtapPdata>) {
        let signal = nack.refused.signal_type();
        let resp = ack::route_nack_response(registry, nack);
        let mut metrics = self.metrics.lock();
        match resp {
            RouteResponse::Sent => metrics.record_acknowledgement(signal, Outcome::Refused),
            RouteResponse::Expired | RouteResponse::Invalid => {
                metrics.record_acknowledgement(signal, Outcome::Failure);
            }
            RouteResponse::None => {}
        }
    }

    async fn handle_control_message(
        &mut self,
        msg: NodeControlMsg<OtapPdata>,
        registry: &AckRegistry,
    ) -> Result<(), Error> {
        match msg {
            NodeControlMsg::CollectTelemetry {
                mut metrics_reporter,
            } => {
                _ = self.metrics.lock().report(&mut metrics_reporter);
            }
            NodeControlMsg::MemoryPressureChanged { update } => {
                self.admission_state.apply(update);
            }
            NodeControlMsg::Ack(ack) => {
                self.handle_ack(registry, ack);
            }
            NodeControlMsg::Nack(nack) => {
                self.handle_nack(registry, nack);
            }
            NodeControlMsg::Shutdown { .. } | NodeControlMsg::DrainIngress { .. } => {}
            _ => {}
        }
        Ok(())
    }

    fn map_transport_error<E: std::error::Error + Send + Sync + 'static>(
        &self,
        effect_handler: &shared::EffectHandler<OtapPdata>,
        error: E,
    ) -> Error {
        let source_detail = format_error_sources(&error);
        Error::ReceiverError {
            receiver: effect_handler.receiver_id(),
            kind: ReceiverErrorKind::Transport,
            error: error.to_string(),
            source_detail,
        }
    }
}

/// Type alias for the gRPC server future.
type GrpcServerTask = Pin<Box<dyn Future<Output = Result<(), tonic::transport::Error>> + Send>>;

/// Type alias for the HTTP server future.
type HttpServerTask = Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>;

#[async_trait]
impl shared::Receiver<OtapPdata> for OTLPReceiver {
    async fn start(
        mut self: Box<Self>,
        mut ctrl_msg_recv: shared::ControlChannel<OtapPdata>,
        effect_handler: shared::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        // Each request forms its whole context through the arrival binding.
        let captures_identity = effect_handler
            .node_bindings()
            .and_then(|bindings| bindings.arrival())
            .map(ArrivalBinding::captures_identity)
            .ok_or_else(|| Error::ReceiverError {
                receiver: effect_handler.receiver_id(),
                kind: ReceiverErrorKind::Configuration,
                error: "OTLP receiver requires a compiled arrival binding".to_owned(),
                source_detail: String::new(),
            })?;
        let grpc_enabled = self.config.protocols.grpc.is_some();
        let both_enabled = self.config.protocols.has_both();

        if let Some(grpc) = &self.config.protocols.grpc {
            otel_info!(
                "otlp.receiver.grpc.start",
                message = "Starting OTLP gRPC receiver",
                endpoint = %grpc.listening_addr
            );
        }
        if let Some(http) = &self.config.protocols.http {
            otel_info!(
                "otlp.receiver.http.start",
                message = "Starting OTLP HTTP receiver",
                endpoint = %http.listening_addr
            );
        }

        // Determine per-protocol concurrency limits. These are tuned in
        // `tune_max_concurrent_requests()` to not exceed downstream capacity.
        let grpc_max = self
            .config
            .protocols
            .grpc
            .as_ref()
            .map(|g| g.max_concurrent_requests)
            .unwrap_or(1)
            .max(1);
        let http_max = self
            .config
            .protocols
            .http
            .as_ref()
            .map(|h| h.max_concurrent_requests)
            .unwrap_or(1)
            .max(1);

        // Optional global receiver-wide cap (derived from downstream capacity in
        // `tune_max_concurrent_requests`). Applied only when both protocols are enabled.
        let global_max = self
            .global_max_concurrent_requests
            .unwrap_or_else(|| grpc_max.max(http_max))
            .max(1);

        // Build gRPC settings if gRPC is enabled.
        let grpc_settings = self
            .config
            .protocols
            .grpc
            .as_ref()
            .map(OtlpServerSettings::from);

        let authorizer: Option<Arc<dyn BearerTokenAuthorizer>> =
            self.authorizer.take().map(Arc::from);

        // Build signal services (gRPC servers are only built if gRPC is enabled).
        let (logs_server, metrics_server, traces_server, ack_registry) = self
            .build_signal_services(
                &effect_handler,
                grpc_settings.as_ref(),
                if both_enabled {
                    global_max
                } else if grpc_enabled {
                    grpc_max
                } else {
                    http_max
                },
            );

        // Optional receiver-wide semaphore used to cap combined gRPC + HTTP load.
        // Only enabled when the cap is provided (i.e., tuning has occurred).
        let global_semaphore = (both_enabled && self.global_max_concurrent_requests.is_some())
            .then(|| Arc::new(Semaphore::new(global_max)));

        let grpc_shutdown = CancellationToken::new();

        // Build gRPC server task if gRPC is enabled.
        let grpc_task: Option<GrpcServerTask> = if let Some(grpc_config) =
            &self.config.protocols.grpc
        {
            let listener = effect_handler.tcp_listener(grpc_config.listening_addr)?;
            let incoming = grpc_config.build_tcp_incoming(listener);

            // gRPC enforces its own per-protocol concurrency limit.
            // When HTTP is also enabled, apply an additional global cap so the combined
            // ingress cannot exceed downstream capacity.
            //
            // Important: `SharedConcurrencyLayer` acquires permits in `poll_ready` (not in
            // `call`), so tonic will apply backpressure and stop accepting new HTTP/2
            // streams when the shared pool is saturated. This avoids unbounded queuing of
            // parked request futures holding decoded payloads in memory.
            //
            // TODO(optimization): When `grpc_max == global_max` (the default case after
            // tuning), the per-protocol `GlobalConcurrencyLimitLayer` is redundant since
            // both semaphores have the same capacity. We could skip it to save one
            // semaphore acquire/release per request. However, the performance benefit is
            // marginal (semaphore ops are ~nanoseconds), and keeping both layers preserves
            // flexibility for users who explicitly set different per-protocol limits.
            let limit_layer = if let Some(global) = global_semaphore.clone() {
                Either::Left(
                    ServiceBuilder::new()
                        .layer(MemoryPressureLayer::with_otlp_metrics(
                            self.admission_state.clone(),
                            self.metrics.clone(),
                        ))
                        .layer(RateLimitLayer::new(
                            self.rate_limiter.clone(),
                            self.metrics.clone(),
                        ))
                        .layer(GlobalConcurrencyLimitLayer::new(grpc_max))
                        .layer(SharedConcurrencyLayer::new(global)),
                )
            } else {
                Either::Right(
                    ServiceBuilder::new()
                        .layer(MemoryPressureLayer::with_otlp_metrics(
                            self.admission_state.clone(),
                            self.metrics.clone(),
                        ))
                        .layer(RateLimitLayer::new(
                            self.rate_limiter.clone(),
                            self.metrics.clone(),
                        ))
                        .layer(GlobalConcurrencyLimitLayer::new(grpc_max)),
                )
            };

            let authorization_layer = authorizer.clone().map(|authorizer| {
                AuthorizationLayer::new(
                    authorizer,
                    self.metrics.clone(),
                    grpc_config.timeout.unwrap_or(DEFAULT_AUTHORIZATION_TIMEOUT),
                    captures_identity,
                )
            });
            // ServiceBuilder runs layers in insertion order, so admission limits
            // remain outside authorization and reject saturated requests first.
            let server_layers = ServiceBuilder::new()
                .layer(limit_layer)
                .option_layer(authorization_layer);
            // Apply the HTTP/2 `max_concurrent_streams` limit here rather than in
            // `grpc::server::apply_server_tuning`. OTLP uses unary RPCs (one short-lived HTTP/2 stream
            // per request), so tracking the request limit is safe: the stream limit only throttles
            // in-flight exports transiently. Streaming protocols (OTAP) need a different policy and
            // apply their own limit.
            let tuned = grpc::server::apply_server_tuning(Server::builder(), grpc_config);
            let fallback_streams =
                grpc_config.max_concurrent_requests.min(u32::MAX as usize) as u32;
            let max_concurrent_streams = grpc_config
                .max_concurrent_streams
                .map(|value| if value == 0 { fallback_streams } else { value })
                .unwrap_or(fallback_streams)
                .max(1);
            let mut server = tuned
                .max_concurrent_streams(Some(max_concurrent_streams))
                .layer(server_layers);

            if let Some(timeout) = grpc_config.timeout {
                server = server.timeout(timeout);
            }

            // Add the gRPC services.
            let server = server
                .add_service(logs_server.expect("gRPC enabled but logs_server is None"))
                .add_service(metrics_server.expect("gRPC enabled but metrics_server is None"))
                .add_service(traces_server.expect("gRPC enabled but traces_server is None"));

            let maybe_tls_acceptor =
                build_tls_acceptor(grpc_config.tls.as_ref())
                    .await
                    .map_err(|e| Error::ReceiverError {
                        receiver: effect_handler.receiver_id(),
                        kind: ReceiverErrorKind::Configuration,
                        error: format!("Failed to configure TLS: {}", e),
                        source_detail: format_error_sources(&e),
                    })?;

            let handshake_timeout = grpc_config.tls.as_ref().and_then(|t| t.handshake_timeout);

            let task: GrpcServerTask = {
                let grpc_shutdown = grpc_shutdown.clone();
                match maybe_tls_acceptor {
                    Some(tls_acceptor) => {
                        let tls_stream =
                            create_tls_stream(incoming, tls_acceptor, handshake_timeout);
                        Box::pin(server.serve_with_incoming_shutdown(tls_stream, async move {
                            grpc_shutdown.cancelled().await;
                        }))
                    }
                    None => Box::pin(server.serve_with_incoming_shutdown(incoming, async move {
                        grpc_shutdown.cancelled().await;
                    })),
                }
            };

            Some(task)
        } else {
            None
        };

        // Build HTTP server task if HTTP is enabled.
        let http_shutdown = CancellationToken::new();
        let http_task: Option<HttpServerTask> =
            if let Some(http_config) = self.config.protocols.http.clone() {
                Some(Box::pin(otel_arrow_dfe_otap::http::otlp::server::serve(
                    effect_handler.clone(),
                    http_config,
                    ack_registry.clone(),
                    self.metrics.clone(),
                    self.admission_state.clone(),
                    self.rate_limiter.clone(),
                    global_semaphore.clone(),
                    authorizer.clone(),
                    http_shutdown.clone(),
                )))
            } else {
                None
            };

        // gRPC setup is complete above, but HTTP binds and configures TLS when its future is
        // first polled. Let the HTTP path signal readiness after that deferred setup finishes.
        if http_task.is_none() {
            effect_handler.signal_ready();
        }

        // Run the event loop based on which protocols are enabled.
        let terminal_state = self
            .run_event_loop(
                &mut ctrl_msg_recv,
                &effect_handler,
                &ack_registry,
                grpc_task,
                grpc_shutdown,
                http_task,
                http_shutdown,
            )
            .await?;

        Ok(terminal_state)
    }
}

impl OTLPReceiver {
    /// Runs the main event loop, handling control messages and server tasks.
    ///
    /// This method handles three deployment modes:
    /// - gRPC only: only polls the gRPC server task
    /// - HTTP only: only polls the HTTP server task
    /// - Both: polls both server tasks concurrently
    #[allow(clippy::too_many_arguments)]
    async fn run_event_loop(
        &mut self,
        ctrl_msg_recv: &mut shared::ControlChannel<OtapPdata>,
        effect_handler: &shared::EffectHandler<OtapPdata>,
        ack_registry: &AckRegistry,
        grpc_task: Option<GrpcServerTask>,
        grpc_shutdown: CancellationToken,
        http_task: Option<HttpServerTask>,
        http_shutdown: CancellationToken,
    ) -> Result<TerminalState, Error> {
        // Convert Options to futures that either run or pend forever.
        let mut grpc_fut: GrpcServerTask = grpc_task
            .map(|t| t as GrpcServerTask)
            .unwrap_or_else(|| Box::pin(std::future::pending()));
        let mut http_fut: HttpServerTask = http_task
            .map(|t| t as HttpServerTask)
            .unwrap_or_else(|| Box::pin(std::future::pending()));

        let grpc_enabled = self.config.protocols.grpc.is_some();
        let http_enabled = self.config.protocols.http.is_some();
        let mut grpc_task_done = !grpc_enabled;
        let mut http_task_done = !http_enabled;
        let mut draining_deadline: Option<Instant> = None;
        let mut draining_reason: Option<String> = None;
        let mut drain_deadline_sleep: Option<clock::Sleep> = None;
        let terminal_deadline: Instant;

        loop {
            if let Some(deadline) = draining_deadline {
                // DrainIngress is receiver-first shutdown: stop accepting new gRPC/HTTP
                // requests immediately, but keep the receiver alive until both serving
                // tasks have exited and all wait_for_result slots have been resolved or
                // force-failed at the deadline.
                grpc_shutdown.cancel();
                http_shutdown.cancel();

                if clock::now() >= deadline {
                    if let Some(reason) = draining_reason.as_deref() {
                        ack_registry.force_shutdown(reason);
                    }
                    drain_deadline_sleep = None;
                } else if drain_deadline_sleep.is_none() {
                    drain_deadline_sleep = Some(clock::sleep_until(deadline));
                }

                if grpc_task_done && http_task_done && ack_registry.is_empty() {
                    effect_handler.notify_receiver_drained().await?;
                    terminal_deadline = deadline;
                    break;
                }
            } else {
                drain_deadline_sleep = None;
            }

            let mut drain_sleep = std::pin::pin!(std::future::poll_fn(|cx| {
                if let Some(sleep) = drain_deadline_sleep.as_mut() {
                    sleep.as_mut().poll(cx)
                } else {
                    Poll::Pending
                }
            }));

            tokio::select! {
                biased;

                // Control-plane messages take priority to react quickly to shutdown/telemetry.
                ctrl_msg = ctrl_msg_recv.recv() => {
                    match ctrl_msg {
                        Ok(msg) => {
                            match msg {
                                NodeControlMsg::DrainIngress { deadline, reason } => {
                                    if draining_deadline.is_none() {
                                        otel_info!("otlp.receiver.drain_ingress");
                                        // Latch the first drain request and close both
                                        // protocol listeners. We intentionally defer
                                        // ReceiverDrained until in-flight wait_for_result
                                        // requests have either completed naturally or
                                        // been force-resolved at the deadline.
                                        draining_deadline = Some(deadline);
                                        draining_reason = Some(reason);
                                        grpc_shutdown.cancel();
                                        http_shutdown.cancel();
                                    }
                                }
                                NodeControlMsg::Shutdown { deadline, reason } => {
                                    otel_info!("otlp.receiver.shutdown");
                                    grpc_shutdown.cancel();
                                    http_shutdown.cancel();
                                    ack_registry.force_shutdown(&reason);
                                    terminal_deadline = deadline;
                                    break;
                                }
                                other => {
                                    self.handle_control_message(
                                        other,
                                        ack_registry,
                                    )
                                    .await?;
                                }
                            }
                        }
                        Err(e) => {
                            return Err(Error::ChannelRecvError(e));
                        }
                    }
                },

                // gRPC serving loop; exits on transport error or graceful stop.
                result = &mut grpc_fut, if grpc_enabled && !grpc_task_done => {
                    grpc_task_done = true;
                    if let Err(error) = result {
                        self.metrics
                            .lock()
                            .record_transport_error(OtlpProtocol::Grpc);
                        return Err(self.map_transport_error(effect_handler, error));
                    }
                    if draining_deadline.is_none() {
                        terminal_deadline = clock::now().add(Duration::from_secs(1));
                        http_shutdown.cancel();
                        break;
                    }
                }

                // HTTP serving loop; exits on IO error.
                result = &mut http_fut, if http_enabled && !http_task_done => {
                    if let Err(error) = result {
                        self.metrics
                            .lock()
                            .record_transport_error(OtlpProtocol::Http);
                        return Err(self.map_transport_error(effect_handler, error));
                    }
                    http_task_done = true;
                    if draining_deadline.is_none() {
                        terminal_deadline = clock::now().add(Duration::from_secs(1));
                        break;
                    }
                }

                _ = &mut drain_sleep => {
                    if let Some(reason) = draining_reason.as_deref() {
                        // The graceful-drain deadline expired before every waiter
                        // resolved naturally. Force-fail the remaining Ack/Nack slots
                        // so the receiver can transition to ReceiverDrained.
                        ack_registry.force_shutdown(reason);
                    }
                    drain_deadline_sleep = None;
                }
            }
        }

        grpc_shutdown.cancel();
        // Ensure HTTP shutdown is triggered and wait for it to complete.
        http_shutdown.cancel();

        if grpc_enabled
            && !grpc_task_done
            && let Err(error) = grpc_fut.await
        {
            self.metrics
                .lock()
                .record_transport_error(OtlpProtocol::Grpc);
            return Err(self.map_transport_error(effect_handler, error));
        }

        if http_enabled
            && !http_task_done
            && let Err(error) = http_fut.await
        {
            self.metrics
                .lock()
                .record_transport_error(OtlpProtocol::Http);
            return Err(self.map_transport_error(effect_handler, error));
        }

        Ok(TerminalState::new(
            terminal_deadline,
            self.metrics.lock().terminal_snapshots(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use otel_arrow_dfe_channel::error::RecvError;
    use otel_arrow_dfe_config::{ContextEntryName, SignalType};
    use otel_arrow_dfe_config::context::authorized_identity::AuthorizedIdentityPolicy;
    use otel_arrow_dfe_config::node::NodeUserConfig;
    use otel_arrow_dfe_config::policy::{
        MemoryLimiterMode, RateLimitAggregation, RateLimitEnforcement, RateLimitPressure,
        RateLimitUnit, RateLimiterPolicy, TokenBucketPolicy,
    };
    use otel_arrow_dfe_config::context::transport_policy::{
        CaptureDefaults, CaptureRule, HeaderCapturePolicy,
    };
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::MessageSourceSharedEffectHandlerExtension;
    use otel_arrow_dfe_engine::ProducerEffectHandlerExtension;
    use otel_arrow_dfe_engine::admission::{AdmissionBinder, AdmissionContext, AdmissionDecision};
    use otel_arrow_dfe_engine::capability::CapabilityError;
    use otel_arrow_dfe_engine::capability::auth::{
        AuthorizedIdentity, AuthzDecision, BearerToken, ClaimValue, DenyReason,
    };
    use otel_arrow_dfe_engine::clock;
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_engine::control::NackMsg;
    use otel_arrow_dfe_engine::control::{
        AckMsg, NodeControlMsg, RuntimeControlMsg, runtime_ctrl_msg_channel,
    };
    use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
    use otel_arrow_dfe_engine::shared::message::{SharedReceiver, SharedSender};
    use otel_arrow_dfe_engine::shared::receiver as shared_receiver;
    use otel_arrow_dfe_engine::testing::{
        context::{
            ARRIVAL_NODE, ContextFixture, captured_headers, identity_claim, identity_claim_names,
        },
        dst::{SimClock, dst_seeds},
        receiver::{NotSendValidateContext, TestContext, TestRuntime},
        test_node,
    };
    use otel_arrow_dfe_otap::compression::CompressionMethod;
    use otel_arrow_dfe_otap::receiver::ack::AckSlot;
    use otel_arrow_dfe_otap::http::otlp::RpcStatus;
    use otel_arrow_dfe_otap::testing::{next_ack, next_nack};
    use otel_arrow_dfe_pdata_codec::builtins::resolve_otlp;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::logs_service_client::LogsServiceClient;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::{
        ExportLogsServiceRequest, ExportLogsServiceResponse,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::metrics_service_client::MetricsServiceClient;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::{
        ExportMetricsServiceRequest, ExportMetricsServiceResponse,
    };

    fn context_name(raw: &str) -> ContextEntryName {
        ContextEntryName::try_from(raw).expect("valid test context entry name")
    }
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::trace::v1::trace_service_client::TraceServiceClient;
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::trace::v1::{
        ExportTraceServiceRequest, ExportTraceServiceResponse,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{InstrumentationScope, KeyValue};
    use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::{
        LogRecord, ResourceLogs, ScopeLogs,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{ResourceMetrics, ScopeMetrics};
    use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;
    use otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::{ResourceSpans, ScopeSpans};
    use otel_arrow_dfe_telemetry::common_attributes::ReceiverRejectionErrorType;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use prost::Message;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn shared_rate_gate(
        policy: RateLimiterPolicy,
        admission_state: SharedReceiverAdmissionState,
    ) -> SharedAdmissionGate {
        AdmissionBinder::configured("test", policy)
            .bind_shared(AdmissionDimension::Bytes, admission_state)
            .expect("bind test admission")
            .expect("configured test admission")
    }
    use tokio::time::timeout;

    use bytes::Bytes;
    use http_body_util::BodyExt;
    use http_body_util::Full;
    use hyper::Method;
    use hyper::client::conn::http1;
    use hyper::header::{AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, HOST, RETRY_AFTER};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpStream;

    struct CountingAuthorizer(Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl BearerTokenAuthorizer for CountingAuthorizer {
        async fn authorize(
            &self,
            _credential: &BearerToken,
        ) -> Result<AuthzDecision, CapabilityError> {
            _ = self.0.fetch_add(1, Ordering::Relaxed);
            Ok(AuthzDecision::allow_anonymous())
        }
    }

    struct PolicyAuthorizer;

    #[async_trait::async_trait]
    impl BearerTokenAuthorizer for PolicyAuthorizer {
        async fn authorize(
            &self,
            credential: &BearerToken,
        ) -> Result<AuthzDecision, CapabilityError> {
            Ok(match credential.expose_token() {
                "allowed" => {
                    AuthzDecision::allow(AuthorizedIdentity::new().with_subject("test-subject"))
                }
                "invalid" => AuthzDecision::deny(DenyReason::InvalidCredential),
                _ => AuthzDecision::deny(DenyReason::NotPermitted),
            })
        }
    }

    fn authorized_identity_policy() -> AuthorizedIdentityPolicy {
        serde_json::from_value(serde_json::json!([
            {
                "claim": "sub",
                "store_as": "customer_id"
            }
        ]))
        .expect("valid authorized identity policy")
    }

    /// Installs the fixture's arrival receiver bindings on a hand-built
    /// receiver, as the pipeline build does for a configured receiver.
    fn with_arrival_fixture(
        receiver: ReceiverWrapper<OtapPdata>,
        fixture: &ContextFixture,
    ) -> ReceiverWrapper<OtapPdata> {
        otel_arrow_dfe_engine::testing::receiver::with_node_bindings(
            receiver,
            fixture.node_bindings(ARRIVAL_NODE),
        )
    }

    fn test_config(addr: SocketAddr) -> Config {
        let grpc = GrpcServerSettings {
            listening_addr: addr,
            max_concurrent_requests: 1000,
            wait_for_result: true,
            ..Default::default()
        };
        Config {
            protocols: Protocols {
                grpc: Some(grpc),
                http: None,
            },
        }
    }

    fn test_config_http_only(addr: SocketAddr) -> Config {
        let http = HttpServerSettings {
            listening_addr: addr,
            max_concurrent_requests: 1000,
            wait_for_result: true,
            ..Default::default()
        };
        Config {
            protocols: Protocols {
                grpc: None,
                http: Some(http),
            },
        }
    }

    fn test_pipeline_context() -> PipelineContext {
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        ControllerContext::new(telemetry_registry_handle).pipeline_context_with(
            "grp".into(),
            "pipeline".into(),
            0,
            1,
            0,
        )
    }

    async fn start_receiver_expect_error(receiver: OTLPReceiver) -> Error {
        start_expect_error(receiver, true).await
    }

    async fn start_expect_error(mut receiver: OTLPReceiver, arrival_binding: bool) -> Error {
        receiver.tune_max_concurrent_requests(1);
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::channel(1);
        let _ctrl_tx = ctrl_tx;
        let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel(1);
        let (readiness_signaller, readiness_probe) =
            otel_arrow_dfe_engine::readiness::ReadinessSignaller::pair_for_test(
                Duration::from_secs(1),
            );
        let (_metrics_rx, metrics_reporter) =
            otel_arrow_dfe_telemetry::reporter::MetricsReporter::create_new_and_receiver(1);
        let effect_handler = shared_receiver::EffectHandler::<OtapPdata>::new(
            test_node("otlp_startup_failure"),
            HashMap::new(),
            None,
            runtime_ctrl_tx,
            metrics_reporter,
            otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
        );
        let effect_handler = if arrival_binding {
            otel_arrow_dfe_engine::testing::receiver::with_arrival_binding(effect_handler)
        } else {
            effect_handler
        }
        .with_readiness_signaller_for_test(readiness_signaller);

        let error = match <OTLPReceiver as shared_receiver::Receiver<OtapPdata>>::start(
            Box::new(receiver),
            shared_receiver::ControlChannel::new(SharedReceiver::mpsc(ctrl_rx)),
            effect_handler,
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("receiver startup should fail"),
        };
        assert_eq!(
            readiness_probe.wait_ready().await,
            Err(otel_arrow_dfe_engine::readiness::ReadinessProbeError::SignallerDropped),
            "failed startup must not signal readiness"
        );
        error
    }

    /// Scenario: The OTLP receiver starts without a compiled arrival binding.
    /// Guarantees: startup fails with a configuration error before listening,
    /// instead of accepting requests whose context cannot be formed.
    #[tokio::test]
    async fn otlp_startup_requires_arrival_binding() {
        let receiver = OTLPReceiver::from_config(
            test_pipeline_context(),
            &serde_json::json!({"protocols": {"grpc": {"listening_addr": "127.0.0.1:0"}}}),
        )
        .expect("valid OTLP config");

        let error = start_expect_error(receiver, false).await;
        assert!(
            matches!(
                &error,
                Error::ReceiverError {
                    kind: ReceiverErrorKind::Configuration,
                    error,
                    ..
                } if error.contains("compiled arrival binding")
            ),
            "unexpected startup error: {error:?}"
        );
    }

    /// Scenario: The OTLP gRPC listening address is already owned by another TCP listener.
    /// Guarantees: gRPC startup returns the original bind failure before entering its serving loop.
    #[tokio::test]
    async fn otlp_grpc_startup_reports_bind_failure() {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("reserve gRPC listen address");
        let addr = listener.local_addr().expect("reserved listener address");
        let receiver = OTLPReceiver::from_config(
            test_pipeline_context(),
            &serde_json::json!({
                "protocols": {
                    "grpc": {
                        "listening_addr": addr.to_string()
                    }
                }
            }),
        )
        .expect("valid OTLP gRPC config");

        let error = start_receiver_expect_error(receiver).await;
        assert!(
            matches!(
                error,
                Error::IoError {
                    ref error,
                    ..
                } if matches!(
                    error.kind(),
                    std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                )
            ),
            "expected bind conflict error, got {error}"
        );
    }

    /// Scenario: The OTLP HTTP listening address is already owned by another TCP listener.
    /// Guarantees: HTTP startup reports a transport failure instead of reaching its serving loop.
    #[tokio::test]
    async fn otlp_http_startup_reports_bind_failure() {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("reserve HTTP listen address");
        let addr = listener.local_addr().expect("reserved listener address");
        let receiver = OTLPReceiver::from_config(
            test_pipeline_context(),
            &serde_json::json!({
                "protocols": {
                    "http": {
                        "listening_addr": addr.to_string()
                    }
                }
            }),
        )
        .expect("valid OTLP HTTP config");

        let error = start_receiver_expect_error(receiver).await;
        assert!(
            matches!(
                error,
                Error::ReceiverError {
                    kind: ReceiverErrorKind::Transport,
                    ..
                }
            ),
            "expected HTTP transport error, got {error}"
        );
    }

    /// Scenario: OTLP gRPC startup receives incomplete server TLS material.
    /// Guarantees: TLS configuration fails before the receiver signals readiness or serves traffic.
    #[tokio::test]
    async fn otlp_grpc_startup_reports_tls_failure() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let receiver = OTLPReceiver::from_config(
            test_pipeline_context(),
            &serde_json::json!({
                "protocols": {
                    "grpc": {
                        "listening_addr": "127.0.0.1:0",
                        "tls": {
                            "cert_pem": "incomplete TLS material"
                        }
                    }
                }
            }),
        )
        .expect("syntactically valid OTLP gRPC TLS config");

        let error = start_receiver_expect_error(receiver).await;
        assert!(
            matches!(
                error,
                Error::ReceiverError {
                    kind: ReceiverErrorKind::Configuration,
                    ..
                }
            ),
            "expected gRPC TLS configuration error, got {error}"
        );
    }

    /// Scenario: OTLP HTTP startup receives incomplete server TLS material.
    /// Guarantees: TLS initialization fails before the HTTP server signals readiness.
    #[tokio::test]
    async fn otlp_http_startup_reports_tls_failure() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let receiver = OTLPReceiver::from_config(
            test_pipeline_context(),
            &serde_json::json!({
                "protocols": {
                    "http": {
                        "listening_addr": "127.0.0.1:0",
                        "tls": {
                            "cert_pem": "incomplete TLS material"
                        }
                    }
                }
            }),
        )
        .expect("syntactically valid OTLP HTTP TLS config");

        let error = start_receiver_expect_error(receiver).await;
        assert!(
            matches!(
                error,
                Error::ReceiverError {
                    kind: ReceiverErrorKind::Transport,
                    ..
                }
            ),
            "expected HTTP TLS transport error, got {error}"
        );
        assert!(
            error.to_string().contains("TLS"),
            "expected TLS configuration detail, got {error}"
        );
    }

    async fn post_otlp_http_with_encoding(
        addr: SocketAddr,
        path: &'static str,
        body: Vec<u8>,
        content_encoding: Option<&'static str>,
    ) -> Result<(http::StatusCode, Bytes), Box<dyn std::error::Error + Send + Sync>> {
        let stream = TcpStream::connect(addr).await?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await?;
        _ = tokio::spawn(async move {
            let _ = conn.await;
        });

        let mut builder = http::Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/x-protobuf");

        if let Some(encoding) = content_encoding {
            builder = builder.header(CONTENT_ENCODING, encoding);
        }

        let req = builder.body(Full::new(Bytes::from(body)))?;

        let resp = sender.send_request(req).await?;
        let status = resp.status();
        let body = resp.into_body().collect().await?.to_bytes();
        Ok((status, body))
    }

    async fn post_otlp_http(
        addr: SocketAddr,
        path: &'static str,
        body: Vec<u8>,
    ) -> Result<(http::StatusCode, Bytes), Box<dyn std::error::Error + Send + Sync>> {
        post_otlp_http_with_encoding(addr, path, body, None).await
    }

    async fn post_otlp_http_with_authorization(
        addr: SocketAddr,
        path: &'static str,
        body: Vec<u8>,
        authorization: &str,
    ) -> Result<(http::StatusCode, Bytes), Box<dyn std::error::Error + Send + Sync>> {
        let stream = TcpStream::connect(addr).await?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await?;
        _ = tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = http::Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/x-protobuf")
            .header(AUTHORIZATION, authorization)
            .body(Full::new(Bytes::from(body)))?;

        let resp = sender.send_request(req).await?;
        let status = resp.status();
        let body = resp.into_body().collect().await?.to_bytes();
        Ok((status, body))
    }

    async fn post_otlp_http_response(
        addr: SocketAddr,
        path: &'static str,
        body: Vec<u8>,
    ) -> Result<(http::StatusCode, http::HeaderMap, Bytes), Box<dyn std::error::Error + Send + Sync>>
    {
        let stream = TcpStream::connect(addr).await?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await?;
        _ = tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = http::Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/x-protobuf")
            .body(Full::new(Bytes::from(body)))?;

        let resp = sender.send_request(req).await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp.into_body().collect().await?.to_bytes();
        Ok((status, headers, body))
    }

    async fn send_http_request(
        addr: SocketAddr,
        method: Method,
        path: &'static str,
    ) -> Result<(http::StatusCode, Bytes), Box<dyn std::error::Error + Send + Sync>> {
        let stream = TcpStream::connect(addr).await?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await?;
        _ = tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = http::Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, "localhost")
            .body(Full::new(Bytes::new()))?;

        let resp = sender.send_request(req).await?;
        let status = resp.status();
        let body = resp.into_body().collect().await?.to_bytes();
        Ok((status, body))
    }

    fn create_logs_service_request() -> ExportLogsServiceRequest {
        ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "a".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                scope_logs: vec![ScopeLogs {
                    scope: Some(InstrumentationScope {
                        attributes: vec![KeyValue {
                            key: "b".to_string(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                    log_records: vec![
                        LogRecord {
                            time_unix_nano: 1,
                            attributes: vec![KeyValue {
                                key: "c".to_string(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        LogRecord {
                            time_unix_nano: 2,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    fn encoded_request(pdata: &OtapPdata, signal: SignalType) -> &[u8] {
        assert_eq!(
            pdata.payload_ref().encoding(),
            Some(&otel_arrow_dfe_pdata_codec::PdataEncoding::OTLP)
        );
        assert_eq!(pdata.signal_type(), signal);
        pdata
            .payload_ref()
            .encoded_bytes()
            .expect("OTLP receiver must preserve encoded storage")
    }

    fn create_logs_pdata() -> OtapPdata {
        let request = create_logs_service_request();
        let mut bytes = Vec::new();
        request
            .encode(&mut bytes)
            .expect("encode test OTLP request");
        OtapPdata::new_default(
            resolve_otlp()
                .expect("validated OTLP codec")
                .admit(SignalType::Logs, Bytes::from(bytes))
                .expect("admit OTLP logs")
                .into(),
        )
    }

    async fn yield_cycles(count: usize) {
        for _ in 0..count {
            tokio::task::yield_now().await;
        }
    }

    async fn run_wait_for_result_dst_seed(seed: u64) {
        let sim_clock = SimClock::new();
        let _clock_guard = sim_clock.install();
        let rt = otel_arrow_dfe_engine::testing::setup_test_runtime();

        rt.block_on(async move {
            let scenario = seed % 4;
            let shutdown_reason = format!("dst shutdown seed {seed}");

            let listen_addr: SocketAddr = "127.0.0.1:4318".parse().unwrap();
            let metrics_registry_handle = TelemetryRegistryHandle::new();
            let controller_ctx = ControllerContext::new(metrics_registry_handle);
            let pipeline_ctx =
                controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

            let mut receiver = OTLPReceiver {
                config: test_config_http_only(listen_addr),
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
            };
            receiver.tune_max_concurrent_requests(16);

            let (runtime_ctrl_tx, mut runtime_ctrl_rx) = runtime_ctrl_msg_channel(16);
            let metrics_system = otel_arrow_dfe_telemetry::InternalTelemetrySystem::default();
            let metrics_reporter = metrics_system.reporter();

            let (output_tx, mut output_rx) = tokio::sync::mpsc::channel(16);
            let mut outputs = HashMap::new();
            let _ = outputs.insert("out".into(), SharedSender::mpsc(output_tx));

            let effect_handler = shared_receiver::EffectHandler::new(
                test_node("otlp-dst"),
                outputs,
                Some("out".into()),
                runtime_ctrl_tx,
                metrics_reporter,
                otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
            );
            let request_effect_handler = effect_handler.clone();

            let ack_registry = AckRegistry::new(Some(AckSlot::new(16)), None, None);
            let slot = ack_registry.logs.clone().expect("logs slot");

            let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::channel(16);
            let mut ctrl_chan = shared_receiver::ControlChannel::new(SharedReceiver::mpsc(ctrl_rx));
            let ctrl_tx = SharedSender::mpsc(ctrl_tx);

            let http_shutdown = CancellationToken::new();
            let http_task: HttpServerTask = {
                let shutdown = http_shutdown.clone();
                Box::pin(async move {
                    shutdown.cancelled().await;
                    Ok(())
                })
            };

            let receiver_handle = tokio::task::spawn_local(async move {
                receiver
                    .run_event_loop(
                        &mut ctrl_chan,
                        &effect_handler,
                        &ack_registry,
                        None,
                        CancellationToken::new(),
                        Some(http_task),
                        http_shutdown,
                    )
                    .await
            });

            let (slot_key, slot_rx) = slot.allocate_waiter().expect("slot allocation");

            let mut pdata = create_logs_pdata();
            request_effect_handler.subscribe_to(
                Interests::ACKS | Interests::NACKS,
                slot_key,
                &mut pdata,
            );
            request_effect_handler
                .send_message_with_source_node(pdata)
                .await
                .expect("admit request into pipeline");
            let admitted = output_rx
                .recv()
                .await
                .expect("downstream should observe admitted request");

            match scenario {
                0 => {
                    let (_node_id, ack) =
                        next_ack(AckMsg::new(admitted)).expect("ack subscription frame");
                    ctrl_tx.send(NodeControlMsg::Ack(ack)).await.unwrap();
                    let ack_result = slot_rx.await.expect("slot should resolve");
                    assert!(
                        ack_result.is_ok(),
                        "seed={seed}: expected ack before drain, got {ack_result:?}"
                    );

                    ctrl_tx
                        .send(NodeControlMsg::DrainIngress {
                            deadline: clock::now() + Duration::from_millis(20),
                            reason: shutdown_reason.clone(),
                        })
                        .await
                        .unwrap();
                }
                1 => {
                    ctrl_tx
                        .send(NodeControlMsg::DrainIngress {
                            deadline: clock::now() + Duration::from_millis(20),
                            reason: shutdown_reason.clone(),
                        })
                        .await
                        .unwrap();
                    yield_cycles(3).await;
                    assert!(
                        matches!(runtime_ctrl_rx.try_recv(), Err(RecvError::Empty)),
                        "seed={seed}: receiver drained before in-flight request resolved"
                    );

                    let (_node_id, nack) = next_nack(NackMsg::new("temporary", admitted))
                        .expect("nack subscription frame");
                    ctrl_tx.send(NodeControlMsg::Nack(nack)).await.unwrap();
                    let nack = slot_rx
                        .await
                        .expect("slot should resolve")
                        .expect_err("temporary nack should fail");
                    assert!(
                        !nack.permanent,
                        "seed={seed}: temporary nack must stay retryable"
                    );
                }
                2 => {
                    ctrl_tx
                        .send(NodeControlMsg::DrainIngress {
                            deadline: clock::now() + Duration::from_millis(20),
                            reason: shutdown_reason.clone(),
                        })
                        .await
                        .unwrap();
                    yield_cycles(3).await;
                    assert!(
                        matches!(runtime_ctrl_rx.try_recv(), Err(RecvError::Empty)),
                        "seed={seed}: receiver drained before permanent nack resolved"
                    );

                    let (_node_id, nack) = next_nack(NackMsg::new_permanent("permanent", admitted))
                        .expect("nack subscription frame");
                    ctrl_tx.send(NodeControlMsg::Nack(nack)).await.unwrap();
                    let nack = slot_rx
                        .await
                        .expect("slot should resolve")
                        .expect_err("permanent nack should fail");
                    assert!(nack.permanent, "seed={seed}: expected permanent nack");
                }
                _ => {
                    ctrl_tx
                        .send(NodeControlMsg::DrainIngress {
                            deadline: clock::now() + Duration::from_millis(20),
                            reason: shutdown_reason.clone(),
                        })
                        .await
                        .unwrap();
                    yield_cycles(3).await;
                    assert!(
                        matches!(runtime_ctrl_rx.try_recv(), Err(RecvError::Empty)),
                        "seed={seed}: receiver drained before shutdown deadline"
                    );

                    sim_clock.advance(Duration::from_millis(25));
                    yield_cycles(6).await;
                    let nack = slot_rx
                        .await
                        .expect("slot should resolve")
                        .expect_err("deadline should force shutdown failure");
                    assert!(
                        !nack.permanent,
                        "seed={seed}: shutdown result should remain retryable"
                    );
                    assert!(
                        nack.reason.contains(&shutdown_reason),
                        "seed={seed}: shutdown nack must include shutdown reason"
                    );
                }
            }

            let drained = timeout(Duration::from_secs(1), runtime_ctrl_rx.recv())
                .await
                .expect("receiver should report drained")
                .expect("runtime control channel should stay open");
            assert!(
                matches!(drained, RuntimeControlMsg::ReceiverDrained { .. }),
                "seed={seed}: expected ReceiverDrained, got {drained:?}"
            );

            drop(ctrl_tx);

            let _terminal_state = timeout(Duration::from_secs(1), receiver_handle)
                .await
                .expect("receiver loop should finish")
                .unwrap()
                .expect("receiver loop should succeed");
        });
    }

    fn create_metrics_service_request() -> ExportMetricsServiceRequest {
        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(Resource {
                    ..Default::default()
                }),
                scope_metrics: vec![ScopeMetrics {
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    fn create_traces_service_request() -> ExportTraceServiceRequest {
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: None,
                scope_spans: vec![
                    ScopeSpans {
                        ..Default::default()
                    },
                    ScopeSpans {
                        ..Default::default()
                    },
                ],
                schema_url: "opentelemetry.io/schema/traces".to_string(),
            }],
        }
    }

    #[test]
    fn test_config_parsing() {
        use serde_json::json;

        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        // Test gRPC only configuration with max_concurrent_requests
        let config_with_max_concurrent_requests = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317",
                    "max_concurrent_requests": 5000
                }
            }
        });
        let receiver =
            OTLPReceiver::from_config(pipeline_ctx.clone(), &config_with_max_concurrent_requests)
                .unwrap();
        let grpc = receiver.config.protocols.grpc.as_ref().unwrap();
        assert_eq!(grpc.max_concurrent_requests, 5000);

        // Test gRPC only with defaults
        let config_default = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317"
                }
            }
        });
        let receiver = OTLPReceiver::from_config(pipeline_ctx.clone(), &config_default).unwrap();
        let grpc = receiver.config.protocols.grpc.as_ref().unwrap();
        assert_eq!(grpc.max_concurrent_requests, 0);
        assert!(grpc.request_compression.is_none());
        assert!(grpc.response_compression.is_none());
        assert!(grpc.preferred_response_compression().is_none());
        assert!(grpc.tcp_nodelay);
        assert_eq!(grpc.tcp_keepalive, Some(Duration::from_secs(45)));
        assert_eq!(grpc.tcp_keepalive_interval, Some(Duration::from_secs(15)));
        assert_eq!(grpc.tcp_keepalive_retries, Some(5));
        assert_eq!(grpc.transport_concurrency_limit, None);
        assert!(grpc.load_shed);
        assert_eq!(grpc.initial_stream_window_size, Some(8 * 1024 * 1024));
        assert_eq!(grpc.initial_connection_window_size, Some(24 * 1024 * 1024));
        assert!(!grpc.http2_adaptive_window);
        assert_eq!(grpc.max_frame_size, Some(16 * 1024));
        assert_eq!(grpc.max_decoding_message_size, Some(4 * 1024 * 1024));
        assert_eq!(grpc.http2_keepalive_interval, Some(Duration::from_secs(30)));
        assert_eq!(grpc.http2_keepalive_timeout, Some(Duration::from_secs(10)));
        // Parsed config value only. When unset, the OTLP serve path derives the applied HTTP/2
        // stream limit from `max_concurrent_requests` (unary RPCs make that safe); the OTAP
        // receiver applies a different policy.
        assert_eq!(grpc.max_concurrent_streams, None);

        // Test gRPC with compression
        let config_full = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317",
                    "request_compression": "gzip",
                    "max_concurrent_requests": 2500
                }
            }
        });
        let receiver = OTLPReceiver::from_config(pipeline_ctx.clone(), &config_full).unwrap();
        let grpc = receiver.config.protocols.grpc.as_ref().unwrap();
        assert_eq!(grpc.max_concurrent_requests, 2500);
        assert_eq!(
            grpc.request_compression,
            Some(vec![CompressionMethod::Gzip])
        );
        assert!(grpc.response_compression.is_none());

        // Test gRPC with all server overrides
        let config_with_server_overrides = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317",
                    "max_concurrent_requests": 512,
                    "tcp_nodelay": false,
                    "tcp_keepalive": "60s",
                    "tcp_keepalive_interval": "20s",
                    "tcp_keepalive_retries": 3,
                    "transport_concurrency_limit": 256,
                    "load_shed": false,
                    "initial_stream_window_size": "4MiB",
                    "initial_connection_window_size": "16MiB",
                    "max_frame_size": "8MiB",
                    "max_decoding_message_size": "6MiB",
                    "http2_keepalive_interval": "45s",
                    "http2_keepalive_timeout": "20s",
                    "max_concurrent_streams": 1024,
                    "http2_adaptive_window": true
                }
            }
        });
        let receiver =
            OTLPReceiver::from_config(pipeline_ctx.clone(), &config_with_server_overrides).unwrap();
        let grpc = receiver.config.protocols.grpc.as_ref().unwrap();
        assert_eq!(grpc.max_concurrent_requests, 512);
        assert!(!grpc.tcp_nodelay);
        assert_eq!(grpc.tcp_keepalive, Some(Duration::from_secs(60)));
        assert_eq!(grpc.tcp_keepalive_interval, Some(Duration::from_secs(20)));
        assert_eq!(grpc.tcp_keepalive_retries, Some(3));
        assert_eq!(grpc.transport_concurrency_limit, Some(256));
        assert!(!grpc.load_shed);
        assert_eq!(grpc.initial_stream_window_size, Some(4 * 1024 * 1024));
        assert_eq!(grpc.initial_connection_window_size, Some(16 * 1024 * 1024));
        assert_eq!(grpc.max_frame_size, Some(8 * 1024 * 1024));
        assert_eq!(grpc.max_decoding_message_size, Some(6 * 1024 * 1024));
        assert_eq!(grpc.http2_keepalive_interval, Some(Duration::from_secs(45)));
        assert_eq!(grpc.http2_keepalive_timeout, Some(Duration::from_secs(20)));
        assert_eq!(grpc.max_concurrent_streams, Some(1024));
        assert!(grpc.http2_adaptive_window);

        // Test compression list
        let config_with_compression_list = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317",
                    "request_compression": ["gzip", "zstd", "gzip"]
                }
            }
        });
        let receiver =
            OTLPReceiver::from_config(pipeline_ctx.clone(), &config_with_compression_list).unwrap();
        let grpc = receiver.config.protocols.grpc.as_ref().unwrap();
        assert_eq!(
            grpc.request_compression,
            Some(vec![CompressionMethod::Gzip, CompressionMethod::Zstd])
        );
        assert!(grpc.response_compression.is_none());

        // Test compression none
        let config_with_compression_none = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317",
                    "request_compression": "none"
                }
            }
        });
        let receiver =
            OTLPReceiver::from_config(pipeline_ctx.clone(), &config_with_compression_none).unwrap();
        let grpc = receiver.config.protocols.grpc.as_ref().unwrap();
        assert_eq!(grpc.request_compression, Some(vec![]));
        assert!(grpc.response_compression.is_none());

        // Test timeout
        let config_with_timeout = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317",
                    "timeout": "30s"
                }
            }
        });
        let receiver =
            OTLPReceiver::from_config(pipeline_ctx.clone(), &config_with_timeout).unwrap();
        let grpc = receiver.config.protocols.grpc.as_ref().unwrap();
        assert_eq!(grpc.timeout, Some(Duration::from_secs(30)));

        // Test timeout in milliseconds
        let config_with_timeout_ms = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317",
                    "timeout": "500ms"
                }
            }
        });
        let receiver =
            OTLPReceiver::from_config(pipeline_ctx.clone(), &config_with_timeout_ms).unwrap();
        let grpc = receiver.config.protocols.grpc.as_ref().unwrap();
        assert_eq!(grpc.timeout, Some(Duration::from_millis(500)));

        // Test HTTP only configuration
        let config_http_only = json!({
            "protocols": {
                "http": {
                    "listening_addr": "127.0.0.1:4318",
                    "max_concurrent_requests": 1000
                }
            }
        });
        let receiver = OTLPReceiver::from_config(pipeline_ctx.clone(), &config_http_only).unwrap();
        assert!(receiver.config.protocols.grpc.is_none());
        let http = receiver.config.protocols.http.as_ref().unwrap();
        assert_eq!(http.max_concurrent_requests, 1000);
        assert_eq!(
            http.listening_addr,
            "127.0.0.1:4318".parse::<SocketAddr>().unwrap()
        );

        // Test both protocols
        let config_both = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317"
                },
                "http": {
                    "listening_addr": "127.0.0.1:4318"
                }
            }
        });
        let receiver = OTLPReceiver::from_config(pipeline_ctx.clone(), &config_both).unwrap();
        assert!(receiver.config.protocols.grpc.is_some());
        assert!(receiver.config.protocols.http.is_some());

        // Test that empty protocols fails validation
        let config_no_protocols = json!({
            "protocols": {}
        });
        let result = OTLPReceiver::from_config(pipeline_ctx.clone(), &config_no_protocols);
        assert!(result.is_err());
        let err = result.err().expect("Expected error");
        assert!(
            err.to_string().contains("At least one protocol"),
            "Expected error about protocol configuration, got: {}",
            err
        );

        // Test that gRPC and HTTP with the same listening address fails validation
        let config_same_addr = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317"
                },
                "http": {
                    "listening_addr": "127.0.0.1:4317"
                }
            }
        });
        let result = OTLPReceiver::from_config(pipeline_ctx.clone(), &config_same_addr);
        assert!(result.is_err());
        let err = result.err().expect("Expected error");
        assert!(
            err.to_string().contains("conflicting listening addresses"),
            "Expected error about conflicting listening addresses, got: {}",
            err
        );

        // Test that unspecified IP (0.0.0.0) with same port as specific IP fails validation
        let config_unspecified_conflict = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "0.0.0.0:4317"
                },
                "http": {
                    "listening_addr": "127.0.0.1:4317"
                }
            }
        });
        let result = OTLPReceiver::from_config(pipeline_ctx.clone(), &config_unspecified_conflict);
        assert!(result.is_err());
        let err = result.err().expect("Expected error");
        assert!(
            err.to_string().contains("conflicting listening addresses"),
            "Expected error about conflicting listening addresses, got: {}",
            err
        );

        // Test that different specific IPs on the same port is allowed (different interfaces)
        let config_different_ips_same_port = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "192.168.1.1:4317"
                },
                "http": {
                    "listening_addr": "10.0.0.1:4317"
                }
            }
        });
        let result = OTLPReceiver::from_config(pipeline_ctx, &config_different_ips_same_port);
        assert!(
            result.is_ok(),
            "Different specific IPs on same port should be allowed, got: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_tune_max_concurrent_requests() {
        use serde_json::json;

        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        // gRPC only: Defaults clamp to downstream capacity.
        let config_default = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317"
                }
            }
        });
        let mut receiver =
            OTLPReceiver::from_config(pipeline_ctx.clone(), &config_default).unwrap();
        receiver.tune_max_concurrent_requests(128);
        assert_eq!(
            receiver
                .config
                .protocols
                .grpc
                .as_ref()
                .unwrap()
                .max_concurrent_requests,
            128
        );

        // gRPC only: User provided smaller value is preserved.
        let config_small = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317",
                    "max_concurrent_requests": 32
                }
            }
        });
        let mut receiver = OTLPReceiver::from_config(pipeline_ctx.clone(), &config_small).unwrap();
        receiver.tune_max_concurrent_requests(128);
        assert_eq!(
            receiver
                .config
                .protocols
                .grpc
                .as_ref()
                .unwrap()
                .max_concurrent_requests,
            32
        );

        // gRPC only: Config value of zero adopts downstream capacity.
        let config_zero = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317",
                    "max_concurrent_requests": 0
                }
            }
        });
        let mut receiver = OTLPReceiver::from_config(pipeline_ctx.clone(), &config_zero).unwrap();
        receiver.tune_max_concurrent_requests(256);
        assert_eq!(
            receiver
                .config
                .protocols
                .grpc
                .as_ref()
                .unwrap()
                .max_concurrent_requests,
            256
        );

        // HTTP only: Defaults clamp to downstream capacity.
        let config_http_only = json!({
            "protocols": {
                "http": {
                    "listening_addr": "127.0.0.1:4318"
                }
            }
        });
        let mut receiver =
            OTLPReceiver::from_config(pipeline_ctx.clone(), &config_http_only).unwrap();
        receiver.tune_max_concurrent_requests(64);
        assert_eq!(
            receiver
                .config
                .protocols
                .http
                .as_ref()
                .unwrap()
                .max_concurrent_requests,
            64
        );

        // Both protocols: Both get tuned.
        let config_both = json!({
            "protocols": {
                "grpc": {
                    "listening_addr": "127.0.0.1:4317"
                },
                "http": {
                    "listening_addr": "127.0.0.1:4318"
                }
            }
        });
        let mut receiver = OTLPReceiver::from_config(pipeline_ctx, &config_both).unwrap();
        receiver.tune_max_concurrent_requests(100);
        assert_eq!(
            receiver
                .config
                .protocols
                .grpc
                .as_ref()
                .unwrap()
                .max_concurrent_requests,
            100
        );
        assert_eq!(
            receiver
                .config
                .protocols
                .http
                .as_ref()
                .unwrap()
                .max_concurrent_requests,
            100
        );
    }

    fn scenario(
        grpc_endpoint: String,
    ) -> impl FnOnce(TestContext<OtapPdata>) -> Pin<Box<dyn Future<Output = ()>>> {
        move |ctx| {
            Box::pin(async move {
                let mut logs_client = LogsServiceClient::connect(grpc_endpoint.clone())
                    .await
                    .expect("Failed to connect to server from Logs Service Client");

                let logs_response = logs_client
                    .export(create_logs_service_request())
                    .await
                    .expect("Can send log request")
                    .into_inner();
                assert_eq!(
                    logs_response,
                    ExportLogsServiceResponse {
                        partial_success: None
                    }
                );

                let mut metrics_client = MetricsServiceClient::connect(grpc_endpoint.clone())
                    .await
                    .expect("Failed to connect to server from Metrics Service Client");
                let metrics_response = metrics_client
                    .export(create_metrics_service_request())
                    .await
                    .expect("can send metrics request")
                    .into_inner();
                assert_eq!(
                    metrics_response,
                    ExportMetricsServiceResponse {
                        partial_success: None
                    }
                );

                let mut traces_client = TraceServiceClient::connect(grpc_endpoint.clone())
                    .await
                    .expect("Failed to connect to server from Traces Service Client");
                let traces_response = traces_client
                    .export(create_traces_service_request())
                    .await
                    .expect("can send traces request")
                    .into_inner();
                assert_eq!(
                    traces_response,
                    ExportTraceServiceResponse {
                        partial_success: None
                    }
                );

                ctx.send_shutdown(Instant::now(), "Test")
                    .await
                    .expect("Failed to send Shutdown");

                timeout(Duration::from_secs(5), async {
                    loop {
                        if LogsServiceClient::connect(grpc_endpoint.clone())
                            .await
                            .is_err()
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("Server did not shutdown");
            })
        }
    }

    fn validation_procedure()
    -> impl FnOnce(NotSendValidateContext<OtapPdata>) -> Pin<Box<dyn Future<Output = ()>>> {
        |mut ctx| {
            Box::pin(async move {
                // Receive logs pdata
                let logs_pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for logs message")
                    .expect("No logs message received");

                // Validate logs payload
                let logs_proto = encoded_request(&logs_pdata, SignalType::Logs);

                let expected = create_logs_service_request();
                let mut expected_bytes = Vec::new();
                expected.encode(&mut expected_bytes).unwrap();
                assert_eq!(&expected_bytes, logs_proto);

                // Send Ack back to unblock the gRPC handler
                if let Some((_node_id, ack)) = next_ack(AckMsg::new(logs_pdata)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack for logs");
                }

                // Receive metrics pdata
                let metrics_pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for metrics message")
                    .expect("No metrics message received");

                // Validate metrics payload
                let metrics_proto = encoded_request(&metrics_pdata, SignalType::Metrics);

                let expected = create_metrics_service_request();
                let mut expected_bytes = Vec::new();
                expected.encode(&mut expected_bytes).unwrap();
                assert_eq!(&expected_bytes, metrics_proto);

                // Send Ack back to unblock the gRPC handler
                if let Some((_node_id, ack)) = next_ack(AckMsg::new(metrics_pdata)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack for metrics");
                }

                // Receive trace pdata
                let trace_pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for trace message")
                    .expect("No trace message received");

                // Validate trace payload
                let trace_proto = encoded_request(&trace_pdata, SignalType::Traces);

                let expected = create_traces_service_request();
                let mut expected_bytes = Vec::new();
                expected.encode(&mut expected_bytes).unwrap();
                assert_eq!(&expected_bytes, trace_proto);

                // Send Ack back to unblock the gRPC handler
                if let Some((_node_id, ack)) = next_ack(AckMsg::new(trace_pdata)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack for traces");
                }
            })
        }
    }

    /// Scenario: the gRPC receiver runs without a bound authorizer capability.
    /// Guarantees: existing unauthenticated OTLP traffic is forwarded and
    /// acknowledged unchanged.
    #[test]
    fn test_otlp_receiver_ack() {
        let test_runtime = TestRuntime::new();

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let addr: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        // Create a proper pipeline context for the test
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config: test_config(addr),
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario(grpc_endpoint))
            .run_validation_concurrent(validation_procedure());
    }

    /// Scenario: An HTTP OTLP receiver runs without an authorizer and waits for downstream acknowledgment.
    /// Guarantees: Unauthenticated logs, metrics, and traces remain encoded and complete after Ack.
    #[test]
    fn test_otlp_http_receiver_ack() {
        let test_runtime = TestRuntime::new();

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{grpc_addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 1000,
            wait_for_result: true,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                for (path, request_bytes, expected) in [
                    (
                        "/v1/logs",
                        create_logs_service_request().encode_to_vec(),
                        ExportLogsServiceResponse::default().encode_to_vec(),
                    ),
                    (
                        "/v1/metrics",
                        create_metrics_service_request().encode_to_vec(),
                        ExportMetricsServiceResponse::default().encode_to_vec(),
                    ),
                    (
                        "/v1/traces",
                        create_traces_service_request().encode_to_vec(),
                        ExportTraceServiceResponse::default().encode_to_vec(),
                    ),
                ] {
                    let (status, body) = post_otlp_http(http_listen, path, request_bytes)
                        .await
                        .expect("http request should succeed");
                    assert_eq!(status, http::StatusCode::OK);
                    assert_eq!(body.as_ref(), expected.as_slice());
                }

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation_procedure());
    }

    /// Scenario: a gRPC receiver with a bound authorizer receives one denied
    /// request followed by one allowed request.
    /// Guarantees: the denied request returns `PERMISSION_DENIED` without
    /// forwarding, while the allowed request reaches the downstream channel.
    #[test]
    fn test_otlp_grpc_authorization_controls_forwarding() {
        let test_runtime = TestRuntime::new();
        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let grpc_listen: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();
        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let mut config = test_config(grpc_listen);
        config
            .protocols
            .grpc
            .as_mut()
            .expect("gRPC test config")
            .wait_for_result = false;

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: Some(Box::new(PolicyAuthorizer)),
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let mut logs_client = LogsServiceClient::connect(grpc_endpoint)
                    .await
                    .expect("connect gRPC logs client");

                let mut denied = tonic::Request::new(create_logs_service_request());
                _ = denied.metadata_mut().insert(
                    "authorization",
                    "Bearer denied".parse().expect("valid metadata value"),
                );
                let status = logs_client
                    .export(denied)
                    .await
                    .expect_err("denied request must fail");
                assert_eq!(status.code(), tonic::Code::PermissionDenied);

                let mut allowed = tonic::Request::new(create_logs_service_request());
                _ = allowed.metadata_mut().insert(
                    "authorization",
                    "Bearer allowed".parse().expect("valid metadata value"),
                );
                _ = logs_client
                    .export(allowed)
                    .await
                    .expect("allowed request must succeed");

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("allowed gRPC request must reach downstream")
                    .expect("downstream channel must remain open");
                let mut expected = Vec::new();
                create_logs_service_request()
                    .encode(&mut expected)
                    .expect("encode expected gRPC payload");
                assert_eq!(
                    encoded_request(&pdata, SignalType::Logs),
                    expected.as_slice()
                );

                if let Ok(Ok(_)) = timeout(Duration::from_millis(200), ctx.recv()).await {
                    panic!("denied gRPC request reached downstream");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    /// Scenario: an authorized OTLP gRPC request passes through the tonic
    /// server with a subject projection policy configured on the receiver.
    /// Guarantees: the verified identity survives tonic request reconstruction
    /// and its subject is stored on the pdata forwarded downstream.
    #[test]
    fn test_otlp_grpc_captures_authorized_identity() {
        let test_runtime = TestRuntime::new();
        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let grpc_listen: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();
        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let mut config = test_config(grpc_listen);
        config
            .protocols
            .grpc
            .as_mut()
            .expect("gRPC test config")
            .wait_for_result = false;

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: Some(Box::new(PolicyAuthorizer)),
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let mut logs_client = LogsServiceClient::connect(grpc_endpoint)
                    .await
                    .expect("connect gRPC logs client");
                let mut request = tonic::Request::new(create_logs_service_request());
                let authorization = ["Bearer", "allowed"].join(" ");
                _ = request.metadata_mut().insert(
                    "authorization",
                    authorization.parse().expect("valid metadata value"),
                );

                _ = logs_client
                    .export(request)
                    .await
                    .expect("authorized gRPC request must succeed");

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("authorized gRPC request must reach downstream")
                    .expect("downstream channel must remain open");
                assert_eq!(
                    identity_claim(pdata.metadata(), "customer_id"),
                    Some(ClaimValue::one("test-subject")),
                    "authorized identity claim must be captured"
                );
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_receiver(with_arrival_fixture(
                receiver,
                &ContextFixture::builder()
                    .authorized_identity(&authorized_identity_policy())
                    .compile_standalone(),
            ))
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    /// Scenario: an HTTP receiver with a bound authorizer receives one denied
    /// request followed by one allowed request.
    /// Guarantees: the denied request returns HTTP 403 without forwarding,
    /// while the allowed request reaches the downstream channel.
    #[test]
    fn test_otlp_http_authorization_controls_forwarding() {
        let test_runtime = TestRuntime::new();
        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("127.0.0.1:{http_port}").parse().unwrap();
        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let mut config = test_config_http_only(http_listen);
        config
            .protocols
            .http
            .as_mut()
            .expect("HTTP test config")
            .wait_for_result = false;

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: Some(Box::new(PolicyAuthorizer)),
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let request = create_logs_service_request();
                let mut request_bytes = Vec::new();
                request
                    .encode(&mut request_bytes)
                    .expect("encode HTTP request");

                let (status, _) = post_otlp_http_with_authorization(
                    http_listen,
                    "/v1/logs",
                    request_bytes.clone(),
                    "Bearer denied",
                )
                .await
                .expect("denied HTTP request must return a response");
                assert_eq!(status, http::StatusCode::FORBIDDEN);

                let (status, _) = post_otlp_http_with_authorization(
                    http_listen,
                    "/v1/logs",
                    request_bytes,
                    "Bearer allowed",
                )
                .await
                .expect("allowed HTTP request must return a response");
                assert_eq!(status, http::StatusCode::OK);

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("allowed HTTP request must reach downstream")
                    .expect("downstream channel must remain open");
                let mut expected = Vec::new();
                create_logs_service_request()
                    .encode(&mut expected)
                    .expect("encode expected HTTP payload");
                assert_eq!(
                    encoded_request(&pdata, SignalType::Logs),
                    expected.as_slice()
                );

                if let Ok(Ok(_)) = timeout(Duration::from_millis(200), ctx.recv()).await {
                    panic!("denied HTTP request reached downstream");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    /// Scenario: an authorized OTLP HTTP request is handled with a subject
    /// projection policy configured on the receiver.
    /// Guarantees: the verified subject is stored under the configured context
    /// entry name on the pdata forwarded downstream.
    #[test]
    fn test_otlp_http_captures_authorized_identity() {
        let test_runtime = TestRuntime::new();
        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("127.0.0.1:{http_port}").parse().unwrap();
        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let mut config = test_config_http_only(http_listen);
        config
            .protocols
            .http
            .as_mut()
            .expect("HTTP test config")
            .wait_for_result = false;

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: Some(Box::new(PolicyAuthorizer)),
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let mut request_bytes = Vec::new();
                create_logs_service_request()
                    .encode(&mut request_bytes)
                    .expect("encode HTTP request");
                let authorization = ["Bearer", "allowed"].join(" ");

                let (status, _) = post_otlp_http_with_authorization(
                    http_listen,
                    "/v1/logs",
                    request_bytes,
                    &authorization,
                )
                .await
                .expect("authorized HTTP request must return a response");
                assert_eq!(status, http::StatusCode::OK);

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("authorized HTTP request must reach downstream")
                    .expect("downstream channel must remain open");
                assert_eq!(
                    identity_claim(pdata.metadata(), "customer_id"),
                    Some(ClaimValue::one("test-subject")),
                    "authorized identity claim must be captured"
                );
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_receiver(with_arrival_fixture(
                receiver,
                &ContextFixture::builder()
                    .authorized_identity(&authorized_identity_policy())
                    .compile_standalone(),
            ))
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    /// Scenario: an OTLP HTTP receiver has an identity projection policy but no authorizer.
    /// Guarantees: an admitted request carries no authorization-derived context entries.
    #[test]
    fn test_otlp_http_identity_policy_without_authorizer_captures_nothing() {
        let test_runtime = TestRuntime::new();
        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("127.0.0.1:{http_port}").parse().unwrap();
        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let mut config = test_config_http_only(http_listen);
        config
            .protocols
            .http
            .as_mut()
            .expect("HTTP test config")
            .wait_for_result = false;

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let mut request_bytes = Vec::new();
                create_logs_service_request()
                    .encode(&mut request_bytes)
                    .expect("encode HTTP request");

                let (status, _) = post_otlp_http(http_listen, "/v1/logs", request_bytes)
                    .await
                    .expect("HTTP request must return a response");
                assert_eq!(status, http::StatusCode::OK);

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("HTTP request must reach downstream")
                    .expect("downstream channel must remain open");
                assert!(
                    identity_claim_names(pdata.metadata()).is_empty(),
                    "unauthenticated pdata must not carry trusted identity entries"
                );
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_receiver(with_arrival_fixture(
                receiver,
                &ContextFixture::builder()
                    .authorized_identity(&authorized_identity_policy())
                    .compile_standalone(),
            ))
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    /// Test HTTP-only mode: receiver configured with only HTTP protocol (no gRPC).
    /// This matches the new flexibility matching Go collector's behavior.
    /// Scenario: The receiver enables HTTP without a gRPC listener.
    /// Guarantees: HTTP requests produce unchanged encoded OTLP with normal acknowledgment handling.
    #[test]
    fn test_otlp_http_only_mode() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 0, 0);

        // HTTP-only configuration - no gRPC!
        let config = test_config_http_only(http_listen);

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let request = create_logs_service_request();
                let mut request_bytes = Vec::new();
                request.encode(&mut request_bytes).unwrap();

                let (status, body) = post_otlp_http(http_listen, "/v1/logs", request_bytes)
                    .await
                    .expect("http request should succeed");

                assert_eq!(status, http::StatusCode::OK);

                let mut expected = Vec::new();
                ExportLogsServiceResponse::default()
                    .encode(&mut expected)
                    .unwrap();
                assert_eq!(body.as_ref(), expected.as_slice());

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let logs_pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for logs message")
                    .expect("No logs message received");

                let logs_proto = encoded_request(&logs_pdata, SignalType::Logs);

                let expected = create_logs_service_request();
                let mut expected_bytes = Vec::new();
                expected.encode(&mut expected_bytes).unwrap();
                assert_eq!(&expected_bytes, logs_proto);

                if let Some((_node_id, ack)) = next_ack(AckMsg::new(logs_pdata)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    #[test]
    fn test_otlp_http_rejects_oversized_identity_body() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 16,
            wait_for_result: false,
            max_request_body_size: 1024,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let request_bytes = vec![0u8; 2048];
                let (status, body) = post_otlp_http(http_listen, "/v1/logs", request_bytes)
                    .await
                    .expect("http request should succeed");

                assert_eq!(status, http::StatusCode::BAD_REQUEST);
                assert!(!body.is_empty());

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation(|_| async {});
    }

    #[test]
    fn test_otlp_http_rejects_oversized_gzip_body() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 16,
            wait_for_result: false,
            max_request_body_size: 1024,
            accept_compressed_requests: true,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                use flate2::Compression;
                use flate2::write::GzEncoder;
                use std::io::Write;

                let decoded = vec![0u8; 2048];
                let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(&decoded).unwrap();
                let compressed = encoder.finish().unwrap();

                let (status, body) =
                    post_otlp_http_with_encoding(http_listen, "/v1/logs", compressed, Some("gzip"))
                        .await
                        .expect("http request should succeed");

                assert_eq!(status, http::StatusCode::BAD_REQUEST);
                assert!(!body.is_empty());

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation(|_| async {});
    }

    #[test]
    fn test_otlp_http_accepts_gzip_body_exactly_at_limit() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 16,
            wait_for_result: true,
            max_request_body_size: 1024,
            accept_compressed_requests: true,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                use flate2::Compression;
                use flate2::write::GzEncoder;
                use std::io::Write;

                // Create payload that decompresses to EXACTLY the limit (1024 bytes)
                let decoded = vec![0u8; 1024];
                let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(&decoded).unwrap();
                let compressed = encoder.finish().unwrap();

                let (status, _body) =
                    post_otlp_http_with_encoding(http_listen, "/v1/logs", compressed, Some("gzip"))
                        .await
                        .expect("http request should succeed");

                // Should be accepted (not 413)
                assert_eq!(status, http::StatusCode::OK);

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let logs_pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for logs message")
                    .expect("No logs message received");

                if let Some((_node_id, ack)) = next_ack(AckMsg::new(logs_pdata)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    #[test]
    fn test_otlp_http_rejects_invalid_gzip_body_with_400() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 16,
            wait_for_result: false,
            max_request_body_size: 1024,
            accept_compressed_requests: true,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                // Not valid gzip bytes.
                let body = vec![0xde, 0xad, 0xbe, 0xef];
                let (status, resp_body) =
                    post_otlp_http_with_encoding(http_listen, "/v1/logs", body, Some("gzip"))
                        .await
                        .expect("http request should succeed");

                assert_eq!(status, http::StatusCode::BAD_REQUEST);
                assert!(!resp_body.is_empty());

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation(|_| async {});
    }

    #[test]
    fn test_otlp_http_rejects_invalid_deflate_body_with_400() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 16,
            wait_for_result: false,
            max_request_body_size: 1024,
            accept_compressed_requests: true,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                // Not valid zlib/deflate bytes.
                let body = vec![0x00, 0x00, 0x00, 0x00];
                let (status, resp_body) =
                    post_otlp_http_with_encoding(http_listen, "/v1/logs", body, Some("deflate"))
                        .await
                        .expect("http request should succeed");

                assert_eq!(status, http::StatusCode::BAD_REQUEST);
                assert!(!resp_body.is_empty());

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation(|_| async {});
    }

    #[test]
    fn test_otlp_http_timeout_late_ack_and_recovery() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 1,
            wait_for_result: true,
            timeout: Some(Duration::from_millis(200)),
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let request = create_logs_service_request();
                let mut request_bytes = Vec::new();
                request.encode(&mut request_bytes).unwrap();

                // First request: no timely ACK -> should time out.
                let (status1, body1) =
                    post_otlp_http(http_listen, "/v1/logs", request_bytes.clone())
                        .await
                        .expect("http request should succeed");
                assert_eq!(status1, http::StatusCode::SERVICE_UNAVAILABLE);
                assert!(!body1.is_empty());

                // Wait long enough for the validation side to send a late ACK and for the
                // request future to have been dropped (SlotGuard cancel).
                tokio::time::sleep(Duration::from_millis(350)).await;

                // Second request: should succeed, proving capacity/slot recovery.
                let (status2, _body2) = post_otlp_http(http_listen, "/v1/logs", request_bytes)
                    .await
                    .expect("http request should succeed");
                assert_eq!(status2, http::StatusCode::OK);

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                // Receive first pdata and intentionally ACK it late.
                let pdata1 = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for first message")
                    .expect("No first message received");

                tokio::time::sleep(Duration::from_millis(300)).await;

                if let Some((_node_id, ack)) = next_ack(AckMsg::new(pdata1)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send late Ack");
                }

                // Receive second pdata and ACK promptly so the HTTP caller succeeds.
                let pdata2 = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for second message")
                    .expect("No second message received");

                if let Some((_node_id, ack)) = next_ack(AckMsg::new(pdata2)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    // Hold a wait_for_result gRPC request in flight, then trigger shutdown
    // before any Ack or Nack is produced. The caller should receive a terminal
    // Unavailable result that carries the shutdown reason instead of hanging.
    #[test]
    fn test_otlp_grpc_wait_for_result_shutdown_returns_unavailable() {
        let test_runtime = TestRuntime::new();

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let grpc_listen: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config: test_config(grpc_listen),
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let request_started = Arc::new(tokio::sync::Notify::new());
        let scenario_started = request_started.clone();
        let validation_started = request_started.clone();
        let shutdown_reason = "shutdown while request is waiting";

        let scenario = move |ctx: TestContext<OtapPdata>| {
            let request_started = scenario_started.clone();
            Box::pin(async move {
                let endpoint = grpc_endpoint.clone();
                let request_handle = tokio::spawn(async move {
                    let mut client = LogsServiceClient::connect(endpoint).await.unwrap();
                    client.export(create_logs_service_request()).await
                });

                timeout(Duration::from_secs(3), request_started.notified())
                    .await
                    .expect("Timed out waiting for the request to reach the pipeline");

                ctx.send_shutdown(Instant::now(), shutdown_reason)
                    .await
                    .expect("Failed to send shutdown");

                let result = timeout(Duration::from_secs(3), request_handle)
                    .await
                    .expect("gRPC request should complete on shutdown")
                    .unwrap();
                let status = result.expect_err("request should fail with shutdown result");
                assert_eq!(status.code(), tonic::Code::Unavailable);
                assert!(status.message().contains("Pipeline processing failed"));
                assert!(status.message().contains(shutdown_reason));
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = move |mut ctx: NotSendValidateContext<OtapPdata>| {
            let request_started = validation_started.clone();
            Box::pin(async move {
                let _pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for gRPC message")
                    .expect("No gRPC message received");
                request_started.notify_one();
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    // Mirror the gRPC shutdown-result scenario on the OTLP HTTP path.
    // An in-flight wait_for_result request should complete with an HTTP 503
    // shutdown response instead of timing out or being dropped silently.
    #[test]
    fn test_otlp_http_wait_for_result_shutdown_returns_503() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config: test_config_http_only(http_listen),
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let request_started = Arc::new(tokio::sync::Notify::new());
        let scenario_started = request_started.clone();
        let validation_started = request_started.clone();
        let shutdown_reason = "http shutdown while waiting";

        let scenario = move |ctx: TestContext<OtapPdata>| {
            let request_started = scenario_started.clone();
            Box::pin(async move {
                let request = create_logs_service_request();
                let mut request_bytes = Vec::new();
                request.encode(&mut request_bytes).unwrap();

                let request_handle = tokio::spawn(async move {
                    post_otlp_http(http_listen, "/v1/logs", request_bytes).await
                });

                timeout(Duration::from_secs(3), request_started.notified())
                    .await
                    .expect("Timed out waiting for the HTTP request to reach the pipeline");

                ctx.send_shutdown(Instant::now(), shutdown_reason)
                    .await
                    .expect("Failed to send shutdown");

                let (status, body) = timeout(Duration::from_secs(3), request_handle)
                    .await
                    .expect("HTTP request should complete on shutdown")
                    .unwrap()
                    .expect("HTTP request should return a response");
                assert_eq!(status, http::StatusCode::SERVICE_UNAVAILABLE);

                let rpc_status = RpcStatus::decode(body.as_ref()).expect("Should decode RpcStatus");
                assert_eq!(rpc_status.code, 14);
                assert!(rpc_status.message.contains("Pipeline processing failed"));
                assert!(rpc_status.message.contains(shutdown_reason));
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = move |mut ctx: NotSendValidateContext<OtapPdata>| {
            let request_started = validation_started.clone();
            Box::pin(async move {
                let _pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for HTTP message")
                    .expect("No HTTP message received");
                request_started.notify_one();
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    #[test]
    fn test_otlp_http_accepts_zstd_body() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 16,
            wait_for_result: false,
            max_request_body_size: 1024 * 1024,
            accept_compressed_requests: true,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let request = create_logs_service_request();
                let mut request_bytes = Vec::new();
                request.encode(&mut request_bytes).unwrap();

                let compressed = zstd::stream::encode_all(request_bytes.as_slice(), 0).unwrap();
                let (status, _body) =
                    post_otlp_http_with_encoding(http_listen, "/v1/logs", compressed, Some("zstd"))
                        .await
                        .expect("http request should succeed");

                assert_eq!(status, http::StatusCode::OK);

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                // The HTTP acceptance path should return as soon as the request is accepted,
                // so observe the delivery without waiting on the ACK handshake.
                let _logs_pdata = timeout(Duration::from_secs(10), ctx.recv())
                    .await
                    .expect("Timed out waiting for logs message")
                    .expect("No logs message received");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    #[test]
    fn test_otlp_http_rejects_invalid_zstd_body_with_400() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 16,
            wait_for_result: false,
            max_request_body_size: 1024,
            accept_compressed_requests: true,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                // Not valid zstd bytes.
                let body = vec![0xde, 0xad, 0xbe, 0xef];
                let (status, resp_body) =
                    post_otlp_http_with_encoding(http_listen, "/v1/logs", body, Some("zstd"))
                        .await
                        .expect("http request should succeed");

                assert_eq!(status, http::StatusCode::BAD_REQUEST);
                assert!(!resp_body.is_empty());

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation(|_| async {});
    }

    #[test]
    fn test_otlp_http_rejects_compressed_when_disabled() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 16,
            wait_for_result: false,
            max_request_body_size: 1024 * 1024,
            accept_compressed_requests: false, // Explicitly disable compression
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                use flate2::Compression;
                use flate2::write::GzEncoder;
                use std::io::Write;

                // Create valid gzip compressed data
                let request = create_logs_service_request();
                let mut request_bytes = Vec::new();
                request.encode(&mut request_bytes).unwrap();

                let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(&request_bytes).unwrap();
                let compressed = encoder.finish().unwrap();

                // Send compressed request when compression is disabled
                let (status, body) =
                    post_otlp_http_with_encoding(http_listen, "/v1/logs", compressed, Some("gzip"))
                        .await
                        .expect("http request should succeed");

                // Should reject with 415 Unsupported Media Type
                assert_eq!(status, http::StatusCode::UNSUPPORTED_MEDIA_TYPE);
                assert!(body.is_empty());

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation(|_| async {});
    }

    #[test]
    fn test_otlp_receiver_nack() {
        let test_runtime = TestRuntime::new();

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let addr: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config: test_config(addr),
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let nack_scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let mut logs_client = LogsServiceClient::connect(grpc_endpoint.clone())
                    .await
                    .expect("Failed to connect to server");

                let result = logs_client.export(create_logs_service_request()).await;

                assert!(result.is_err(), "Expected error response");
                let status = result.unwrap_err();

                // Verify we get UNAVAILABLE status code
                assert_eq!(status.code(), tonic::Code::Unavailable);
                assert!(status.message().contains("Test nack reason"));
                assert!(status.message().contains("Pipeline processing failed"));

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let nack_validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                // Receive the logs pdata, create Nack message and send it back
                let logs_pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for logs message")
                    .expect("No logs message received");

                let nack = NackMsg::new("Test nack reason", logs_pdata);
                if let Some((_node_id, nack)) = next_nack(nack) {
                    ctx.send_control_msg(NodeControlMsg::Nack(nack))
                        .await
                        .expect("Failed to send Nack");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(nack_scenario)
            .run_validation_concurrent(nack_validation);
    }

    fn run_otlp_grpc_rate_limit_rejection_test(oversized: bool) {
        let test_runtime = TestRuntime::new();

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let addr: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let memory_pressure_state = pipeline_ctx.memory_pressure_state();
        memory_pressure_state
            .set_level_for_tests(otel_arrow_dfe_engine::memory_limiter::MemoryPressureLevel::Soft);
        memory_pressure_state.configure(
            otel_arrow_dfe_engine::memory_limiter::MemoryPressureBehaviorConfig {
                retry_after_secs: 7,
                fail_readiness_on_hard: true,
                mode: MemoryLimiterMode::Enforce,
            },
        );
        let admission_state =
            SharedReceiverAdmissionState::from_process_state(&memory_pressure_state);
        let request_weight = create_logs_service_request().encoded_len() as u64;
        assert!(request_weight > 1);
        let burst = if oversized {
            request_weight - 1
        } else {
            request_weight
        };
        let rate_limiter = shared_rate_gate(
            RateLimiterPolicy {
                enforcement: RateLimitEnforcement::Enforce,
                aggregation: RateLimitAggregation::ReceiverInstance,
                unit: RateLimitUnit::RequestBytes,
                pressure: RateLimitPressure::Soft,
                token_bucket: TokenBucketPolicy {
                    // Keep the bucket saturated for the entire test so the request
                    // deterministically reaches the pre-decode rejection path.
                    allow: 1,
                    interval: Duration::from_secs(60 * 60),
                    burst: Some(burst),
                },
            },
            admission_state.clone(),
        );
        if !oversized {
            assert_eq!(
                rate_limiter.admit(request_weight, AdmissionContext::EMPTY),
                AdmissionDecision::Admit
            );
        }

        let metrics = Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx)));
        let scenario_metrics = metrics.clone();
        let authorization_calls = Arc::new(AtomicUsize::new(0));

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config: test_config(addr),
                metrics,
                rate_limiter: Some(rate_limiter),
                global_max_concurrent_requests: None,
                authorizer: (!oversized).then(|| {
                    Box::new(CountingAuthorizer(authorization_calls.clone()))
                        as Box<dyn BearerTokenAuthorizer>
                }),
                admission_state,
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            let authorization_calls = authorization_calls.clone();
            Box::pin(async move {
                let mut logs_client = LogsServiceClient::connect(grpc_endpoint.clone())
                    .await
                    .expect("Failed to connect to server");

                let mut request = tonic::Request::new(create_logs_service_request());
                _ = request
                    .metadata_mut()
                    .insert("authorization", "Bearer allowed".parse().unwrap());
                let result = logs_client.export(request).await;

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");

                let status = result.expect_err("rate limit should reject request");

                assert_eq!(status.code(), tonic::Code::ResourceExhausted);
                let (expected_message, expected_pushback) = if oversized {
                    ("request exceeds rate limit burst", Some("-1"))
                } else {
                    ("rate limit", None)
                };
                assert_eq!(status.message(), expected_message);
                assert_eq!(
                    status
                        .metadata()
                        .get("grpc-retry-pushback-ms")
                        .and_then(|value| value.to_str().ok()),
                    expected_pushback
                );
                if !oversized {
                    assert_eq!(authorization_calls.load(Ordering::Relaxed), 0);
                }

                {
                    let metrics = scenario_metrics.lock();
                    assert_eq!(
                        metrics
                            .rejections_for(
                                OtlpProtocol::Grpc,
                                ReceiverRejectionErrorType::RateLimit,
                            )
                            .requests
                            .get(),
                        1
                    );
                    assert_eq!(
                        metrics
                            .requests_for(SignalType::Logs, OtlpProtocol::Grpc)
                            .accepted
                            .get(),
                        0
                    );
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation(|mut ctx| async move {
                assert!(matches!(ctx.recv().await, Err(RecvError::Closed)));
            });
    }

    fn run_otlp_grpc_under_capacity_rate_limit_test(enforcement: RateLimitEnforcement) {
        let test_runtime = TestRuntime::new();
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://127.0.0.1:{grpc_port}");
        let grpc_listen: SocketAddr = format!("127.0.0.1:{grpc_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let memory_pressure_state = pipeline_ctx.memory_pressure_state();
        memory_pressure_state
            .set_level_for_tests(otel_arrow_dfe_engine::memory_limiter::MemoryPressureLevel::Soft);
        let admission_state =
            SharedReceiverAdmissionState::from_process_state(&memory_pressure_state);

        let request = create_logs_service_request();
        let request_weight = request.encoded_len() as u64;
        let rate_limiter = shared_rate_gate(
            RateLimiterPolicy {
                enforcement,
                aggregation: RateLimitAggregation::ReceiverInstance,
                unit: RateLimitUnit::RequestBytes,
                pressure: RateLimitPressure::Soft,
                token_bucket: TokenBucketPolicy {
                    allow: request_weight * 2,
                    interval: Duration::from_secs(1),
                    burst: Some(request_weight * 2),
                },
            },
            admission_state.clone(),
        );
        let metrics = Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx)));
        let scenario_metrics = metrics.clone();

        let mut config = test_config(grpc_listen);
        config
            .protocols
            .grpc
            .as_mut()
            .expect("gRPC should be configured")
            .wait_for_result = false;
        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics,
                rate_limiter: Some(rate_limiter),
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state,
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let mut logs_client = LogsServiceClient::connect(grpc_endpoint)
                    .await
                    .expect("Failed to connect to server");
                let response = logs_client
                    .export(create_logs_service_request())
                    .await
                    .expect("under-capacity request should be admitted")
                    .into_inner();
                assert_eq!(response, ExportLogsServiceResponse::default());

                {
                    let metrics = scenario_metrics.lock();
                    let requests = metrics.requests_for(SignalType::Logs, OtlpProtocol::Grpc);
                    assert_eq!(requests.accepted.get(), 1);
                    assert_eq!(
                        metrics
                            .rejections_for(
                                OtlpProtocol::Grpc,
                                ReceiverRejectionErrorType::RateLimit,
                            )
                            .requests
                            .get(),
                        0
                    );
                }

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = move |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for admitted gRPC request")
                    .expect("No admitted gRPC request received");
                let proto = encoded_request(&pdata, SignalType::Logs);
                let mut expected = Vec::new();
                request.encode(&mut expected).unwrap();
                assert_eq!(proto, expected.as_slice());
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation(validation);
    }

    /// Scenario: an enforcing gRPC limiter has capacity while soft pressure is active.
    /// Guarantees: the request follows the normal response, forwarding, and metrics path.
    #[test]
    fn test_otlp_grpc_enforce_under_capacity_is_transparent() {
        run_otlp_grpc_under_capacity_rate_limit_test(RateLimitEnforcement::Enforce);
    }

    /// Scenario: an observe-only gRPC limiter has capacity while soft pressure is active.
    /// Guarantees: the request follows the normal response, forwarding, and metrics path.
    #[test]
    fn test_otlp_grpc_observe_only_under_capacity_is_transparent() {
        run_otlp_grpc_under_capacity_rate_limit_test(RateLimitEnforcement::ObserveOnly);
    }

    /// Scenario: an OTLP gRPC request reaches a saturated bucket before its weight is known.
    /// Guarantees: the client receives a generic resource-exhausted response without
    /// request-specific pushback, and neither authorization nor admission runs.
    #[test]
    fn test_otlp_grpc_transient_rate_limit_rejection() {
        run_otlp_grpc_rate_limit_rejection_test(false);
    }

    /// Scenario: an OTLP gRPC request is larger than the configured burst.
    /// Guarantees: the client receives non-retryable pushback and the request is not admitted.
    #[test]
    fn test_otlp_grpc_oversized_rate_limit_rejection() {
        run_otlp_grpc_rate_limit_rejection_test(true);
    }

    fn run_otlp_http_under_capacity_rate_limit_test(enforcement: RateLimitEnforcement) {
        let test_runtime = TestRuntime::new();
        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("127.0.0.1:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let memory_pressure_state = pipeline_ctx.memory_pressure_state();
        memory_pressure_state
            .set_level_for_tests(otel_arrow_dfe_engine::memory_limiter::MemoryPressureLevel::Soft);
        let admission_state =
            SharedReceiverAdmissionState::from_process_state(&memory_pressure_state);

        let request = create_logs_service_request();
        let mut request_bytes = Vec::new();
        request.encode(&mut request_bytes).unwrap();
        let expected_request_bytes = request_bytes.clone();
        let request_weight = request_bytes.len() as u64;
        let rate_limiter = shared_rate_gate(
            RateLimiterPolicy {
                enforcement,
                aggregation: RateLimitAggregation::ReceiverInstance,
                unit: RateLimitUnit::RequestBytes,
                pressure: RateLimitPressure::Soft,
                token_bucket: TokenBucketPolicy {
                    allow: request_weight * 2,
                    interval: Duration::from_secs(1),
                    burst: Some(request_weight * 2),
                },
            },
            admission_state.clone(),
        );
        let metrics = Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx)));
        let scenario_metrics = metrics.clone();

        let mut config = test_config_http_only(http_listen);
        config
            .protocols
            .http
            .as_mut()
            .expect("HTTP should be configured")
            .wait_for_result = false;
        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics,
                rate_limiter: Some(rate_limiter),
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state,
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let (status, body) = post_otlp_http(http_listen, "/v1/logs", request_bytes.clone())
                    .await
                    .expect("HTTP request should succeed");
                assert_eq!(status, http::StatusCode::OK);
                let mut expected_body = Vec::new();
                ExportLogsServiceResponse::default()
                    .encode(&mut expected_body)
                    .unwrap();
                assert_eq!(body.as_ref(), expected_body.as_slice());

                {
                    let metrics = scenario_metrics.lock();
                    let requests = metrics.requests_for(SignalType::Logs, OtlpProtocol::Http);
                    assert_eq!(requests.accepted.get(), 1);
                    assert_eq!(
                        metrics
                            .rejections_for(
                                OtlpProtocol::Http,
                                ReceiverRejectionErrorType::RateLimit,
                            )
                            .requests
                            .get(),
                        0
                    );
                }

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = move |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for admitted HTTP request")
                    .expect("No admitted HTTP request received");
                let proto = encoded_request(&pdata, SignalType::Logs);
                assert_eq!(proto, expected_request_bytes.as_slice());
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation(validation);
    }

    /// Scenario: an enforcing HTTP limiter has capacity while soft pressure is active.
    /// Guarantees: the request follows the normal response, forwarding, and metrics path.
    #[test]
    fn test_otlp_http_enforce_under_capacity_is_transparent() {
        run_otlp_http_under_capacity_rate_limit_test(RateLimitEnforcement::Enforce);
    }

    /// Scenario: an observe-only HTTP limiter has capacity while soft pressure is active.
    /// Guarantees: the request follows the normal response, forwarding, and metrics path.
    #[test]
    fn test_otlp_http_observe_only_under_capacity_is_transparent() {
        run_otlp_http_under_capacity_rate_limit_test(RateLimitEnforcement::ObserveOnly);
    }

    /// Scenario: an OTLP HTTP request is larger than the configured rate-limit burst.
    /// Guarantees: HTTP returns non-retryable 413 without forwarding or admission metrics.
    #[test]
    fn test_otlp_http_oversized_rate_limit_rejection() {
        let test_runtime = TestRuntime::new();
        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("127.0.0.1:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let memory_pressure_state = pipeline_ctx.memory_pressure_state();
        memory_pressure_state
            .set_level_for_tests(otel_arrow_dfe_engine::memory_limiter::MemoryPressureLevel::Soft);
        let admission_state =
            SharedReceiverAdmissionState::from_process_state(&memory_pressure_state);

        let request = create_logs_service_request();
        let mut request_bytes = Vec::new();
        request.encode(&mut request_bytes).unwrap();
        let request_weight = request_bytes.len() as u64;
        assert!(request_weight > 1);
        let rate_limiter = shared_rate_gate(
            RateLimiterPolicy {
                enforcement: RateLimitEnforcement::Enforce,
                aggregation: RateLimitAggregation::ReceiverInstance,
                unit: RateLimitUnit::RequestBytes,
                pressure: RateLimitPressure::Soft,
                token_bucket: TokenBucketPolicy {
                    allow: request_weight,
                    interval: Duration::from_secs(1),
                    burst: Some(request_weight - 1),
                },
            },
            admission_state.clone(),
        );
        let metrics = Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx)));
        let scenario_metrics = metrics.clone();

        let mut config = test_config_http_only(http_listen);
        config
            .protocols
            .http
            .as_mut()
            .expect("HTTP should be configured")
            .wait_for_result = false;
        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics,
                rate_limiter: Some(rate_limiter),
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state,
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let (status, headers, _body) =
                    post_otlp_http_response(http_listen, "/v1/logs", request_bytes)
                        .await
                        .expect("HTTP request should succeed");
                assert_eq!(status, http::StatusCode::PAYLOAD_TOO_LARGE);
                assert!(!headers.contains_key(RETRY_AFTER));

                {
                    let metrics = scenario_metrics.lock();
                    assert_eq!(
                        metrics
                            .rejections_for(
                                OtlpProtocol::Http,
                                ReceiverRejectionErrorType::RateLimit,
                            )
                            .requests
                            .get(),
                        1
                    );
                    assert_eq!(
                        metrics
                            .requests_for(SignalType::Logs, OtlpProtocol::Http)
                            .accepted
                            .get(),
                        0
                    );
                }

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation(|mut ctx| async move {
                assert!(matches!(ctx.recv().await, Err(RecvError::Closed)));
            });
    }

    #[test]
    fn test_otlp_http_receiver_nack() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 16,
            wait_for_result: true, // Enable wait_for_result to test NACK path
            max_request_body_size: 1024 * 1024,
            accept_compressed_requests: true,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let nack_scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                // Send HTTP request
                let request = create_logs_service_request();
                let mut request_bytes = Vec::new();
                request.encode(&mut request_bytes).unwrap();

                let (status, body) = post_otlp_http(http_listen, "/v1/logs", request_bytes)
                    .await
                    .expect("http request should succeed");

                // Should receive 503 Service Unavailable with NACK reason
                assert_eq!(status, http::StatusCode::SERVICE_UNAVAILABLE);
                assert!(!body.is_empty(), "Response body should contain NACK reason");

                // Decode the RpcStatus response
                let rpc_status = RpcStatus::decode(body.as_ref()).expect("Should decode RpcStatus");

                // Verify the NACK reason is included
                assert_eq!(rpc_status.code, 14); // gRPC UNAVAILABLE code
                assert!(
                    rpc_status.message.contains("Test nack reason"),
                    "Response should contain nack reason, got: {}",
                    rpc_status.message
                );
                assert!(
                    rpc_status.message.contains("Pipeline processing failed"),
                    "Response should contain error prefix, got: {}",
                    rpc_status.message
                );

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let nack_validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                // Receive the logs pdata, create Nack message and send it back
                let logs_pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for logs message")
                    .expect("No logs message received");

                let nack = NackMsg::new("Test nack reason", logs_pdata);
                if let Some((_node_id, nack)) = next_nack(nack) {
                    ctx.send_control_msg(NodeControlMsg::Nack(nack))
                        .await
                        .expect("Failed to send Nack");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(nack_scenario)
            .run_validation_concurrent(nack_validation);
    }

    #[test]
    fn test_http_rejects_non_protobuf_content_type() {
        let test_runtime = TestRuntime::new();

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{grpc_addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 1000,
            wait_for_result: true,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let request = create_logs_service_request();
                let mut request_bytes = Vec::new();
                request.encode(&mut request_bytes).unwrap();

                // Send with JSON content type
                let stream = TcpStream::connect(http_listen).await.unwrap();
                let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await.unwrap();
                _ = tokio::spawn(async move {
                    let _ = conn.await;
                });

                let req = http::Request::builder()
                    .method(Method::POST)
                    .uri("/v1/logs")
                    .header(HOST, "localhost")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Full::new(Bytes::from(request_bytes)))
                    .unwrap();

                let resp = sender.send_request(req).await.unwrap();
                assert_eq!(resp.status(), http::StatusCode::UNSUPPORTED_MEDIA_TYPE);

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        // No validation needed - request rejected at HTTP layer before reaching the pipeline
        let validation = |mut _ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {}) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    #[test]
    fn test_http_accepts_protobuf_with_charset() {
        let test_runtime = TestRuntime::new();

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{grpc_addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 1000,
            wait_for_result: true,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let request = create_logs_service_request();
                let mut request_bytes = Vec::new();
                request.encode(&mut request_bytes).unwrap();

                // Send with UTF-8 charset suffix
                let stream = TcpStream::connect(http_listen).await.unwrap();
                let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await.unwrap();
                _ = tokio::spawn(async move {
                    let _ = conn.await;
                });

                let req = http::Request::builder()
                    .method(Method::POST)
                    .uri("/v1/logs")
                    .header(HOST, "localhost")
                    .header(CONTENT_TYPE, "application/x-protobuf; charset=utf-8")
                    .body(Full::new(Bytes::from(request_bytes)))
                    .unwrap();

                let resp = sender.send_request(req).await.unwrap();
                assert_eq!(resp.status(), http::StatusCode::OK);

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let logs_pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for logs message")
                    .expect("No logs message received");

                if let Some((_node_id, ack)) = next_ack(AckMsg::new(logs_pdata)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    #[test]
    fn test_http_unknown_path_returns_404_even_for_get() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();
        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));
        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 16,
            wait_for_result: false,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let (status, body) = send_http_request(http_listen, Method::GET, "/v1/unknown")
                    .await
                    .expect("http request should succeed");
                assert_eq!(status, http::StatusCode::NOT_FOUND);
                assert!(body.is_empty());

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation(|_| async {});
    }

    #[test]
    fn test_http_known_path_returns_405_for_get() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();
        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));
        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 16,
            wait_for_result: false,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let (status, body) = send_http_request(http_listen, Method::GET, "/v1/logs")
                    .await
                    .expect("http request should succeed");
                assert_eq!(status, http::StatusCode::METHOD_NOT_ALLOWED);
                assert!(body.is_empty());

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation(|_| async {});
    }

    #[test]
    fn test_mixed_protocol_concurrent_traffic() {
        let test_runtime = TestRuntime::new();

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let grpc_listen: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{grpc_addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        // Enable wait_for_result for both
        config.protocols.grpc.as_mut().unwrap().wait_for_result = true;
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 1000,
            wait_for_result: true,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let mut handles = Vec::new();

                // Launch 5 gRPC requests
                for _ in 0..5 {
                    let endpoint = grpc_endpoint.clone();
                    handles.push(tokio::spawn(async move {
                        let mut client = LogsServiceClient::connect(endpoint).await.unwrap();
                        let result = client.export(create_logs_service_request()).await;
                        assert!(result.is_ok(), "gRPC request failed");
                    }));
                }

                // Launch 5 HTTP requests
                for _ in 0..5 {
                    let addr = http_listen;
                    handles.push(tokio::spawn(async move {
                        let request = create_logs_service_request();
                        let mut request_bytes = Vec::new();
                        request.encode(&mut request_bytes).unwrap();
                        let (status, _) = post_otlp_http(addr, "/v1/logs", request_bytes)
                            .await
                            .unwrap();
                        assert_eq!(status, http::StatusCode::OK, "HTTP request failed");
                    }));
                }

                // Wait for all requests to complete
                for handle in handles {
                    handle.await.unwrap();
                }

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        // We expect 10 requests total
        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                for _ in 0..10 {
                    let pdata = timeout(Duration::from_secs(5), ctx.recv())
                        .await
                        .expect("Timed out waiting for message")
                        .expect("No message received");

                    // Ack everything so the clients unblock and succeed
                    if let Some((_node_id, ack)) = next_ack(AckMsg::new(pdata)) {
                        ctx.send_control_msg(NodeControlMsg::Ack(ack))
                            .await
                            .expect("Failed to send Ack");
                    }
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    #[test]
    fn test_shared_concurrency_across_grpc_and_http() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{addr}:{grpc_port}");
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();

        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));

        let metrics_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(metrics_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config
            .protocols
            .grpc
            .as_mut()
            .unwrap()
            .max_concurrent_requests = 1;
        config.protocols.grpc.as_mut().unwrap().wait_for_result = true;
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 1,
            wait_for_result: false,
            timeout: Some(Duration::from_millis(200)),
            ..Default::default()
        });

        // Coordinate between scenario and validation so we only fire the HTTP request once the
        // gRPC request has definitely reached the receiver (and therefore acquired the shared
        // permit).
        let grpc_started = Arc::new(tokio::sync::Notify::new());
        let grpc_started_scenario = grpc_started.clone();
        let grpc_started_validation = grpc_started.clone();

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: Some(1),
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let grpc_started = grpc_started_scenario.clone();

                // Start one gRPC request that will hold the single shared permit.
                let endpoint = grpc_endpoint.clone();
                let grpc_handle = tokio::spawn(async move {
                    let mut client = LogsServiceClient::connect(endpoint).await.unwrap();
                    client.export(create_logs_service_request()).await
                });

                // Wait until the validation side observes the gRPC request.
                timeout(Duration::from_secs(3), grpc_started.notified())
                    .await
                    .expect("Timed out waiting for gRPC to start");

                // While gRPC is in-flight, HTTP should be unable to acquire a permit and should
                // return 503 (permit acquisition timeout).
                let request = create_logs_service_request();
                let mut request_bytes = Vec::new();
                request.encode(&mut request_bytes).unwrap();

                let (status, _body) = post_otlp_http(http_listen, "/v1/logs", request_bytes)
                    .await
                    .expect("HTTP request should return a response");

                assert_eq!(
                    status,
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    "HTTP should be rejected while gRPC holds the shared permit"
                );

                // The validation side will ACK the gRPC request; it should then complete.
                let grpc_result = grpc_handle.await.unwrap();
                assert!(grpc_result.is_ok(), "gRPC request should succeed after ACK");

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let grpc_started = grpc_started_validation.clone();
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for gRPC message")
                    .expect("No gRPC message received");

                grpc_started.notify_one();

                // Hold the request long enough for the HTTP request to observe permit contention.
                tokio::time::sleep(Duration::from_millis(300)).await;

                if let Some((_node_id, ack)) = next_ack(AckMsg::new(pdata)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    // Run the receiver-side DST sweep for wait_for_result completion.
    // The seeded scenarios cover normal Ack, temporary Nack, permanent Nack,
    // and shutdown-forced completion without standing up real network servers.
    #[test]
    fn dst_otlp_wait_for_result_shutdown_seeded() {
        for seed in dst_seeds(&[7, 23, 61], 8) {
            futures::executor::block_on(run_wait_for_result_dst_seed(seed));
        }
    }

    // -- Transport header capture tests ----------------------------------------

    /// Helper: builds a capture policy that matches the given header names.
    fn capture_policy_for(header_names: &[&str]) -> HeaderCapturePolicy {
        HeaderCapturePolicy::new(
            CaptureDefaults::default(),
            header_names
                .iter()
                .map(|name| CaptureRule {
                    match_names: vec![context_name(name)],
                    store_as: None,
                    sensitive: false,
                    value_kind: None,
                    transform: Default::default(),
                })
                .collect(),
        )
    }

    /// Helper: sends an HTTP POST with additional custom headers.
    async fn post_otlp_http_with_headers(
        addr: SocketAddr,
        path: &'static str,
        body: Vec<u8>,
        extra_headers: &[(&str, &str)],
    ) -> Result<(http::StatusCode, Bytes), Box<dyn std::error::Error + Send + Sync>> {
        let stream = TcpStream::connect(addr).await?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await?;
        _ = tokio::spawn(async move {
            let _ = conn.await;
        });

        let mut builder = http::Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/x-protobuf");

        for (name, value) in extra_headers {
            builder = builder.header(*name, *value);
        }

        let req = builder.body(Full::new(Bytes::from(body)))?;

        let resp = sender.send_request(req).await?;
        let status = resp.status();
        let body = resp.into_body().collect().await?.to_bytes();
        Ok((status, body))
    }

    /// Scenario: a gRPC export carries an `x-tenant-id` metadata entry and the
    /// receiver's arrival binding captures that header.
    /// Guarantees: the forwarded pdata carries exactly one captured
    /// `x-tenant-id` header with the sent text value.
    #[cfg_attr(any(windows), ignore = "Skipping on Windows due to flakiness")]
    #[test]
    fn test_otlp_grpc_transport_header_capture() {
        let test_runtime = TestRuntime::new();

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let addr: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config: test_config(addr),
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let capture_policy = capture_policy_for(&["x-tenant-id"]);

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let mut logs_client = LogsServiceClient::connect(grpc_endpoint.clone())
                    .await
                    .expect("Failed to connect to gRPC server");

                let mut request = tonic::Request::new(create_logs_service_request());
                _ = request
                    .metadata_mut()
                    .insert("x-tenant-id", "acme".parse().unwrap());

                let _response = logs_client
                    .export(request)
                    .await
                    .expect("gRPC export should succeed");

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");

                // Wait for server to shut down.
                timeout(Duration::from_secs(1), async {
                    loop {
                        if LogsServiceClient::connect(grpc_endpoint.clone())
                            .await
                            .is_err()
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("Server did not shut down");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for logs message")
                    .expect("No logs message received");

                // Verify transport headers were captured.
                let headers = captured_headers(pdata.metadata())
                    .expect("pdata should have transport headers when capture policy is set");
                let tenant_headers: Vec<_> = headers.find_by_name("x-tenant-id").collect();
                assert_eq!(
                    tenant_headers.len(),
                    1,
                    "should capture exactly one x-tenant-id header"
                );
                assert_eq!(
                    tenant_headers[0].value_as_str(),
                    Some("acme"),
                    "captured header value should match"
                );

                // ACK to unblock the gRPC handler.
                if let Some((_node_id, ack)) = next_ack(AckMsg::new(pdata)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_receiver(with_arrival_fixture(
                receiver,
                &ContextFixture::builder()
                    .header_capture(&capture_policy)
                    .compile_standalone(),
            ))
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    /// Scenario: a gRPC export carries a binary `x-trace-bin` metadata entry and
    /// the receiver's arrival binding captures that header.
    /// Guarantees: the captured header holds the raw decoded bytes rather than
    /// the base64 wire encoding, so downstream gRPC propagation does not
    /// double-encode it.
    #[cfg_attr(any(windows), ignore = "Skipping on Windows due to flakiness")]
    #[test]
    fn test_otlp_grpc_transport_header_capture_binary() {
        let test_runtime = TestRuntime::new();

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let addr: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config: test_config(addr),
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let capture_policy = capture_policy_for(&["x-trace-bin"]);

        let raw_bytes: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let raw_bytes_for_validation = raw_bytes.clone();

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let mut logs_client = LogsServiceClient::connect(grpc_endpoint.clone())
                    .await
                    .expect("Failed to connect to gRPC server");

                let mut request = tonic::Request::new(create_logs_service_request());
                _ = request.metadata_mut().insert_bin(
                    "x-trace-bin",
                    tonic::metadata::BinaryMetadataValue::from_bytes(&raw_bytes),
                );

                let _response = logs_client
                    .export(request)
                    .await
                    .expect("gRPC export should succeed");

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");

                // Wait for server to shut down.
                timeout(Duration::from_secs(1), async {
                    loop {
                        if LogsServiceClient::connect(grpc_endpoint.clone())
                            .await
                            .is_err()
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("Server did not shut down");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = move |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for logs message")
                    .expect("No logs message received");

                // Verify transport headers contain the raw decoded bytes,
                // not the base64 wire encoding.
                let headers = captured_headers(pdata.metadata())
                    .expect("pdata should have transport headers when capture policy is set");
                let trace_headers: Vec<_> = headers.find_by_name("x-trace-bin").collect();
                assert_eq!(
                    trace_headers.len(),
                    1,
                    "should capture exactly one x-trace-bin header"
                );
                assert_eq!(
                    trace_headers[0].value.bytes,
                    raw_bytes_for_validation.as_slice(),
                    "captured binary header should contain raw decoded bytes, not base64 wire form"
                );

                // ACK to unblock the gRPC handler.
                if let Some((_node_id, ack)) = next_ack(AckMsg::new(pdata)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_receiver(with_arrival_fixture(
                receiver,
                &ContextFixture::builder()
                    .header_capture(&capture_policy)
                    .compile_standalone(),
            ))
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    /// Scenario: a gRPC export carries an `x-tenant-id` metadata entry but the
    /// receiver has no header capture policy.
    /// Guarantees: the forwarded pdata carries no captured transport headers.
    #[cfg_attr(any(windows), ignore = "Skipping on Windows due to flakiness")]
    #[test]
    fn test_otlp_grpc_no_transport_headers_without_policy() {
        let test_runtime = TestRuntime::new();

        let grpc_addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_endpoint = format!("http://{grpc_addr}:{grpc_port}");
        let addr: SocketAddr = format!("{grpc_addr}:{grpc_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config: test_config(addr),
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let mut logs_client = LogsServiceClient::connect(grpc_endpoint.clone())
                    .await
                    .expect("Failed to connect to gRPC server");

                let mut request = tonic::Request::new(create_logs_service_request());
                _ = request
                    .metadata_mut()
                    .insert("x-tenant-id", "acme".parse().unwrap());

                let _response = logs_client
                    .export(request)
                    .await
                    .expect("gRPC export should succeed");

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");

                timeout(Duration::from_secs(1), async {
                    loop {
                        if LogsServiceClient::connect(grpc_endpoint.clone())
                            .await
                            .is_err()
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("Server did not shut down");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for logs message")
                    .expect("No logs message received");

                // Without a capture policy, transport headers should be absent.
                assert!(
                    captured_headers(pdata.metadata()).is_none(),
                    "pdata should NOT have transport headers when no capture policy is set"
                );

                if let Some((_node_id, ack)) = next_ack(AckMsg::new(pdata)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        // Note: no header capture is configured for the arrival receiver.
        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    /// Scenario: an HTTP export carries an `x-tenant-id` request header and the
    /// receiver's arrival binding captures that header.
    /// Guarantees: the forwarded pdata carries exactly one captured
    /// `x-tenant-id` header with the sent text value.
    #[cfg_attr(any(windows), ignore = "Skipping on Windows due to flakiness")]
    #[test]
    fn test_otlp_http_transport_header_capture() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let grpc_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let grpc_listen: SocketAddr = format!("{addr}:{grpc_port}").parse().unwrap();
        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut config = test_config(grpc_listen);
        config.protocols.http = Some(HttpServerSettings {
            listening_addr: http_listen,
            max_concurrent_requests: 1000,
            wait_for_result: true,
            ..Default::default()
        });

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config,
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let capture_policy = capture_policy_for(&["x-tenant-id"]);

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let request = create_logs_service_request();
                let mut request_bytes = Vec::new();
                request.encode(&mut request_bytes).unwrap();

                let (status, _body) = post_otlp_http_with_headers(
                    http_listen,
                    "/v1/logs",
                    request_bytes,
                    &[("x-tenant-id", "acme")],
                )
                .await
                .expect("HTTP request should succeed");

                assert_eq!(status, http::StatusCode::OK);

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for logs message")
                    .expect("No logs message received");

                // Verify transport headers were captured from HTTP headers.
                let headers = captured_headers(pdata.metadata())
                    .expect("pdata should have transport headers when capture policy is set");
                let tenant_headers: Vec<_> = headers.find_by_name("x-tenant-id").collect();
                assert_eq!(
                    tenant_headers.len(),
                    1,
                    "should capture exactly one x-tenant-id header"
                );
                assert_eq!(
                    tenant_headers[0].value_as_str(),
                    Some("acme"),
                    "captured header value should match"
                );

                if let Some((_node_id, ack)) = next_ack(AckMsg::new(pdata)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_receiver(with_arrival_fixture(
                receiver,
                &ContextFixture::builder()
                    .header_capture(&capture_policy)
                    .compile_standalone(),
            ))
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    /// Scenario: an HTTP export carries an `x-tenant-id` request header but the
    /// receiver has no header capture policy.
    /// Guarantees: the forwarded pdata carries no captured transport headers.
    #[test]
    fn test_otlp_http_no_transport_headers_without_policy() {
        let test_runtime = TestRuntime::new();

        let addr = "127.0.0.1";
        let http_port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let http_listen: SocketAddr = format!("{addr}:{http_port}").parse().unwrap();

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(OTLP_RECEIVER_URN));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let receiver = ReceiverWrapper::shared(
            OTLPReceiver {
                config: test_config_http_only(http_listen),
                metrics: Arc::new(Mutex::new(OtlpReceiverMetrics::register(&pipeline_ctx))),
                rate_limiter: None,
                global_max_concurrent_requests: None,
                authorizer: None,
                admission_state: SharedReceiverAdmissionState::from_process_state(
                    &pipeline_ctx.memory_pressure_state(),
                ),
            },
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                let request = create_logs_service_request();
                let mut request_bytes = Vec::new();
                request.encode(&mut request_bytes).unwrap();

                let (status, _body) = post_otlp_http_with_headers(
                    http_listen,
                    "/v1/logs",
                    request_bytes,
                    &[("x-tenant-id", "acme")],
                )
                .await
                .expect("HTTP request should succeed");

                assert_eq!(status, http::StatusCode::OK);

                ctx.send_shutdown(Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for logs message")
                    .expect("No logs message received");

                // Without a capture policy, transport headers should be absent.
                assert!(
                    captured_headers(pdata.metadata()).is_none(),
                    "pdata should NOT have transport headers when no capture policy is set"
                );

                if let Some((_node_id, ack)) = next_ack(AckMsg::new(pdata)) {
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("Failed to send Ack");
                }
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        // No capture policy set.
        test_runtime
            .set_arrival_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }
}
