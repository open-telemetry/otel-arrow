// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! OpAMP controller extension.
//!
//! This allows the engine to be controlled by a connection to a remote OpAMP server.
//!
//! Example:
//! ```yaml
//! version: otel_dataflow/v1
//! engine:
//!   controller:
//!     extensions:
//!       opamp:
//!         type: "urn:otel:extension:opamp"
//!         config:
//!           endpoint: "ws://127.0.0.1:4320/v1/opamp"
//! ```
//!
//! See [config] for more configuration options.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use linkme::distributed_slice;
use otel_arrow_dfe_admin::{
    ControlPlaneError, EngineConfigReconcileRequest, EngineConfigReconcileState,
    EngineConfigReconcileStatus,
};

use prost::Message as _;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};
use tokio_tungstenite::{connect_async_tls_with_config, tungstenite::Message};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::extension::opamp::config::Config;
use crate::extension::opamp::consts::health_status;
use crate::extension::opamp::error::Error;
use crate::extension::opamp::proto::opamp::v1::server_error_response::Details;
use crate::extension::opamp::proto::opamp::v1::{
    AgentCapabilities, AgentConfigFile, AgentConfigMap, AgentDescription, AgentDisconnect,
    AgentIdentification, AgentToServer, AgentToServerFlags, CommandType, ComponentHealth,
    ConnectionSettingsStatus, ConnectionSettingsStatuses, CustomCapabilities, CustomMessage,
    EffectiveConfig, KeyValue, OpAmpConnectionSettings, RemoteConfigStatus, RemoteConfigStatuses,
    ServerErrorResponseType, ServerToAgent, ServerToAgentFlags,
};
use crate::extension::opamp::tls::create_client_config;
use crate::extension::opamp::util::ExponentialBackoff;
use crate::{
    CONTROLLER_EXTENSION_FACTORIES, ControllerExtensionContext, ControllerExtensionError,
    ControllerExtensionFactory, ControllerExtensionTaskFactory,
};
use otel_arrow_dfe_config::PipelineKey;
use otel_arrow_dfe_config::engine::OtelDataflowSpec;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_state::phase::PipelinePhase;
use otel_arrow_dfe_state::pipeline_status::PipelineStatus;

pub mod config;
pub mod consts;
pub mod error;
pub mod proto;
mod tls;
mod util;

const CONTROL_EXTENSION_URN: &str = "urn:otel:extension:opamp";

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = CONTROL_EXTENSION_URN,
    target = "otel.extension.opamp",
);

/// Custom capability type - represents the custom message which can be sent by this OpAMP agent
/// implementation containing the full pipeline status.
const CUSTOM_CAPABILITY_STATUS: &str = "io.opentelemetry.otap-dfe.pipeline-status/v1";

/// Header prepended to every OpAMP WebSocket message. Per the OpAMP spec, each WebSocket
/// message is a varint-encoded unsigned 64 bit integer header (currently always zero)
/// followed by the protobuf-encoded message bytes.
/// See https://opentelemetry.io/docs/specs/opamp/#websocket-message-format
const WS_MESSAGE_HEADER: u64 = 0;

/// Factory registration of OpAMP Controller Extension
#[otel_arrow_dfe_engine::component_inventory(category = Extension, description = "OpAMP controller extension", attributes(scope = "controller"))]
#[allow(unsafe_code)]
#[distributed_slice(CONTROLLER_EXTENSION_FACTORIES)]
pub static OPAMP_CONTROLLER_EXTENSION: ControllerExtensionFactory = ControllerExtensionFactory {
    name: CONTROL_EXTENSION_URN,
    description: "OpAMP controller extension",
    documentation_url: "",
    validate_config,
    start,
};

fn validate_config(config: &serde_json::Value) -> Result<(), ConfigError> {
    let config: Config =
        serde_json::from_value(config.clone()).map_err(|e| ConfigError::InvalidUserConfig {
            error: e.to_string(),
        })?;

    // Run cheap validation first (endpoint scheme, instance_uid, scheme/TLS mismatch)
    config
        .validate()
        .map_err(|e| ConfigError::InvalidUserConfig {
            error: e.to_string(),
        })?;

    // Then validate TLS config by attempting to build the client config (may read files)
    if let Some(tls_client_config) = &config.tls {
        // This function is async because internally it uses tokio fs utils to read certs
        // from the filesystem and loads system roots into a tokio OnceCell. We either run
        // it in the current runtime (if available) or spawn a new one.
        let client_connector_fut = create_client_config(tls_client_config);

        let connector_init_result = if tokio::runtime::Handle::try_current().is_ok() {
            // We're in an async runtime, but it might be single-threaded so we can't
            // just block_on. Spin up another thread with a new runtime.
            std::thread::scope(|s| {
                s.spawn(|| {
                    tokio::runtime::Runtime::new()
                        .expect("can create async runtime")
                        .block_on(client_connector_fut)
                })
                .join()
                .expect("can join thread")
            })
        } else {
            tokio::runtime::Runtime::new()
                .expect("can create async runtime")
                .block_on(client_connector_fut)
        };

        _ = connector_init_result?;
    }

    Ok(())
}

fn start(
    context: ControllerExtensionContext,
) -> Result<ControllerExtensionTaskFactory, ControllerExtensionError> {
    // safety: we can 'expect' the deserialization to have succeeded because it's also deserialized
    // in the `validate_config` call
    let config: Config =
        serde_json::from_value(context.extension.config.clone()).expect("config validated");

    Ok(Box::new(move |cancellation_token| {
        Box::pin(async move {
            let client_tls_config = if let Some(tls_client_config) = &config.tls {
                create_client_config(tls_client_config).await.map_err(|e| {
                    // even though we've already validated that the TLS configuration is valid,
                    // there could be a small window where the file-based certs were moved or
                    // changed so surface the runtime error here from this unlikely scenario
                    ControllerExtensionError::from(e)
                })?
            } else {
                None
            };

            let connector = match client_tls_config {
                Some(client_tls_config) => Connector::Rustls(Arc::new(client_tls_config)),
                None => Connector::Plain,
            };

            run_websocket_connect_loop(context, config, connector, cancellation_token).await
        })
    }))
}

/// State of session between OpAMP Agent (this client) and control planes OpAMP server
struct SessionState {
    // The OpAMP Agent's instance_uid. This will be initialized from config (if set), otherwise
    // a UUIDv7 will be generated.
    instance_uid: [u8; 16],

    /// OpAMP sequence number. Increments by one for each new message sent to server and used
    /// to detect missing sequences of messages.
    sequence_num: u64,

    /// The last config_hash received from the server a part of a [`AgentRemoteConfig`] message.
    /// This is used by the agent when replying to the server to fill in the value of
    /// [`RemoteConfigStatus::last_remote_config_hash`].
    last_config_hash: Option<Vec<u8>>,

    /// The result the attempt to reconcile the previous configuration sent from the server.
    /// This will be used by the agent when replying to the server to fill in
    /// [`RemoteConfigStats::status`] and any associated errors.
    last_reconcile_result: Option<Result<EngineConfigReconcileStatus, ControlPlaneError>>,

    /// Phase of message exchange. When connected, the client runs a simple loop and this
    /// phase determines the behaviour of each iteration. See [`Phase`] enum.
    phase: Phase,

    /// this is retained for cases where the server tells us to re-send the last message
    last_sent_message: Option<AgentToServer>,

    /// when the server requests the previous message be resent after a reconnect (by sending the
    /// error response of  type `Unavailable` See
    /// https://opentelemetry.io/docs/specs/opamp/#throttling  for more information.), the client
    /// enters the retry/backoff phase.
    ///
    /// This is value for how long to backoff after reconnecting before resending the message.
    retry_backoff_ns: Option<u64>,

    /// The start time of the controller extension (e..g start time of the data-plane itself).
    /// This will be reported to the server as part of the [`AgentToServer::health`] message.
    start_time_unix_nano: u64,
}

impl SessionState {
    fn try_new(config: &Config) -> Result<Self, Error> {
        let instance_uid = match &config.instance_uid {
            Some(instance_uid) => {
                // safety: this was validated in validate_config
                Uuid::parse_str(instance_uid).expect("valid UUID")
            }
            None => Uuid::now_v7(),
        }
        .into_bytes();

        Ok(Self {
            instance_uid,
            sequence_num: 0,
            phase: Phase::Initiating,
            last_sent_message: None,
            last_config_hash: None,
            last_reconcile_result: None,
            retry_backoff_ns: None,
            start_time_unix_nano: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("now after epoch")
                .as_nanos() as u64,
        })
    }
}

/// Phase of execution of client session. When the client is connected, this controls what
/// action the client will perform next.
#[derive(PartialEq)]
enum Phase {
    /// Session initiating - the client will craft an initial [`ServerToAgent`] message
    /// containing the full state.
    Initiating,

    /// The client is exchanging a stream of messages with the server. In this phase, the client is
    /// waiting to receive a [`ServerToAgent`] message with updated config while sending periodic
    /// heartbeat's to the server.
    ExchangeMessages,

    /// The client waits some time, then resends the previous message. This occurs when  server
    /// has sent an error reply with type `Unavailable`, meaning the client must backoff then retry
    /// previous message (see See https://opentelemetry.io/docs/specs/opamp/#throttling).
    RetryBackoff,
}

/// This "outer" loop connects the websocket, and then passes websocket the inner
/// `run_request_loop` which drives the exchange of messages until either cancelled or the
/// websocket must disconnect for some reason.
async fn run_websocket_connect_loop(
    context: ControllerExtensionContext,
    config: Config,
    connector: Connector,
    cancellation_token: CancellationToken,
) -> Result<(), ControllerExtensionError> {
    let mut session_state = SessionState::try_new(&config)?;

    let mut retry_connect_backoff = config.connect_retry.clone();
    let retry_connect_initial_backoff = retry_connect_backoff.next_delay();
    retry_connect_backoff.set_current(retry_connect_initial_backoff); // reset

    loop {
        // connect websocket
        let Some(ws_stream) = connect_websocket(
            &config,
            connector.clone(),
            &cancellation_token,
            &mut retry_connect_backoff,
        )
        .await
        else {
            break;
        };

        // enter inner loop where client and server exchange messages over the connected websocket.
        let stats = run_websocket_request_loop(
            &context,
            &config,
            &cancellation_token,
            &mut session_state,
            ws_stream,
        )
        .await;

        // If only a single message was exchanged, perform an backoff before we reconnect.
        // This prevents case where server does something that causes a socket disconnect (like
        // returning an unexpected error), and there being a tight loop of retrying the initial
        // AgentToServer request.
        if stats.messages_sent <= 1 || stats.messages_received <= 1 {
            let delay = retry_connect_backoff.next_delay();
            if cancellation_token
                .run_until_cancelled(tokio::time::sleep(delay))
                .await
                .is_none()
            {
                break;
            }
        } else {
            retry_connect_backoff.set_current(retry_connect_initial_backoff); // reset
        }

        // if we're not in the "disconnect then retry" phase, always restart communication from
        // the initial message
        if session_state.phase != Phase::RetryBackoff {
            session_state.phase = Phase::Initiating;
        }
    }

    Ok(())
}

/// Connect to the websocket. This will continue to retry connecting until cancelled and returns
/// `None` if cancelled before connecting.
async fn connect_websocket(
    config: &Config,
    connector: Connector,
    cancellation_token: &CancellationToken,
    backoff: &mut ExponentialBackoff,
) -> Option<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    loop {
        let connect_result = cancellation_token
            .run_until_cancelled(connect_async_tls_with_config(
                &config.endpoint,
                None,
                false,
                Some(connector.clone()),
            ))
            .await?;

        match connect_result {
            Ok((stream, _response)) => {
                otel_info!("opamp.controller_extension.ws_connect.success");
                return Some(stream);
            }

            // backoff and retry connection
            Err(e) => {
                let retry_in = backoff.next_delay();
                otel_warn!(
                    "opamp.controller_extension.ws_connect.error",
                    message = "Error initiating websocket",
                    error =? e,
                    retry_in =? retry_in
                );

                cancellation_token
                    .run_until_cancelled(tokio::time::sleep(retry_in))
                    .await?;
            }
        }
    }
}

/// Statistics about how many messages were received by the connected websocket.
///
/// This is used by the loop that controls reestablishing the connection so it knows how quickly
/// to retry connecting.
#[derive(Default)]
struct WebsocketRequestLoopStats {
    messages_sent: usize,
    messages_received: usize,
}

