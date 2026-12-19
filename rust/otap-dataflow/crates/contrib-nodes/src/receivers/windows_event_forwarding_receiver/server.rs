// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Preparatory HTTP/1.1 transport; not registered with the receiver factory.
//!
//! Connections are polled locally without spawning tasks. The connection cap
//! includes TLS handshakes, request buffers, deliveries, and response writes.
//! Each connection serves one request, then closes. After TLS, one request
//! deadline covers headers and body; a finite connection budget additionally
//! allows the delivery deadline and one request-timeout budget for flushing.
//! Hyper's header buffer is capped at 32 KiB and 64 headers. Compression is
//! unsupported. Termination notices preserve progress; enumeration advertises
//! only the authenticated source's committed bookmark. Delivery rejects bookmark
//! candidates that cannot fit the local enumeration budget with UUID correlation.
//! Failed accepts are logged and retried after one second without suspending
//! active connections or engine controls; exhaustion of the incoming stream is
//! terminal. Generic UTF-16 honors either BOM and retains WEF's little-endian
//! interpretation for unmarked bodies; explicit endianness remains strict.

use super::{
    config::Config,
    delivery::{Delivery, DeliveryContext, DeliveryError},
    identity::SourceIdentity,
    metrics::{Metrics, RequestOutcome},
    tls::{SourceAcceptor, accept_source, build_acceptor},
    wsman::{
        self, Encoding, Envelope, Route,
        messages::{Action, SOAP_CONTENT_TYPE, subscription::Advertisement},
    },
};
use bytes::Bytes;
use futures::{
    FutureExt, Stream, StreamExt, channel::oneshot, future::Shared, stream::FuturesUnordered,
};
use http::{HeaderMap, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use otel_arrow_dfe_engine::{
    context::PipelineContext, control::NodeControlMsg, local::receiver,
    terminal_state::TerminalState,
};
use otel_arrow_dfe_otap::pdata::OtapPdata;
use otel_arrow_dfe_telemetry::{otel_info, otel_warn};
use std::{cell::Cell, convert::Infallible, io, net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    time::Instant,
};
use uuid::Uuid;

const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_XML_NODES: usize = 100_000;
// Limit accept attempts under resource exhaustion without delaying active work.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_secs(1);
type Drain = Shared<oneshot::Receiver<()>>;

enum BodyEncoding {
    Explicit(Encoding),
    Utf16,
}

impl BodyEncoding {
    fn resolve(self, body: &[u8]) -> Encoding {
        match self {
            Self::Explicit(encoding) => encoding,
            Self::Utf16 if body.starts_with(&[0xfe, 0xff]) => Encoding::Utf16Be,
            Self::Utf16 => Encoding::Utf16Le,
        }
    }
}

/// One core's bound listener, credential snapshot, and delivery state.
pub struct Server {
    listener: TcpListener,
    transport: Transport,
}

struct Transport {
    config: Config,
    acceptor: SourceAcceptor,
    delivery: Delivery,
    advertisement: Option<Advertisement>,
    subscription_id: Uuid,
    connection_budget: Duration,
    metrics: Metrics,
}

impl Server {
    /// Validate and load startup credentials, then bind the configured address.
    ///
    /// Supply the receiver's node-scoped context to register local metrics.
    pub async fn bind(
        config: Config,
        receiver_name: &str,
        context: &PipelineContext,
    ) -> io::Result<Self> {
        let delivery = Delivery::from_config(&config, receiver_name)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let advertisement = Advertisement::from_config(&config, receiver_name)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let subscription_id = config.subscriptions[0]
            .identifiers(receiver_name)
            .map_err(io::Error::other)?
            .0;
        let connection_budget = config
            .limits
            .request_timeout
            .checked_mul(2)
            .and_then(|duration| duration.checked_add(config.limits.feedback_timeout))
            .filter(|duration| Instant::now().checked_add(*duration).is_some())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "HTTP timeout is too large")
            })?;
        let acceptor = build_acceptor(&config).await?;
        let listener = TcpListener::bind(config.endpoint).await?;
        Ok(Self {
            listener,
            transport: Transport {
                config,
                acceptor,
                delivery,
                advertisement,
                subscription_id,
                connection_budget,
                metrics: Metrics::new(context),
            },
        })
    }

    /// Return the bound address, including an OS-assigned ephemeral port.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Serve until engine shutdown, keeping feedback live during ingress drain.
    ///
    /// Dropping this future closes every owned connection and rejects uncommitted
    /// work. Drain stops new requests and allows requests already reading their
    /// body to finish until its deadline; Shutdown cancels remaining work.
    /// On normal shutdown, the caller must hand the returned terminal metrics
    /// to the engine. Snapshots include cancellations after connections close.
    pub async fn run(
        self,
        control: receiver::ControlChannel<OtapPdata>,
        handler: receiver::EffectHandler<OtapPdata>,
    ) -> io::Result<TerminalState> {
        let listener = self.listener;
        let incoming = futures::stream::poll_fn(move |cx| listener.poll_accept(cx).map(Some));
        self.transport.run(incoming, control, handler).await
    }
}

