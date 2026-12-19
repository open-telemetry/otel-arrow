// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Utilities for testing OpAMP Controller Extension

use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{FromRequest, Request, State, WebSocketUpgrade, ws::Message},
    response::IntoResponse,
    routing::any,
    serve,
};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use otel_arrow_dfe_admin::{
    ControlPlane, ControlPlaneError, EngineConfigReconcileRequest, EngineConfigReconcileState,
    EngineConfigReconcileStatus,
};
use otel_arrow_dfe_config::{
    engine::{EngineConfig, OtelDataflowSpec},
    pipeline_group::PipelineGroupConfig,
    policy::Policies,
    tls::TlsServerConfig,
};
use prost::Message as _;
use rustls::{RootCertStore, server::WebPkiClientVerifier};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use tokio::{fs::File, io::AsyncReadExt, net::TcpListener, sync::RwLock};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message as TungsteniteMessage;
use tokio_util::sync::CancellationToken;

use crate::extension::opamp::proto::opamp::v1::{
    AgentConfigFile, AgentConfigMap, AgentRemoteConfig, AgentToServer, ServerToAgent,
};

/// Returns an empty Engine configuration
pub fn empty_engine_config() -> OtelDataflowSpec {
    OtelDataflowSpec::from_yaml("version: otel_dataflow/v1").unwrap()
}

/// Mock [`ControlPlane`] implementation for testing behaviour of OpAMP controller extension.
///
/// Many of the [`ControlPlane`] trait methods will return an error that they are unimplemented
/// methods may be given a mock implementation as the need arises and the controller extension's
/// interaction with the control plane become more sophisticated and require more testing.
pub(crate) struct MockControlPlane {
    current_config: Mutex<OtelDataflowSpec>,
    reconcile_result: Mutex<Result<EngineConfigReconcileStatus, ControlPlaneError>>,
}

impl MockControlPlane {
    pub fn new(initial_config: OtelDataflowSpec) -> Self {
        let default_result = Ok(EngineConfigReconcileStatus::new(
            "test-reconcile-0".into(),
            EngineConfigReconcileState::Succeeded,
            None,
            "2026-06-01T00:00:00Z".into(),
        ));

        Self {
            current_config: Mutex::new(initial_config),
            reconcile_result: Mutex::new(default_result),
        }
    }

    pub fn set_reconcile_result(
        &self,
        result: Result<EngineConfigReconcileStatus, ControlPlaneError>,
    ) {
        *self.reconcile_result.lock().unwrap() = result;
    }
}

impl ControlPlane for MockControlPlane {
    fn engine_config_snapshot(&self) -> Result<OtelDataflowSpec, ControlPlaneError> {
        Ok(self.current_config.lock().unwrap().clone())
    }

    fn reconcile_engine_config(
        &self,
        request: EngineConfigReconcileRequest,
    ) -> Result<EngineConfigReconcileStatus, ControlPlaneError> {
        let result = self.reconcile_result.lock().unwrap().clone();
        if matches!(
            result,
            Ok(ref status) if status.state == EngineConfigReconcileState::Succeeded
        ) {
            *self.current_config.lock().unwrap() = request.config;
        }
        result
    }

    fn shutdown_all(&self, _timeout_secs: u64) -> Result<(), ControlPlaneError> {
        Err(not_implemented())
    }

    fn has_active_instances(&self) -> bool {
        false
    }

    fn shutdown_pipeline(
        &self,
        _pipeline_group_id: &str,
        _pipeline_id: &str,
        _timeout_secs: u64,
        _initiator: otel_arrow_dfe_admin::PipelineShutdownInitiator,
    ) -> Result<otel_arrow_dfe_admin::ShutdownStatus, ControlPlaneError> {
        Err(not_implemented())
    }

    fn reconfigure_pipeline(
        &self,
        _pipeline_group_id: &str,
        _pipeline_id: &str,
        _request: otel_arrow_dfe_admin::ReconfigureRequest,
    ) -> Result<otel_arrow_dfe_admin::RolloutStatus, ControlPlaneError> {
        Err(not_implemented())
    }

    fn pipeline_details(
        &self,
        _pipeline_group_id: &str,
        _pipeline_id: &str,
    ) -> Result<Option<otel_arrow_dfe_admin::PipelineDetails>, ControlPlaneError> {
        Err(not_implemented())
    }

    fn rollout_status(
        &self,
        _pipeline_group_id: &str,
        _pipeline_id: &str,
        _rollout_id: &str,
    ) -> Result<Option<otel_arrow_dfe_admin::RolloutStatus>, ControlPlaneError> {
        Err(not_implemented())
    }