async fn run_websocket_request_loop(
    context: &ControllerExtensionContext,
    config: &Config,
    cancellation_token: &CancellationToken,
    session_state: &mut SessionState,
    ws_stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
) -> WebsocketRequestLoopStats {
    let (mut ws_sender, mut ws_receiver) = ws_stream.split();
    let mut stats = WebsocketRequestLoopStats::default();

    loop {
        match session_state.phase {
            Phase::Initiating => {
                let message = initial_message(session_state, config, context);
                let send_result = send_message(&message, cancellation_token, &mut ws_sender).await;
                if !is_message_send_success(send_result) {
                    return stats;
                }

                stats.messages_sent += 1;
                session_state.last_sent_message = Some(message);
                session_state.phase = Phase::ExchangeMessages;
            }

            Phase::RetryBackoff => {
                // wait the configured backoff
                let wait_ns = session_state.retry_backoff_ns.unwrap_or_default();
                if cancellation_token
                    .run_until_cancelled(tokio::time::sleep(Duration::from_nanos(wait_ns)))
                    .await
                    .is_none()
                {
                    // cancellation token was cancelled during backoff
                    return stats;
                }

                let Some(last_message) = session_state.last_sent_message.as_ref() else {
                    otel_warn!(
                        "opamp.controller_extension.retry.invalid_state",
                        message = "RetryBackoff phase entered with no last_sent_message; resetting to Initiating"
                    );
                    session_state.phase = Phase::Initiating;
                    continue;
                };

                let send_result =
                    send_message(last_message, cancellation_token, &mut ws_sender).await;
                if !is_message_send_success(send_result) {
                    return stats;
                }

                stats.messages_sent += 1;
                session_state.phase = Phase::ExchangeMessages;
            }
            Phase::ExchangeMessages => {
                tokio::select! {
                    _ = cancellation_token.cancelled() => {
                        send_websocket_disconnect_and_close(
                            session_state,
                            context,
                            &mut ws_sender,
                            config.shutdown_timeout
                        ).await;
                        return stats;
                    }

                    // receive message from server
                    maybe_received_message = ws_receiver.next() => {
                        let Some(received_message) = maybe_received_message else {
                            otel_info!(
                                "opamp.controller_extension.receive_message.server_disconnected",
                                message = "Server disconnected websocket while waiting for message"
                            );
                            return stats
                        };

                        let message = match received_message {
                            Ok(m) => m,
                            Err(e) => {
                                otel_error!(
                                    "opamp.controller_extension.receive_message.error",
                                    error =? e
                                );
                                return stats
                            }
                        };

                        stats.messages_received += 1;
                        let action = handle_received_websocket_message(
                            message,
                            session_state,
                            config,
                        );
                        let do_continue = process_handled_message_action(
                            action,
                            cancellation_token,
                            config,
                            context,
                            session_state,
                            &mut ws_sender,
                        ).await;

                        if !do_continue {
                            return stats
                        }
                    }

                    // periodically send heartbeat
                    _ = tokio::time::sleep(config.heartbeat_interval) => {
                        session_state.sequence_num += 1;
                         stats.messages_sent += 1;
                        let message = heartbeat_message(
                            session_state,
                            context,
                        );
                        let send_result = send_message(
                            &message,
                            cancellation_token,
                            &mut ws_sender
                        ).await;
                        if !is_message_send_success(send_result) {
                            return stats;
                        }
                        session_state.last_sent_message = Some(message);
                    }
                }
            }
        }
    }
}

/// Try to send message to server
///
/// Returns `None` if cancellation token is cancelled before request completes,
/// otherwise returns the result of the attempt to send the message.
async fn send_message<T, E>(
    message: &AgentToServer,
    cancellation_token: &CancellationToken,
    ws_sender: &mut T,
) -> Option<Result<(), E>>
where
    T: SinkExt<Message, Error = E> + Unpin,
{
    // safety: encode will return an error if the buffer does not have sufficient capacity which
    // is not the case here because vec can always grow, so we are safe to expect
    let mut msg_bytes = Vec::with_capacity(message.encoded_len() + 1);
    prost::encoding::encode_varint(WS_MESSAGE_HEADER, &mut msg_bytes);
    message.encode(&mut msg_bytes).expect("buffer has capacity");

    cancellation_token
        .run_until_cancelled(ws_sender.send(Message::Binary(Bytes::from(msg_bytes))))
        .await
}

fn is_message_send_success<E: std::fmt::Debug>(
    maybe_message_send_result: Option<Result<(), E>>,
) -> bool {
    match maybe_message_send_result {
        Some(message_send_result) => {
            if let Err(e) = message_send_result {
                otel_error!(
                    "opamp.controller_extension.send_message.error",
                    message = "Error sending AgentToServer message",
                    error =? e
                );

                false
            } else {
                true
            }
        }

        // cancelled before send completed
        None => false,
    }
}

/// Attempts send message to the server with the agent_disconnect flag set, then sends a websocket
/// close frame. This is the shutdown behaviour in the OpAMP spec. The deadline argument is how
/// long the operation has to complete before it will be abandoned, so that shutdown is not blocked
/// indefinitely by slow network and/or server
async fn send_websocket_disconnect_and_close<T, E>(
    session_state: &SessionState,
    context: &ControllerExtensionContext,
    ws_sender: &mut T,
    deadline: Duration,
) where
    T: SinkExt<Message, Error = E> + Unpin,
    E: std::fmt::Debug,
{
    let cancellation_token = CancellationToken::new();
    tokio::select! {
        _ = send_disconnect_message_and_close_frame(
            session_state,
            context,
            cancellation_token.clone(),
            ws_sender,
        ) => {
            // success
        }

        _ = tokio::time::sleep(deadline) => {
            cancellation_token.cancel();
        }
    };
}

async fn send_disconnect_message_and_close_frame<T, E>(
    session_state: &SessionState,
    context: &ControllerExtensionContext,
    shutdown_cancellation_token: CancellationToken,
    ws_sender: &mut T,
) where
    T: SinkExt<Message, Error = E> + Unpin,
    E: std::fmt::Debug,
{
    // end the final AgentToServer message with agent_disconnect set
    let mut last_message = heartbeat_message(session_state, context);
    last_message.agent_disconnect = Some(AgentDisconnect::default());
    match send_message(&last_message, &shutdown_cancellation_token, ws_sender).await {
        Some(Err(e)) => {
            otel_error!(
                "opamp.controller_extension.shutdown_message.error",
                message = "Error sending final AgentToServer message frame",
                error =? e
            );

            return;
        }
        None => {
            // timed out
            otel_warn!(
                "opamp.controller_extension.shutdown_message.timeout",
                message = "Unable to send final AgentToServer message before shutdown timeout"
            );
            return;
        }
        _ => {
            // success
        }
    }

    // send the final WebSocket Close frame
    let shutdown_send_result = shutdown_cancellation_token
        .run_until_cancelled(ws_sender.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "Agent shutting down".into(),
        }))))
        .await;

    match shutdown_send_result {
        Some(Err(e)) => {
            otel_error!(
                "opamp.controller_extension.shutdown_close_ws.error",
                message = "Error sending close frame",
                error =? e
            );
        }
        None => {
            otel_warn!(
                "opamp.controller_extension.shutdown_close_ws.timeout",
                message = "Unable to send WebSocket Close message before timeout"
            )
        }
        _ => {
            // success
        }
    }
}

/// Decide what must be done with a websocket message received from OpAMP server
fn handle_received_websocket_message(
    message: Message,
    session_state: &SessionState,
    config: &Config,
) -> HandledMessageAction {
    match message {
        Message::Binary(mut message_bytes) => {
            // Per the OpAMP spec, each WebSocket message starts with a varint-encoded header
            // (currently always zero) followed by the protobuf message bytes.
            // See https://opentelemetry.io/docs/specs/opamp/#websocket-message-format
            match prost::encoding::decode_varint(&mut message_bytes) {
                Ok(WS_MESSAGE_HEADER) => {}
                Ok(header) => {
                    otel_error!(
                        "opamp.controller_extension.decode.error",
                        message = "Unexpected non-zero header in websocket message",
                        header = header,
                    );
                    return HandledMessageAction::Ignore;
                }
                Err(e) => {
                    otel_error!(
                        "opamp.controller_extension.decode.error",
                        message = "Failed to decode websocket message header",
                        error =? e,
                    );
                    return HandledMessageAction::Ignore;
                }
            }

            match ServerToAgent::decode(message_bytes) {
                Ok(message) => handle_server_to_agent_message(message, session_state, config),
                Err(e) => {
                    otel_error!(
                        "opamp.controller_extension.decode.error",
                        message = "Failed to decode ServerToAgent protobuf message",
                        error =? e,
                    );
                    HandledMessageAction::Ignore
                }
            }
        }
        _ => HandledMessageAction::Ignore,
    }
}

/// Action to take in response to the received [`ServerToAgent`] message
///
/// TODO: more actions may be added in the future, such as `Restart` to handle server pushed
/// restart command
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
enum HandledMessageAction {
    /// Take no action, either because the message was an error,  or something invalid such as an
    /// instance_uid mismatch (indicating this instance of the agent was not target recipient),
    /// an unknown command type, etc.
    Ignore,

    /// The client should disconnect and retry the request due to an overloaded server. The server
    /// may optionally specify an amount of time to wait before retrying, otherwise an exponential
    /// backoff strategy must be used. For more details, see
    /// https://opentelemetry.io/docs/specs/opamp/#throttling
    DisconnectAndRetry(Option<u64>),

    /// Update the configuration of the engine and/or the state of the client, and send a reply to
    /// the server with the updated status and whatever else it has requested via flags.
    UpdateAndReply {
        updates: ServerUpdates,
        reply: ReplyOptions,
    },
}

/// Updates that the agent should apply, either to the engine it is managing or its own state
#[derive(Debug, Default)]
struct ServerUpdates {
    /// Update engine config
    engine_config: Option<EngineConfigUpdate>,

    /// Update agent identification
    agent_identification: Option<AgentIdentification>,

    /// Update connection settings between agent and server
    connection_settings: Option<OpAmpConnectionSettings>,
}

/// Server initiated update to the engine configuration
#[derive(Debug)]
struct EngineConfigUpdate {
    /// Engine configuration to be applied
    engine_config: OtelDataflowSpec,

    /// Server's Hash of the configuration
    config_hash: Vec<u8>,
}

/// Options determining what to include in the reply to the server. These may be controlled by the
/// [`ServerToAgent`] message's flags
#[derive(Debug, Default)]
struct ReplyOptions {
    /// Whether the server has requested that the full state be supplied. This may be requested by
    /// the server in the event of a missed message / unexpected sequence_num
    report_full_state: bool,

    /// Whether to send the full list of available components.
    report_available_components: bool,

    /// Whether to reply to the server that there was an error applying the configuration it sent.
    /// This could be the case where, for example, the configuration was not deserializable.
    reply_error: Option<ReplyError>,
}

#[derive(Debug, Default)]
struct ReplyError {
    message: String,

    config_hash: Vec<u8>,
}

fn parse_remote_engine_config(content_type: &str, body: &[u8]) -> Result<OtelDataflowSpec, String> {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match media_type.as_str() {
        "application/json" => serde_json::from_slice(body).map_err(|error| error.to_string()),
        "application/yaml" | "application/x-yaml" | "text/yaml" | "text/x-yaml" => {
            serde_yaml::from_slice(body).map_err(|error| error.to_string())
        }
        // Preserve the historical empty-as-JSON behavior, then support servers such as
        // opamp-go that omit the content type for YAML payloads.
        "" => serde_json::from_slice(body).or_else(|json_error| {
            serde_yaml::from_slice(body).map_err(|yaml_error| {
                format!("could not parse as JSON ({json_error}) or YAML ({yaml_error})")
            })
        }),
        other => Err(format!(
            "unsupported content type `{other}`; expected JSON or YAML"
        )),
    }
}

