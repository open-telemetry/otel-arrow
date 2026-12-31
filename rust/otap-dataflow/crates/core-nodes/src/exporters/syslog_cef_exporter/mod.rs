// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Syslog/CEF encoded-batch passthrough exporter.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = SYSLOG_CEF_EXPORTER_URN,
    target = "otel.exporter.syslog_cef",
);

/// Syslog/CEF exporter configuration.
pub mod config;
pub use config::*;

use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_engine::config::ExporterConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::control::{AckMsg, NackCause, NackMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::Error;
use otel_arrow_dfe_engine::exporter::ExporterWrapper;
use otel_arrow_dfe_engine::local::exporter::{EffectHandler, Exporter};
use otel_arrow_dfe_engine::message::{ExporterInbox, Message};
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_engine::{ConsumerEffectHandlerExtension, ExporterFactory};
use otel_arrow_dfe_otap::OTAP_EXPORTER_FACTORIES;
use otel_arrow_dfe_otap::metrics::{ExporterAttempt, ExporterMetrics};
use otel_arrow_dfe_otap::pdata::{OtapPdata, PdataEffectHandlerExtension};
use otel_arrow_dfe_pdata_codec::builtins::syslog::{MAX_MESSAGE_SIZE, validated_messages};
use otel_arrow_dfe_pdata_codec::{EncodePolicy, EncodingPlan, PdataEncoding};
use otel_arrow_dfe_telemetry::common_attributes::ErrorType;
use otel_arrow_dfe_telemetry::error::Error as TelemetryError;
use otel_arrow_dfe_telemetry::metrics::MetricSetSnapshot;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
#[cfg(unix)]
use tokio::net::{UnixDatagram, UnixStream};
use tokio::time::timeout;

/// Component URN for the syslog CEF exporter.
pub const SYSLOG_CEF_EXPORTER_URN: &str = "urn:otel:exporter:syslog_cef";
const SYSLOG_BATCH: PdataEncoding = PdataEncoding::new("syslog-batch");

/// Metrics emitted by a syslog CEF exporter: standard boundary metrics.
pub struct SyslogCefExporterMetrics {
    boundary: ExporterMetrics,
}

impl SyslogCefExporterMetrics {
    fn register(pipeline: &PipelineContext) -> Self {
        Self {
            boundary: ExporterMetrics::register(pipeline),
        }
    }

    fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        self.boundary.report(reporter)
    }

    fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        self.boundary.terminal_snapshots()
    }
}

#[derive(Default)]
struct TransportState {
    tcp: Option<TcpStream>,
    udp: Option<UdpSocket>,
    #[cfg(unix)]
    unix_datagram: Option<UnixDatagram>,
    #[cfg(unix)]
    unix_stream: Option<UnixStream>,
    #[cfg(unix)]
    unix_datagram_max_bytes: OnceLock<Option<usize>>,
}

impl TransportState {
    fn reset(&mut self) {
        self.tcp = None;
        self.udp = None;
        #[cfg(unix)]
        {
            self.unix_datagram = None;
            self.unix_stream = None;
        }
    }

    #[cfg(unix)]
    fn effective_unix_datagram_limit(&self) -> Option<usize> {
        *self
            .unix_datagram_max_bytes
            .get_or_init(|| Self::probe_unix_datagram_limit(self.unix_datagram.as_ref()))
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    fn probe_unix_datagram_limit(existing: Option<&UnixDatagram>) -> Option<usize> {
        if let Some(socket) = existing {
            return socket2::SockRef::from(socket)
                .send_buffer_size()
                .ok()
                .filter(|&size| size > 0);
        }
        let probe = std::os::unix::net::UnixDatagram::unbound().ok()?;
        socket2::SockRef::from(&probe)
            .send_buffer_size()
            .ok()
            .filter(|&size| size > 0)
    }

    #[cfg(all(
        unix,
        not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))
    ))]
    fn probe_unix_datagram_limit(_existing: Option<&UnixDatagram>) -> Option<usize> {
        None
    }
}

struct SyslogCefExporter {
    config: SyslogCefExporterConfig,
    transports: TransportState,
    metrics: SyslogCefExporterMetrics,
}

impl SyslogCefExporter {
    fn new(config: SyslogCefExporterConfig, pipeline: &PipelineContext) -> Self {
        Self {
            config,
            transports: TransportState::default(),
            metrics: SyslogCefExporterMetrics::register(pipeline),
        }
    }
}

/// Declares the syslog CEF exporter as a local exporter factory.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Exporter)]
#[distributed_slice(OTAP_EXPORTER_FACTORIES)]
pub static SYSLOG_CEF_EXPORTER: ExporterFactory<OtapPdata> = ExporterFactory {
    name: SYSLOG_CEF_EXPORTER_URN,
    create:
        |pipeline: PipelineContext,
         node: NodeId,
         node_config: Arc<otel_arrow_dfe_config::node::NodeUserConfig>,
         exporter_config: &ExporterConfig,
         _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities| {
            let config = SyslogCefExporterConfig::parse(&node_config.config)?;
            Ok(ExporterWrapper::local(
                SyslogCefExporter::new(config, &pipeline),
                node,
                node_config,
                exporter_config,
            ))
        },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
    validate_config: |value| SyslogCefExporterConfig::parse(value).map(|_| ()),
};

#[async_trait(?Send)]
impl Exporter<OtapPdata> for SyslogCefExporter {
    async fn start(
        mut self: Box<Self>,
        mut inbox: ExporterInbox<OtapPdata>,
        effect_handler: EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let encoding_plan =
            effect_handler.resolve_encoding_plan(&SYSLOG_BATCH, EncodePolicy::default())?;

        loop {
            match inbox.recv().await {
                Ok(Message::PData(pdata)) => {
                    if let Some(terminal_state) = self
                        .export(pdata, &encoding_plan, &mut inbox, &effect_handler)
                        .await?
                    {
                        return Ok(terminal_state);
                    }
                }
                Ok(Message::Control(NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                })) => {
                    _ = self.metrics.report(&mut metrics_reporter);
                }
                Ok(Message::Control(NodeControlMsg::Shutdown { deadline, .. })) => {
                    self.drain_shutdown_inbox(&mut inbox, &effect_handler)
                        .await?;
                    return Ok(TerminalState::new(
                        deadline,
                        self.metrics.terminal_snapshots(),
                    ));
                }
                Ok(_) => {}
                Err(otel_arrow_dfe_channel::error::RecvError::Closed) => {
                    self.drain_shutdown_inbox(&mut inbox, &effect_handler)
                        .await?;
                    return Ok(TerminalState::new(
                        std::time::Instant::now(),
                        self.metrics.terminal_snapshots(),
                    ));
                }
                Err(e) => return Err(Error::ChannelRecvError(e)),
            }
        }
    }
}