impl Transport {
    async fn run<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        incoming: impl Stream<Item = io::Result<(S, SocketAddr)>> + Unpin,
        mut control: receiver::ControlChannel<OtapPdata>,
        handler: receiver::EffectHandler<OtapPdata>,
    ) -> io::Result<TerminalState> {
        let draining = Cell::new(false);
        let (signal, drain) = oneshot::channel();
        let mut signal = Some(signal);
        let drain = drain.shared();
        let mut connections = FuturesUnordered::new();
        let mut drain_deadline = None;
        let mut notified = false;
        let mut incoming = Some(incoming);
        let mut accept_after = Instant::now();
        let transport = self;
        // Also runs when the run future is cancelled or an engine operation fails.
        let _cleanup = StopDelivery(&transport.delivery);
        loop {
            if draining.get() && connections.is_empty() && !notified {
                transport.delivery.shutdown().map_err(io::Error::other)?;
            }
            tokio::select! {
                biased;
                message = control.recv() => match message.map_err(io::Error::other)? {
                    NodeControlMsg::CollectTelemetry { mut metrics_reporter } => {
                        let (sources, pending) = transport.delivery.counts();
                        transport.metrics.report(&mut metrics_reporter, connections.len(), sources, pending);
                    }
                    NodeControlMsg::Ack(ack) => {
                        if let Err(error) = transport.delivery.handle_ack(ack) {
                            otel_warn!("wef.feedback.invalid", error = %error);
                        }
                    }
                    NodeControlMsg::Nack(nack) => {
                        if let Err(error) = transport.delivery.handle_nack(nack) {
                            otel_warn!("wef.feedback.invalid", error = %error);
                        }
                    }
                    NodeControlMsg::DrainIngress { deadline, .. } => {
                        draining.set(true);
                        drop(incoming.take());
                        if let Some(signal) = signal.take() {
                            let _ = signal.send(());
                        }
                        if !notified {
                            let deadline = Instant::from_std(deadline);
                            drain_deadline = Some(drain_deadline.map_or(deadline, |old: Instant| old.min(deadline)));
                        }
                    }
                    NodeControlMsg::Shutdown { deadline, .. } => {
                        transport.delivery.shutdown().map_err(io::Error::other)?;
                        connections.clear();
                        let (sources, _) = transport.delivery.counts();
                        return Ok(transport.metrics.terminal_state(deadline, sources));
                    },
                    _ => {}
                },
                () = async {
                    if let Some(deadline) = drain_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        futures::future::pending::<()>().await;
                    }
                }, if !connections.is_empty() => {
                    transport.delivery.shutdown().map_err(io::Error::other)?;
                    connections.clear();
                },
                result = handler.notify_receiver_drained(),
                    if draining.get() && connections.is_empty() && !notified => {
                    result.map_err(io::Error::other)?;
                    notified = true;
                    drain_deadline = None;
                },
                result = connections.next(), if !connections.is_empty() => {
                    if let Some(Err(error)) = result {
                        transport.metrics.state.borrow_mut().connection_failures.add(1);
                        otel_warn!("wef.connection.failed", error = %error);
                    }
                },
                accepted = async {
                    if Instant::now() < accept_after {
                        tokio::time::sleep_until(accept_after).await;
                    }
                    match &mut incoming {
                        Some(incoming) => incoming.next().await,
                        None => futures::future::pending().await,
                    }
                }, if !draining.get() && connections.len() < transport.config.limits.max_connections => {
                    match accepted.ok_or_else(|| {
                        io::Error::new(io::ErrorKind::UnexpectedEof, "HTTP listener closed")
                    })? {
                        Ok((stream, peer)) => {
                            connections.push(transport.connection(stream, peer, &handler, &draining, drain.clone()));
                        }
                        Err(error) => {
                            // Resource-exhaustion errors are platform-specific; retry
                            // yielded accept errors, but never a terminated listener.
                            otel_warn!("wef.accept.failed", error = %error);
                            transport.metrics.state.borrow_mut().accept_failures.add(1);
                            accept_after = Instant::now() + ACCEPT_RETRY_DELAY;
                        }
                    }
                },
            }
            tokio::task::yield_now().await;
        }
    }
    async fn connection<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: S,
        peer: SocketAddr,
        handler: &receiver::EffectHandler<OtapPdata>,
        draining: &Cell<bool>,
        drain: Drain,
    ) -> io::Result<()> {
        let (stream, source) = tokio::select! {
            biased;
            _ = drain.clone() => return Ok(()),
            result = accept_source(stream, &self.acceptor, &self.config) => result?,
        };
        let issuer = if self.advertisement.is_some() {
            Some(self.acceptor.issuer_thumbprint(
                stream.get_ref().1.peer_certificates().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "missing verified client chain",
                    )
                })?,
            )?)
        } else {
            None
        };
        let read_deadline = Instant::now() + self.config.limits.request_timeout;
        let admitted = Cell::new(false);
        let peer = peer.to_string();
        let service = service_fn(|request| {
            let admitted = &admitted;
            let source = &source;
            let peer = &peer;
            async move {
                let result = if draining.get() {
                    let mut observation = self.metrics.request();
                    observation.outcome = RequestOutcome::Rejected;
                    Err(StatusCode::SERVICE_UNAVAILABLE)
                } else {
                    admitted.set(true);
                    self.request(
                        request,
                        source,
                        peer,
                        issuer.as_ref(),
                        handler,
                        read_deadline,
                    )
                    .await
                };
                let response = match result {
                    Ok(response) => response,
                    Err(status) => {
                        otel_warn!("wef.request.rejected", status = status.as_u16());
                        response(status, Vec::new())
                    }
                };
                Ok::<_, Infallible>(response)
            }
        });
        let mut builder = http1::Builder::new();
        let connection = builder
            .keep_alive(false)
            .max_buf_size(MAX_HEADER_BYTES)
            .max_header_size(MAX_HEADER_BYTES)
            .max_headers(MAX_HEADERS)
            .timer(TokioTimer::new())
            .header_read_timeout(self.config.limits.request_timeout)
            .serve_connection(TokioIo::new(stream), service);
        tokio::pin!(connection);
        let serving = async {
            tokio::select! {
                biased;
                _ = drain => {
                    if admitted.get() {
                        connection.as_mut().graceful_shutdown();
                        connection.await.map_err(io::Error::other)
                    } else {
                        Ok(())
                    }
                },
                result = &mut connection => result.map_err(io::Error::other),
            }
        };
        tokio::time::timeout(self.connection_budget, serving)
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "HTTP connection deadline expired")
            })?
    }

    async fn request(
        &self,
        request: Request<Incoming>,
        source: &SourceIdentity,
        peer: &str,
        issuer: Option<&[u8; 20]>,
        handler: &receiver::EffectHandler<OtapPdata>,
        deadline: Instant,
    ) -> Result<Response<Full<Bytes>>, StatusCode> {
        let mut observation = self.metrics.request();
        let result = async {
            if request.method() != Method::POST {
                return Err(StatusCode::METHOD_NOT_ALLOWED);
            }
            let uri = request.uri();
            if uri.query().is_some() || uri.scheme().is_some() || uri.authority().is_some() {
                return Err(StatusCode::BAD_REQUEST);
            }
            let path = uri.path().to_owned();
            let route =
                Route::parse(&path, self.subscription_id).map_err(|_| StatusCode::NOT_FOUND)?;
            if matches!(route, Route::Delivery { .. }) && self.advertisement.is_none() {
                return Err(StatusCode::NOT_FOUND);
            }
            let encoding = encoding(request.headers())?;
            if let Some(length) = request.headers().get(header::CONTENT_LENGTH) {
                let length = length
                    .to_str()
                    .ok()
                    .and_then(|length| length.parse::<u64>().ok())
                    .ok_or(StatusCode::BAD_REQUEST)?;
                if length > self.config.limits.max_request_bytes as u64 {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
            }
            let mut body = request.into_body();
            let read = async {
                let mut bytes = Vec::new();
                while let Some(frame) = body.frame().await {
                    let frame = frame.map_err(|_| StatusCode::BAD_REQUEST)?;
                    let data = frame.into_data().map_err(|_| StatusCode::BAD_REQUEST)?;
                    if data.len()
                        > self
                            .config
                            .limits
                            .max_request_bytes
                            .saturating_sub(bytes.len())
                    {
                        return Err(StatusCode::PAYLOAD_TOO_LARGE);
                    }
                    bytes.extend_from_slice(&data);
                    tokio::task::yield_now().await;
                }
                Ok(bytes)
            };
            let bytes = tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline) => return Err(StatusCode::REQUEST_TIMEOUT),
                result = read => result?,
            };
            let xml = wsman::decode_body(
                &bytes,
                encoding.resolve(&bytes),
                self.config.limits.max_decompressed_bytes,
            )
            .map_err(protocol_status)?;
            let envelope = Envelope::parse(
                &xml,
                self.config.limits.max_decompressed_bytes,
                MAX_XML_NODES,
            )
            .map_err(protocol_status)?;
            let request = envelope
                .request(&route, self.config.limits.max_request_bytes)
                .map_err(protocol_status)?;
            observation.action = request.action().into();
            request
                .validate_destination(
                    self.advertisement
                        .as_ref()
                        .map(Advertisement::public_origin),
                    &path,
                )
                .map_err(protocol_status)?;
            if let Some(identifier) = request.identifier()
                && Uuid::parse_str(identifier).ok() != Some(self.subscription_id)
            {
                return Err(StatusCode::BAD_REQUEST);
            }
            if Instant::now() >= deadline {
                return Err(StatusCode::REQUEST_TIMEOUT);
            }
            let bytes = match request.action() {
                Action::Enumerate => match (&self.advertisement, issuer) {
                    (Some(advertisement), Some(issuer)) => request.encode_enumeration(
                        Uuid::new_v4(),
                        advertisement,
                        issuer,
                        Uuid::new_v4(),
                        self.delivery.bookmark(source).as_deref(),
                    ),
                    (None, _) => request.encode_empty_enumeration(Uuid::new_v4()),
                    _ => return Err(StatusCode::INTERNAL_SERVER_ERROR),
                }
                .map_err(protocol_status)?,
                Action::Heartbeat => request
                    .encode_ack(Uuid::new_v4())
                    .map_err(protocol_status)?,
                Action::End => return Ok(response(StatusCode::NO_CONTENT, Vec::new())),
                Action::SubscriptionEnd => {
                    let bytes = request
                        .encode_ack(Uuid::new_v4())
                        .map_err(protocol_status)?;
                    let status = request
                        .termination_status()
                        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
                    otel_info!("wef.subscription.ended", status = status.as_str());
                    bytes
                }
                Action::Events => {
                    let context = DeliveryContext {
                        source,
                        peer,
                        path: &path,
                        observed_time_unix_nano: chrono::Utc::now()
                            .timestamp_nanos_opt()
                            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?,
                    };
                    self.delivery
                        .deliver(&envelope, &context, handler)
                        .await
                        .map_err(|error| {
                            let status = match &error {
                                DeliveryError::Request(wsman::Error::TooLarge) => {
                                    StatusCode::PAYLOAD_TOO_LARGE
                                }
                                DeliveryError::Request(_) | DeliveryError::Conversion(_) => {
                                    StatusCode::BAD_REQUEST
                                }
                                DeliveryError::Timeout => StatusCode::GATEWAY_TIMEOUT,
                                DeliveryError::Admission(_)
                                | DeliveryError::Downstream(_)
                                | DeliveryError::Shutdown => StatusCode::SERVICE_UNAVAILABLE,
                                _ => StatusCode::INTERNAL_SERVER_ERROR,
                            };
                            otel_warn!("wef.delivery.failed", error = %error);
                            status
                        })?
                }
            };
            Ok(response(StatusCode::OK, bytes))
        }
        .await;
        observation.outcome = match &result {
            Ok(_) => RequestOutcome::Success,
            Err(StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT) => {
                RequestOutcome::Timeout
            }
            Err(_) => RequestOutcome::Rejected,
        };
        result
    }
}