/// Decide what must be done with the ServerToAgent message
fn handle_server_to_agent_message(
    message: ServerToAgent,
    session_state: &SessionState,
    config: &Config,
) -> HandledMessageAction {
    // ensure uid matches. An empty instance_uid is accepted: the field exists to
    // disambiguate multiplexed connections, and servers (e.g. the opamp-go reference
    // server) may leave it unset on server-initiated pushes over a dedicated connection.
    if !message.instance_uid.is_empty() && message.instance_uid != session_state.instance_uid {
        otel_warn!(
            "opamp.controller_extension.message.ignored",
            message = "Ignoring ServerToAgent message due to instance_uid mismatch",
            expected =? session_state.instance_uid,
            received =? message.instance_uid
        );
        return HandledMessageAction::Ignore;
    }

    // if error message is set, we handle it and can ignore the other fields. According to the
    // OpAMP spec, if this field is set, then all other fields MUST be unset so we assume this is
    // the case
    if let Some(error_response) = message.error_response {
        let error_type = ServerErrorResponseType::try_from(error_response.r#type).ok();
        let (should_retry, retry_after_ns) = match error_type {
            Some(ServerErrorResponseType::BadRequest | ServerErrorResponseType::Unknown) | None => {
                (false, None)
            }

            // Only retry on Unavailable errors.
            // For more details, see
            // https://opentelemetry.io/docs/specs/opamp/#throttling
            //https://opentelemetry.io/docs/specs/opamp/#servererrorresponsetype
            Some(ServerErrorResponseType::Unavailable) => match error_response.details {
                Some(Details::RetryInfo(retry_info)) => {
                    (true, Some(retry_info.retry_after_nanoseconds))
                }
                None => (true, None),
            },
        };

        otel_error!(
            "opamp.controller_extension.message.error",
            message = "ServerToAgent message contained error response",
            type =? error_type,
            error = error_response.error_message,
            will_retry = should_retry,
        );

        return if should_retry {
            HandledMessageAction::DisconnectAndRetry(retry_after_ns)
        } else {
            HandledMessageAction::Ignore
        };
    }

    // If the server has supplied a command, as per the OpAMP spec, the agent should execute the
    // command and ignore all other fields
    if let Some(command) = message.command {
        return match CommandType::try_from(command.r#type).ok() {
            Some(CommandType::Restart) => {
                // TODO - handle this differently once Restart command supported
                otel_warn!(
                    "opamp.controller_extension.message.command_ignored",
                    message = "ServerToAgent message contained command which is not yet supported.",
                    command =? "Restart"
                );
                HandledMessageAction::Ignore
            }
            None => {
                otel_info!(
                    "opamp.controller_extension.message.command",
                    message = "ServerToAgent message contained command",
                    command_type =? command.r#type
                );
                HandledMessageAction::Ignore
            }
        };
    }

    // below, we prepare any state updates and determine what must be sent to the server in
    // response to its message.

    let mut updates = ServerUpdates::default();
    let mut reply = ReplyOptions::default();

    if let Some(connection_settings) = message.connection_settings {
        if let Some(opamp_connection_settings) = connection_settings.opamp {
            updates.connection_settings = Some(opamp_connection_settings);
        }

        // since the DFE has its own internal telemetry pipeline which is supplied by configuration
        // (and it may not always export via OTLP, or some other networked exporter), we the own-
        // telemetry connection settings are simply ignored. Any connection settings for this type
        // of telemetry export should be supplied to the agent via engine config.
        if connection_settings.own_logs.is_some() {
            otel_debug!(
                "opamp.controller_extension.message.ignored_connection_setting",
                message = "ServerToAgent message value connection_setting.own_logs will be ignored"
            )
        }
        if connection_settings.own_metrics.is_some() {
            otel_debug!(
                "opamp.controller_extension.message.ignored_connection_setting",
                message =
                    "ServerToAgent message value connection_setting.own_metrics will be ignored"
            )
        }
        if connection_settings.own_traces.is_some() {
            otel_debug!(
                "opamp.controller_extension.message.ignored_connection_setting",
                message =
                    "ServerToAgent message value connection_setting.own_traces will be ignored"
            )
        }
        if !connection_settings.other_connections.is_empty() {
            otel_debug!(
                "opamp.controller_extension.message.ignored_connection_setting",
                message = "ServerToAgent message value connection_setting.other_connections will be ignored"
            )
        }
    }

    if message.flags != ServerToAgentFlags::Unspecified as u64 {
        if message.flags & ServerToAgentFlags::ReportFullState as u64 > 0 {
            reply.report_full_state = true;
        }

        if message.flags & ServerToAgentFlags::ReportAvailableComponents as u64 > 0 {
            reply.report_available_components = true
        }
    }

    if let Some(agent_identification) = message.agent_identification {
        updates.agent_identification = Some(agent_identification)
    }

    if let Some(remote_config) = message.remote_config {
        if let Some(remote_config_config) = remote_config.config {
            if Some(&remote_config.config_hash) != session_state.last_config_hash.as_ref() {
                if let Some(config_file) = remote_config_config
                    .config_map
                    .get(&config.remote_config_key)
                {
                    if !config_file.body.is_empty() {
                        match parse_remote_engine_config(
                            &config_file.content_type,
                            &config_file.body,
                        ) {
                            Ok(engine_config) => {
                                otel_debug!("opamp.controller_extension.remote_config.accepted");
                                updates.engine_config = Some(EngineConfigUpdate {
                                    engine_config,
                                    config_hash: remote_config.config_hash,
                                })
                            }
                            Err(error) => {
                                let message = format!(
                                    "Remote configuration was rejected: {error}; the current engine configuration remains active"
                                );
                                otel_error!(
                                    "opamp.controller_extension.message.invalid_config",
                                    message = message,
                                    error = error,
                                );
                                reply.reply_error = Some(ReplyError {
                                    message,
                                    config_hash: remote_config.config_hash,
                                })
                            }
                        }
                    } else {
                        otel_debug!(
                            "opamp.controller_extension.remote_config.empty",
                            message = "Ignoring empty remote configuration body"
                        );
                    }
                } else {
                    otel_warn!(
                        "opamp.controller_extension.message.missing_config_key",
                        message = "No key config key found in remote_config.config.config_map",
                        expected_key = config.remote_config_key
                    );
                }
            } else {
                otel_debug!(
                    "opamp.controller_extension.message.skip_update_config",
                    message = "Skipping config update because config hash matches last applied config hash"
                )
            }

            // emit logs about the ignored config
            if remote_config_config.config_map.len() > 1 {
                for key in remote_config_config.config_map.keys() {
                    if key == &config.remote_config_key {
                        continue;
                    }

                    otel_debug!(
                        "opamp.controller.message.ignored_config",
                        message = "Ignoring unexpected key found in remote.config.config_map",
                        key = key
                    )
                }
            }
        } else {
            otel_debug!("opamp.controller_extension.remote_config.missing");
        }
    }

    HandledMessageAction::UpdateAndReply { updates, reply }
}

/// Processes the handled message. Returns `true` if the request/response flow should continue,
/// or false if the client should disconnect/reconnect
async fn process_handled_message_action<T, E>(
    handled_action: HandledMessageAction,
    cancellation_token: &CancellationToken,
    config: &Config,
    context: &ControllerExtensionContext,
    session_state: &mut SessionState,
    ws_sender: &mut T,
) -> bool
where
    T: SinkExt<Message, Error = E> + Unpin,
    E: std::fmt::Debug,
{
    match handled_action {
        HandledMessageAction::Ignore => {
            session_state.phase = Phase::ExchangeMessages;
            session_state.retry_backoff_ns = None;
            true
        }
        HandledMessageAction::DisconnectAndRetry(maybe_backoff_ns) => {
            // returning will cause the websocket to disconnect, then after reconnect
            // we will reenter this loop to resend the message
            session_state.phase = Phase::RetryBackoff;
            if maybe_backoff_ns.is_some() {
                session_state.retry_backoff_ns = maybe_backoff_ns;
            } else {
                let mut backoff = config.request_retry.clone();
                if let Some(last_backoff) = session_state.retry_backoff_ns {
                    backoff.set_current(Duration::from_nanos(last_backoff));
                }
                session_state.retry_backoff_ns = Some(backoff.next_delay().as_nanos() as u64);
            }

            false
        }

        HandledMessageAction::UpdateAndReply { updates, reply } => {
            session_state.retry_backoff_ns = None;

            // update agent identification
            if let Some(agent_identification) = updates.agent_identification {
                if agent_identification.new_instance_uid.len() == 16 {
                    session_state.instance_uid = agent_identification
                        .new_instance_uid
                        .try_into()
                        // safety: we've checked the length
                        .expect("len == 16");
                } else {
                    otel_error!(
                        "opamp.controller_extension.new_instance_id.invalid",
                        message = "Will not update instance_id. Supplied instance_id has invalid length (expected len = 16)",
                        actual_len = agent_identification.new_instance_uid.len(),
                        new_instance_id =? &agent_identification.new_instance_uid
                    )
                }
            }

            // update connection settings
            if let Some(_connection_settings) = updates.connection_settings {
                // TODO support this eventually
                otel_warn!(
                    "opamp.controller_extension.connection_settings.update",
                    message = "Ignoring update to opamp connection settings. Not yet supported"
                )
            }

            // update engine config & report results to server
            if let Some(engine_config) = updates.engine_config {
                otel_info!(
                    "opamp.controller_extension.remote_config.reconcile_start",
                    delete_missing = config.reconcile.delete_missing
                );
                // Send message to let the server we're applying the config
                session_state.sequence_num += 1;
                let message = applying_message(
                    session_state,
                    &engine_config.config_hash,
                    &reply,
                    config,
                    context,
                );
                let send_result = send_message(&message, cancellation_token, ws_sender).await;
                if !is_message_send_success(send_result) {
                    return false;
                }
                session_state.last_sent_message = Some(message);

                // time to update config
                let reconcile_result =
                    context
                        .control_plane
                        .reconcile_engine_config(EngineConfigReconcileRequest {
                            config: engine_config.engine_config,
                            step_timeout_secs: config.reconcile.step_timeout_secs,
                            drain_timeout_secs: config.reconcile.drain_timeout_secs,
                            delete_timeout_secs: config.reconcile.delete_timeout_secs,
                            delete_missing: config.reconcile.delete_missing,
                        });

                match &reconcile_result {
                    Ok(status) if status.state == EngineConfigReconcileState::Succeeded => {
                        otel_info!(
                            "opamp.controller_extension.remote_config.reconcile_succeeded",
                            changes = status.changes.len()
                        );
                    }
                    Ok(status) => {
                        let failure_reason = status.failure_reason.as_deref().unwrap_or(
                            "Controller returned a non-success status without a failure reason",
                        );
                        otel_error!(
                            "opamp.controller_extension.remote_config.reconcile_failed",
                            message = failure_reason,
                            state =? status.state,
                            changes = status.changes.len()
                        );
                    }
                    Err(error) => {
                        otel_error!(
                            "opamp.controller_extension.remote_config.reconcile_failed",
                            message = "Remote configuration was not committed",
                            error =? error
                        );
                    }
                }

                session_state.sequence_num += 1;
                let reconcile_result_message = applied_result_message(
                    &reconcile_result,
                    session_state,
                    &engine_config.config_hash,
                    context,
                );

                let send_result =
                    send_message(&reconcile_result_message, cancellation_token, ws_sender).await;
                if !is_message_send_success(send_result) {
                    return false;
                }
                session_state.last_sent_message = Some(reconcile_result_message);
                session_state.last_reconcile_result = Some(reconcile_result);
                session_state.last_config_hash = Some(engine_config.config_hash.clone());

                session_state.phase = Phase::ExchangeMessages
            } else if reply.report_full_state
                || reply.report_available_components
                || reply.reply_error.is_some()
            {
                // Server didn't send valid new config but we need to reply to it either with state
                // it requested, or possibly an error letting it know we couldn't process the
                // config it tried to send
                session_state.sequence_num += 1;
                let mut message = full_state_reply_message(session_state, config, context);

                if let Some(error) = reply.reply_error {
                    message.remote_config_status = Some(RemoteConfigStatus {
                        last_remote_config_hash: error.config_hash,
                        status: RemoteConfigStatuses::Failed as i32,
                        error_message: error.message,
                    })
                }

                let send_result = send_message(&message, cancellation_token, ws_sender).await;
                if !is_message_send_success(send_result) {
                    return false;
                }
                session_state.last_sent_message = Some(message);
            }

            true
        }
    }
}

/// Generate the initial [`AgentToServer`] message sent when connection to the server is initiated
fn initial_message(
    session_state: &SessionState,
    config: &Config,
    context: &ControllerExtensionContext,
) -> AgentToServer {
    let status_snapshot = context.observed_state.snapshot();
    AgentToServer {
        instance_uid: session_state.instance_uid.to_vec(),
        sequence_num: session_state.sequence_num,
        agent_description: agent_description(config),
        capabilities: capabilities(),
        health: Some(component_health(session_state, &status_snapshot)),
        effective_config: Some(effective_config(context)),
        flags: AgentToServerFlags::Unspecified as u64,
        custom_capabilities: Some(custom_capabilities()),
        remote_config_status: Some(RemoteConfigStatus {
            status: RemoteConfigStatuses::Unset as i32,
            ..Default::default()
        }),
        connection_settings_status: Some(ConnectionSettingsStatus {
            status: ConnectionSettingsStatuses::Unset as i32,
            ..Default::default()
        }),
        agent_disconnect: None,
        package_statuses: None,
        connection_settings_request: None,
        custom_message: pipeline_status_custom_message(&status_snapshot),
        available_components: None,
    }
}

/// Generate the reply to the server after it has sent a new config and we begin applying it.
fn applying_message(
    session_state: &SessionState,
    config_hash: &[u8],
    reply_to_server: &ReplyOptions,
    config: &Config,
    context: &ControllerExtensionContext,
) -> AgentToServer {
    let status_snapshot = context.observed_state.snapshot();
    let mut message = AgentToServer {
        instance_uid: session_state.instance_uid.to_vec(),
        sequence_num: session_state.sequence_num,
        capabilities: capabilities(),
        health: Some(component_health(session_state, &status_snapshot)),
        remote_config_status: Some(RemoteConfigStatus {
            last_remote_config_hash: config_hash.to_vec(),
            status: RemoteConfigStatuses::Applying as i32,
            error_message: "".into(),
        }),
        agent_disconnect: None,
        flags: AgentToServerFlags::Unspecified as u64,
        connection_settings_request: None,
        custom_message: pipeline_status_custom_message(&status_snapshot),

        // by OpAMP spec, the following fields SHOULD remain unset if not changed since the last
        // message. Since these currently don't change at runtime, we set them all to None.
        // however, we'll fill them in below if the server asked for them in its last message
        effective_config: None,
        agent_description: None,
        available_components: None,
        custom_capabilities: None,

        ..Default::default()
    };

    if reply_to_server.report_full_state {
        message.effective_config = Some(effective_config(context));
        message.agent_description = agent_description(config);
        message.custom_capabilities = Some(custom_capabilities());

        // TODO - when we support updating connection statuses, need to fill this in for real
        message.connection_settings_status = Some(ConnectionSettingsStatus {
            status: ConnectionSettingsStatuses::Unset as i32,
            ..Default::default()
        })
    }

    if reply_to_server.report_available_components {
        // TODO when we support the agent reporting its components, fill these in here.
    }

    message
}

/// Generate a reply to the server after we have attempted to reconcile the config it has sent us
/// reporting state from the result of the reconciliation
fn applied_result_message(
    result: &Result<EngineConfigReconcileStatus, ControlPlaneError>,
    session_state: &SessionState,
    config_hash: &[u8],
    context: &ControllerExtensionContext,
) -> AgentToServer {
    let mut remote_config_status = RemoteConfigStatus {
        last_remote_config_hash: config_hash.to_vec(),
        ..Default::default()
    };
    set_remote_config_status_from_reconcile_result(&mut remote_config_status, Some(result));
    let status_snapshot = context.observed_state.snapshot();
    AgentToServer {
        instance_uid: session_state.instance_uid.to_vec(),
        sequence_num: session_state.sequence_num,
        flags: AgentToServerFlags::Unspecified as u64,
        capabilities: capabilities(),
        health: Some(component_health(session_state, &status_snapshot)),
        effective_config: Some(effective_config(context)),
        remote_config_status: Some(remote_config_status),
        custom_message: pipeline_status_custom_message(&status_snapshot),
        ..Default::default()
    }
}

/// Derive [`AgentDescription`] from config for [`AgentToServer::agent_description`] field
fn agent_description(config: &Config) -> Option<AgentDescription> {
    config
        .agent_description
        .as_ref()
        .map(|agent_description_config| AgentDescription {
            identifying_attributes: agent_description_config
                .identifying_attributes
                .as_ref()
                .map(|attrs| {
                    attrs
                        .iter()
                        .map(|(k, v)| KeyValue {
                            key: k.clone(),
                            value: Some(v.into()),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            non_identifying_attributes: agent_description_config
                .non_identifying_attributes
                .as_ref()
                .map(|attrs| {
                    attrs
                        .iter()
                        .map(|(k, v)| KeyValue {
                            key: k.clone(),
                            value: Some(v.into()),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
}

/// Generate a full-state reply when the server requests it via `ReportFullState` flag
/// without sending a config update.
fn full_state_reply_message(
    session_state: &SessionState,
    config: &Config,
    context: &ControllerExtensionContext,
) -> AgentToServer {
    let status_snapshot = context.observed_state.snapshot();
    let mut remote_config_status = RemoteConfigStatus {
        last_remote_config_hash: session_state.last_config_hash.clone().unwrap_or_default(),
        ..Default::default()
    };
    set_remote_config_status_from_reconcile_result(
        &mut remote_config_status,
        session_state.last_reconcile_result.as_ref(),
    );
    AgentToServer {
        instance_uid: session_state.instance_uid.to_vec(),
        sequence_num: session_state.sequence_num,
        capabilities: capabilities(),
        health: Some(component_health(session_state, &status_snapshot)),
        effective_config: Some(effective_config(context)),
        agent_description: agent_description(config),
        custom_capabilities: Some(custom_capabilities()),
        remote_config_status: Some(remote_config_status),
        custom_message: pipeline_status_custom_message(&status_snapshot),
        connection_settings_status: Some(ConnectionSettingsStatus {
            status: ConnectionSettingsStatuses::Unset as i32,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn heartbeat_message(
    session_state: &SessionState,
    context: &ControllerExtensionContext,
) -> AgentToServer {
    let status_snapshot = context.observed_state.snapshot();
    let mut remote_config_status = RemoteConfigStatus {
        last_remote_config_hash: session_state.last_config_hash.clone().unwrap_or_default(),
        ..Default::default()
    };
    set_remote_config_status_from_reconcile_result(
        &mut remote_config_status,
        session_state.last_reconcile_result.as_ref(),
    );
    AgentToServer {
        instance_uid: session_state.instance_uid.to_vec(),
        sequence_num: session_state.sequence_num,
        capabilities: capabilities(),
        health: Some(component_health(session_state, &status_snapshot)),
        custom_message: pipeline_status_custom_message(&status_snapshot),
        remote_config_status: Some(remote_config_status),
        ..Default::default()
    }
}

fn set_remote_config_status_from_reconcile_result(
    remote_config_status: &mut RemoteConfigStatus,
    reconcile_result: Option<&Result<EngineConfigReconcileStatus, ControlPlaneError>>,
) {
    match reconcile_result {
        Some(Ok(status)) => match status.state {
            EngineConfigReconcileState::Succeeded => {
                remote_config_status.status = RemoteConfigStatuses::Applied as i32;
            }
            EngineConfigReconcileState::Pending | EngineConfigReconcileState::Running => {
                remote_config_status.status = RemoteConfigStatuses::Applying as i32;
            }
            EngineConfigReconcileState::Failed => {
                remote_config_status.status = RemoteConfigStatuses::Failed as i32;
                remote_config_status.error_message =
                    status.failure_reason.clone().unwrap_or_default();
            }
        },
        Some(Err(e)) => {
            remote_config_status.status = RemoteConfigStatuses::Failed as i32;
            remote_config_status.error_message =
                format!("Reconciliation failed with control plane error: {e:?}");
        }
        None => remote_config_status.status = RemoteConfigStatuses::Unset as i32,
    }
}

/// Report supported capabilities for [`AgentToServer::capabilities`] field
fn capabilities() -> u64 {
    (AgentCapabilities::ReportsStatus as u64)
        | (AgentCapabilities::AcceptsRemoteConfig as u64)
        | (AgentCapabilities::ReportsEffectiveConfig as u64)
        | (AgentCapabilities::ReportsHealth as u64)
        | (AgentCapabilities::ReportsRemoteConfig as u64)
        | (AgentCapabilities::ReportsHeartbeat as u64)
}

/// Derive the health of each pipeline/group as a [`ComponentHealth`] object
fn component_health(
    session_state: &SessionState,
    status_snapshot: &HashMap<PipelineKey, PipelineStatus>,
) -> ComponentHealth {
    let mut group_health_map = HashMap::new();

    for (pipeline_key, pipeline_status) in status_snapshot {
        let group_id = pipeline_key.pipeline_group_id().to_string();
        let group_health = group_health_map
            .entry(group_id)
            .or_insert(ComponentHealth::default());

        let pipeline_health = pipeline_health(pipeline_status);
        _ = group_health
            .component_health_map
            .insert(pipeline_key.pipeline_id().to_string(), pipeline_health);
    }

    for group_health in group_health_map.values_mut() {
        set_health_and_status_from_components(group_health);
    }

    let mut agent_health = ComponentHealth {
        start_time_unix_nano: session_state.start_time_unix_nano,
        status_time_unix_nano: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("after epoch")
            .as_nanos() as u64,
        component_health_map: group_health_map,
        // we don't fill in the last error, but this can be determined by controller from the
        // pipeline status which we report as a custom message
        last_error: "".into(),
        ..Default::default()
    };
    set_health_and_status_from_components(&mut agent_health);

    agent_health
}

/// Derive the health of a pipeline as a [`ComponentHealth`] object`
fn pipeline_health(pipeline_status: &PipelineStatus) -> ComponentHealth {
    if pipeline_status.readiness() && pipeline_status.liveness() {
        ComponentHealth {
            healthy: true,
            status: health_status::RUNNING.into(),
            ..Default::default()
        }
    } else {
        let mut all_running = true;
        let mut all_stopped = true;
        let mut any_shutting_down = false;
        let mut any_pending = false;
        let mut all_failed = true;
        for status in pipeline_status.per_instance().values() {
            match status.phase() {
                PipelinePhase::Deleted | PipelinePhase::Stopped => {
                    all_running = false;
                    all_failed = false;
                }
                PipelinePhase::Deleting(_) | PipelinePhase::Draining => {
                    // shutting down
                    all_running = false;
                    all_stopped = false;
                    all_failed = false;
                    any_shutting_down = true;
                }
                PipelinePhase::Pending
                | PipelinePhase::Starting
                | PipelinePhase::Updating
                | PipelinePhase::RollingBack => {
                    any_pending = true;
                    all_running = false;
                    all_stopped = false;
                    all_failed = false;
                }

                PipelinePhase::Failed(_) | PipelinePhase::Rejected(_) => {
                    all_running = false;
                    all_stopped = false;
                }
                PipelinePhase::Running => {
                    all_stopped = false;
                    all_failed = false;
                }
            }
        }

        // If there are no instances, nothing has failed
        if pipeline_status.per_instance().is_empty() {
            all_failed = false;
        }

        let status = if all_running {
            health_status::RUNNING
        } else if all_stopped {
            health_status::STOPPED
        } else if any_shutting_down {
            health_status::STOPPING
        } else if any_pending {
            health_status::STARTING
        } else if all_failed {
            health_status::FAILED
        } else {
            health_status::DEGRADED
        }
        .into();

        ComponentHealth {
            healthy: false,
            status,
            ..Default::default()
        }
    }
}

/// Sets the `health` and `status` field on the passed [`ComponentHealth`] by inspecting
/// the health and status of its children.
fn set_health_and_status_from_components(group_health: &mut ComponentHealth) {
    let mut all_running = true;
    let mut all_stopped = true;
    let mut all_failed = true;
    let mut any_shutting_down = false;
    let mut healthy = true;

    for pipeline_health in group_health.component_health_map.values() {
        match pipeline_health.status.as_str() {
            health_status::RUNNING => {
                all_stopped = false;
                all_failed = false;
            }
            health_status::STOPPED => {
                all_running = false;
                all_failed = false;
                healthy = false;
            }
            health_status::STOPPING => {
                all_running = false;
                all_stopped = false;
                all_failed = false;
                any_shutting_down = true;
                healthy = false;
            }
            health_status::FAILED => {
                all_running = false;
                all_stopped = false;
                healthy = false;
            }
            health_status::STARTING => {
                all_running = false;
                all_stopped = false;
                all_failed = false;
                healthy = false;
            }
            _ => {
                all_running = false;
                all_stopped = false;
                all_failed = false;
                healthy = false;
            }
        }
    }

    // If there are no components, nothing has failed
    if group_health.component_health_map.is_empty() {
        all_failed = false;
    }

    let status = if all_running {
        health_status::RUNNING
    } else if all_stopped {
        health_status::STOPPED
    } else if any_shutting_down {
        health_status::STOPPING
    } else if all_failed {
        health_status::FAILED
    } else {
        health_status::DEGRADED
    }
    .into();

    group_health.healthy = healthy;
    group_health.status = status;
}

/// Serialize the current applied config as the effective config for the AgentToServer message
fn effective_config(context: &ControllerExtensionContext) -> EffectiveConfig {
    let config_result = context
        .control_plane
        .engine_config_snapshot()
        .map_err(|e| format!("Failed to get engine config snapshot: {e:?}"))
        .and_then(|config| {
            serde_json::to_vec(&config)
                .map_err(|e| format!("Failed to serialize engine config: {e}"))
        });

    match config_result {
        Ok(body) => {
            let config_file = AgentConfigFile {
                content_type: "application/json".into(),
                body,
            };

            let mut config_map = HashMap::new();
            _ = config_map.insert("state".into(), config_file);

            EffectiveConfig {
                config_map: Some(AgentConfigMap { config_map }),
            }
        }
        Err(e) => {
            otel_error!(
                "opamp.controller_extension.effective_config.error",
                message = "Could not build effective config",
                error = e.as_str(),
            );
            EffectiveConfig { config_map: None }
        }
    }
}

fn custom_capabilities() -> CustomCapabilities {
    CustomCapabilities {
        capabilities: vec![CUSTOM_CAPABILITY_STATUS.into()],
    }
}

/// Derive a custom status message that contains the full state of the pipeline serialized as JSON
/// The custom message type is "report".
///
/// Returns `None` if, for some unexpected reason, the config snapshot could not be converted to
/// the message.
fn pipeline_status_custom_message(
    config_snapshot: &HashMap<PipelineKey, PipelineStatus>,
) -> Option<CustomMessage> {
    let data = match serde_json::to_vec(config_snapshot) {
        Ok(data) => data,
        Err(e) => {
            otel_warn!(
                "opamp.controller_extension.status.generate_failed",
                message = "Error serializing status report",
                error =? e,
            );

            return None;
        }
    };

    Some(CustomMessage {
        capability: CUSTOM_CAPABILITY_STATUS.into(),
        r#type: "report".into(),
        data,
    })
}

#[cfg(test)]
mod test {
    use std::{borrow::Cow, sync::Arc};

    use tempfile::TempDir;

    use otel_arrow_dfe_admin::ControlPlane;
    use otel_arrow_dfe_config::{
        extension::{ExtensionUrn, ExtensionUserConfig},
        observed_state::ObservedStateSettings,
        tls::{TlsClientConfig, TlsConfig, TlsServerConfig},
    };
    use otel_arrow_dfe_engine::entities::{ControllerExtension, Engine};
    use otel_arrow_dfe_state::store::ObservedStateStore;
    use otel_arrow_dfe_telemetry::registry::{EntityKey, TelemetryRegistryHandle};
    use otel_arrow_dfe_test_tls_certs::{ExtendedKeyUsage, generate_ca};

    use crate::extension::opamp::proto::opamp::v1::{
        AgentRemoteConfig, AnyValue, RetryInfo, ServerErrorResponse, any_value::Value,
    };
    use crate::extension::opamp::test::util::{
        EXPECTED_INSTANCE_UID_BYTES, EXPECTED_INSTANCE_UID_STR, MockControlPlane,
        MockWebSocketServer, empty_engine_config, server_to_agent_with_config, test_config,
    };

    use super::*;

    mod util;

    fn opamp_entity(registry: &TelemetryRegistryHandle) -> EntityKey {
        let engine = registry.register_typed_entity(Engine {}, &[]);
        registry.register_typed_entity(
            ControllerExtension {
                id: "opamp".to_owned(),
                engine,
            },
            &[],
        )
    }

    /// Start a mock server, and the agent controller with the passed config. Messages will then
    /// be exchanged until the number of expected exchanges have occurred. Afterward, the requests
    /// sent by the OpAMP agent are returned.
    ///
    /// For the config, there is no need to set the endpoint -- it can be left as an empty string
    /// and this test will set it to the correct IP/port of the mock server. Any endpoint value
    /// that is actually passed will be overridden.
    async fn run_web_socket_test_with_config(
        mock_server_responses: Vec<Option<ServerToAgent>>,
        control_plane: Arc<dyn ControlPlane>,
        expected_exchanges: usize,
        mut config: Config,
        server_tls_config: Option<TlsServerConfig>,
    ) -> Vec<AgentToServer> {
        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        config.endpoint = if server_tls_config.is_some() {
            // TLS tests must use wss:// and "localhost" (matching the server cert SAN)
            format!("wss://localhost:{port}/v1/opamp")
        } else {
            format!("ws://127.0.0.1:{port}/v1/opamp")
        };

        let client_tls_config = if let Some(tls_client_config) = &config.tls {
            create_client_config(tls_client_config).await.unwrap()
        } else {
            None
        };
        let connector = match client_tls_config {
            Some(client_tls_config) => Connector::Rustls(Arc::new(client_tls_config)),
            None => Connector::Plain,
        };

        let cancellation_token = CancellationToken::new();
        let mut server = if let Some(server_tls_config) = server_tls_config {
            MockWebSocketServer::new_tls(port, mock_server_responses, server_tls_config)
        } else {
            MockWebSocketServer::new(port, mock_server_responses)
        };
        let server_state = server.state();
        let server_cancellation_token = cancellation_token.clone();

        let server_handle =
            tokio::spawn(async move { server.serve(server_cancellation_token).await });

        let telemetry_registry_handle = TelemetryRegistryHandle::default();
        let observed_state_store = ObservedStateStore::new(
            &ObservedStateSettings::default(),
            telemetry_registry_handle.clone(),
        );

        let extension_urn = ExtensionUrn::parse(CONTROL_EXTENSION_URN).unwrap();
        let context = ControllerExtensionContext {
            extension_id: Cow::Borrowed("opamp"),
            extension: Arc::new(ExtensionUserConfig::new(
                extension_urn,
                serde_json::to_value(&config).unwrap(),
            )),
            control_plane,
            observed_state: observed_state_store.handle(),
            entity: opamp_entity(&telemetry_registry_handle),
            telemetry_registry: telemetry_registry_handle,
            engine_config: empty_engine_config(),
        };

        let client_cancellation_token = cancellation_token.clone();
        let client_handle = tokio::spawn(async move {
            run_websocket_connect_loop(context, config, connector, client_cancellation_token).await
        });

        server_state
            .wait_for_exchanges(expected_exchanges, Duration::from_secs(10))
            .await;
        cancellation_token.cancel();
        server_handle.await.unwrap();
        client_handle.await.unwrap().unwrap();

        server_state.take_requests().await
    }

    /// Start a TLS mock server and an OpAMP client with intentionally mismatched TLS
    /// configuration. Waits for the client to attempt at least `min_connection_attempts`
    /// TCP connections, then asserts that zero application-level WebSocket messages were
    /// exchanged (proving the TLS handshake blocked all traffic).
    async fn run_web_socket_tls_failure_test(
        server_tls_config: TlsServerConfig,
        client_tls_config: TlsClientConfig,
        min_connection_attempts: usize,
    ) {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();

        let client_config = create_client_config(&client_tls_config).await.unwrap();
        let connector = match client_config {
            Some(cfg) => Connector::Rustls(Arc::new(cfg)),
            None => Connector::Plain,
        };

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": format!("wss://localhost:{port}/v1/opamp"),
            "connect_retry": { "initial": "10ms", "max": "50ms" },
        }))
        .unwrap();

        let cancellation_token = CancellationToken::new();
        let mut server = MockWebSocketServer::new_tls(port, vec![], server_tls_config);
        let server_state = server.state();

        let server_cancel = cancellation_token.clone();
        let server_handle = tokio::spawn(async move { server.serve(server_cancel).await });

        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));
        let telemetry_registry_handle = TelemetryRegistryHandle::default();
        let observed_state_store = ObservedStateStore::new(
            &ObservedStateSettings::default(),
            telemetry_registry_handle.clone(),
        );
        let extension_urn = ExtensionUrn::parse(CONTROL_EXTENSION_URN).unwrap();
        let context = ControllerExtensionContext {
            extension_id: Cow::Borrowed("opamp"),
            extension: Arc::new(ExtensionUserConfig::new(
                extension_urn,
                serde_json::to_value(&config).unwrap(),
            )),
            control_plane,
            observed_state: observed_state_store.handle(),
            entity: opamp_entity(&telemetry_registry_handle),
            telemetry_registry: telemetry_registry_handle,
            engine_config: empty_engine_config(),
        };

        let client_cancel = cancellation_token.clone();
        let client_handle = tokio::spawn(async move {
            run_websocket_connect_loop(context, config, connector, client_cancel).await
        });

        // Wait for the client to attempt connections (deterministic, no arbitrary sleep)
        server_state
            .wait_for_connection_attempts(min_connection_attempts, Duration::from_secs(10))
            .await;

        // The TLS handshake should have blocked all application-level traffic
        assert_eq!(
            server_state.num_message_exchanges(),
            0,
            "expected zero message exchanges when TLS handshake fails"
        );

        cancellation_token.cancel();
        server_handle.await.unwrap();
        client_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_config_update() {
        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));

        let responses = vec![
            Some(server_to_agent_with_config(&test_config(), vec![5, 1, 4])),
            None,
            None,
        ];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": ""
        }))
        .unwrap();
        let requests =
            run_web_socket_test_with_config(responses, control_plane, 3, config, None).await;
        assert_eq!(requests.len(), 3);

        let uid = EXPECTED_INSTANCE_UID_BYTES.to_vec();
        let expected_capabilities = (AgentCapabilities::ReportsStatus as u64)
            | (AgentCapabilities::AcceptsRemoteConfig as u64)
            | (AgentCapabilities::ReportsEffectiveConfig as u64)
            | (AgentCapabilities::ReportsHealth as u64)
            | (AgentCapabilities::ReportsRemoteConfig as u64)
            | (AgentCapabilities::ReportsHeartbeat as u64);

        // Message 1: initial full-state
        let initial = &requests[0];
        assert_eq!(initial.instance_uid, uid);
        assert_eq!(initial.sequence_num, 0);
        assert!(initial.agent_description.is_none());
        assert!(initial.health.is_some());
        assert!(initial.effective_config.is_some());
        assert!(initial.custom_capabilities.is_some());
        assert_eq!(initial.capabilities, expected_capabilities);
        assert_eq!(
            initial.remote_config_status.as_ref().unwrap().status,
            RemoteConfigStatuses::Unset as i32
        );

        // Message 2: applying
        let applying = &requests[1];
        assert_eq!(applying.instance_uid, uid);
        assert_eq!(applying.sequence_num, 1);
        let applying_status = applying.remote_config_status.as_ref().unwrap();
        assert_eq!(
            applying_status.status,
            RemoteConfigStatuses::Applying as i32
        );
        assert_eq!(applying_status.last_remote_config_hash, vec![5, 1, 4]);

        // Message 3: applied (succeeded)
        let applied = &requests[2];
        assert_eq!(applied.instance_uid, uid);
        assert_eq!(applied.sequence_num, 2);
        let applied_status = applied.remote_config_status.as_ref().unwrap();
        assert_eq!(applied_status.status, RemoteConfigStatuses::Applied as i32);
        assert_eq!(applied_status.last_remote_config_hash, vec![5, 1, 4]);
        assert!(applied.effective_config.is_some());
    }

    #[tokio::test]
    async fn test_reports_agent_description_if_configured() {
        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));

        let responses = vec![
            Some(server_to_agent_with_config(&test_config(), vec![5, 1, 4])),
            None,
            None,
        ];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": "",
            "agent_description": {
                "identifying_attributes": {
                    "attr1": "hello",
                    "attr2": 514,
                    "attr3": 418.0,
                    "attr4": true,
                },
                "non_identifying_attributes": {
                    "attr5": "world"
                }
            }
        }))
        .unwrap();
        let requests =
            run_web_socket_test_with_config(responses, control_plane, 3, config, None).await;
        assert_eq!(requests.len(), 3);

        // Message 1: initial full-state - should contain the agent description since is in config
        let initial = &requests[0];
        assert!(initial.agent_description.is_some());

        let agent_description = initial.agent_description.clone().unwrap();
        assert_eq!(
            agent_description,
            AgentDescription {
                identifying_attributes: vec![
                    KeyValue {
                        key: "attr1".into(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue("hello".into())),
                        })
                    },
                    KeyValue {
                        key: "attr2".into(),
                        value: Some(AnyValue {
                            value: Some(Value::IntValue(514)),
                        })
                    },
                    KeyValue {
                        key: "attr3".into(),
                        value: Some(AnyValue {
                            value: Some(Value::DoubleValue(418.0))
                        })
                    },
                    KeyValue {
                        key: "attr4".into(),
                        value: Some(AnyValue {
                            value: Some(Value::BoolValue(true))
                        })
                    }
                ],
                non_identifying_attributes: vec![KeyValue {
                    key: "attr5".into(),
                    value: Some(AnyValue {
                        value: Some(Value::StringValue("world".into())),
                    })
                }],
            }
        )
    }

    #[tokio::test]
    async fn test_config_update_failed() {
        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));

        let mut reconcile_status = EngineConfigReconcileStatus::new(
            "test".into(),
            EngineConfigReconcileState::Failed,
            None,
            "2026-06-01T00:00:00Z".into(),
        );
        reconcile_status.failure_reason = Some("failed to apply config".into());
        control_plane.set_reconcile_result(Ok(reconcile_status));

        let responses = vec![
            Some(server_to_agent_with_config(&test_config(), vec![5, 1, 4])),
            None,
            None,
        ];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": ""
        }))
        .unwrap();
        let requests =
            run_web_socket_test_with_config(responses, control_plane, 3, config, None).await;
        assert_eq!(requests.len(), 3);

        let applied = &requests[2];
        let status = applied.remote_config_status.as_ref().unwrap();
        assert_eq!(status.status, RemoteConfigStatuses::Failed as i32);
        assert!(status.error_message.contains("failed to apply config"));
    }

    /// Scenario: OpAMP adds, removes, or replaces the state root.
    /// Guarantees: OpAMP reports failure and committed config stays intact.
    #[tokio::test]
    async fn state_dir_changes_fail_through_opamp() {
        let root_a = std::path::PathBuf::from(if cfg!(windows) {
            r"C:\otel\a"
        } else {
            "/var/lib/otel/a"
        });
        let root_b = std::path::PathBuf::from(if cfg!(windows) {
            r"C:\otel\b"
        } else {
            "/var/lib/otel/b"
        });
        for (current, desired) in [
            (None, Some(root_a.clone())),
            (Some(root_a.clone()), None),
            (Some(root_a), Some(root_b)),
        ] {
            let mut initial = empty_engine_config();
            initial.engine.state_dir = current;
            let control_plane = crate::live_control::state_directory_test_control_plane(&initial);
            let mut candidate = initial.clone();
            candidate.engine.state_dir = desired;
            let responses = vec![
                Some(server_to_agent_with_config(&candidate, vec![5, 1, 4])),
                None,
                None,
            ];
            let config: Config = serde_json::from_value(serde_json::json!({
                "instance_uid": EXPECTED_INSTANCE_UID_STR, "endpoint": ""
            }))
            .unwrap();
            let requests =
                run_web_socket_test_with_config(responses, control_plane.clone(), 3, config, None)
                    .await;
            let status = requests[2].remote_config_status.as_ref().unwrap();
            assert_eq!(status.status, RemoteConfigStatuses::Failed as i32);
            assert!(
                status.error_message.contains("engine.state_dir"),
                "{status:?}"
            );
            assert_eq!(control_plane.engine_config_snapshot().unwrap(), initial);
        }
    }

    #[tokio::test]
    async fn test_config_update_error() {
        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));
        control_plane.set_reconcile_result(Err(ControlPlaneError::Internal {
            message: "error happen".into(),
        }));

        let responses = vec![
            Some(server_to_agent_with_config(&test_config(), vec![5, 1, 4])),
            None,
            None,
        ];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": ""
        }))
        .unwrap();
        let requests =
            run_web_socket_test_with_config(responses, control_plane, 3, config, None).await;
        assert_eq!(requests.len(), 3);

        let applied = &requests[2];
        let status = applied.remote_config_status.as_ref().unwrap();
        assert_eq!(status.status, RemoteConfigStatuses::Failed as i32);
        assert!(status.error_message.contains("error happen"));
    }

    /// Scenario: OpAMP submits a config rejected by live-mutation capability admission.
    /// Guarantees: the error reports Failed and leaves the original config effective.
    #[tokio::test]
    async fn test_config_update_capability_errors_preserve_effective_config() {
        let errors = [ControlPlaneError::UnsupportedMutation {
            message: "restart or rewrite the mutation".into(),
        }];

        for error in errors {
            let initial_config = empty_engine_config();
            let control_plane = Arc::new(MockControlPlane::new(initial_config.clone()));
            control_plane.set_reconcile_result(Err(error));
            let retained_control_plane = Arc::clone(&control_plane);
            let responses = vec![
                Some(server_to_agent_with_config(&test_config(), vec![5, 1, 4])),
                None,
                None,
            ];
            let config: Config = serde_json::from_value(serde_json::json!({
                "instance_uid": EXPECTED_INSTANCE_UID_STR,
                "endpoint": ""
            }))
            .unwrap();

            let requests =
                run_web_socket_test_with_config(responses, control_plane, 3, config, None).await;

            let status = requests[2].remote_config_status.as_ref().unwrap();
            assert_eq!(status.status, RemoteConfigStatuses::Failed as i32);
            assert_eq!(
                retained_control_plane.engine_config_snapshot().unwrap(),
                initial_config
            );
        }
    }

    /// Scenario: the OpAMP server sends a remote configuration containing malformed JSON.
    /// Guarantees: the agent reports the configuration as failed without reconciling it.
    #[tokio::test]
    async fn test_unparsable_config() {
        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));
        let responses = vec![
            Some(ServerToAgent {
                remote_config: Some(AgentRemoteConfig {
                    config_hash: vec![0, 1, 2],
                    config: Some(AgentConfigMap {
                        config_map: HashMap::from_iter([(
                            "".into(),
                            AgentConfigFile {
                                content_type: "application/json".into(),
                                body: "not valid json".to_string().encode_to_vec(),
                            },
                        )]),
                    }),
                }),
                instance_uid: EXPECTED_INSTANCE_UID_BYTES.to_vec(),
                ..Default::default()
            }),
            None,
        ];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": "",
        }))
        .unwrap();

        let requests =
            run_web_socket_test_with_config(responses, control_plane, 2, config, None).await;
        assert_eq!(requests.len(), 2);

        let applied = &requests[1];
        let status = applied.remote_config_status.as_ref().unwrap();
        assert_eq!(status.status, RemoteConfigStatuses::Failed as i32);
        assert!(
            status.error_message.contains("expected value at line"),
            "status should include the JSON parser error: {}",
            status.error_message
        );
        assert!(
            status
                .error_message
                .ends_with("the current engine configuration remains active"),
            "status should explain that the existing config remains active: {}",
            status.error_message
        );
    }

    /// Scenario: an OpAMP config file declares a standard YAML media type.
    /// Guarantees: all supported YAML media types deserialize the engine config.
    #[test]
    fn test_parse_remote_yaml_content_types() {
        let body = serde_yaml::to_string(&test_config()).expect("test config should serialize");

        for content_type in [
            "application/yaml",
            "application/x-yaml",
            "text/yaml",
            "text/x-yaml; charset=utf-8",
        ] {
            let parsed = parse_remote_engine_config(content_type, body.as_bytes())
                .expect("YAML remote config should parse");
            assert_eq!(parsed.version, "otel_dataflow/v1");
        }
    }

    /// Scenario: an OpAMP config file contains JSON and omits its content type.
    /// Guarantees: format detection preserves the historical JSON behavior.
    #[test]
    fn test_parse_remote_json_without_content_type() {
        let body = serde_json::to_vec(&test_config()).expect("test config should serialize");

        let parsed = parse_remote_engine_config("", &body)
            .expect("JSON remote config without a content type should parse");

        assert_eq!(parsed.version, "otel_dataflow/v1");
    }

    /// Scenario: an OpAMP config file declares an unsupported media type or malformed YAML.
    /// Guarantees: parsing rejects the payload with an actionable format error.
    #[test]
    fn test_parse_remote_config_rejects_unsupported_or_malformed_payload() {
        let unsupported = parse_remote_engine_config("text/plain", b"version: otel_dataflow/v1")
            .expect_err("unsupported media type should fail");
        assert!(unsupported.contains("unsupported content type `text/plain`"));

        let malformed = parse_remote_engine_config("application/yaml", b"version: [")
            .expect_err("malformed YAML should fail");
        assert!(!malformed.is_empty());
    }

    /// Scenario: the opamp-go example UI sends YAML without a content type.
    /// Guarantees: the agent detects YAML, reconciles it, and reports the config as applied.
    #[tokio::test]
    async fn test_yaml_config_without_content_type_is_applied() {
        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));
        let desired = test_config();
        let body = serde_yaml::to_string(&desired).expect("test config should serialize");
        let responses = vec![
            Some(ServerToAgent {
                remote_config: Some(AgentRemoteConfig {
                    config_hash: vec![5, 1, 4],
                    config: Some(AgentConfigMap {
                        config_map: HashMap::from_iter([(
                            "".into(),
                            AgentConfigFile {
                                content_type: String::new(),
                                body: body.into_bytes(),
                            },
                        )]),
                    }),
                }),
                instance_uid: EXPECTED_INSTANCE_UID_BYTES.to_vec(),
                ..Default::default()
            }),
            None,
        ];
        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": "",
        }))
        .expect("OpAMP test config should parse");

        let requests =
            run_web_socket_test_with_config(responses, control_plane.clone(), 3, config, None)
                .await;

        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[2]
                .remote_config_status
                .as_ref()
                .expect("applied response should include remote config status")
                .status,
            RemoteConfigStatuses::Applied as i32
        );
        assert_eq!(
            control_plane
                .engine_config_snapshot()
                .expect("effective config should be available"),
            desired
        );
    }

    /// Scenario: the agent has successfully applied a remote configuration.
    /// Guarantees: a later heartbeat reports health and pipeline status with a new sequence number.
    #[tokio::test]
    async fn test_heartbeat_sent_after_applied_config() {
        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));
        let responses = vec![
            Some(server_to_agent_with_config(&test_config(), vec![5, 1, 4])),
            None,
            None,
            None,
        ];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": "",
            "heartbeat_interval": "200ms"
        }))
        .unwrap();

        let requests =
            run_web_socket_test_with_config(responses, control_plane, 4, config, None).await;
        assert_eq!(requests.len(), 4);

        let heartbeat = &requests[3];
        assert_eq!(heartbeat.instance_uid, EXPECTED_INSTANCE_UID_BYTES.to_vec());
        assert!(heartbeat.sequence_num > 2);
        assert!(heartbeat.health.is_some());
        assert!(heartbeat.custom_message.is_some());
        let custom = heartbeat.custom_message.as_ref().unwrap();
        assert_eq!(custom.capability, CUSTOM_CAPABILITY_STATUS);
    }

    #[tokio::test]
    async fn test_server_unavailable_triggers_retry() {
        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));
        let responses = vec![
            Some(ServerToAgent {
                error_response: Some(ServerErrorResponse {
                    r#type: ServerErrorResponseType::Unavailable as i32,
                    error_message: "please try again".into(),
                    details: Some(Details::RetryInfo(RetryInfo {
                        retry_after_nanoseconds: 1000,
                    })),
                }),
                instance_uid: EXPECTED_INSTANCE_UID_BYTES.to_vec(),
                ..Default::default()
            }),
            Some(server_to_agent_with_config(&test_config(), vec![5, 1, 4])),
            None,
            None,
        ];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": ""
        }))
        .unwrap();
        let requests =
            run_web_socket_test_with_config(responses, control_plane, 4, config, None).await;
        assert_eq!(requests.len(), 4);

        // assert the first request was retried - same message and same sequence number
        assert_eq!(requests[0].sequence_num, 0);
        assert_eq!(requests[1].sequence_num, 0);
        assert_eq!(requests[0], requests[1]);
    }

    #[tokio::test]
    async fn test_client_reconnects_after_server_drops() {
        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));
        let responses = vec![];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": "",
            "connect_retry": {
                "initial": "50ms",
                "max": "200ms"
            }
        }))
        .unwrap();
        let requests =
            run_web_socket_test_with_config(responses, control_plane, 2, config, None).await;
        assert_eq!(requests.len(), 2);
    }

    /// Scenario: client trusts the server CA via an inline PEM string.
    /// Guarantees: the TLS handshake succeeds and messages are exchanged normally.
    #[tokio::test]
    async fn test_client_configured_with_server_tls_pem() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path();
        let ca = generate_ca("Test CA");
        let server = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server.write_to_dir(path, "server");

        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));
        let responses = vec![
            Some(server_to_agent_with_config(&test_config(), vec![5, 1, 4])),
            None,
            None,
        ];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": "",
            "tls": {
                "ca_pem": &ca.cert_pem
            }
        }))
        .unwrap();

        let requests = run_web_socket_test_with_config(
            responses,
            control_plane,
            3,
            config,
            Some(TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    ..Default::default()
                },
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(requests.len(), 3);
    }

    /// Scenario: client trusts the server CA via a file path.
    /// Guarantees: the TLS handshake succeeds and messages are exchanged normally.
    #[tokio::test]
    async fn test_client_configured_with_server_tls_file() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path();
        let ca = generate_ca("Test CA");
        let server = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server.write_to_dir(path, "server");
        ca.write_cert_to_dir(path, "ca");

        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));
        let responses = vec![
            Some(server_to_agent_with_config(&test_config(), vec![5, 1, 4])),
            None,
            None,
        ];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": "",
            "tls": {
                "ca_file": &path.join("ca.crt")
            }
        }))
        .unwrap();

        let requests = run_web_socket_test_with_config(
            responses,
            control_plane,
            3,
            config,
            Some(TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    ..Default::default()
                },
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(requests.len(), 3);
    }

    /// Scenario: client has no CA configured; server presents a cert from a private CA.
    /// Guarantees: the TLS handshake fails (unknown issuer) and no messages are exchanged.
    #[tokio::test]
    async fn test_tls_failure_no_ca_configured() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path();

        let ca = generate_ca("Test CA");
        let server_cert = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server_cert.write_to_dir(path, "server");

        run_web_socket_tls_failure_test(
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    ..Default::default()
                },
                ..Default::default()
            },
            // Client has no ca_pem / ca_file -- empty root store
            TlsClientConfig::default(),
            2,
        )
        .await;
    }

    /// Scenario: client trusts CA-B but server cert is signed by CA-A.
    /// Guarantees: the TLS handshake fails (wrong issuer) and no messages are exchanged.
    #[tokio::test]
    async fn test_tls_failure_wrong_ca() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path();

        let server_ca = generate_ca("Server CA");
        let wrong_ca = generate_ca("Wrong CA");
        let server_cert = server_ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server_cert.write_to_dir(path, "server");

        run_web_socket_tls_failure_test(
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    ..Default::default()
                },
                ..Default::default()
            },
            TlsClientConfig {
                ca_pem: Some(wrong_ca.cert_pem),
                ..Default::default()
            },
            2,
        )
        .await;
    }

    /// Scenario: server requires client certificate (mTLS) but client presents none.
    /// Guarantees: the TLS handshake fails and no messages are exchanged.
    #[tokio::test]
    async fn test_mtls_failure_no_client_cert() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path();

        let ca = generate_ca("Test CA");
        let server_cert = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server_cert.write_to_dir(path, "server");

        run_web_socket_tls_failure_test(
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    ..Default::default()
                },
                client_ca_pem: Some(ca.cert_pem.clone()),
                ..Default::default()
            },
            // Client trusts the server CA but does not present a client cert
            TlsClientConfig {
                ca_pem: Some(ca.cert_pem),
                ..Default::default()
            },
            2,
        )
        .await;
    }

    /// Scenario: server requires client cert from CA-A, but client presents cert from CA-B.
    /// Guarantees: the TLS handshake fails and no messages are exchanged.
    #[tokio::test]
    async fn test_mtls_failure_wrong_client_cert() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path();

        let server_ca = generate_ca("Server CA");
        let wrong_ca = generate_ca("Wrong Client CA");

        let server_cert = server_ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        let wrong_client_cert =
            wrong_ca.issue_leaf("Bad Client", None, Some(ExtendedKeyUsage::ClientAuth));
        server_cert.write_to_dir(path, "server");

        run_web_socket_tls_failure_test(
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    ..Default::default()
                },
                // Server trusts only server_ca for client certs
                client_ca_pem: Some(server_ca.cert_pem.clone()),
                ..Default::default()
            },
            TlsClientConfig {
                ca_pem: Some(server_ca.cert_pem),
                config: TlsConfig {
                    cert_pem: Some(wrong_client_cert.cert_pem),
                    key_pem: Some(wrong_client_cert.key_pem),
                    ..Default::default()
                },
                ..Default::default()
            },
            2,
        )
        .await;
    }

    /// Scenario: client connects directly to a TLS server whose cert it does not trust.
    /// Guarantees: connect_async_tls_with_config returns an error containing
    /// "InvalidCertificate".
    #[tokio::test]
    async fn test_tls_direct_connect_unknown_issuer() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path();

        let server_ca = generate_ca("Server CA");
        let wrong_ca = generate_ca("Wrong CA");
        let server_cert = server_ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server_cert.write_to_dir(path, "server");

        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let cancel = CancellationToken::new();

        let mut server = MockWebSocketServer::new_tls(
            port,
            vec![],
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let server_cancel = cancel.clone();
        let server_handle = tokio::spawn(async move { server.serve(server_cancel).await });

        // Build client connector trusting the wrong CA
        let client_tls = create_client_config(&TlsClientConfig {
            ca_pem: Some(wrong_ca.cert_pem),
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
        let connector = Connector::Rustls(Arc::new(client_tls));

        // Give the server a moment to bind
        tokio::time::sleep(Duration::from_millis(50)).await;

        let url = format!("wss://localhost:{port}/v1/opamp");
        let result = connect_async_tls_with_config(&url, None, false, Some(connector)).await;

        assert!(result.is_err(), "connection should fail with wrong CA");
        let err_str = format!("{:?}", result.unwrap_err());
        assert!(
            err_str.contains("InvalidCertificate"),
            "expected InvalidCertificate error, got: {err_str}"
        );

        cancel.cancel();
        server_handle.await.unwrap();
    }

    /// Scenario: server requires a client certificate but the client presents none.
    /// Guarantees: connect_async_tls_with_config returns an error indicating the
    /// handshake was rejected by the server.
    #[tokio::test]
    async fn test_tls_direct_connect_client_cert_required() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path();

        let ca = generate_ca("Test CA");
        let server_cert = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        server_cert.write_to_dir(path, "server");

        let port = otel_arrow_dfe_test_net::pick_unused_loopback_tcp_port();
        let cancel = CancellationToken::new();

        let mut server = MockWebSocketServer::new_tls(
            port,
            vec![],
            TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    ..Default::default()
                },
                client_ca_pem: Some(ca.cert_pem.clone()),
                ..Default::default()
            },
        );
        let server_cancel = cancel.clone();
        let server_handle = tokio::spawn(async move { server.serve(server_cancel).await });

        // Build client connector that trusts the server but has no client cert
        let client_tls = create_client_config(&TlsClientConfig {
            ca_pem: Some(ca.cert_pem),
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
        let connector = Connector::Rustls(Arc::new(client_tls));

        // Give the server a moment to bind
        tokio::time::sleep(Duration::from_millis(50)).await;

        let url = format!("wss://localhost:{port}/v1/opamp");
        let result = connect_async_tls_with_config(&url, None, false, Some(connector)).await;

        assert!(
            result.is_err(),
            "connection should fail when client cert is required but not presented"
        );

        cancel.cancel();
        server_handle.await.unwrap();
    }

    /// Scenario: mTLS with client cert and key provided as inline PEM strings.
    /// Guarantees: the mTLS handshake succeeds and messages are exchanged normally.
    #[tokio::test]
    async fn test_client_configured_with_client_tls_from_pems() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path();
        let ca = generate_ca("Test CA");
        let server_cert = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        let client_cert = ca.issue_leaf("Test Client", None, Some(ExtendedKeyUsage::ClientAuth));
        server_cert.write_to_dir(path, "server");
        client_cert.write_to_dir(path, "client");

        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));
        let responses = vec![
            Some(server_to_agent_with_config(&test_config(), vec![5, 1, 4])),
            None,
            None,
        ];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": "",
            "tls": {
                "cert_pem": &client_cert.cert_pem,
                "key_pem": &client_cert.key_pem,
                "ca_pem": &ca.cert_pem
            }
        }))
        .unwrap();

        let requests = run_web_socket_test_with_config(
            responses,
            control_plane,
            3,
            config,
            Some(TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    ..Default::default()
                },
                client_ca_pem: Some(ca.cert_pem.to_string()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(requests.len(), 3);
    }

    /// Scenario: mTLS with client cert and key provided as file paths.
    /// Guarantees: the mTLS handshake succeeds and messages are exchanged normally.
    #[tokio::test]
    async fn test_client_configured_with_client_tls_from_files() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path();
        let ca = generate_ca("Test CA");
        let server_cert = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(ExtendedKeyUsage::ServerAuth),
        );
        let client_cert = ca.issue_leaf("Test Client", None, Some(ExtendedKeyUsage::ClientAuth));
        server_cert.write_to_dir(path, "server");
        client_cert.write_to_dir(path, "client");

        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));
        let responses = vec![
            Some(server_to_agent_with_config(&test_config(), vec![5, 1, 4])),
            None,
            None,
        ];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": "",
            "tls": {
                "cert_file": &path.join("client.crt"),
                "key_file": &path.join("client.key"),
                "ca_pem": &ca.cert_pem
            }
        }))
        .unwrap();

        let requests = run_web_socket_test_with_config(
            responses,
            control_plane,
            3,
            config,
            Some(TlsServerConfig {
                config: TlsConfig {
                    cert_file: Some(path.join("server.crt")),
                    key_file: Some(path.join("server.key")),
                    ..Default::default()
                },
                client_ca_pem: Some(ca.cert_pem.to_string()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(requests.len(), 3);
    }

    /// Helper: create an ObservedStateStore, spawn its consumer loop, send engine events to
    /// transition pipelines into the desired phases, wait for propagation, then return a snapshot
    /// of the pipeline statuses along with a cleanup handle.
    ///
    /// Each entry in `pipelines` is (group_id, pipeline_id, events_to_send) where events_to_send
    /// is a list of EngineEvent factory closures applied to the pipeline's DeployedPipelineKey.
    async fn build_status_snapshot(
        pipelines: Vec<(
            &str,
            &str,
            Vec<
                Box<
                    dyn FnOnce(
                        otel_arrow_dfe_config::DeployedPipelineKey,
                    ) -> otel_arrow_dfe_telemetry::event::EngineEvent,
                >,
            >,
        )>,
    ) -> HashMap<PipelineKey, PipelineStatus> {
        use otel_arrow_dfe_config::observed_state::ObservedStateSettings;
        use otel_arrow_dfe_state::store::ObservedStateStore;

        let telemetry_registry_handle = TelemetryRegistryHandle::default();
        let store =
            ObservedStateStore::new(&ObservedStateSettings::default(), telemetry_registry_handle);
        let handle = store.handle();
        let reporter = store.engine_reporter(Default::default());

        let cancel = CancellationToken::new();
        let store_clone = store.clone();
        let cancel_clone = cancel.clone();
        let consumer = tokio::spawn(async move { store_clone.run(cancel_clone).await });

        for (group_id, pipeline_id, events) in pipelines {
            let pipeline_key = PipelineKey::new(
                Cow::Owned(group_id.to_owned()),
                Cow::Owned(pipeline_id.to_owned()),
            );
            store.set_pipeline_active_generation(pipeline_key.clone(), 0);
            store.set_pipeline_active_cores(pipeline_key, [0]);
            store.set_pipeline_serving_generation(
                PipelineKey::new(
                    Cow::Owned(group_id.to_owned()),
                    Cow::Owned(pipeline_id.to_owned()),
                ),
                0,
                0,
            );

            for event_fn in events {
                let deployed_key = otel_arrow_dfe_config::DeployedPipelineKey {
                    pipeline_group_id: Cow::Owned(group_id.to_owned()),
                    pipeline_id: Cow::Owned(pipeline_id.to_owned()),
                    core_id: 0,
                    deployment_generation: 0,
                };
                reporter.report(event_fn(deployed_key));
            }
        }

        // Wait for events to propagate through the consumer loop
        tokio::time::sleep(Duration::from_millis(100)).await;

        let snapshot = handle.snapshot();
        cancel.cancel();
        let _ = consumer.await;
        snapshot
    }

    #[tokio::test]
    async fn test_pipeline_health_running() {
        use otel_arrow_dfe_telemetry::event::EngineEvent;

        let snapshot = build_status_snapshot(vec![(
            "group1",
            "pipeline1",
            vec![
                Box::new(|k| EngineEvent::admitted(k, None)),
                Box::new(|k| EngineEvent::ready(k, None)),
            ],
        )])
        .await;

        assert_eq!(snapshot.len(), 1);
        let status = snapshot.values().next().unwrap();
        let health = pipeline_health(status);
        assert!(health.healthy);
        assert_eq!(health.status, health_status::RUNNING);
    }

    #[tokio::test]
    async fn test_pipeline_health_failed() {
        use otel_arrow_dfe_telemetry::event::{EngineEvent, ErrorSummary};

        let snapshot = build_status_snapshot(vec![(
            "group1",
            "pipeline1",
            vec![
                Box::new(|k| EngineEvent::admitted(k, None)),
                Box::new(|k| EngineEvent::ready(k, None)),
                Box::new(|k| {
                    EngineEvent::pipeline_runtime_error(
                        k,
                        "boom",
                        ErrorSummary::Pipeline {
                            error_kind: "test".into(),
                            message: "test error".into(),
                            source: None,
                        },
                    )
                }),
            ],
        )])
        .await;

        assert_eq!(snapshot.len(), 1);
        let status = snapshot.values().next().unwrap();
        let health = pipeline_health(status);
        assert!(!health.healthy);
        assert_eq!(health.status, health_status::FAILED);
    }

    #[tokio::test]
    async fn test_pipeline_health_stopped() {
        use otel_arrow_dfe_telemetry::event::EngineEvent;

        let snapshot = build_status_snapshot(vec![(
            "group1",
            "pipeline1",
            vec![
                Box::new(|k| EngineEvent::admitted(k, None)),
                Box::new(|k| EngineEvent::ready(k, None)),
                Box::new(|k| EngineEvent::shutdown_requested(k, None)),
                Box::new(|k| EngineEvent::drained(k, None)),
            ],
        )])
        .await;

        assert_eq!(snapshot.len(), 1);
        let status = snapshot.values().next().unwrap();
        let health = pipeline_health(status);
        assert!(!health.healthy);
        assert_eq!(health.status, health_status::STOPPED);
    }

    #[tokio::test]
    async fn test_pipeline_health_starting() {
        use otel_arrow_dfe_telemetry::event::EngineEvent;

        // Only send admitted (not ready) -- pipeline is in Starting phase
        let snapshot = build_status_snapshot(vec![(
            "group1",
            "pipeline1",
            vec![Box::new(|k| EngineEvent::admitted(k, None))],
        )])
        .await;

        assert_eq!(snapshot.len(), 1);
        let status = snapshot.values().next().unwrap();
        let health = pipeline_health(status);
        assert!(!health.healthy);
        assert_eq!(health.status, health_status::STARTING);
    }

    #[tokio::test]
    async fn test_pipeline_health_stopping() {
        use otel_arrow_dfe_telemetry::event::EngineEvent;

        // admitted -> ready -> shutdown_requested puts it into Draining
        let snapshot = build_status_snapshot(vec![(
            "group1",
            "pipeline1",
            vec![
                Box::new(|k| EngineEvent::admitted(k, None)),
                Box::new(|k| EngineEvent::ready(k, None)),
                Box::new(|k| EngineEvent::shutdown_requested(k, None)),
            ],
        )])
        .await;

        assert_eq!(snapshot.len(), 1);
        let status = snapshot.values().next().unwrap();
        let health = pipeline_health(status);
        assert!(!health.healthy);
        assert_eq!(health.status, health_status::STOPPING);
    }

    /// Scenario: an incumbent is stopped while its replacement is still starting,
    /// and compaction retains that active candidate.
    /// Guarantees: OpAMP preserves its existing STARTING lifecycle report rather
    /// than reporting STOPPED based only on the selected incumbent.
    #[tokio::test]
    async fn pipeline_health_reports_starting_candidate_after_incumbent_stops() {
        use otel_arrow_dfe_config::DeployedPipelineKey;
        use otel_arrow_dfe_config::observed_state::ObservedStateSettings;
        use otel_arrow_dfe_state::pipeline_status::RuntimeInstanceKey;
        use otel_arrow_dfe_state::store::ObservedStateStore;
        use otel_arrow_dfe_telemetry::event::EngineEvent;

        let store = ObservedStateStore::new(
            &ObservedStateSettings::default(),
            TelemetryRegistryHandle::default(),
        );
        let pipeline_key = PipelineKey::new("group1".into(), "pipeline1".into());
        store.set_pipeline_active_generation(pipeline_key.clone(), 0);
        store.set_pipeline_active_cores(pipeline_key.clone(), [0]);
        let reporter = store.engine_reporter(Default::default());
        let incumbent = DeployedPipelineKey {
            pipeline_group_id: "group1".into(),
            pipeline_id: "pipeline1".into(),
            core_id: 0,
            deployment_generation: 0,
        };
        let candidate = DeployedPipelineKey {
            deployment_generation: 1,
            ..incumbent.clone()
        };
        reporter.report(EngineEvent::admitted(incumbent.clone(), None));
        reporter.report(EngineEvent::ready(incumbent.clone(), None));
        reporter.report(EngineEvent::shutdown_requested(incumbent.clone(), None));
        reporter.report(EngineEvent::drained(incumbent, None));
        reporter.report(EngineEvent::admitted(candidate, None));

        // A cancelled consumer drains queued events without background work or sleeps.
        let cancel = CancellationToken::new();
        cancel.cancel();
        store
            .clone()
            .run(cancel)
            .await
            .expect("queued lifecycle events should apply");
        store.compact_pipeline_instances(
            &pipeline_key,
            [RuntimeInstanceKey {
                core_id: 0,
                deployment_generation: 1,
            }],
        );
        let status = store
            .handle()
            .pipeline_status(&pipeline_key)
            .expect("compacted status should exist");
        assert_eq!(status.per_instance().len(), 2);
        let health = pipeline_health(&status);
        assert!(!health.healthy);
        assert_eq!(health.status, health_status::STARTING);
    }

    #[tokio::test]
    async fn test_component_health_empty_snapshot() {
        let session_state = SessionState::try_new(
            &serde_json::from_value::<Config>(serde_json::json!({
                "endpoint": "ws://127.0.0.1:4320"
            }))
            .unwrap(),
        )
        .unwrap();

        let snapshot = HashMap::new();
        let health = component_health(&session_state, &snapshot);

        // With no pipelines, agent-level health is vacuously "running"
        assert!(health.healthy);
        assert_eq!(health.status, health_status::RUNNING);
        assert!(health.component_health_map.is_empty());
        assert!(health.start_time_unix_nano > 0);
        assert!(health.status_time_unix_nano > 0);
    }

    #[tokio::test]
    async fn test_component_health_aggregates_pipeline_groups() {
        use otel_arrow_dfe_telemetry::event::{EngineEvent, ErrorSummary};

        let snapshot = build_status_snapshot(vec![
            (
                "group_a",
                "pipeline1",
                vec![
                    Box::new(|k| EngineEvent::admitted(k, None)),
                    Box::new(|k| EngineEvent::ready(k, None)),
                ],
            ),
            (
                "group_a",
                "pipeline2",
                vec![
                    Box::new(|k| EngineEvent::admitted(k, None)),
                    Box::new(|k| EngineEvent::ready(k, None)),
                    Box::new(|k| {
                        EngineEvent::pipeline_runtime_error(
                            k,
                            "boom",
                            ErrorSummary::Pipeline {
                                error_kind: "test".into(),
                                message: "test error".into(),
                                source: None,
                            },
                        )
                    }),
                ],
            ),
            (
                "group_b",
                "pipeline3",
                vec![
                    Box::new(|k| EngineEvent::admitted(k, None)),
                    Box::new(|k| EngineEvent::ready(k, None)),
                ],
            ),
        ])
        .await;

        let session_state = SessionState::try_new(
            &serde_json::from_value::<Config>(serde_json::json!({
                "endpoint": "ws://127.0.0.1:4320"
            }))
            .unwrap(),
        )
        .unwrap();

        let health = component_health(&session_state, &snapshot);

        // Agent level: has a failed child in group_a, so not fully healthy
        assert!(!health.healthy);

        // Two groups
        assert_eq!(health.component_health_map.len(), 2);

        // group_a has one running and one failed pipeline -> degraded
        let group_a = &health.component_health_map["group_a"];
        assert_eq!(group_a.component_health_map.len(), 2);
        assert!(!group_a.healthy);
        assert_eq!(group_a.status, health_status::DEGRADED);

        let p1 = &group_a.component_health_map["pipeline1"];
        assert!(p1.healthy);
        assert_eq!(p1.status, health_status::RUNNING);

        let p2 = &group_a.component_health_map["pipeline2"];
        assert!(!p2.healthy);
        assert_eq!(p2.status, health_status::FAILED);

        // group_b has one running pipeline -> healthy
        let group_b = &health.component_health_map["group_b"];
        assert_eq!(group_b.component_health_map.len(), 1);
        assert!(group_b.healthy);
        assert_eq!(group_b.status, health_status::RUNNING);
    }

    #[tokio::test]
    async fn test_set_health_and_status_from_components_all_running() {
        let mut parent = ComponentHealth {
            component_health_map: HashMap::from_iter([
                (
                    "a".into(),
                    ComponentHealth {
                        healthy: true,
                        status: health_status::RUNNING.into(),
                        ..Default::default()
                    },
                ),
                (
                    "b".into(),
                    ComponentHealth {
                        healthy: true,
                        status: health_status::RUNNING.into(),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };
        set_health_and_status_from_components(&mut parent);
        assert!(parent.healthy);
        assert_eq!(parent.status, health_status::RUNNING);
    }

    #[tokio::test]
    async fn test_set_health_and_status_from_components_mixed() {
        let mut parent = ComponentHealth {
            component_health_map: HashMap::from_iter([
                (
                    "a".into(),
                    ComponentHealth {
                        healthy: true,
                        status: health_status::RUNNING.into(),
                        ..Default::default()
                    },
                ),
                (
                    "b".into(),
                    ComponentHealth {
                        healthy: false,
                        status: health_status::FAILED.into(),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };
        set_health_and_status_from_components(&mut parent);
        assert!(!parent.healthy);
        assert_eq!(parent.status, health_status::DEGRADED);
    }

    #[tokio::test]
    async fn test_set_health_and_status_from_components_all_stopped() {
        let mut parent = ComponentHealth {
            component_health_map: HashMap::from_iter([(
                "a".into(),
                ComponentHealth {
                    healthy: false,
                    status: health_status::STOPPED.into(),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        set_health_and_status_from_components(&mut parent);
        assert!(!parent.healthy);
        assert_eq!(parent.status, health_status::STOPPED);
    }

    #[test]
    fn test_validate_config_accepts_valid() {
        let config_value = serde_json::json!({
            "endpoint": "ws://127.0.0.1:4320/v1/opamp"
        });
        assert!(validate_config(&config_value).is_ok());
    }

    #[test]
    fn test_validate_config_rejects_invalid_json_structure() {
        // Missing required "endpoint" field
        let config_value = serde_json::json!({
            "not_a_real_field": "hello"
        });
        let err = validate_config(&config_value).unwrap_err();
        assert!(
            err.to_string().contains("endpoint"),
            "expected error about missing endpoint, got: {err}"
        );
    }

    #[test]
    fn test_validate_config_rejects_invalid_endpoint() {
        let config_value = serde_json::json!({
            "endpoint": "ftp://nope.invalid:1234"
        });
        let err = validate_config(&config_value).unwrap_err();
        assert!(
            err.to_string().contains("ftp"),
            "expected error mentioning invalid scheme, got: {err}"
        );
    }

    #[test]
    fn test_validate_config_rejects_invalid_instance_uid() {
        let config_value = serde_json::json!({
            "endpoint": "ws://127.0.0.1:4320",
            "instance_uid": "not-a-uuid"
        });
        let err = validate_config(&config_value).unwrap_err();
        assert!(
            err.to_string().contains("invalid"),
            "expected error about invalid UUID, got: {err}"
        );
    }

    /// Scenario: validate_config with TLS (ca_file on disk) called from a sync context.
    /// Guarantees: TLS validation succeeds by creating a new async runtime internally.
    #[test]
    fn test_validate_config_tls_from_sync_context() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let ca = generate_ca("Test CA");
        ca.write_cert_to_dir(temp_dir.path(), "ca");

        let config_value = serde_json::json!({
            "endpoint": "wss://localhost:4320/v1/opamp",
            "tls": { "ca_file": temp_dir.path().join("ca.crt") }
        });
        validate_config(&config_value).unwrap();
    }

    /// Scenario: validate_config with TLS (ca_file on disk) called from a multi-threaded
    ///           tokio runtime.
    /// Guarantees: TLS validation succeeds by spawning a thread with a new runtime
    ///             (avoiding block_on inside block_on).
    #[tokio::test]
    async fn test_validate_config_tls_from_multi_thread_runtime() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let ca = generate_ca("Test CA");
        ca.write_cert_to_dir(temp_dir.path(), "ca");

        let config_value = serde_json::json!({
            "endpoint": "wss://localhost:4320/v1/opamp",
            "tls": { "ca_file": temp_dir.path().join("ca.crt") }
        });
        validate_config(&config_value).unwrap();
    }

    /// Scenario: validate_config with TLS (ca_file on disk) called from a single-threaded
    ///           tokio runtime.
    /// Guarantees: TLS validation succeeds without deadlocking the current-thread runtime.
    #[tokio::test(flavor = "current_thread")]
    async fn test_validate_config_tls_from_current_thread_runtime() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().unwrap();
        let ca = generate_ca("Test CA");
        ca.write_cert_to_dir(temp_dir.path(), "ca");

        let config_value = serde_json::json!({
            "endpoint": "wss://localhost:4320/v1/opamp",
            "tls": { "ca_file": temp_dir.path().join("ca.crt") }
        });
        validate_config(&config_value).unwrap();
    }

    #[tokio::test]
    async fn test_presents_consistent_view_of_last_applied_status() {
        let control_plane = Arc::new(MockControlPlane::new(empty_engine_config()));
        let mut reconcile_status = EngineConfigReconcileStatus::new(
            "test".into(),
            EngineConfigReconcileState::Failed,
            None,
            "2026-06-01T00:00:00Z".into(),
        );
        reconcile_status.failure_reason = Some("failed to apply config".into());
        control_plane.set_reconcile_result(Ok(reconcile_status));

        let responses = vec![
            Some(server_to_agent_with_config(&test_config(), vec![5, 1, 4])),
            None,
            None,
        ];

        let config: Config = serde_json::from_value(serde_json::json!({
            "instance_uid": EXPECTED_INSTANCE_UID_STR,
            "endpoint": "",
            "heartbeat_interval": "200ms"
        }))
        .unwrap();
        let requests =
            run_web_socket_test_with_config(responses, control_plane, 4, config, None).await;
        assert_eq!(requests.len(), 4);

        // expect that the 3rd message (the one w/ the applying status) has presented that the last
        // applied config has failed
        let applied_result_msg = &requests[2];
        let first_remote_config_status = applied_result_msg.remote_config_status.as_ref().unwrap();
        assert_eq!(
            first_remote_config_status.status,
            RemoteConfigStatuses::Failed as i32
        );

        // also expect that the heartbeat following this message has status failed
        let heartbeat = &requests[3];
        let heartbeat_remote_config_status = heartbeat.remote_config_status.as_ref().unwrap();
        assert_eq!(
            heartbeat_remote_config_status.status,
            RemoteConfigStatuses::Failed as i32
        );
    }
}