    fn shutdown_status(
        &self,
        _pipeline_group_id: &str,
        _pipeline_id: &str,
        _shutdown_id: &str,
    ) -> Result<Option<otel_arrow_dfe_admin::ShutdownStatus>, ControlPlaneError> {
        Err(not_implemented())
    }
}

fn not_implemented() -> ControlPlaneError {
    ControlPlaneError::InvalidRequest {
        message: "not yet implemented".into(),
    }
}

/// The expected instance_uid (big-endian bytes of UUID 8be4df61-93ca-11d2-aa0d-00e098032b8c,
/// i.e. the standard RFC 4122 byte order).
///
/// This is the instance_uid used in many tests in this module.
pub const EXPECTED_INSTANCE_UID_BYTES: [u8; 16] = [
    139, 228, 223, 97, 147, 202, 17, 210, 170, 13, 0, 224, 152, 3, 43, 140,
];

pub const EXPECTED_INSTANCE_UID_STR: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";

/// Constructs a simple [`OtelDataflowSpec`] with a single pipeline group
pub fn test_config() -> OtelDataflowSpec {
    OtelDataflowSpec {
        version: "otel_dataflow/v1".into(),
        policies: Policies::default(),
        codecs: None,
        topics: HashMap::new(),
        extensions: Default::default(),
        engine: EngineConfig::default(),
        groups: HashMap::from_iter([(Cow::Borrowed("test_pipeline"), PipelineGroupConfig::new())]),
    }
}

/// Constructs a [`ServerToAgent`] message containing the passed config & config hash
pub fn server_to_agent_with_config(
    config: &OtelDataflowSpec,
    config_hash: Vec<u8>,
) -> ServerToAgent {
    ServerToAgent {
        remote_config: Some(AgentRemoteConfig {
            config_hash,
            config: Some(AgentConfigMap {
                config_map: HashMap::from_iter([(
                    "".into(),
                    AgentConfigFile {
                        content_type: "application/json".into(),
                        body: serde_json::to_vec(config).unwrap(),
                    },
                )]),
            }),
        }),
        instance_uid: EXPECTED_INSTANCE_UID_BYTES.to_vec(),
        ..Default::default()
    }
}

/// Mock OpAMP Server implementation serving a websocket.
///
/// The implementation keeps a copy of the request it receives, and replies with a scripted set
/// of responses to each [`AgentToServer`] message it receives.
pub(crate) struct MockWebSocketServer {
    /// The server will bind this port on the loopback IP
    port: u16,

    /// state of the server
    state: ServerState,

    /// configuration of server TLS
    tls_config: Option<TlsServerConfig>,
}

impl MockWebSocketServer {
    pub fn new(port: u16, responses: Vec<Option<ServerToAgent>>) -> Self {
        Self {
            port,
            state: ServerState::new(Arc::new(RwLock::new(responses.into_iter().collect()))),
            tls_config: None,
        }
    }

    pub fn new_tls(
        port: u16,
        responses: Vec<Option<ServerToAgent>>,
        tls_server_config: TlsServerConfig,
    ) -> Self {
        Self {
            port,
            state: ServerState::new(Arc::new(RwLock::new(responses.into_iter().collect()))),
            tls_config: Some(tls_server_config),
        }
    }

    /// Get a clone of the server's state
    pub fn state(&self) -> ServerState {
        self.state.clone()
    }

    pub async fn serve(&mut self, cancellation_token: CancellationToken) {
        if let Some(tls_config) = self.tls_config.as_ref() {
            self.serve_tls(tls_config.clone(), cancellation_token).await;
        } else {
            self.serve_plain(cancellation_token).await;
        }
    }

    async fn serve_plain(&self, cancellation_token: CancellationToken) {
        let state = self.state.clone();
        let app = Router::new()
            .route("/v1/opamp", any(request_handler))
            .with_state(state);

        let bind_addr = format!("127.0.0.1:{}", self.port);
        let listener = TcpListener::bind(&bind_addr).await.unwrap();

        serve(listener, app)
            .with_graceful_shutdown(cancellation_token.cancelled_owned())
            .await
            .unwrap();
    }