struct StopDelivery<'a>(&'a Delivery);

impl Drop for StopDelivery<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.0.shutdown() {
            otel_warn!("wef.shutdown.failed", error = %error);
        }
    }
}

fn protocol_status(error: wsman::Error) -> StatusCode {
    match error {
        wsman::Error::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        _ => StatusCode::BAD_REQUEST,
    }
}

fn response(status: StatusCode, body: Vec<u8>) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = status;
    let _ = response.headers_mut().insert(
        header::CONNECTION,
        header::HeaderValue::from_static("close"),
    );
    if status == StatusCode::OK {
        let _ = response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(SOAP_CONTENT_TYPE),
        );
    }
    response
}

fn encoding(headers: &HeaderMap) -> Result<BodyEncoding, StatusCode> {
    if headers.contains_key(header::CONTENT_ENCODING) || headers.contains_key(header::TRAILER) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let mut values = headers.get_all(header::CONTENT_TYPE).iter();
    let value = values
        .next()
        .ok_or(StatusCode::UNSUPPORTED_MEDIA_TYPE)?
        .to_str()
        .map_err(|_| StatusCode::UNSUPPORTED_MEDIA_TYPE)?;
    if values.next().is_some() {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let mut parts = value.split(';');
    if !parts
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("application/soap+xml")
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let mut encoding = None;
    for parameter in parts {
        let (name, value) = parameter
            .trim()
            .split_once('=')
            .ok_or(StatusCode::UNSUPPORTED_MEDIA_TYPE)?;
        if !name.trim().eq_ignore_ascii_case("charset") || encoding.is_some() {
            return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .unwrap_or(value);
        encoding = Some(if value.eq_ignore_ascii_case("utf-8") {
            BodyEncoding::Explicit(Encoding::Utf8)
        } else if value.eq_ignore_ascii_case("utf-16") {
            BodyEncoding::Utf16
        } else if value.eq_ignore_ascii_case("utf-16le") {
            BodyEncoding::Explicit(Encoding::Utf16Le)
        } else if value.eq_ignore_ascii_case("utf-16be") {
            BodyEncoding::Explicit(Encoding::Utf16Be)
        } else {
            return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        });
    }
    encoding.ok_or(StatusCode::UNSUPPORTED_MEDIA_TYPE)
}

#[cfg(test)]
mod tests;