impl SyslogCefExporter {
    async fn export(
        &mut self,
        pdata: OtapPdata,
        encoding_plan: &EncodingPlan,
        inbox: &mut ExporterInbox<OtapPdata>,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> Result<Option<TerminalState>, Error> {
        let batch_deadline = tokio::time::Instant::now() + self.config.batch_timeout;

        if pdata.signal_type() != SignalType::Logs {
            let reason = "syslog_cef exporter only supports logs signal";
            let attempt = self.metrics.boundary.attempt(pdata.signal_type());
            let refused = attempt.error(ErrorType::Configuration, reason);
            _ = self
                .metrics
                .boundary
                .record(attempt.complete::<(), _>(Err(refused)));
            effect_handler
                .notify_nack(NackMsg::new_permanent_with_cause(
                    reason,
                    pdata,
                    NackCause::Refused,
                ))
                .await?;
            return Ok(None);
        }

        let (context, mut payload) = pdata.into_parts();
        let encoded_bytes = match effect_handler
            .encode_owned(&mut payload, encoding_plan)
            .await
        {
            Ok(bytes) => bytes,
            Err(error) => {
                let reason = format!("syslog-batch encoding failed: {error}");
                let attempt = self.metrics.boundary.attempt(SignalType::Logs);
                let refused = attempt.error(ErrorType::Encoding, &reason);
                _ = self
                    .metrics
                    .boundary
                    .record(attempt.complete::<(), _>(Err(refused)));
                effect_handler
                    .notify_nack(NackMsg::new_permanent_with_cause(
                        reason,
                        OtapPdata::new(context, payload),
                        NackCause::Refused,
                    ))
                    .await?;
                return Ok(None);
            }
        };

        let messages = match validated_messages(&encoded_bytes) {
            Ok(messages) => messages,
            Err(error) => {
                let reason = format!("invalid syslog-batch: {error}");
                let attempt = self.metrics.boundary.attempt(SignalType::Logs);
                let refused = attempt.error(ErrorType::Decoding, &reason);
                _ = self
                    .metrics
                    .boundary
                    .record(attempt.complete::<(), _>(Err(refused)));
                effect_handler
                    .notify_nack(NackMsg::new_permanent_with_cause(
                        reason,
                        OtapPdata::new(context, payload),
                        NackCause::Refused,
                    ))
                    .await?;
                return Ok(None);
            }
        };

        if let Err(reason) = self.validate_transport(&messages) {
            let attempt = self.metrics.boundary.attempt(SignalType::Logs);
            // The message cannot be framed for the configured transport; no
            // remote party refused it.
            let refused = attempt.error(ErrorType::Encoding, &reason);
            _ = self
                .metrics
                .boundary
                .record(attempt.complete::<(), _>(Err(refused)));
            effect_handler
                .notify_nack(NackMsg::new_permanent_with_cause(
                    reason,
                    OtapPdata::new(context, payload),
                    NackCause::Refused,
                ))
                .await?;
            return Ok(None);
        }

        let mut shutdown_deadline: Option<tokio::time::Instant> = None;
        let mut shutdown_std_deadline: Option<std::time::Instant> = None;
        let mut inbox_closed = false;

        for message in &messages {
            let current_deadline = shutdown_deadline
                .unwrap_or(batch_deadline)
                .min(batch_deadline);

            let mut attempt = self.metrics.boundary.attempt(SignalType::Logs);
            attempt.set_item_count_with(|| 1);
            attempt.set_payload_size_with(|| message.len());

            if tokio::time::Instant::now() >= current_deadline {
                let error = if shutdown_deadline.is_some_and(|dl| tokio::time::Instant::now() >= dl)
                {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "syslog export cancelled: shutdown deadline expired",
                    )
                } else {
                    io::Error::new(io::ErrorKind::TimedOut, "syslog batch send timed out")
                };
                self.transports.reset();
                let failed = attempt.error(ErrorType::Timeout, &error);
                _ = self
                    .metrics
                    .boundary
                    .record(attempt.complete::<(), _>(Err(failed)));
                effect_handler
                    .notify_nack(NackMsg::new(
                        format!("syslog transport send failed: {error}"),
                        OtapPdata::new(context, payload),
                    ))
                    .await?;
                if let Some(deadline) = shutdown_std_deadline {
                    self.drain_shutdown_inbox(inbox, effect_handler).await?;
                    return Ok(Some(TerminalState::new(
                        deadline,
                        self.metrics.terminal_snapshots(),
                    )));
                }
                return Ok(None);
            }

            let message_result = {
                let mut send_fut = std::pin::pin!(Self::send_message_stream(
                    &self.config.protocol,
                    &mut self.transports,
                    message,
                    self.config.io_timeout,
                ));

                loop {
                    let current_deadline = shutdown_deadline
                        .unwrap_or(batch_deadline)
                        .min(batch_deadline);

                    tokio::select! {
                        _ = tokio::time::sleep_until(current_deadline) => {
                            if shutdown_deadline.is_some_and(|dl| tokio::time::Instant::now() >= dl) {
                                break Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "syslog export cancelled: shutdown deadline expired",
                                ));
                            } else {
                                break Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "syslog batch send timed out",
                                ));
                            }
                        }
                        ctrl = async {
                            if !inbox_closed {
                                inbox.recv_when(false).await
                            } else {
                                std::future::pending().await
                            }
                        } => {
                            match ctrl {
                                Ok(Message::Control(NodeControlMsg::CollectTelemetry {
                                    mut metrics_reporter,
                                })) => {
                                    _ = self.metrics.report(&mut metrics_reporter);
                                }
                                Ok(Message::Control(NodeControlMsg::Shutdown { deadline, .. })) => {
                                    let instant = tokio::time::Instant::from_std(deadline);
                                    shutdown_deadline = Some(instant);
                                    shutdown_std_deadline = Some(deadline);
                                    if tokio::time::Instant::now() >= instant {
                                        break Err(io::Error::new(
                                            io::ErrorKind::TimedOut,
                                            "syslog export cancelled: shutdown deadline expired",
                                        ));
                                    }
                                }
                                Ok(Message::Control(_)) => {}
                                Ok(Message::PData(data)) => {
                                    Self::nack_drained_pdata(
                                        &mut self.metrics,
                                        data,
                                        effect_handler,
                                    )
                                    .await?;
                                }
                                Err(_) => {
                                    inbox_closed = true;
                                    if shutdown_std_deadline.is_none() {
                                        shutdown_std_deadline = Some(std::time::Instant::now());
                                    }
                                }
                            }
                        }
                        res = &mut send_fut => {
                            break res;
                        }
                    }
                }
            };

            match message_result {
                Ok(()) => {
                    _ = self
                        .metrics
                        .boundary
                        .record(attempt.complete::<(), io::Error>(Ok(())));
                }
                Err(error) => {
                    let nack = self.record_send_failure_nack(
                        attempt,
                        &error,
                        OtapPdata::new(context, payload),
                    );
                    effect_handler.notify_nack(nack).await?;
                    if let Some(deadline) = shutdown_std_deadline {
                        self.drain_shutdown_inbox(inbox, effect_handler).await?;
                        return Ok(Some(TerminalState::new(
                            deadline,
                            self.metrics.terminal_snapshots(),
                        )));
                    }
                    return Ok(None);
                }
            }
        }

        effect_handler
            .notify_ack(AckMsg::new(OtapPdata::new(context, payload)))
            .await?;

        if let Some(deadline) = shutdown_std_deadline {
            self.drain_shutdown_inbox(inbox, effect_handler).await?;
            return Ok(Some(TerminalState::new(
                deadline,
                self.metrics.terminal_snapshots(),
            )));
        }
        Ok(None)
    }

    fn record_send_failure_nack(
        &mut self,
        attempt: ExporterAttempt,
        error: &io::Error,
        pdata: OtapPdata,
    ) -> NackMsg<OtapPdata> {
        if is_emsgsize(error) {
            let reason = format!("syslog message exceeds OS datagram size limit: {error}");
            // The local OS datagram size limit, not the receiver, refused it.
            let refused = attempt.error(ErrorType::Encoding, &reason);
            _ = self
                .metrics
                .boundary
                .record(attempt.complete::<(), _>(Err(refused)));
            NackMsg::new_permanent_with_cause(reason, pdata, NackCause::Refused)
        } else {
            self.transports.reset();
            let error_type = if error.kind() == io::ErrorKind::TimedOut {
                ErrorType::Timeout
            } else {
                ErrorType::Transport
            };
            let failed = attempt.error(error_type, error);
            _ = self
                .metrics
                .boundary
                .record(attempt.complete::<(), _>(Err(failed)));
            NackMsg::new(format!("syslog transport send failed: {error}"), pdata)
        }
    }

    async fn nack_drained_pdata(
        metrics: &mut SyslogCefExporterMetrics,
        mut data: OtapPdata,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> Result<(), Error> {
        let reason = "syslog exporter shutdown before batch send";
        let mut attempt = metrics.boundary.attempt(data.signal_type());
        attempt.set_item_count_with(|| data.num_items() as u64);
        // Shutdown has no shared error type yet, so this stays unclassified.
        let refused = attempt.refused(reason);
        _ = metrics
            .boundary
            .record(attempt.complete::<(), _>(Err(refused)));
        effect_handler
            .notify_nack(NackMsg::new(reason, data))
            .await?;
        Ok(())
    }

    async fn drain_shutdown_inbox(
        &mut self,
        inbox: &mut ExporterInbox<OtapPdata>,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> Result<(), Error> {
        while let Ok(msg) = timeout(Duration::ZERO, inbox.recv_when(false)).await {
            match msg {
                Ok(Message::PData(data)) => {
                    Self::nack_drained_pdata(&mut self.metrics, data, effect_handler).await?;
                }
                Ok(Message::Control(NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                })) => {
                    _ = self.metrics.report(&mut metrics_reporter);
                }
                Ok(Message::Control(_)) => {}
                Err(_) => break,
            }
        }
        Ok(())
    }

    fn validate_transport(&self, messages: &[&[u8]]) -> Result<(), String> {
        #[cfg(unix)]
        let unix_limit = if matches!(self.config.protocol, Protocol::UnixDatagram(_)) {
            self.transports.effective_unix_datagram_limit()
        } else {
            None
        };

        for message in messages {
            if message.is_empty() {
                return Err("empty syslog message cannot be forwarded".into());
            }
            match &self.config.protocol {
                Protocol::Tcp(TcpConfig { framing, .. }) => {
                    validate_stream_framing(*framing, message)?;
                }
                #[cfg(unix)]
                Protocol::UnixStream(UnixStreamConfig { framing, .. }) => {
                    validate_stream_framing(*framing, message)?;
                }
                Protocol::Udp(_) if message.len() >= MAX_MESSAGE_SIZE => {
                    return Err("UDP message reaches receiver truncation limit".into());
                }
                #[cfg(unix)]
                Protocol::UnixDatagram(_) => {
                    if let Some(limit) = unix_limit
                        && message.len() > limit
                    {
                        return Err(format!(
                            "Unix datagram message ({} bytes) exceeds socket send limit ({limit} bytes)",
                            message.len()
                        ));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[allow(dead_code)]
    async fn send_message(&mut self, message: &[u8]) -> io::Result<()> {
        Self::send_message_stream(
            &self.config.protocol,
            &mut self.transports,
            message,
            self.config.io_timeout,
        )
        .await
    }

    async fn send_message_stream(
        protocol: &Protocol,
        transports: &mut TransportState,
        message: &[u8],
        io_duration: Duration,
    ) -> io::Result<()> {
        match protocol {
            Protocol::Tcp(config) => {
                if transports.tcp.is_none() {
                    transports.tcp =
                        Some(io_timeout(TcpStream::connect(&config.endpoint), io_duration).await?);
                }
                let stream = transports.tcp.as_mut().expect("connected TCP stream");
                write_framed_message(stream, config.framing, message, io_duration).await?;
            }
            Protocol::Udp(config) => {
                if transports.udp.is_none() {
                    let socket = io_timeout(
                        async {
                            let addrs = tokio::net::lookup_host(&config.endpoint).await?;
                            let mut last_error = None;
                            for addr in addrs {
                                let bind: SocketAddr = if addr.is_ipv4() {
                                    "0.0.0.0:0".parse().expect("static IPv4 bind address")
                                } else {
                                    "[::]:0".parse().expect("static IPv6 bind address")
                                };
                                match UdpSocket::bind(bind).await {
                                    Ok(socket) => match socket.connect(addr).await {
                                        Ok(()) => return Ok(socket),
                                        Err(err) => last_error = Some(err),
                                    },
                                    Err(err) => last_error = Some(err),
                                }
                            }
                            Err(last_error.unwrap_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::NotFound,
                                    format!("no addresses found for {}", config.endpoint),
                                )
                            }))
                        },
                        io_duration,
                    )
                    .await?;
                    transports.udp = Some(socket);
                }
                let sent = io_timeout(
                    transports
                        .udp
                        .as_ref()
                        .expect("connected UDP socket")
                        .send(message),
                    io_duration,
                )
                .await?;
                if sent != message.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "partial UDP datagram",
                    ));
                }
            }
            #[cfg(unix)]
            Protocol::UnixDatagram(config) => {
                if transports.unix_datagram.is_none() {
                    let socket = UnixDatagram::unbound()?;
                    socket.connect(&config.path)?;
                    transports.unix_datagram = Some(socket);
                }
                let socket = transports
                    .unix_datagram
                    .as_ref()
                    .expect("connected Unix datagram socket");
                let sent =
                    send_unix_datagram_with_backoff(io_duration, || socket.send(message)).await?;
                if sent != message.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "partial Unix datagram",
                    ));
                }
            }
            #[cfg(not(unix))]
            Protocol::UnixDatagram(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "unix_datagram transport is only supported on Unix platforms",
                ));
            }
            #[cfg(unix)]
            Protocol::UnixStream(config) => {
                if transports.unix_stream.is_none() {
                    transports.unix_stream =
                        Some(io_timeout(UnixStream::connect(&config.path), io_duration).await?);
                }
                let stream = transports
                    .unix_stream
                    .as_mut()
                    .expect("connected Unix stream");
                write_framed_message(stream, config.framing, message, io_duration).await?;
            }
            #[cfg(not(unix))]
            Protocol::UnixStream(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "unix_stream transport is only supported on Unix platforms",
                ));
            }
        }
        Ok(())
    }
}