    async fn serve_tls(&self, tls_config: TlsServerConfig, cancellation_token: CancellationToken) {
        let server_config = build_test_server_tls_config(&tls_config).await;
        let tls_acceptor = TlsAcceptor::from(Arc::new(server_config));

        let bind_addr = format!("127.0.0.1:{}", self.port);
        let listener = TcpListener::bind(&bind_addr).await.unwrap();

        loop {
            tokio::select! {
                _ = cancellation_token.cancelled() => break,
                accept_result = listener.accept() => {
                    let (tcp_stream, _) = accept_result.unwrap();
                    self.state.record_connection_attempt();

                    let acceptor = tls_acceptor.clone();
                    let state = self.state.clone();
                    let cancel = cancellation_token.clone();

                    drop(tokio::spawn(async move {
                        let tls_stream = match acceptor.accept(tcp_stream).await {
                            Ok(s) => s,
                            Err(_) => return, // TLS handshake failed
                        };
                        let ws_stream = match tokio_tungstenite::accept_async(tls_stream).await {
                            Ok(s) => s,
                            Err(_) => return, // WebSocket upgrade failed
                        };
                        handle_tls_ws_session(ws_stream, state, cancel).await;
                    }));
                }
            }
        }
    }
}

/// Build a `rustls::ServerConfig` from the test `TlsServerConfig`.
///
/// If `client_ca_pem` is set, the server will require and verify client certificates (mTLS).
async fn build_test_server_tls_config(tls_config: &TlsServerConfig) -> rustls::ServerConfig {
    let cert_pem = read_pem_bytes(
        tls_config.config.cert_file.as_deref(),
        tls_config.config.cert_pem.as_deref(),
    )
    .await
    .expect("server cert must be configured");

    let key_pem = read_pem_bytes(
        tls_config.config.key_file.as_deref(),
        tls_config.config.key_pem.as_deref(),
    )
    .await
    .expect("server key must be configured");

    let cert_chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .expect("parse server cert chain");
    let key = PrivateKeyDer::from_pem_slice(&key_pem).expect("parse server private key");

    let builder = rustls::ServerConfig::builder();

    let builder = if let Some(client_ca_pem) = &tls_config.client_ca_pem {
        let mut roots = RootCertStore::empty();
        for cert in
            CertificateDer::pem_reader_iter(&mut io::BufReader::new(client_ca_pem.as_bytes()))
        {
            roots
                .add(cert.expect("parse client CA cert"))
                .expect("add client CA cert");
        }
        let verifier = WebPkiClientVerifier::builder(roots.into())
            .build()
            .expect("build client cert verifier");
        builder.with_client_cert_verifier(verifier)
    } else {
        builder.with_no_client_auth()
    };

    let mut config = builder
        .with_single_cert(cert_chain, key)
        .expect("build server TLS config");
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    config
}

/// Read PEM bytes from either a file path or an inline PEM string.
async fn read_pem_bytes(file: Option<&std::path::Path>, pem: Option<&str>) -> Option<Vec<u8>> {
    if let Some(path) = file {
        let mut bytes = Vec::new();
        let mut f = File::open(path).await.expect("open PEM file");
        _ = f.read_to_end(&mut bytes).await.expect("read PEM file");
        Some(bytes)
    } else {
        pem.map(|s| s.as_bytes().to_vec())
    }
}

/// Handle a WebSocket session over a TLS stream using tokio-tungstenite types.
///
/// This mirrors the logic in `request_handler` (the axum-based plain text handler) but
/// operates on `tokio_tungstenite` message types instead of axum's.
async fn handle_tls_ws_session<S>(
    ws_stream: tokio_tungstenite::WebSocketStream<S>,
    state: ServerState,
    _cancellation_token: CancellationToken,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut ws_sender, mut ws_receiver) = ws_stream.split();

    loop {
        let Some(rx_result) = ws_receiver.next().await else {
            return;
        };

        let msg = match rx_result {
            Err(e) => {
                let err_str = format!("{e:?}");
                if err_str.contains("ResetWithoutClosingHandshake")
                    || err_str.contains("ConnectionReset")
                {
                    return;
                }
                panic!("unexpected WS error: {e}");
            }
            Ok(m) => m,
        };

        let TungsteniteMessage::Binary(mut bytes) = msg else {
            continue;
        };

        // Decode OpAMP varint header (must be zero)
        let header = prost::encoding::decode_varint(&mut bytes).unwrap();
        assert_eq!(header, 0, "expected zero websocket message header");

        let agent_to_server = AgentToServer::decode(bytes).unwrap();
        {
            let mut requests = state.requests.write().await;
            requests.push(agent_to_server);
        }

        let next_response = {
            let mut responses = state.responses.write().await;
            responses.pop_front()
        };
        _ = state.num_message_exchanges.fetch_add(1, Ordering::Relaxed);

        match next_response {
            Some(Some(response)) => {
                let mut bytes = vec![0u8];
                response.encode(&mut bytes).unwrap();
                ws_sender
                    .send(TungsteniteMessage::Binary(bytes.into()))
                    .await
                    .unwrap();
            }
            Some(None) => continue,
            None => return,
        }
    }
}