fn validate_stream_framing(framing: StreamFraming, message: &[u8]) -> Result<(), String> {
    if matches!(framing, StreamFraming::Newline) {
        if message.contains(&b'\n') {
            return Err("newline framing cannot preserve a message containing LF".into());
        }
        if message.len() + 1 > MAX_MESSAGE_SIZE {
            return Err("newline-framed message exceeds receiver size limit".into());
        }
    }
    Ok(())
}

fn format_octet_prefix(buf: &mut [u8; 24], len: usize) -> &[u8] {
    buf[buf.len() - 1] = b' ';
    let mut pos = buf.len() - 1;
    let mut n = len;
    loop {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    &buf[pos..]
}

async fn write_framed_message<S: AsyncWrite + Unpin>(
    stream: &mut S,
    framing: StreamFraming,
    message: &[u8],
    io_duration: Duration,
) -> io::Result<()> {
    match framing {
        StreamFraming::Newline => {
            io_timeout(stream.write_all(message), io_duration).await?;
            io_timeout(stream.write_all(b"\n"), io_duration).await?;
        }
        StreamFraming::OctetCounting => {
            let mut buf = [0u8; 24];
            let prefix = format_octet_prefix(&mut buf, message.len());
            io_timeout(stream.write_all(prefix), io_duration).await?;
            io_timeout(stream.write_all(message), io_duration).await?;
        }
    }
    Ok(())
}

#[cfg(unix)]
const MAX_ENOBUFS_BACKOFF: Duration = Duration::from_millis(25);

fn matches_os_errno(
    error: &io::Error,
    #[allow(unused_variables)] linux: i32,
    #[allow(unused_variables)] bsd: i32,
    #[allow(unused_variables)] windows: Option<i32>,
) -> bool {
    error.raw_os_error().is_some_and(|code| {
        #[cfg(target_os = "linux")]
        {
            code == linux
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        {
            code == bsd
        }
        #[cfg(windows)]
        {
            windows == Some(code)
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
            windows
        )))]
        {
            let _ = code;
            false
        }
    })
}

#[cfg(unix)]
fn is_enobufs(error: &io::Error) -> bool {
    #[cfg(target_os = "linux")]
    let linux = libc::ENOBUFS;
    #[cfg(not(target_os = "linux"))]
    let linux = -1;
    matches_os_errno(error, linux, 55, None)
}

fn is_emsgsize(error: &io::Error) -> bool {
    #[cfg(target_os = "linux")]
    let linux = libc::EMSGSIZE;
    #[cfg(not(target_os = "linux"))]
    let linux = -1;
    matches_os_errno(error, linux, 40, Some(10040))
}

#[cfg(unix)]
async fn send_unix_datagram_with_backoff<F, Fut>(
    io_duration: Duration,
    mut send_once: F,
) -> io::Result<usize>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = io::Result<usize>>,
{
    let deadline = tokio::time::Instant::now() + io_duration;
    let mut backoff = Duration::from_millis(1);
    let mut last_enobufs = None;

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(last_enobufs.unwrap_or_else(|| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "syslog transport operation timed out",
                )
            }));
        }
        match io_timeout(send_once(), remaining).await {
            Ok(sent) => return Ok(sent),
            Err(error) if is_enobufs(&error) => {
                last_enobufs = Some(error);
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(last_enobufs.expect("last_enobufs recorded"));
                }
                tokio::time::sleep(backoff.min(remaining)).await;
                backoff = (backoff * 2).min(MAX_ENOBUFS_BACKOFF);
            }
            Err(error) => return Err(error),
        }
    }
}