/// handle a request made to the MockWebSocketServer (plain text / axum path)
async fn request_handler(State(state): State<ServerState>, request: Request) -> impl IntoResponse {
    let upgrade = WebSocketUpgrade::from_request(request, &()).await.unwrap();
    upgrade
        .on_upgrade(async move |socket| {
            let (mut ws_sender, mut ws_receiver) = socket.split();

            loop {
                // save the request
                let Some(rx_result) = ws_receiver.next().await else {
                    // break loop of handing websocket messages when receiver is finished
                    return;
                };

                let request = match rx_result {
                    Err(e) => {
                        let inner_err = e.into_inner();
                        if format!("{:?}", inner_err)
                            .contains("Protocol(ResetWithoutClosingHandshake)")
                        {
                            // test suite doesn't have a very graceful shutdown, so if the other
                            // side hung up, just return assuming test is done
                            return;
                        } else {
                            panic!("{}", inner_err)
                        }
                    }
                    Ok(r) => r,
                };

                let Message::Binary(mut bytes) = request else {
                    panic!("invalid message: {request:?}")
                };

                // Per the OpAMP spec websocket framing, each message starts with a
                // varint-encoded header which must currently be zero.
                let header = prost::encoding::decode_varint(&mut bytes).unwrap();
                assert_eq!(header, 0, "expected zero websocket message header");

                let agent_to_server = AgentToServer::decode(bytes).unwrap();
                {
                    let mut requests = state.requests.write().await;
                    requests.push(agent_to_server);
                }

                // reply if the response is configured
                let next_response = {
                    let mut responses = state.responses.write().await;
                    responses.pop_front()
                };
                _ = state.num_message_exchanges.fetch_add(1, Ordering::Relaxed);

                match next_response {
                    Some(Some(response)) => {
                        // serialize and send the next response, prefixed with the
                        // varint-encoded zero header required by the OpAMP websocket framing
                        let mut bytes = vec![0u8];
                        response.encode(&mut bytes).unwrap();
                        ws_sender
                            .send(Message::Binary(Bytes::from(bytes)))
                            .await
                            .unwrap()
                    }
                    Some(None) => {
                        // nothing to send
                        continue;
                    }
                    None => {
                        // No more scripted responses - close this connection.
                        // Note: the server does keep running and could accept a new connection
                        return;
                    }
                }
            }
        })
        .into_response()
}

#[derive(Clone)]
pub(crate) struct ServerState {
    requests: Arc<RwLock<Vec<AgentToServer>>>,
    responses: Arc<RwLock<VecDeque<Option<ServerToAgent>>>>,
    num_message_exchanges: Arc<AtomicUsize>,
    num_connection_attempts: Arc<AtomicUsize>,
}

impl ServerState {
    fn new(responses: Arc<RwLock<VecDeque<Option<ServerToAgent>>>>) -> Self {
        Self {
            responses,
            requests: Arc::new(RwLock::new(Vec::new())),
            num_message_exchanges: Arc::new(AtomicUsize::new(0)),
            num_connection_attempts: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn num_message_exchanges(&self) -> usize {
        self.num_message_exchanges.load(Ordering::Acquire)
    }

    pub fn num_connection_attempts(&self) -> usize {
        self.num_connection_attempts.load(Ordering::Acquire)
    }

    fn record_connection_attempt(&self) {
        _ = self.num_connection_attempts.fetch_add(1, Ordering::Relaxed);
    }

    pub async fn take_requests(&self) -> Vec<AgentToServer> {
        let mut guard = self.requests.write().await;
        std::mem::take(&mut *guard)
    }

    pub async fn wait_for_exchanges(&self, n: usize, timeout: Duration) {
        let start = Instant::now();
        loop {
            if self.num_message_exchanges() >= n {
                return;
            }

            assert!(
                start.elapsed() < timeout,
                "timed out waiting for {n} message exchanges (got {})",
                self.num_message_exchanges()
            );

            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn wait_for_connection_attempts(&self, n: usize, timeout: Duration) {
        let start = Instant::now();
        loop {
            if self.num_connection_attempts() >= n {
                return;
            }

            assert!(
                start.elapsed() < timeout,
                "timed out waiting for {n} connection attempts (got {})",
                self.num_connection_attempts()
            );

            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