async fn io_timeout<T>(
    future: impl Future<Output = io::Result<T>>,
    duration: Duration,
) -> io::Result<T> {
    timeout(duration, future).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "syslog transport operation timed out",
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_engine::control::PipelineCompletionMsg;
    use otel_arrow_dfe_engine::testing::exporter::{
        TestContext, TestRuntime, create_exporter_from_factory,
    };
    use otel_arrow_dfe_engine::testing::test_pipeline_ctx_with_interests;
    use otel_arrow_dfe_otap::testing::{TestCallData, create_test_pdata, next_nack};
    use otel_arrow_dfe_pdata::OtlpProtoBytes;
    use otel_arrow_dfe_pdata_codec::builtins::syslog::SyslogBatchBuilder;
    use otel_arrow_dfe_pdata_codec::{CodecRegistry, EncodedPdata, EncodedPdataBatch};
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use prost::Message as _;
    use serde_json::json;
    use std::time::Instant as StdInstant;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    fn exporter(protocol: Protocol) -> SyslogCefExporter {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline = controller.pipeline_context_with("grp".into(), "syslog_cef".into(), 0, 1, 0);
        SyslogCefExporter::new(
            SyslogCefExporterConfig {
                protocol,
                io_timeout: DEFAULT_IO_TIMEOUT,
                batch_timeout: DEFAULT_BATCH_TIMEOUT,
            },
            &pipeline,
        )
    }

    fn syslog_pdata(messages: &[&[u8]]) -> OtapPdata {
        let mut builder = SyslogBatchBuilder::new();
        for message in messages {
            builder.append_with_year(message, 2026).unwrap();
        }
        let batch = builder.finish(0).unwrap();
        let (bytes, _) = batch.into_parts();
        let registry = CodecRegistry::global().unwrap();
        let encoded = EncodedPdata::new(&registry, &SYSLOG_BATCH, SignalType::Logs, bytes).unwrap();
        OtapPdata::new_default(encoded.into())
    }

    async fn assert_nack(
        ctx: &mut TestContext<OtapPdata>,
        expected_permanent: bool,
        expected_reason: &str,
        expected_cause: NackCause,
    ) {
        let mut completion_receiver = ctx.take_pipeline_completion_receiver().unwrap();
        let completion = timeout(Duration::from_secs(5), completion_receiver.recv())
            .await
            .expect("timed out waiting for NACK")
            .expect("completion channel closed before NACK");
        match completion {
            PipelineCompletionMsg::DeliverNack { nack } => {
                assert_eq!(nack.permanent, expected_permanent);
                assert_eq!(nack.cause, expected_cause);
                assert!(
                    nack.reason.contains(expected_reason),
                    "unexpected reason: {}",
                    nack.reason
                );
            }
            PipelineCompletionMsg::DeliverAck { .. } => panic!("expected a NACK, got ACK"),
        }
    }

    async fn assert_ack(ctx: &mut TestContext<OtapPdata>) {
        let mut completion_receiver = ctx.take_pipeline_completion_receiver().unwrap();
        let completion = timeout(Duration::from_secs(5), completion_receiver.recv())
            .await
            .expect("timed out waiting for ACK")
            .expect("completion channel closed before ACK");
        match completion {
            PipelineCompletionMsg::DeliverAck { .. } => {}
            PipelineCompletionMsg::DeliverNack { nack } => {
                panic!("expected ACK, got NACK: {}", nack.reason);
            }
        }
    }

    /// Scenario: TCP destination uses newline framing for two original messages.
    /// Guarantees: A reused connection carries exact message bytes plus one delimiter each.
    #[tokio::test]
    async fn tcp_newline_sends_original_messages() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let receiver = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let _ = stream.read_to_end(&mut bytes).await.unwrap();
            bytes
        });
        let mut exporter = exporter(Protocol::Tcp(TcpConfig {
            endpoint: endpoint.to_string(),
            framing: TcpFraming::Newline,
        }));
        exporter.send_message(b"<13>first").await.unwrap();
        exporter.send_message(b"CEF:0|second").await.unwrap();
        drop(exporter);
        let bytes = timeout(Duration::from_secs(10), receiver)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"<13>first\nCEF:0|second\n");
    }

    /// Scenario: TCP destination selects RFC 6587 octet-counted framing.
    /// Guarantees: Length prefixes match original message byte lengths exactly.
    #[tokio::test]
    async fn tcp_octet_counting_sends_length_prefix() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let receiver = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let _ = stream.read_to_end(&mut bytes).await.unwrap();
            bytes
        });
        let mut exporter = exporter(Protocol::Tcp(TcpConfig {
            endpoint: endpoint.to_string(),
            framing: TcpFraming::OctetCounting,
        }));
        exporter.send_message(b"a\nb").await.unwrap();
        drop(exporter);
        let bytes = timeout(Duration::from_secs(10), receiver)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"3 a\nb");
    }

    /// Scenario: UDP destination receives two syslog messages.
    /// Guarantees: Each original message occupies exactly one datagram.
    #[tokio::test]
    async fn udp_sends_one_message_per_datagram() {
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let endpoint = receiver.local_addr().unwrap();
        let mut exporter = exporter(Protocol::Udp(UdpConfig {
            endpoint: endpoint.to_string(),
        }));
        let mut buffer = [0; 128];
        for expected in [b"<13>first".as_slice(), b"CEF:0|second".as_slice()] {
            exporter.send_message(expected).await.unwrap();
            let (size, _) = timeout(Duration::from_secs(10), receiver.recv_from(&mut buffer))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&buffer[..size], expected);
        }
    }

    /// Scenario: Inputs use newline framing or reach the receiver's UDP limit.
    /// Guarantees: Incompatible content is rejected before any network send.
    #[test]
    fn validates_transport_compatibility() {
        let endpoint = "127.0.0.1:514".to_string();
        let newline = exporter(Protocol::Tcp(TcpConfig {
            endpoint: endpoint.clone(),
            framing: TcpFraming::Newline,
        }));
        assert!(newline.validate_transport(&[b"a\nb"]).is_err());
        assert!(
            newline
                .validate_transport(&[&vec![b'x'; MAX_MESSAGE_SIZE]])
                .is_err()
        );
        assert!(newline.validate_transport(&[b""]).is_err());
        let udp = exporter(Protocol::Udp(UdpConfig { endpoint }));
        assert!(
            udp.validate_transport(&[&vec![b'x'; MAX_MESSAGE_SIZE]])
                .is_err()
        );
        #[cfg(unix)]
        {
            let unix = exporter(Protocol::UnixDatagram(UnixDatagramConfig {
                path: std::path::PathBuf::from("/dev/log"),
            }));
            assert!(unix.validate_transport(&[b""]).is_err());
            assert!(unix.validate_transport(&[b"<13>hello"]).is_ok());

            let unix_stream_newline = exporter(Protocol::UnixStream(UnixStreamConfig {
                path: std::path::PathBuf::from("/var/run/syslog.sock"),
                framing: StreamFraming::Newline,
            }));
            assert!(unix_stream_newline.validate_transport(&[b""]).is_err());
            assert!(unix_stream_newline.validate_transport(&[b"a\nb"]).is_err());
            assert!(
                unix_stream_newline
                    .validate_transport(&[&vec![b'x'; MAX_MESSAGE_SIZE]])
                    .is_err()
            );
            assert!(
                unix_stream_newline
                    .validate_transport(&[b"<13>hello"])
                    .is_ok()
            );

            let unix_stream_octet = exporter(Protocol::UnixStream(UnixStreamConfig {
                path: std::path::PathBuf::from("/var/run/syslog.sock"),
                framing: StreamFraming::OctetCounting,
            }));
            assert!(unix_stream_octet.validate_transport(&[b""]).is_err());
            assert!(unix_stream_octet.validate_transport(&[b"a\nb"]).is_ok());
            assert!(
                unix_stream_octet
                    .validate_transport(&[&vec![b'x'; MAX_MESSAGE_SIZE]])
                    .is_ok()
            );
        }
    }

    /// Scenario: Config selects supported transports, accepts DNS hostnames and custom durations, and rejects invalid fields.
    /// Guarantees: Valid configurations pass validation while malformed endpoints or timeouts are rejected.
    #[test]
    fn validates_config() {
        assert!(
            SyslogCefExporterConfig::parse(&json!({
                "protocol": {"tcp": {"endpoint": "syslog.example.com:514", "framing": "octet_counting"}},
                "io_timeout": "10s",
                "batch_timeout": "1m"
            }))
            .is_ok()
        );
        // Invalid protocol option
        assert!(
            SyslogCefExporterConfig::parse(&json!({
                "protocol": {"udp": {"endpoint": "127.0.0.1:514", "framing": "newline"}}
            }))
            .is_err()
        );
        // Missing port in endpoint
        assert!(
            SyslogCefExporterConfig::parse(&json!({
                "protocol": {"tcp": {"endpoint": "127.0.0.1"}}
            }))
            .is_err()
        );
        // Invalid port in endpoint
        assert!(
            SyslogCefExporterConfig::parse(&json!({
                "protocol": {"tcp": {"endpoint": "127.0.0.1:invalid"}}
            }))
            .is_err()
        );
        // Zero duration rejected
        assert!(
            SyslogCefExporterConfig::parse(&json!({
                "protocol": {"tcp": {"endpoint": "127.0.0.1:514"}},
                "io_timeout": "0s"
            }))
            .is_err()
        );
        // Empty host in endpoint rejected
        assert!(
            SyslogCefExporterConfig::parse(&json!({
                "protocol": {"tcp": {"endpoint": ":514"}}
            }))
            .is_err()
        );
        // Port 0 rejected
        assert!(
            SyslogCefExporterConfig::parse(&json!({
                "protocol": {"tcp": {"endpoint": "127.0.0.1:0"}}
            }))
            .is_err()
        );
        // IPv6 endpoint accepted
        assert!(
            SyslogCefExporterConfig::parse(&json!({
                "protocol": {"tcp": {"endpoint": "[::1]:514"}}
            }))
            .is_ok()
        );
        // Surrounding whitespace trimmed and stored
        let trimmed_cfg = SyslogCefExporterConfig::parse(&json!({
            "protocol": {"tcp": {"endpoint": "  127.0.0.1:514  "}}
        }))
        .unwrap();
        match trimmed_cfg.protocol {
            Protocol::Tcp(tcp) => assert_eq!(tcp.endpoint, "127.0.0.1:514"),
            _ => unreachable!(),
        }
        #[cfg(unix)]
        {
            let unix_cfg = SyslogCefExporterConfig::parse(&json!({
                "protocol": {"unix_datagram": {"path": "  /dev/log  "}}
            }))
            .unwrap();
            match unix_cfg.protocol {
                Protocol::UnixDatagram(unix) => {
                    assert_eq!(unix.path, std::path::Path::new("/dev/log"));
                }
                _ => unreachable!(),
            }
            // Empty unix_datagram path rejected
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_datagram": {"path": ""}}
                }))
                .is_err()
            );
            // Whitespace-only unix_datagram path rejected
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_datagram": {"path": "   "}}
                }))
                .is_err()
            );
            // NUL byte in unix_datagram path rejected
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_datagram": {"path": "/tmp/a\0b"}}
                }))
                .is_err()
            );
            // Unknown field in unix_datagram rejected
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_datagram": {"path": "/dev/log", "framing": "newline"}}
                }))
                .is_err()
            );
            // Overlong Unix socket path rejected at validation time
            let overlong = format!("/{}.sock", "a".repeat(256));
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_datagram": {"path": overlong}}
                }))
                .is_err()
            );
            // Non-UTF-8 PathBuf containing embedded NUL byte rejected
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;
            let non_utf8_nul = SyslogCefExporterConfig {
                protocol: Protocol::UnixDatagram(UnixDatagramConfig {
                    path: std::path::PathBuf::from(OsString::from_vec(vec![0xff, 0x00])),
                }),
                io_timeout: DEFAULT_IO_TIMEOUT,
                batch_timeout: DEFAULT_BATCH_TIMEOUT,
            };
            assert!(non_utf8_nul.validate().is_err());
            // Valid non-UTF-8 Unix path accepted
            let valid_non_utf8 = SyslogCefExporterConfig {
                protocol: Protocol::UnixDatagram(UnixDatagramConfig {
                    path: std::path::PathBuf::from(OsString::from_vec(
                        b"/tmp/syslog_\xff.sock".to_vec(),
                    )),
                }),
                io_timeout: DEFAULT_IO_TIMEOUT,
                batch_timeout: DEFAULT_BATCH_TIMEOUT,
            };
            assert!(valid_non_utf8.validate().is_ok());

            let unix_stream_cfg = SyslogCefExporterConfig::parse(&json!({
                "protocol": {"unix_stream": {"path": "  /var/run/syslog.sock  "}}
            }))
            .unwrap();
            match unix_stream_cfg.protocol {
                Protocol::UnixStream(unix) => {
                    assert_eq!(unix.path, std::path::Path::new("/var/run/syslog.sock"));
                    assert_eq!(unix.framing, StreamFraming::Newline);
                }
                _ => unreachable!(),
            }
            let unix_stream_octet = SyslogCefExporterConfig::parse(&json!({
                "protocol": {
                    "unix_stream": {
                        "path": "/var/run/syslog.sock",
                        "framing": "octet_counting"
                    }
                }
            }))
            .unwrap();
            match unix_stream_octet.protocol {
                Protocol::UnixStream(unix) => {
                    assert_eq!(unix.framing, StreamFraming::OctetCounting);
                }
                _ => unreachable!(),
            }
            // Empty unix_stream path rejected
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_stream": {"path": ""}}
                }))
                .is_err()
            );
            // Whitespace-only unix_stream path rejected
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_stream": {"path": "   "}}
                }))
                .is_err()
            );
            // NUL byte in unix_stream path rejected
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_stream": {"path": "/tmp/a\0b"}}
                }))
                .is_err()
            );
            // Invalid framing in unix_stream rejected
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_stream": {"path": "/var/run/syslog.sock", "framing": "bogus"}}
                }))
                .is_err()
            );
            // Unknown field in unix_stream rejected
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_stream": {"path": "/var/run/syslog.sock", "endpoint": "127.0.0.1:514"}}
                }))
                .is_err()
            );
            // Overlong unix_stream path rejected at validation time
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_stream": {"path": overlong}}
                }))
                .is_err()
            );
            // Non-UTF-8 PathBuf containing embedded NUL byte rejected for unix_stream
            let stream_non_utf8_nul = SyslogCefExporterConfig {
                protocol: Protocol::UnixStream(UnixStreamConfig {
                    path: std::path::PathBuf::from(OsString::from_vec(vec![0xff, 0x00])),
                    framing: StreamFraming::Newline,
                }),
                io_timeout: DEFAULT_IO_TIMEOUT,
                batch_timeout: DEFAULT_BATCH_TIMEOUT,
            };
            assert!(stream_non_utf8_nul.validate().is_err());
        }
        #[cfg(not(unix))]
        {
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_datagram": {"path": "/dev/log"}}
                }))
                .is_err()
            );
            assert!(
                SyslogCefExporterConfig::parse(&json!({
                    "protocol": {"unix_stream": {"path": "/var/run/syslog.sock"}}
                }))
                .is_err()
            );
        }
    }

    /// Scenario: A batch has a valid first message and an invalid second message (contains LF in newline framing).
    /// Guarantees: Batch-wide validation permanently rejects the batch before any network transmission occurs.
    #[test]
    fn batch_wide_validation_rejects_before_send() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"tcp": {"endpoint": endpoint.to_string(), "framing": "newline"}}}),
        )
        .unwrap();

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(|ctx| async move {
                let pdata = syslog_pdata(&[b"<13>valid_msg", b"invalid\nmsg"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    1,
                );
                ctx.send_pdata(pdata).await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_nack(
                    &mut ctx,
                    true,
                    "newline framing cannot preserve a message containing LF",
                    NackCause::Refused,
                )
                .await;
            });

        listener.set_nonblocking(true).unwrap();
        let err = listener.accept().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    }

    fn test_metrics_pdata() -> OtapPdata {
        let empty =
            otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::MetricsData::new(vec![]);
        let mut otlp_bytes = vec![];
        empty
            .encode(&mut otlp_bytes)
            .expect("failed to encode empty OTLP ExportMetricsServiceRequest");
        OtapPdata::new_default(
            OtlpProtoBytes::ExportMetricsRequest(bytes::Bytes::from(otlp_bytes)).into(),
        )
    }

    /// Scenario: Non-logs signal payload (e.g. metrics pdata) is delivered to the exporter.
    /// Guarantees: Exporter permanently rejects with a NACK and records refused attempt.
    #[test]
    fn unsupported_signal_permanently_nacked() {
        let endpoint = "127.0.0.1:514";
        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"tcp": {"endpoint": endpoint}}}),
        )
        .unwrap();

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(|ctx| async move {
                let pdata = test_metrics_pdata().test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    2,
                );
                ctx.send_pdata(pdata).await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_nack(
                    &mut ctx,
                    true,
                    "syslog_cef exporter only supports logs signal",
                    NackCause::Refused,
                )
                .await;
            });
    }

    /// Scenario: Structured log pdata (e.g. OTLP/OTAP log record) is delivered to the exporter.
    /// Guarantees: Exporter encodes the logs to syslog-batch, sends over TCP, ACKs, and records success metrics.
    #[test]
    fn native_logs_encoded_and_exported() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"tcp": {"endpoint": endpoint.to_string(), "framing": "newline"}}}),
        )
        .unwrap();

        let receiver = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            use std::io::Read;
            let _ = stream.read_to_end(&mut buf);
            buf
        });

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(|ctx| async move {
                let pdata = create_test_pdata().test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    10,
                );
                ctx.send_pdata(pdata).await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_ack(&mut ctx).await;
            });

        let received = receiver.join().unwrap();
        assert!(!received.is_empty());
        assert!(received.ends_with(b"\n"));
    }

    /// Scenario: TCP connection fails (destination connection refused / closed immediately).
    /// Guarantees: Exporter emits a retryable NACK and records exporter.attempted failure.
    #[test]
    fn transport_failure_retryable_nack_and_failed_metrics() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = socket.local_addr().unwrap();
        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"tcp": {"endpoint": endpoint.to_string()}}}),
        )
        .unwrap();

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(|ctx| async move {
                let _socket = socket;
                let pdata = syslog_pdata(&[b"<13>msg1", b"<13>msg2"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    3,
                );
                ctx.send_pdata(pdata).await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_nack(
                    &mut ctx,
                    false,
                    "syslog transport send failed",
                    NackCause::Unspecified,
                )
                .await;
            });
    }

    /// Scenario: TCP export succeeds for two valid syslog messages.
    /// Guarantees: Destination receives both messages framed, exporter ACKs, and records success metrics for both messages.
    #[test]
    fn successful_export_acks_and_records_success_metrics() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"tcp": {"endpoint": endpoint.to_string(), "framing": "newline"}}}),
        )
        .unwrap();

        let receiver = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            use std::io::Read;
            let _ = stream.read_to_end(&mut buf);
            buf
        });

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(|ctx| async move {
                let pdata = syslog_pdata(&[b"<13>first", b"<13>second"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    4,
                );
                ctx.send_pdata(pdata).await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_ack(&mut ctx).await;
                let bytes = receiver.join().unwrap();
                assert_eq!(bytes, b"<13>first\n<13>second\n");
            });
    }

    /// Scenario: Metrics are recorded for successful sends, failed sends, and rejected batches.
    /// Guarantees: Boundary `exporter.attempted` metrics are emitted with correct outcomes, counts, and sizes.
    #[test]
    fn metrics_record_outcomes_and_boundary() {
        let (pipeline, _registry) = test_pipeline_ctx_with_interests(
            Interests::NODE_INPUT_METRICS
                | Interests::NODE_LOCAL_DURATION
                | Interests::NODE_ITEM_COUNTS
                | Interests::NODE_SIZE,
        );
        let mut metrics = SyslogCefExporterMetrics::register(&pipeline);

        let mut attempt_ok = metrics.boundary.attempt(SignalType::Logs);
        attempt_ok.set_item_count_with(|| 1);
        attempt_ok.set_payload_size_with(|| 20);
        _ = metrics
            .boundary
            .record(attempt_ok.complete::<(), &str>(Ok(())));

        let mut attempt_fail = metrics.boundary.attempt(SignalType::Logs);
        attempt_fail.set_item_count_with(|| 1);
        attempt_fail.set_payload_size_with(|| 20);
        let failed = attempt_fail.failed("test failure");
        _ = metrics
            .boundary
            .record(attempt_fail.complete::<(), _>(Err(failed)));

        let attempt_refused = metrics.boundary.attempt(SignalType::Logs);
        let refused = attempt_refused.refused("test refused");
        _ = metrics
            .boundary
            .record(attempt_refused.complete::<(), _>(Err(refused)));

        let snapshots = metrics.terminal_snapshots();

        assert!(snapshots.iter().any(|s| {
            s.descriptor().name == "exporter.attempted"
                && s.measurement_attribute_value("outcome") == Some("success")
        }));
        assert!(snapshots.iter().any(|s| {
            s.descriptor().name == "exporter.attempted"
                && s.measurement_attribute_value("outcome") == Some("failure")
        }));
        assert!(snapshots.iter().any(|s| {
            s.descriptor().name == "exporter.attempted"
                && s.measurement_attribute_value("outcome") == Some("refused")
        }));
    }

    fn bind_constrained_tcp_listener() -> (std::net::TcpListener, SocketAddr) {
        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .expect("create socket2 TCP socket");
        _ = socket.set_recv_buffer_size(2048);
        socket
            .bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap().into())
            .expect("bind constrained socket");
        socket.listen(1).expect("listen on constrained socket");
        let listener: std::net::TcpListener = socket.into();
        let addr = listener.local_addr().expect("local addr");
        (listener, addr)
    }

    /// Scenario: Pipeline shutdown occurs while a batch send is blocked in flight and another batch is queued.
    /// Guarantees: The in-flight send honors the shutdown deadline and emits a retryable NACK, and the queued batch
    /// receives a retryable NACK instead of being dropped.
    #[test]
    fn shutdown_nacks_queued_batch_while_send_is_in_flight() {
        let (listener, endpoint) = bind_constrained_tcp_listener();
        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"tcp": {"endpoint": endpoint.to_string(), "framing": "newline"}}}),
        )
        .unwrap();

        let (server_ready_tx, server_ready_rx) = tokio::sync::oneshot::channel();

        let receiver = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let sock = socket2::SockRef::from(&stream);
            _ = sock.set_recv_buffer_size(2048);
            let _ = server_ready_tx.send(());
            // Hold the connection open without reading so the sender's buffer fills up.
            std::thread::sleep(Duration::from_secs(2));
            drop(stream);
        });

        // 100 messages of 15,000 bytes = 1.5MB, safely below MAX_BATCH_BYTES (2MB)
        // but large enough to reliably fill a constrained TCP buffer.
        let large_msg = vec![b'a'; 15_000];
        let large_msgs: Vec<&[u8]> = (0..100).map(|_| large_msg.as_slice()).collect();
        let batch1 = syslog_pdata(&large_msgs).test_subscribe_to(
            Interests::ACKS | Interests::NACKS,
            TestCallData::new_with(1, 1).into(),
            1,
        );
        let batch2 = syslog_pdata(&[b"<13>queued_second_batch"]).test_subscribe_to(
            Interests::ACKS | Interests::NACKS,
            TestCallData::new_with(2, 2).into(),
            2,
        );

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(move |ctx| async move {
                // Send first large batch
                ctx.send_pdata(batch1).await.unwrap();

                // Wait for TCP server to accept connection
                server_ready_rx.await.unwrap();

                // Send second batch while first batch is blocked in flight
                ctx.send_pdata(batch2).await.unwrap();

                // Allow a moment for the second batch to be buffered in inbox
                tokio::time::sleep(Duration::from_millis(30)).await;

                // Send shutdown with a 150ms deadline
                ctx.send_shutdown(
                    StdInstant::now() + Duration::from_millis(150),
                    "test shutdown",
                )
                .await
                .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                let mut completion_receiver = ctx.take_pipeline_completion_receiver().unwrap();

                let mut got_inflight_nack = false;
                let mut got_queued_nack = false;

                for _ in 0..2 {
                    let completion = timeout(Duration::from_secs(5), completion_receiver.recv())
                        .await
                        .expect("timed out waiting for completion")
                        .expect("channel closed before receiving completion");
                    match completion {
                        PipelineCompletionMsg::DeliverNack { nack } => {
                            assert!(!nack.permanent, "expected retryable NACK during shutdown");
                            let (node_id, nack) = next_nack(nack).expect("nack should be routable");
                            if node_id == 1 {
                                let got: TestCallData = nack
                                    .unwind
                                    .route
                                    .calldata
                                    .try_into()
                                    .expect("nack calldata should parse");
                                assert_eq!(got, TestCallData::new_with(1, 1));
                                assert!(
                                    nack.reason.contains("shutdown deadline expired"),
                                    "unexpected in-flight NACK reason: {}",
                                    nack.reason
                                );
                                got_inflight_nack = true;
                            } else if node_id == 2 {
                                let got: TestCallData = nack
                                    .unwind
                                    .route
                                    .calldata
                                    .try_into()
                                    .expect("nack calldata should parse");
                                assert_eq!(got, TestCallData::new_with(2, 2));
                                assert!(
                                    nack.reason
                                        .contains("syslog exporter shutdown before batch send"),
                                    "unexpected queued NACK reason: {}",
                                    nack.reason
                                );
                                got_queued_nack = true;
                            } else {
                                panic!("unexpected node_id: {node_id}");
                            }
                        }
                        PipelineCompletionMsg::DeliverAck { .. } => {
                            panic!("expected only NACKs during shutdown, got ACK");
                        }
                    }
                }

                assert!(got_inflight_nack, "expected in-flight batch to be NACKed");
                assert!(got_queued_nack, "expected queued batch to be NACKed");
            });

        let _ = receiver.join();
    }

    /// Scenario: A batch takes longer to export than the configured `batch_timeout`.
    /// Guarantees: Exporter times out, clears TCP connection, and emits a retryable NACK with timeout error.
    #[test]
    fn batch_timeout_expires_emits_retryable_nack() {
        let (listener, endpoint) = bind_constrained_tcp_listener();

        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({
                "protocol": {"tcp": {"endpoint": endpoint.to_string(), "framing": "newline"}},
                "batch_timeout": "50ms",
                "io_timeout": "5s"
            }),
        )
        .unwrap();

        let (server_ready_tx, server_ready_rx) = tokio::sync::oneshot::channel();
        let receiver = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let sock = socket2::SockRef::from(&stream);
            _ = sock.set_recv_buffer_size(2048);
            let _ = server_ready_tx.send(());
            std::thread::sleep(Duration::from_secs(2));
            drop(stream);
        });

        let msg = vec![b'a'; 15_000];
        let large_msgs: Vec<&[u8]> = (0..100).map(|_| msg.as_slice()).collect();
        let batch = syslog_pdata(&large_msgs).test_subscribe_to(
            Interests::ACKS | Interests::NACKS,
            TestCallData::default().into(),
            1,
        );

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(move |ctx| async move {
                ctx.send_pdata(batch).await.unwrap();
                server_ready_rx.await.unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_nack(
                    &mut ctx,
                    false,
                    "syslog batch send timed out",
                    NackCause::Unspecified,
                )
                .await;
            });

        let _ = receiver.join();
    }

    /// Scenario: Unix domain datagram destination receives two syslog messages.
    /// Guarantees: Each original message is delivered as exactly one datagram without TCP framing.
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_datagram_sends_one_message_per_datagram() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("syslog.sock");
        let receiver = UnixDatagram::bind(&socket_path).unwrap();
        let mut exporter = exporter(Protocol::UnixDatagram(UnixDatagramConfig {
            path: socket_path,
        }));
        let mut buffer = [0; 128];
        for expected in [b"<13>first".as_slice(), b"CEF:0|second".as_slice()] {
            exporter.send_message(expected).await.unwrap();
            let size = timeout(Duration::from_secs(10), receiver.recv(&mut buffer))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&buffer[..size], expected);
        }
    }

    /// Scenario: Exporter sends a syslog batch over a Unix domain datagram socket.
    /// Guarantees: Receiver collects each message as an individual datagram and the exporter ACKs the batch.
    #[cfg(unix)]
    #[test]
    fn unix_datagram_export_acks_batch() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("syslog.sock");
        let receiver_sock = std::os::unix::net::UnixDatagram::bind(&socket_path).unwrap();
        receiver_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"unix_datagram": {"path": socket_path}}}),
        )
        .unwrap();

        let receiver = std::thread::spawn(move || {
            let mut datagrams = Vec::with_capacity(2);
            let mut buf = [0u8; 256];
            for _ in 0..2 {
                let len = receiver_sock.recv(&mut buf).unwrap();
                datagrams.push(buf[..len].to_vec());
            }
            datagrams
        });

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(|ctx| async move {
                let pdata = syslog_pdata(&[b"<13>first", b"CEF:0|second"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    1,
                );
                ctx.send_pdata(pdata).await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_ack(&mut ctx).await;
                let datagrams = receiver.join().unwrap();
                assert_eq!(
                    datagrams,
                    vec![b"<13>first".to_vec(), b"CEF:0|second".to_vec()]
                );
            });
    }

    /// Scenario: Unix domain datagram path does not exist.
    /// Guarantees: Exporter emits a retryable NACK with transport failure context.
    #[cfg(unix)]
    #[test]
    fn unix_datagram_missing_socket_nacks_retryable() {
        let dir = tempfile::TempDir::new().unwrap();
        let missing_path = dir.path().join("missing.sock");
        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"unix_datagram": {"path": missing_path}}}),
        )
        .unwrap();

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(|ctx| async move {
                let pdata = syslog_pdata(&[b"<13>msg1"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    1,
                );
                ctx.send_pdata(pdata).await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_nack(
                    &mut ctx,
                    false,
                    "syslog transport send failed",
                    NackCause::Unspecified,
                )
                .await;
            });
    }

    /// Scenario: Local syslog daemon restarts and replaces the Unix datagram socket file.
    /// Guarantees: Failed send resets the cached Unix socket so the next batch reconnects cleanly and succeeds.
    #[cfg(unix)]
    #[test]
    fn unix_datagram_reconnects_after_socket_replacement() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("syslog.sock");
        let recv1 = std::os::unix::net::UnixDatagram::bind(&socket_path).unwrap();
        recv1
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"unix_datagram": {"path": &socket_path}}}),
        )
        .unwrap();

        let (replaced_tx, replaced_rx) = tokio::sync::oneshot::channel();
        let (received_after_tx, received_after_rx) = tokio::sync::oneshot::channel();
        let receiver_path = socket_path.clone();
        let receiver = std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            let len1 = recv1.recv(&mut buf).unwrap();
            let first = buf[..len1].to_vec();

            // Simulate daemon restart: close and replace the socket inode.
            drop(recv1);
            std::fs::remove_file(&receiver_path).unwrap();
            let recv2 = std::os::unix::net::UnixDatagram::bind(&receiver_path).unwrap();
            recv2
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let _ = replaced_tx.send(());

            let len2 = recv2.recv(&mut buf).unwrap();
            let second = buf[..len2].to_vec();
            let _ = received_after_tx.send(());
            (first, second)
        });

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(move |ctx| async move {
                let batch1 = syslog_pdata(&[b"<13>before_restart"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::new_with(1, 1).into(),
                    1,
                );
                ctx.send_pdata(batch1).await.unwrap();
                replaced_rx.await.unwrap();

                // Second batch fails against the replaced inode (NACKed and resets cached socket).
                let batch2 = syslog_pdata(&[b"<13>during_restart"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::new_with(2, 2).into(),
                    1,
                );
                ctx.send_pdata(batch2).await.unwrap();

                // Third batch reconnects to the new socket inode and delivers.
                let batch3 = syslog_pdata(&[b"<13>after_restart"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::new_with(3, 3).into(),
                    1,
                );
                ctx.send_pdata(batch3).await.unwrap();
                received_after_rx.await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                let mut rx = ctx.take_pipeline_completion_receiver().unwrap();
                let c1 = timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(c1, PipelineCompletionMsg::DeliverAck { .. }));

                let c2 = timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(
                    c2,
                    PipelineCompletionMsg::DeliverNack { nack } if !nack.permanent
                ));

                let c3 = timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(c3, PipelineCompletionMsg::DeliverAck { .. }));

                let (first, second) = receiver.join().unwrap();
                assert_eq!(first, b"<13>before_restart");
                assert_eq!(second, b"<13>after_restart");
            });
    }

    #[cfg(unix)]
    fn sample_enobufs_error() -> io::Error {
        #[cfg(target_os = "linux")]
        let errno = libc::ENOBUFS;
        #[cfg(not(target_os = "linux"))]
        let errno = 55;
        io::Error::from_raw_os_error(errno)
    }

    fn sample_emsgsize_error() -> io::Error {
        #[cfg(target_os = "linux")]
        let errno = libc::EMSGSIZE;
        #[cfg(windows)]
        let errno = 10040;
        #[cfg(not(any(target_os = "linux", windows)))]
        let errno = 40;
        io::Error::from_raw_os_error(errno)
    }

    /// Scenario: Transient ENOBUFS errors occur before the receiver drains space, or persist past io_timeout.
    /// Guarantees: Bounded backoff retries only the failing datagram and succeeds once space frees, or returns ENOBUFS at timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_datagram_retries_on_enobufs_with_bounded_backoff() {
        let mut attempts = 0usize;
        let sent = send_unix_datagram_with_backoff(Duration::from_millis(200), || {
            attempts += 1;
            let attempt = attempts;
            async move {
                if attempt < 3 {
                    Err(sample_enobufs_error())
                } else {
                    Ok(12)
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(sent, 12);
        assert_eq!(attempts, 3);

        let err = send_unix_datagram_with_backoff(Duration::from_millis(20), || async {
            Err(sample_enobufs_error())
        })
        .await
        .unwrap_err();
        assert!(is_enobufs(&err));
    }

    /// Scenario: Receiver Unix datagram queue fills mid-batch on BSD/macOS and triggers ENOBUFS, then drains.
    /// Guarantees: Only the stalled datagram retries under existing deadlines, delivering every message once and ACKing the batch.
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    #[test]
    fn unix_datagram_recovers_from_enobufs_without_batch_duplication() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("syslog.sock");
        let receiver_sock = std::os::unix::net::UnixDatagram::bind(&socket_path).unwrap();
        receiver_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({
                "protocol": {"unix_datagram": {"path": &socket_path}},
                "io_timeout": "2s",
                "batch_timeout": "5s"
            }),
        )
        .unwrap();

        let expected: Vec<Vec<u8>> = (0..6)
            .map(|i| {
                let mut msg = format!("<13>msg_{i}_").into_bytes();
                msg.resize(1200, b'a' + u8::try_from(i).unwrap());
                msg
            })
            .collect();
        let msg_slices: Vec<&[u8]> = expected.iter().map(Vec::as_slice).collect();
        let pdata = syslog_pdata(&msg_slices).test_subscribe_to(
            Interests::ACKS | Interests::NACKS,
            TestCallData::default().into(),
            1,
        );

        let receiver = std::thread::spawn(move || {
            // Pause briefly so the 4 KiB macOS receive queue fills and triggers ENOBUFS.
            std::thread::sleep(Duration::from_millis(50));
            let mut received = Vec::with_capacity(6);
            let mut buf = [0u8; 2048];
            for _ in 0..6 {
                let len = receiver_sock.recv(&mut buf).unwrap();
                received.push(buf[..len].to_vec());
            }
            received
        });

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(move |ctx| async move {
                ctx.send_pdata(pdata).await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_ack(&mut ctx).await;
                let received = receiver.join().unwrap();
                assert_eq!(received, expected);
            });
    }

    /// Scenario: Send encounters EMSGSIZE versus a normal transport connection failure.
    /// Guarantees: EMSGSIZE produces a permanent Refused NACK without resetting the cached socket and records a local
    /// `outcome=failure,error.type=encoding` attempt, whereas other errors emit retryable NACK, reset transports, and
    /// record `error.type=transport`.
    #[tokio::test]
    async fn send_failure_emsgsize_emits_permanent_nack_without_reset() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let mut exporter = exporter(Protocol::Tcp(TcpConfig {
            endpoint: endpoint.to_string(),
            framing: TcpFraming::Newline,
        }));
        exporter.transports.tcp = Some(TcpStream::connect(endpoint).await.unwrap());
        let (pipeline, _registry) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        exporter.metrics = SyslogCefExporterMetrics::register(&pipeline);

        let attempt_emsgsize = exporter.metrics.boundary.attempt(SignalType::Logs);
        let nack_perm = exporter.record_send_failure_nack(
            attempt_emsgsize,
            &sample_emsgsize_error(),
            syslog_pdata(&[b"<13>oversized"]),
        );
        assert!(nack_perm.permanent);
        assert_eq!(nack_perm.cause, NackCause::Refused);
        assert!(exporter.transports.tcp.is_some());

        let attempt_reset = exporter.metrics.boundary.attempt(SignalType::Logs);
        let nack_retry = exporter.record_send_failure_nack(
            attempt_reset,
            &io::Error::new(io::ErrorKind::ConnectionReset, "reset"),
            syslog_pdata(&[b"<13>reset"]),
        );
        assert!(!nack_retry.permanent);
        assert_eq!(nack_retry.cause, NackCause::Unspecified);
        assert!(exporter.transports.tcp.is_none());

        let snapshots = exporter.metrics.terminal_snapshots();
        for error_type in ["encoding", "transport"] {
            assert!(
                snapshots.iter().any(|s| {
                    s.descriptor().name == "exporter.attempted"
                        && s.measurement_attribute_value("outcome") == Some("failure")
                        && s.measurement_attribute_value("error.type") == Some(error_type)
                }),
                "missing failure {error_type}"
            );
        }
        assert!(!snapshots.iter().any(|s| {
            s.descriptor().name == "exporter.attempted"
                && s.measurement_attribute_value("outcome") == Some("refused")
        }));
    }

    /// Scenario: Batch contains a valid message followed by one exceeding the OS Unix datagram limit.
    /// Guarantees: Whole batch is permanently NACKed before any datagram is sent.
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    #[test]
    fn unix_datagram_rejects_oversized_batch_before_first_send() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("syslog.sock");
        let receiver_sock = std::os::unix::net::UnixDatagram::bind(&socket_path).unwrap();
        receiver_sock.set_nonblocking(true).unwrap();

        let probe_exporter = exporter(Protocol::UnixDatagram(UnixDatagramConfig {
            path: socket_path.clone(),
        }));
        let limit = probe_exporter
            .transports
            .effective_unix_datagram_limit()
            .expect("BSD/macOS Unix datagram limit should be known");
        assert!(limit < MAX_MESSAGE_SIZE);

        let oversized = vec![b'x'; limit + 1];
        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"unix_datagram": {"path": &socket_path}}}),
        )
        .unwrap();

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(move |ctx| async move {
                let pdata = syslog_pdata(&[b"<13>valid_first", &oversized]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    1,
                );
                ctx.send_pdata(pdata).await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_nack(
                    &mut ctx,
                    true,
                    "exceeds socket send limit",
                    NackCause::Refused,
                )
                .await;
                let mut buf = [0u8; 128];
                let err = receiver_sock.recv(&mut buf).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
            });
    }

    /// Scenario: Unix stream destination uses newline framing for two original messages.
    /// Guarantees: A reused Unix stream connection carries exact message bytes plus one delimiter each.
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_stream_newline_sends_original_messages() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("syslog.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let receiver = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let _ = stream.read_to_end(&mut bytes).await.unwrap();
            bytes
        });
        let mut exporter = exporter(Protocol::UnixStream(UnixStreamConfig {
            path: socket_path,
            framing: StreamFraming::Newline,
        }));
        exporter.send_message(b"<13>first").await.unwrap();
        exporter.send_message(b"CEF:0|second").await.unwrap();
        drop(exporter);
        let bytes = timeout(Duration::from_secs(10), receiver)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"<13>first\nCEF:0|second\n");
    }

    /// Scenario: Unix stream destination selects RFC 6587 octet-counted framing.
    /// Guarantees: Length prefixes match original message byte lengths exactly, preserving embedded newlines.
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_stream_octet_counting_sends_length_prefix() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("syslog.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let receiver = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let _ = stream.read_to_end(&mut bytes).await.unwrap();
            bytes
        });
        let mut exporter = exporter(Protocol::UnixStream(UnixStreamConfig {
            path: socket_path,
            framing: StreamFraming::OctetCounting,
        }));
        exporter.send_message(b"a\nb").await.unwrap();
        drop(exporter);
        let bytes = timeout(Duration::from_secs(10), receiver)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"3 a\nb");
    }

    /// Scenario: Batch contains a valid message and one incompatible with newline framing over unix_stream.
    /// Guarantees: Batch-wide pre-validation permanently NACKs without connecting to the Unix stream listener.
    #[cfg(unix)]
    #[test]
    fn unix_stream_rejects_invalid_batch_before_send() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("syslog.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"unix_stream": {"path": &socket_path, "framing": "newline"}}}),
        )
        .unwrap();

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(|ctx| async move {
                let pdata = syslog_pdata(&[b"<13>valid_msg", b"invalid\nmsg"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    1,
                );
                ctx.send_pdata(pdata).await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_nack(
                    &mut ctx,
                    true,
                    "newline framing cannot preserve a message containing LF",
                    NackCause::Refused,
                )
                .await;
            });

        let err = listener.accept().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    }

    /// Scenario: Exporter exports a multi-message syslog batch over Unix stream socket.
    /// Guarantees: Both framed messages are delivered on one stream and the batch is ACKed.
    #[cfg(unix)]
    #[test]
    fn unix_stream_export_acks_batch() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("syslog.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"unix_stream": {"path": &socket_path}}}),
        )
        .unwrap();

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(|ctx| async move {
                let pdata = syslog_pdata(&[b"<13>first", b"CEF:0|second"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    1,
                );
                ctx.send_pdata(pdata).await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_ack(&mut ctx).await;
                let (mut conn, _) = listener.accept().unwrap();
                conn.set_nonblocking(true).unwrap();
                let mut bytes = Vec::new();
                let _ = io::Read::read_to_end(&mut conn, &mut bytes).unwrap();
                assert_eq!(bytes, b"<13>first\nCEF:0|second\n");
            });
    }

    /// Scenario: Unix domain stream path does not exist.
    /// Guarantees: Exporter emits a retryable NACK with transport failure context.
    #[cfg(unix)]
    #[test]
    fn unix_stream_missing_socket_nacks_retryable() {
        let dir = tempfile::TempDir::new().unwrap();
        let missing_path = dir.path().join("missing.sock");
        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"unix_stream": {"path": missing_path}}}),
        )
        .unwrap();

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(|ctx| async move {
                let pdata = syslog_pdata(&[b"<13>msg1"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    1,
                );
                ctx.send_pdata(pdata).await.unwrap();
                ctx.send_shutdown(StdInstant::now() + Duration::from_secs(5), "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                assert_nack(
                    &mut ctx,
                    false,
                    "syslog transport send failed",
                    NackCause::Unspecified,
                )
                .await;
            });
    }

    #[cfg(unix)]
    fn accept_unix_within(
        listener: &std::os::unix::net::UnixListener,
        stop: &std::sync::atomic::AtomicBool,
        wait: Duration,
    ) -> std::os::unix::net::UnixStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = StdInstant::now() + wait;
        loop {
            assert!(
                !stop.load(std::sync::atomic::Ordering::Acquire),
                "receiver stopped before accepting connection"
            );
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(wait)).unwrap();
                    return stream;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        StdInstant::now() < deadline,
                        "timed out waiting for Unix stream connection"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("Unix stream accept failed: {err}"),
            }
        }
    }

    #[cfg(unix)]
    struct ReceiverGuard<T> {
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<T>>,
    }

    #[cfg(unix)]
    impl<T> ReceiverGuard<T> {
        fn join(mut self) -> T {
            self.handle
                .take()
                .expect("receiver handle present")
                .join()
                .unwrap()
        }
    }

    #[cfg(unix)]
    impl<T> Drop for ReceiverGuard<T> {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Scenario: Local syslog daemon restarts, closes the accepted stream, and replaces the socket file.
    /// Guarantees: Failed write resets the cached Unix stream so the next batch reconnects cleanly and succeeds.
    #[cfg(unix)]
    #[test]
    fn unix_stream_reconnects_after_socket_replacement() {
        const WAIT: Duration = Duration::from_secs(5);
        let dir = tempfile::TempDir::new().unwrap();
        let socket_path = dir.path().join("syslog.sock");
        let listener1 = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();

        let exporter = create_exporter_from_factory(
            &SYSLOG_CEF_EXPORTER,
            json!({"protocol": {"unix_stream": {"path": &socket_path}}}),
        )
        .unwrap();

        let (replaced_tx, replaced_rx) = tokio::sync::oneshot::channel();
        let (received_after_tx, received_after_rx) = tokio::sync::oneshot::channel();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let receiver_path = socket_path.clone();
        let receiver = ReceiverGuard {
            stop,
            handle: Some(std::thread::spawn(move || {
                use io::BufRead;
                let conn1 = accept_unix_within(&listener1, &thread_stop, WAIT);
                let mut reader1 = io::BufReader::new(conn1);
                let mut first = String::new();
                let _ = reader1.read_line(&mut first).unwrap();

                // Simulate daemon restart: close active connection and replace the socket file.
                let conn1 = reader1.into_inner();
                let _ = conn1.shutdown(std::net::Shutdown::Both);
                drop(conn1);
                drop(listener1);
                std::fs::remove_file(&receiver_path).unwrap();
                let listener2 = std::os::unix::net::UnixListener::bind(&receiver_path).unwrap();
                let _ = replaced_tx.send(());

                let conn2 = accept_unix_within(&listener2, &thread_stop, WAIT);
                let mut reader2 = io::BufReader::new(conn2);
                let mut second = String::new();
                let _ = reader2.read_line(&mut second).unwrap();
                let _ = received_after_tx.send(());
                (first.into_bytes(), second.into_bytes())
            })),
        };

        TestRuntime::new()
            .set_exporter(exporter)
            .run_test(move |ctx| async move {
                let batch1 = syslog_pdata(&[b"<13>before_restart"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::new_with(1, 1).into(),
                    1,
                );
                ctx.send_pdata(batch1).await.unwrap();
                timeout(WAIT, replaced_rx)
                    .await
                    .expect("timed out waiting for socket replacement")
                    .unwrap();

                // Second batch fails writing to the closed stream (NACKed and resets cached stream).
                let batch2 = syslog_pdata(&[b"<13>during_restart"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::new_with(2, 2).into(),
                    1,
                );
                ctx.send_pdata(batch2).await.unwrap();

                // Third batch reconnects to the replacement listener and delivers.
                let batch3 = syslog_pdata(&[b"<13>after_restart"]).test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::new_with(3, 3).into(),
                    1,
                );
                ctx.send_pdata(batch3).await.unwrap();
                timeout(WAIT, received_after_rx)
                    .await
                    .expect("timed out waiting for reconnected delivery")
                    .unwrap();
                ctx.send_shutdown(StdInstant::now() + WAIT, "test complete")
                    .await
                    .unwrap();
            })
            .run_validation(move |mut ctx, result| async move {
                result.unwrap();
                let mut rx = ctx.take_pipeline_completion_receiver().unwrap();
                let c1 = timeout(WAIT, rx.recv()).await.unwrap().unwrap();
                assert!(matches!(c1, PipelineCompletionMsg::DeliverAck { .. }));

                let c2 = timeout(WAIT, rx.recv()).await.unwrap().unwrap();
                assert!(matches!(
                    c2,
                    PipelineCompletionMsg::DeliverNack { nack } if !nack.permanent
                ));

                let c3 = timeout(WAIT, rx.recv()).await.unwrap().unwrap();
                assert!(matches!(c3, PipelineCompletionMsg::DeliverAck { .. }));

                let (first, second) = receiver.join();
                assert_eq!(first, b"<13>before_restart\n");
                assert_eq!(second, b"<13>after_restart\n");
            });
    }
}
