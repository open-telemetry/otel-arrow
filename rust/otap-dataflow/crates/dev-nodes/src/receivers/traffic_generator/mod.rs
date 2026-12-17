// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! A traffic generator receiver.
//! Note: This receiver will be replaced in the future with a more sophisticated implementation.
//!

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = TRAFFIC_GENERATOR_RECEIVER_URN,
    target = "otel.receiver.traffic_generator",
);

use crate::receivers::traffic_generator::config::Config;
use async_trait::async_trait;
use linkme::distributed_slice;
use metrics::{
    AttemptKind, RunTerminationOutcome, SmoothRunTerminationAttributes, SmoothSendAttributes,
    TrafficGeneratorMetrics,
};
use otel_arrow_dfe_channel::error::{RecvError, SendError};
use otel_arrow_dfe_config::context::transport_headers::ValueKind;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_config::{ContextEntryName, error::Error as ConfigError};
use otel_arrow_dfe_engine::MessageSourceLocalEffectHandlerExtension;
use otel_arrow_dfe_engine::config::ReceiverConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::control::CallData;
use otel_arrow_dfe_engine::error::{Error, ReceiverErrorKind, TypedError};
use otel_arrow_dfe_engine::local::receiver as local;
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::pdata_context::{
    ConfigNodeContextDeclaration, ContextDeclaration, ContextDeclarationProvider, EditEntry,
    EditValue, Metadata, NodeContextDeclarations, ProductionBinding,
};
use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_engine::{
    Interests, ProducerEffectHandlerExtension, ReceiverFactory, control::NodeControlMsg,
};
use otel_arrow_dfe_otap::OTAP_RECEIVER_FACTORIES;
use otel_arrow_dfe_otap::pdata::OtapPdata;
use otel_arrow_dfe_pdata_codec::OtapPayload;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant as StdInstant;
use tokio::time::{Duration, Interval, MissedTickBehavior, interval};

use self::file_replay::FileReplay;
use self::producer::{GenerateError, TrafficProducer};

pub mod attributes;

#[cfg(test)]
mod compression_ratio_tests;
/// allows the user to configure their traffic generator receiver
pub mod config;
/// provides synthetic data for generated signals
pub mod fake_data;
/// Replays requests recorded by the OpenTelemetry Collector file exporter
mod file_replay;
/// traffic generator metrics implementation
pub mod metrics;
/// Signal generation abstractions
pub mod producer;
/// generates signals based on OTel semantic conventions registry
pub mod semconv_signal;
/// Synthetic hardcoded signal generators for lightweight load testing
pub mod synthetic_signal;

/// The URN for the traffic generator receiver.
pub const TRAFFIC_GENERATOR_RECEIVER_URN: &str = "urn:otel:receiver:traffic_generator";

const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// A Receiver that generates fake OTAP data for testing purposes.
pub struct TrafficGeneratorReceiver {
    /// Configuration for the traffic generator
    config: Config,

    /// Metrics for the traffic generator
    metrics: TrafficGeneratorMetrics,

    /// Successfully admitted batches still waiting for Ack/Nack completion.
    pending_completions: u64,

    /// Forms the context attached to generated payloads.
    production: ProductionBinding,

    /// Configured transport headers, resolved against `production`.
    produced_headers: Vec<ProducedHeader>,
}

/// One configured transport header, resolved to its production entry.
struct ProducedHeader {
    entry: EditEntry,
    kind: ValueKind,
    bytes: Box<[u8]>,
}

fn smooth_batch_interval(run_len: usize) -> Option<Duration> {
    if run_len == 0 {
        return None;
    }

    let run_len = run_len as u128;
    let nanos = NANOS_PER_SECOND.div_ceil(run_len);
    u64::try_from(nanos).ok().map(Duration::from_nanos)
}

fn duration_secs(duration: Duration) -> f64 {
    duration.as_secs_f64()
}

fn elapsed_secs(start: StdInstant) -> f64 {
    duration_secs(start.elapsed())
}

/// Declares the traffic generator as a local receiver factory
///
/// Unsafe code is temporarily used here to allow the use of `distributed_slice` macro
/// This macro is part of the `linkme` crate which is considered safe and well maintained.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Receiver)]
#[distributed_slice(OTAP_RECEIVER_FACTORIES)]
pub static TRAFFIC_GENERATOR_RECEIVER: ReceiverFactory<OtapPdata> = ReceiverFactory {
    name: TRAFFIC_GENERATOR_RECEIVER_URN,
    create:
        |pipeline: PipelineContext,
         node: NodeId,
         node_config: Arc<NodeUserConfig>,
         receiver_config: &ReceiverConfig,
         _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities| {
            Ok(ReceiverWrapper::local(
                TrafficGeneratorReceiver::from_config(pipeline, &node_config.config)?,
                node,
                node_config,
                receiver_config,
            ))
        },
    work_coordinators: None,
    context_declarations: Some(ContextDeclarationProvider::from_typed_config::<Config>()),
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
    validate_config,
};

/// Validates the Traffic Generator receiver configuration at config load time.
///
/// Runs before any node is started (initial load and live reconfigure), so bad
/// configuration is rejected fast and attributed to the offending node rather
/// than surfacing as an opaque client error at startup.
fn validate_config(config: &Value) -> Result<(), otel_arrow_dfe_config::error::Error> {
    let _ = validate_config_impl(config)?;
    Ok(())
}

fn validate_config_impl(config: &Value) -> Result<Config, otel_arrow_dfe_config::error::Error> {
    let config: Config = serde_json::from_value(config.clone()).map_err(|err| {
        otel_arrow_dfe_config::error::Error::InvalidUserConfig {
            error: err.to_string(),
        }
    })?;

    config.validate()?;
    Ok(config)
}

impl TrafficGeneratorReceiver {
    /// creates a new TrafficGeneratorReceiver
    pub fn new(pipeline_ctx: PipelineContext, config: Config) -> Result<Self, ConfigError> {
        let production = pipeline_ctx
            .node_bindings()
            .and_then(|bindings| bindings.production().cloned())
            .ok_or_else(|| ConfigError::InvalidUserConfig {
                error: "traffic generator has no compiled context production binding".to_owned(),
            })?;
        let produced_headers =
            resolve_headers(&production, config.transport_headers()).map_err(|error| {
                ConfigError::InvalidUserConfig {
                    error: format!("traffic generator transport headers: {error}"),
                }
            })?;
        let metrics = TrafficGeneratorMetrics::register(&pipeline_ctx);
        Ok(Self {
            config,
            metrics,
            pending_completions: 0,
            production,
            produced_headers,
        })
    }

    /// Creates a new traffic generator from a configuration object
    pub fn from_config(
        pipeline_ctx: PipelineContext,
        config: &Value,
    ) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let config = validate_config_impl(config)?;
        config.validate_context_declarations(&pipeline_ctx)?;
        TrafficGeneratorReceiver::new(pipeline_ctx, config)
    }

    async fn run_smooth(
        mut self: Box<Self>,
        mut ctrl_msg_recv: local::ControlChannel<OtapPdata>,
        handler: &local::EffectHandler<OtapPdata>,
        mut producer: TrafficProducer,
        mut run_ticker: Interval,
        mut batch_ticker: Interval,
    ) -> Result<TerminalState, Error> {
        let mut run_produced: u64 = 0;
        let mut next_pdata: Option<OtapPdata> = None;
        let enable_ack_nack = self.config.enable_ack_nack();

        loop {
            producer.record_production(run_produced);
            run_produced = 0;

            let Ok(Some(mut current_run)) = producer.next_run() else {
                return wait_for_terminal(
                    ctrl_msg_recv,
                    handler,
                    enable_ack_nack,
                    &mut self.pending_completions,
                    &mut self.metrics,
                )
                .await;
            };

            self.metrics.other.smooth_runs_started.add(1);
            let mut run_completed = false;

            loop {
                tokio::select! {
                    biased;

                    msg = ctrl_msg_recv.recv() => {
                        if let Some(terminal) = handle_control_msg(
                            msg,
                            &mut ctrl_msg_recv,
                            handler,
                            enable_ack_nack,
                            &mut self.pending_completions,
                            &mut self.metrics,
                        ).await? {
                            return Ok(terminal);
                        }
                    }

                    _ = run_ticker.tick() => {
                        let remaining_batches = current_run.len() + usize::from(next_pdata.is_some());
                        let remaining_items = current_run.remaining_signal_count()
                            + next_pdata.as_mut().map_or(0, |pdata| pdata.num_items() as u64);
                        if remaining_batches > 0 {
                            self.metrics
                                .other
                                .smooth_schedule_deadline_misses
                                .add(1);
                            self.metrics
                                .smooth_run_terminations
                                .with(SmoothRunTerminationAttributes {
                                    outcome: RunTerminationOutcome::Late,
                                })
                                .terminations
                                .add(1);
                            self.metrics
                                .other
                                .smooth_late_remaining_batches
                                .record(remaining_batches as f64);
                            self.metrics
                                .other
                                .smooth_late_remaining_items
                                .record(remaining_items as f64);
                            otel_warn!(
                                "traffic_generator.smooth_run_behind",
                                message = "Data generator is falling behind and didn't finish the current run. For highest possible throughput, use production_mode: open",
                                remaining=remaining_batches,
                                remaining_items,
                            );
                        } else if !run_completed {
                            self.metrics
                                .smooth_run_terminations
                                .with(SmoothRunTerminationAttributes {
                                    outcome: RunTerminationOutcome::OnTime,
                                })
                                .terminations
                                .add(1);
                            run_completed = true;
                        }

                        if next_pdata.is_some() {
                            continue;
                        }

                        break;
                    }

                    scheduled = batch_ticker.tick() => {
                        let tick_lateness = tokio::time::Instant::now()
                            .saturating_duration_since(scheduled);
                        self.metrics
                            .other
                            .smooth_batch_tick_lateness_duration_s
                            .record(duration_secs(tick_lateness));

                        let (channel_result, attempt_kind) = match next_pdata.take() {
                            Some(pdata) => {
                                let send_start = StdInstant::now();
                                let result = self.export_pdata(handler, pdata)?;
                                self.metrics
                                    .other
                                    .smooth_payload_send_duration_s
                                    .record(elapsed_secs(send_start));
                                (result, AttemptKind::Retry)
                            }
                            None => {
                                let generate_start = StdInstant::now();
                                let payload = current_run.next();

                                let Some(payload) = payload else {
                                    if !run_completed {
                                        self.metrics
                                            .smooth_run_terminations
                                            .with(SmoothRunTerminationAttributes {
                                                outcome: RunTerminationOutcome::OnTime,
                                            })
                                            .terminations
                                            .add(1);
                                        run_completed = true;
                                    }
                                    continue;
                                };
                                self.metrics
                                    .other
                                    .smooth_payload_generate_duration_s
                                    .record(elapsed_secs(generate_start));

                                let send_start = StdInstant::now();
                                let result = self.handle_payload(handler, payload)?;
                                self.metrics
                                    .other
                                    .smooth_payload_send_duration_s
                                    .record(elapsed_secs(send_start));
                                (result, AttemptKind::Initial)
                            }
                        };

                        match channel_result {
                            Ok(count) => {
                                self.metrics
                                    .smooth_send
                                    .with(SmoothSendAttributes {
                                        attempt: attempt_kind,
                                        outcome: otel_arrow_dfe_telemetry::common_attributes::Outcome::Success,
                                    })
                                    .attempts
                                    .add(1);
                                run_produced += count;
                            }
                            Err(pdata) => {
                                self.metrics
                                    .smooth_send
                                    .with(SmoothSendAttributes {
                                        attempt: attempt_kind,
                                        outcome: otel_arrow_dfe_telemetry::common_attributes::Outcome::Refused,
                                    })
                                    .attempts
                                    .add(1);
                                next_pdata = Some(pdata);
                            }
                        }
                    }
                }
            }
        }
    }

    async fn run_open(
        mut self: Box<Self>,
        mut ctrl_msg_recv: local::ControlChannel<OtapPdata>,
        handler: &local::EffectHandler<OtapPdata>,
        mut producer: TrafficProducer,
        mut run_ticker: Interval,
    ) -> Result<TerminalState, Error> {
        let mut run_produced: u64 = 0;
        let enable_ack_nack = self.config.enable_ack_nack();
        'start: loop {
            producer.record_production(run_produced);
            run_produced = 0;

            let Ok(Some(mut current_run)) = producer.next_run() else {
                return wait_for_terminal(
                    ctrl_msg_recv,
                    handler,
                    enable_ack_nack,
                    &mut self.pending_completions,
                    &mut self.metrics,
                )
                .await;
            };

            // First phase is the open export phase where we pump data as fast as
            // possible one chunk at a time while checking for control messages
            // in between.
            let mut next_pdata: Option<OtapPdata> = None;
            loop {
                // In the first select statement, we try to drain the entire run
                tokio::select! {
                    biased;

                    msg = ctrl_msg_recv.recv() => {
                        if let Some(terminal) = handle_control_msg(
                            msg,
                            &mut ctrl_msg_recv,
                            handler,
                            enable_ack_nack,
                            &mut self.pending_completions,
                            &mut self.metrics,
                        ).await? {
                            return Ok(terminal);
                        }
                    }

                    _ = run_ticker.tick() => {
                        otel_debug!(
                            "traffic_generator.open_run_behind",
                            message = "Data generator is falling behind and didn't finish the current run.",
                            remaining=current_run.len(),
                        );

                        continue 'start;
                    }

                    _ = std::future::ready(()) => {
                        let channel_result = match next_pdata.take() {
                            Some(pdata) => {
                                self.export_pdata(handler, pdata)?
                            }
                            None => {
                                let Some(payload) = current_run.next() else {
                                    break;
                                };

                               self.handle_payload(handler, payload)?
                            }
                        };

                        match channel_result {
                            Ok(count) => {
                                run_produced += count;
                            }
                            Err(pdata) => {
                                next_pdata = Some(pdata);
                                tokio::task::yield_now().await;
                            }
                        }
                    }
                }
            }

            loop {
                // The second phase starts once we exhaust a traffic run. At this point
                // we only process control messages while we wait for a tick at which point
                // we start the next run.
                tokio::select! {
                    biased;

                    msg = ctrl_msg_recv.recv() => {
                        if let Some(terminal) = handle_control_msg(
                            msg,
                            &mut ctrl_msg_recv,
                            handler,
                            enable_ack_nack,
                            &mut self.pending_completions,
                            &mut self.metrics,
                        ).await? {
                            return Ok(terminal);
                        }
                    }

                    _ = run_ticker.tick() => {
                        continue 'start;
                    }
                }
            }
        }
    }

    // There are two failure modes here
    fn handle_payload(
        &mut self,
        handler: &local::EffectHandler<OtapPdata>,
        payload: Result<OtapPayload, GenerateError>,
    ) -> Result<Result<u64, OtapPdata>, Error> {
        let payload = match payload {
            Ok(payload) => payload,
            Err(e) => {
                return Err(Error::ReceiverError {
                    receiver: handler.receiver_id(),
                    kind: ReceiverErrorKind::Other,
                    error: format!("Failed to generate data: {}", e),
                    source_detail: String::new(),
                });
            }
        };

        let context = self.build_context().map_err(|error| Error::ReceiverError {
            receiver: handler.receiver_id(),
            kind: ReceiverErrorKind::Other,
            error: format!("Failed to form context: {error}"),
            source_detail: String::new(),
        })?;
        let mut pdata = OtapPdata::new(context.into(), payload);
        if self.config.enable_ack_nack() {
            handler.subscribe_to(
                Interests::ACKS | Interests::NACKS,
                CallData::default(),
                &mut pdata,
            );
        }

        self.export_pdata(handler, pdata)
    }

    fn export_pdata(
        &mut self,
        handler: &local::EffectHandler<OtapPdata>,
        mut pdata: OtapPdata,
    ) -> Result<Result<u64, OtapPdata>, Error> {
        let count = pdata.num_items() as u64;

        match handler.try_send_message_with_source_node(pdata) {
            Ok(()) => {
                self.count_pending_completion();
                Ok(Ok(count))
            }
            Err(e) => {
                let TypedError::ChannelSendError(SendError::Full(pdata)) = e else {
                    return Err(Error::ReceiverError {
                        receiver: handler.receiver_id(),
                        kind: ReceiverErrorKind::Other,
                        error: format!("Failed to generate data: {}", e),
                        source_detail: String::new(),
                    });
                };

                Ok(Err(pdata))
            }
        }
    }

    /// Counts a batch that the output channel accepted as awaiting its Ack or Nack.
    fn count_pending_completion(&mut self) {
        if !self.config.enable_ack_nack() {
            return;
        }
        self.pending_completions = self.pending_completions.saturating_add(1);
        self.metrics
            .other
            .completion_pending
            .set(self.pending_completions);
    }
}

/// Resolves the user-configured transport headers against the production
/// binding. Called once, when the receiver is created.
///
/// Keys with `Some(value)` produce fixed header values.
/// Keys with `None` produce a random value, chosen here once: a 16-char
/// random printable string for text headers, or 16 raw random bytes
/// for binary headers (keys ending in `-bin`).
fn resolve_headers(
    production: &ProductionBinding,
    config_headers: &HashMap<ContextEntryName, Option<String>>,
) -> Result<Vec<ProducedHeader>, String> {
    let mut resolved = Vec::with_capacity(config_headers.len());
    for (name, value) in config_headers {
        let entry = production.entry(name).map_err(|error| error.to_string())?;
        // Infer the value kind from the key name, matching the convention
        // used by the header capture policy: keys ending in `-bin` are
        // treated as binary (the gRPC binary metadata convention).
        let (kind, bytes) = if name.as_str().ends_with("-bin") {
            let bytes = match value {
                Some(v) => v.as_bytes().to_vec(),
                None => {
                    let mut buf = [0u8; 16];
                    rand::RngExt::fill(&mut rand::rng(), &mut buf);
                    buf.to_vec()
                }
            };
            (ValueKind::Binary, bytes)
        } else {
            let bytes = match value {
                Some(v) => v.as_bytes().to_vec(),
                None => {
                    // Generate bytes in ASCII printable range (space..tilde)
                    let mut rng = rand::rng();
                    (0..16)
                        .map(|_| rand::RngExt::random_range(&mut rng, 32u8..127))
                        .collect()
                }
            };
            (ValueKind::Text, bytes)
        };
        resolved.push(ProducedHeader {
            entry,
            kind,
            bytes: bytes.into_boxed_slice(),
        });
    }
    Ok(resolved)
}

impl TrafficGeneratorReceiver {
    /// Forms the context attached to one generated payload. Called per
    /// payload so composite randomness members get a fresh value each time.
    fn build_context(&self) -> Result<Metadata, String> {
        self.production
            .form(self.produced_headers.iter().map(|header| EditValue {
                entry: &header.entry,
                kind: header.kind,
                bytes: header.bytes.clone(),
            }))
            .map_err(|error| error.to_string())
    }
}

/// Waits for a terminal control message after the producer has finished.
///
/// This is used when `max_signal_count` has been reached and the receiver has
/// no more data to produce, but must remain alive for graceful shutdown.
async fn wait_for_terminal(
    mut ctrl_msg_recv: local::ControlChannel<OtapPdata>,
    handler: &local::EffectHandler<OtapPdata>,
    enable_ack_nack: bool,
    pending_completions: &mut u64,
    metrics: &mut TrafficGeneratorMetrics,
) -> Result<TerminalState, Error> {
    loop {
        let msg = ctrl_msg_recv.recv().await;
        if let Some(terminal) = handle_control_msg(
            msg,
            &mut ctrl_msg_recv,
            handler,
            enable_ack_nack,
            pending_completions,
            metrics,
        )
        .await?
        {
            return Ok(terminal);
        }
    }
}

fn record_completion(
    _is_ack: bool,
    pending_completions: &mut u64,
    metrics: &mut TrafficGeneratorMetrics,
) {
    // Note: per-message ack/nack outcome tracking is handled by the engine's
    // `node.output.messages` channel metric set, so we only track the pending
    // gauge here.
    *pending_completions = pending_completions.saturating_sub(1);
    metrics.other.completion_pending.set(*pending_completions);
}

async fn drain_pending_completions(
    ctrl_msg_recv: &mut local::ControlChannel<OtapPdata>,
    effect_handler: &local::EffectHandler<OtapPdata>,
    deadline: StdInstant,
    pending_completions: &mut u64,
    metrics: &mut TrafficGeneratorMetrics,
) -> Result<TerminalState, Error> {
    while *pending_completions > 0 {
        tokio::select! {
            biased;

            msg = ctrl_msg_recv.recv() => match msg {
                Ok(NodeControlMsg::Ack(_)) => {
                    record_completion(true, pending_completions, metrics);
                }
                Ok(NodeControlMsg::Nack(_)) => {
                    record_completion(false, pending_completions, metrics);
                }
                Ok(NodeControlMsg::CollectTelemetry { mut metrics_reporter }) => {
                    _ = metrics.report(&mut metrics_reporter);
                }
                Ok(NodeControlMsg::Shutdown { deadline, .. }) => {
                    otel_info!("traffic_generator.shutdown");
                    return Ok(TerminalState::new(deadline, metrics.terminal_snapshots()));
                }
                Err(e) => return Err(Error::ChannelRecvError(e)),
                _ => {}
            },

            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                metrics.other.completion_drain_deadline_forced.add(1);
                otel_warn!(
                    "traffic_generator.completion_drain.deadline_reached",
                    pending_batches = *pending_completions,
                    message = "Completion drain deadline reached with unresolved batches"
                );
                break;
            }
        }
    }

    effect_handler.notify_receiver_drained().await?;
    Ok(TerminalState::new(deadline, metrics.terminal_snapshots()))
}

/// Handle a control message received on the control channel.
///
/// Returns `Ok(Some(terminal_state))` when the receiver should exit,
/// `Ok(None)` when it should continue the event loop, or `Err` on a
/// channel error.
async fn handle_control_msg(
    ctrl_msg: Result<NodeControlMsg<OtapPdata>, RecvError>,
    ctrl_msg_recv: &mut local::ControlChannel<OtapPdata>,
    effect_handler: &local::EffectHandler<OtapPdata>,
    enable_ack_nack: bool,
    pending_completions: &mut u64,
    metrics: &mut TrafficGeneratorMetrics,
) -> Result<Option<TerminalState>, Error> {
    match ctrl_msg {
        Ok(NodeControlMsg::CollectTelemetry {
            mut metrics_reporter,
        }) => {
            _ = metrics.report(&mut metrics_reporter);
            Ok(None)
        }
        Ok(NodeControlMsg::DrainIngress { deadline, .. }) => {
            otel_info!("traffic_generator.drain_ingress");
            if enable_ack_nack && *pending_completions > 0 {
                return drain_pending_completions(
                    ctrl_msg_recv,
                    effect_handler,
                    deadline,
                    pending_completions,
                    metrics,
                )
                .await
                .map(Some);
            }
            effect_handler.notify_receiver_drained().await?;
            Ok(Some(TerminalState::new(
                deadline,
                metrics.terminal_snapshots(),
            )))
        }
        Ok(NodeControlMsg::Ack(_)) if enable_ack_nack => {
            record_completion(true, pending_completions, metrics);
            Ok(None)
        }
        Ok(NodeControlMsg::Nack(_)) if enable_ack_nack => {
            record_completion(false, pending_completions, metrics);
            Ok(None)
        }
        Ok(NodeControlMsg::Shutdown { deadline, .. }) => {
            otel_info!("traffic_generator.shutdown");
            Ok(Some(TerminalState::new(
                deadline,
                metrics.terminal_snapshots(),
            )))
        }
        Err(e) => Err(Error::ChannelRecvError(e)),
        _ => Ok(None),
    }
}

/// Implement the Receiver trait for the TrafficGeneratorReceiver
#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for TrafficGeneratorReceiver {
    async fn start(
        mut self: Box<Self>,
        ctrl_msg_recv: local::ControlChannel<OtapPdata>,
        effect_handler: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        // Recorded batches can be neither dropped, resized, nor planned a second ahead, so they do
        // not go through the run loops below. See `run_file_replay` for the details.
        if let config::DataSource::FileReplay(file_replay) = self.config.data_source() {
            let replay = FileReplay::new(file_replay, self.config.get_traffic_config()).map_err(
                |error| Error::ReceiverError {
                    receiver: effect_handler.receiver_id(),
                    kind: ReceiverErrorKind::Configuration,
                    error,
                    source_detail: String::new(),
                },
            )?;
            return self
                .run_file_replay(ctrl_msg_recv, &effect_handler, replay)
                .await;
        }

        let producer =
            TrafficProducer::from_config(&self.config).map_err(|e| Error::ReceiverError {
                receiver: effect_handler.receiver_id(),
                kind: ReceiverErrorKind::Configuration,
                error: format!("Failed to generate producer: {}", e),
                source_detail: String::new(),
            })?;

        let run_len = producer.run_len();

        // We consume one tick here because it's always immediately ready and would
        // make us think we're lagging;
        let mut run_ticker = interval(Duration::from_secs(1));
        run_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        _ = run_ticker.tick().await;

        // When signals_per_second is None (uncapped), always use Open mode
        // regardless of the configured production_mode, since Smooth pacing
        // is meaningless without a target rate.
        let effective_mode = if self
            .config
            .get_traffic_config()
            .signals_per_second
            .is_none()
        {
            config::ProductionMode::Open
        } else {
            self.config.get_traffic_config().production_mode.clone()
        };

        match effective_mode {
            config::ProductionMode::Smooth => {
                if let Some(batch_duration) = smooth_batch_interval(run_len) {
                    self.metrics.other.smooth_run_batches.set(run_len as u64);
                    self.metrics
                        .other
                        .smooth_batch_interval_ns
                        .set(batch_duration.as_nanos() as u64);
                    let mut batch_ticker = interval(batch_duration);
                    batch_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
                    self.run_smooth(
                        ctrl_msg_recv,
                        &effect_handler,
                        producer,
                        run_ticker,
                        batch_ticker,
                    )
                    .await
                } else {
                    otel_warn!(
                        "traffic_generator.smooth_fallback_open",
                        reason = "smooth batch interval is zero"
                    );
                    self.run_open(ctrl_msg_recv, &effect_handler, producer, run_ticker)
                        .await
                }
            }
            config::ProductionMode::Open => {
                self.run_open(ctrl_msg_recv, &effect_handler, producer, run_ticker)
                    .await
            }
        }
    }
}

impl ConfigNodeContextDeclaration for Config {
    fn context_declarations(
        &self,
    ) -> Result<NodeContextDeclarations, otel_arrow_dfe_config::error::Error> {
        let mut entries = self.transport_headers().keys().cloned().collect::<Vec<_>>();
        entries.sort_unstable();
        Ok([ContextDeclaration::Produces {
            entries: entries.into_boxed_slice(),
        }]
        .into_iter()
        .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::config::{DataSource, GenerationStrategy};
    use super::*;

    fn into_otlp(payload: OtapPayload) -> OtlpProtoBytes {
        otel_arrow_dfe_pdata::TryIntoWithOptions::try_into_with_default(payload)
            .expect("OTLP conversion")
    }

    use crate::receivers::traffic_generator::config::{Config, TrafficConfig};
    use otel_arrow_dfe_config::context::transport_headers::ValueKind;
    use otel_arrow_dfe_config::node::NodeUserConfig;
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_engine::pdata_context::ContextDeclaration;
    use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
    use otel_arrow_dfe_engine::testing::{
        context::{captured_headers, materialized_member},
        install_test_context_bindings,
        receiver::{NotSendValidateContext, TestContext, TestRuntime},
        test_node,
    };
    use otel_arrow_dfe_otap::OTAP_PIPELINE_FACTORY;
    use otel_arrow_dfe_pdata::OtlpProtoBytes;
    use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
    use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::LogsData;
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::MetricsData;
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::metric::Data;
    use otel_arrow_dfe_pdata::proto::opentelemetry::trace::v1::TracesData;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use prost::Message;
    use std::future::Future;
    use std::pin::Pin;
    use tokio::time::{Duration, sleep};

    use std::collections::HashSet;
    use weaver_forge::v1::registry::ResolvedRegistry;

    use serde_json::json;

    const RESOURCE_COUNT: usize = 1;
    const SCOPE_COUNT: usize = 1;
    const MESSAGE_COUNT: usize = 1;
    const RUN_TILL_SHUTDOWN: u64 = 999;
    const MESSAGE_PER_SECOND: usize = 3;
    const MAX_SIGNALS: u64 = 3;
    const MAX_BATCH: usize = 30;

    fn context_name(raw: &str) -> ContextEntryName {
        ContextEntryName::try_from(raw).expect("valid test context entry name")
    }

    /// Compiles the generator's context bindings into `pipeline_ctx`, as the
    /// engine does, then constructs the receiver.
    pub(super) fn traffic_receiver(
        mut pipeline_ctx: PipelineContext,
        config: Config,
    ) -> TrafficGeneratorReceiver {
        let mut node_config = NodeUserConfig::new_receiver_config(TRAFFIC_GENERATOR_RECEIVER_URN);
        node_config.config = serde_json::to_value(&config).expect("serializable config");
        let pipeline_config = serde_json::from_value(json!({
            "nodes": { "traffic_generator": &node_config }
        }))
        .expect("test pipeline configuration");
        install_test_context_bindings(&mut pipeline_ctx, &OTAP_PIPELINE_FACTORY, pipeline_config)
            .expect("context bindings compile");
        traffic_receiver_for(pipeline_ctx, config)
    }

    /// Constructs the receiver as node `traffic_generator` from a
    /// `pipeline_ctx` that already holds compiled context bindings.
    fn traffic_receiver_for(
        pipeline_ctx: PipelineContext,
        config: Config,
    ) -> TrafficGeneratorReceiver {
        let node_config = NodeUserConfig::new_receiver_config(TRAFFIC_GENERATOR_RECEIVER_URN);
        let pipeline_ctx = pipeline_ctx.with_node_context(
            "traffic_generator".into(),
            node_config.r#type.clone(),
            node_config.kind(),
            HashMap::new(),
        );
        TrafficGeneratorReceiver::new(pipeline_ctx, config)
            .expect("valid traffic generator configuration")
    }

    /// Scenario: Ack/Nack tracking is enabled, one generated batch remains
    /// unresolved when receiver-first shutdown begins, and its Ack arrives later.
    /// Guarantees: DrainIngress keeps the receiver alive until the Ack resolves
    /// the pending batch, then reports the receiver as drained.
    #[test]
    fn test_drain_ingress_waits_for_pending_ack() {
        let test_runtime = TestRuntime::new();
        let registry_path = config::vendored_registry_path();
        let traffic_config = TrafficConfig::new(None, Some(1), 1, 0, 0, 1);
        let config = Config::new(traffic_config, registry_path)
            .with_data_source(DataSource::Synthetic)
            .with_generation_strategy(GenerationStrategy::PreGenerated)
            .with_ack_nack(true);

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let receiver = ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node("traffic_generator_ack_drain"),
            node_config,
            test_runtime.config(),
        );

        let scenario = |ctx: TestContext<OtapPdata>| async move {
            sleep(Duration::from_millis(50)).await;
            ctx.send_control_msg(NodeControlMsg::DrainIngress {
                deadline: std::time::Instant::now() + Duration::from_secs(2),
                reason: "test completion drain".to_owned(),
            })
            .await
            .expect("Failed to send DrainIngress");
        };

        test_runtime
            .set_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(|mut ctx| async move {
                let pdata = tokio::time::timeout(Duration::from_secs(1), ctx.recv())
                    .await
                    .expect("timed out waiting for generated pdata")
                    .expect("generated pdata channel closed");

                // Send the Ack after DrainIngress. If the receiver reports
                // drained immediately, its control channel closes and this
                // completion cannot be delivered.
                sleep(Duration::from_millis(100)).await;
                ctx.send_control_msg(NodeControlMsg::Ack(
                    otel_arrow_dfe_engine::control::AckMsg::new(pdata),
                ))
                .await
                .expect("receiver must remain alive for the pending Ack");
            });
    }

    #[test]
    fn test_smooth_batch_interval_uses_sub_millisecond_precision() {
        let interval = smooth_batch_interval(2000).expect("interval should exist");

        assert_eq!(interval, Duration::from_micros(500));
    }

    #[test]
    fn test_smooth_batch_interval_does_not_overdrive_run() {
        let interval = smooth_batch_interval(88).expect("interval should exist");

        assert!(interval * 88 >= Duration::from_secs(1));
        assert!(interval * 87 < Duration::from_secs(1));
    }

    /// Convert OtapPdata signal to OtlpProtoMessage for testing purposes.
    fn pdata_to_otlp_message(value: OtapPdata) -> OtlpProtoMessage {
        let otlp_bytes = into_otlp(value.payload().clone());
        match otlp_bytes {
            OtlpProtoBytes::ExportLogsRequest(bytes) => {
                OtlpProtoMessage::Logs(LogsData::decode(bytes.as_ref()).expect("can decode bytes"))
            }
            OtlpProtoBytes::ExportMetricsRequest(bytes) => OtlpProtoMessage::Metrics(
                MetricsData::decode(bytes.as_ref()).expect("can decode bytes"),
            ),
            OtlpProtoBytes::ExportTracesRequest(bytes) => OtlpProtoMessage::Traces(
                TracesData::decode(bytes.as_ref()).expect("can decode bytes"),
            ),
        }
    }

    /// Test closure that simulates a typical receiver scenario.
    fn scenario() -> impl FnOnce(TestContext<OtapPdata>) -> Pin<Box<dyn Future<Output = ()>>> {
        move |ctx| {
            Box::pin(async move {
                // no scenario to run here as scenario is already defined in the configuration
                // wait for the scenario to finish running
                sleep(Duration::from_millis(RUN_TILL_SHUTDOWN)).await;
                // send a Shutdown event to terminate the receiver.
                ctx.send_shutdown(std::time::Instant::now(), "Test")
                    .await
                    .expect("Failed to send Shutdown");
            })
        }
    }

    /// Validation closure that checks the received message and counters (!Send context).
    fn validation_procedure(
        resolved_registry: ResolvedRegistry,
    ) -> impl FnOnce(NotSendValidateContext<OtapPdata>) -> Pin<Box<dyn Future<Output = ()>>> {
        |mut ctx| {
            Box::pin(async move {
                // check that messages have been sent through the effect_handler
                while let Ok(received_signal) = ctx.recv().await {
                    match pdata_to_otlp_message(received_signal) {
                        OtlpProtoMessage::Metrics(metric) => {
                            // loop and check count
                            let resource_count = metric.resource_metrics.len();
                            assert!(resource_count == RESOURCE_COUNT);
                            for resource in metric.resource_metrics.iter() {
                                let scope_count = resource.scope_metrics.len();
                                assert!(scope_count == SCOPE_COUNT);
                                for scope in resource.scope_metrics.iter() {
                                    let metric_count = scope.metrics.len();
                                    assert!(metric_count == MESSAGE_COUNT);
                                    for metric in scope.metrics.iter() {
                                        let metric_definition = resolved_registry
                                            .groups
                                            .iter()
                                            .find(|group| {
                                                group.metric_name == Some(metric.name.clone())
                                            })
                                            .expect("metric not found in registry");
                                        assert_eq!(metric.description, metric_definition.brief);
                                        assert_eq!(
                                            Some(metric.unit.clone()),
                                            metric_definition.unit
                                        );

                                        let keys_metric_definition: HashSet<&str> =
                                            metric_definition
                                                .attributes
                                                .iter()
                                                .map(|attribute| attribute.name.as_str())
                                                .collect();

                                        match metric.data.as_ref().expect("metric has no data") {
                                            Data::Sum(sum) => {
                                                for datapoints in sum.data_points.iter() {
                                                    let keys: HashSet<&str> = datapoints
                                                        .attributes
                                                        .iter()
                                                        .map(|attribute| attribute.key.as_str())
                                                        .collect();

                                                    assert_eq!(keys, keys_metric_definition);
                                                }
                                            }
                                            Data::Gauge(gauge) => {
                                                for datapoints in gauge.data_points.iter() {
                                                    let keys: HashSet<&str> = datapoints
                                                        .attributes
                                                        .iter()
                                                        .map(|attribute| attribute.key.as_str())
                                                        .collect();

                                                    assert_eq!(keys, keys_metric_definition);
                                                }
                                            }
                                            Data::Histogram(histogram) => {
                                                for datapoints in histogram.data_points.iter() {
                                                    let keys: HashSet<&str> = datapoints
                                                        .attributes
                                                        .iter()
                                                        .map(|attribute| attribute.key.as_str())
                                                        .collect();

                                                    assert_eq!(keys, keys_metric_definition);
                                                }
                                            }
                                            _ => unreachable!(),
                                        }
                                    }
                                }
                            }
                        }
                        OtlpProtoMessage::Traces(span) => {
                            let resource_count = span.resource_spans.len();
                            assert!(resource_count == RESOURCE_COUNT);
                            for resource in span.resource_spans.iter() {
                                let scope_count = resource.scope_spans.len();
                                assert!(scope_count == SCOPE_COUNT);
                                for scope in resource.scope_spans.iter() {
                                    let span_count = scope.spans.len();
                                    assert!(span_count == MESSAGE_COUNT);
                                    for span in scope.spans.iter() {
                                        let span_definition = resolved_registry
                                            .groups
                                            .iter()
                                            .find(|group| group.id == span.name)
                                            .expect("span not found in registry");
                                        let keys: HashSet<&str> = span
                                            .attributes
                                            .iter()
                                            .map(|attribute| attribute.key.as_str())
                                            .collect();
                                        let keys_span_definition: HashSet<&str> = span_definition
                                            .attributes
                                            .iter()
                                            .map(|attribute| attribute.name.as_str())
                                            .collect();

                                        assert_eq!(keys, keys_span_definition);

                                        let events: HashSet<&str> = span
                                            .events
                                            .iter()
                                            .map(|event| event.name.as_str())
                                            .collect();

                                        let events_span_definition: HashSet<&str> = span_definition
                                            .events
                                            .iter()
                                            .map(|event_name| event_name.as_str())
                                            .collect();
                                        assert_eq!(events, events_span_definition);
                                    }
                                }
                            }
                        }
                        OtlpProtoMessage::Logs(log) => {
                            let resource_count = log.resource_logs.len();
                            assert!(resource_count == RESOURCE_COUNT);
                            for resource in log.resource_logs.iter() {
                                let scope_count = resource.scope_logs.len();
                                assert!(scope_count == SCOPE_COUNT);
                                for scope in resource.scope_logs.iter() {
                                    let log_record_count = scope.log_records.len();
                                    assert!(log_record_count == MESSAGE_COUNT);
                                    for log_record in scope.log_records.iter() {
                                        let log_record_definition = resolved_registry
                                            .groups
                                            .iter()
                                            .find(|group| {
                                                group.name == Some(log_record.event_name.clone())
                                            })
                                            .expect("metric not found in registry");
                                        let keys: HashSet<&str> = log_record
                                            .attributes
                                            .iter()
                                            .map(|attribute| attribute.key.as_str())
                                            .collect();
                                        let keys_log_record_definition: HashSet<&str> =
                                            log_record_definition
                                                .attributes
                                                .iter()
                                                .map(|attribute| attribute.name.as_str())
                                                .collect();

                                        assert_eq!(keys, keys_log_record_definition);
                                    }
                                }
                            }
                        }
                    }
                }
            })
        }
    }

    #[test]
    fn test_traffic_generator_receiver() {
        let test_runtime = TestRuntime::new();

        let registry_path = config::vendored_registry_path();

        let traffic_config = TrafficConfig::new(Some(MESSAGE_PER_SECOND), None, MAX_BATCH, 1, 1, 1);
        let config = Config::new(traffic_config, registry_path);
        let registry = config
            .get_registry()
            .expect("failed to get registry")
            .expect("registry should be Some for SemanticConventions data source");

        // create our receiver
        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        // create our receiver
        let receiver = ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        // run the test
        test_runtime
            .set_receiver(receiver)
            .run_test(scenario())
            .run_validation(validation_procedure(registry));
    }

    /// Validation closure that checks the received message and counters (!Send context).
    fn validation_procedure_message_rate()
    -> impl FnOnce(NotSendValidateContext<OtapPdata>) -> Pin<Box<dyn Future<Output = ()>>> {
        |mut ctx| {
            Box::pin(async move {
                let mut received_messages = 0;

                while let Ok(received_signal) = ctx.recv().await {
                    match pdata_to_otlp_message(received_signal) {
                        OtlpProtoMessage::Metrics(metric) => {
                            // loop and check count
                            for resource in metric.resource_metrics.iter() {
                                for scope in resource.scope_metrics.iter() {
                                    received_messages += scope.metrics.len();
                                    assert!(scope.metrics.len() <= MAX_BATCH);
                                }
                            }
                        }
                        OtlpProtoMessage::Traces(span) => {
                            for resource in span.resource_spans.iter() {
                                for scope in resource.scope_spans.iter() {
                                    received_messages += scope.spans.len();
                                    assert!(scope.spans.len() <= MAX_BATCH);
                                }
                            }
                        }
                        OtlpProtoMessage::Logs(log) => {
                            for resource in log.resource_logs.iter() {
                                for scope in resource.scope_logs.iter() {
                                    received_messages += scope.log_records.len();
                                    assert!(scope.log_records.len() <= MAX_BATCH);
                                }
                            }
                        }
                    }
                }

                // Allow 1 to 2x (observed)
                assert!(received_messages >= MESSAGE_PER_SECOND);
                assert!(received_messages <= 2 * MESSAGE_PER_SECOND);
            })
        }
    }

    #[test]
    fn test_traffic_generator_receiver_message_rate_only() {
        let test_runtime = TestRuntime::new();

        let registry_path = config::vendored_registry_path();

        let traffic_config = TrafficConfig::new(Some(MESSAGE_PER_SECOND), None, MAX_BATCH, 1, 0, 0);
        let config = Config::new(traffic_config, registry_path);

        // create our receiver
        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        // create our receiver
        let receiver = ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node("fake_receiver"),
            node_config,
            test_runtime.config(),
        );

        // run the test
        test_runtime
            .set_receiver(receiver)
            .run_test(scenario())
            .run_validation(validation_procedure_message_rate());
    }

    /// Validation closure that checks the received message and counters (!Send context).
    fn validation_procedure_max_signal()
    -> impl FnOnce(NotSendValidateContext<OtapPdata>) -> Pin<Box<dyn Future<Output = ()>>> {
        |mut ctx| {
            Box::pin(async move {
                let mut received_messages = 0;

                while let Ok(received_signal) = ctx.recv().await {
                    match pdata_to_otlp_message(received_signal) {
                        OtlpProtoMessage::Metrics(metric) => {
                            // loop and check count
                            for resource in metric.resource_metrics.iter() {
                                for scope in resource.scope_metrics.iter() {
                                    received_messages += scope.metrics.len();
                                    assert!(scope.metrics.len() <= MAX_BATCH);
                                }
                            }
                        }
                        OtlpProtoMessage::Traces(span) => {
                            for resource in span.resource_spans.iter() {
                                for scope in resource.scope_spans.iter() {
                                    received_messages += scope.spans.len();
                                    assert!(scope.spans.len() <= MAX_BATCH);
                                }
                            }
                        }
                        OtlpProtoMessage::Logs(log) => {
                            for resource in log.resource_logs.iter() {
                                for scope in resource.scope_logs.iter() {
                                    received_messages += scope.log_records.len();
                                    assert!(scope.log_records.len() <= MAX_BATCH);
                                }
                            }
                        }
                    }
                }

                assert!(received_messages as u64 == MAX_SIGNALS);
            })
        }
    }
    #[test]
    fn test_traffic_generator_receiver_max_signal_count_only() {
        let test_runtime = TestRuntime::new();
        let registry_path = config::vendored_registry_path();

        let traffic_config = TrafficConfig::new(None, Some(MAX_SIGNALS), MAX_BATCH, 1, 0, 0);
        let config = Config::new(traffic_config, registry_path);

        // create our receiver
        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        // create our receiver
        let receiver = ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node("fake_receiver"),
            node_config,
            test_runtime.config(),
        );

        // run the test
        test_runtime
            .set_receiver(receiver)
            .run_test(scenario())
            .run_validation(validation_procedure_max_signal());
    }

    /// Validation closure for PreGenerated strategy test
    fn validation_procedure_pregenerated()
    -> impl FnOnce(NotSendValidateContext<OtapPdata>) -> Pin<Box<dyn Future<Output = ()>>> {
        |mut ctx| {
            Box::pin(async move {
                let mut received_messages = 0;

                while let Ok(received_signal) = ctx.recv().await {
                    match pdata_to_otlp_message(received_signal) {
                        OtlpProtoMessage::Metrics(metric) => {
                            for resource in metric.resource_metrics.iter() {
                                for scope in resource.scope_metrics.iter() {
                                    received_messages += scope.metrics.len();
                                }
                            }
                        }
                        OtlpProtoMessage::Traces(span) => {
                            for resource in span.resource_spans.iter() {
                                for scope in resource.scope_spans.iter() {
                                    received_messages += scope.spans.len();
                                }
                            }
                        }
                        OtlpProtoMessage::Logs(log) => {
                            for resource in log.resource_logs.iter() {
                                for scope in resource.scope_logs.iter() {
                                    received_messages += scope.log_records.len();
                                }
                            }
                        }
                    }
                }

                // Should have received at least some messages
                assert!(
                    received_messages > 0,
                    "Should receive messages from pre-generated cache"
                );
            })
        }
    }

    #[test]
    fn test_traffic_generator_receiver_static_pregenerated() {
        let test_runtime = TestRuntime::new();

        // Use Synthetic data source with PreGenerated strategy
        let registry_path = config::vendored_registry_path();

        let traffic_config = TrafficConfig::new(Some(MESSAGE_PER_SECOND), None, MAX_BATCH, 1, 1, 1);
        let config = Config::new(traffic_config, registry_path)
            .with_data_source(DataSource::Synthetic)
            .with_generation_strategy(GenerationStrategy::PreGenerated);

        // create our receiver
        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        // create our receiver
        let receiver = ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node("fake_receiver_pregenerated"),
            node_config,
            test_runtime.config(),
        );

        // run the test
        test_runtime
            .set_receiver(receiver)
            .run_test(scenario())
            .run_validation(validation_procedure_pregenerated());
    }

    /// Regression test: verifies that the receiver handles DrainIngress
    /// promptly instead of stalling until the drain deadline expires.
    /// Without proper DrainIngress handling the receiver would sleep
    /// through the entire rate-limit interval, causing DrainDeadlineReached.
    #[test]
    fn test_drain_ingress_exits_promptly() {
        let test_runtime = TestRuntime::new();

        let registry_path = config::vendored_registry_path();

        // signals_per_second=1 means the receiver sleeps ~1s between sends.
        // DrainIngress must interrupt that sleep and exit promptly.
        let traffic_config = TrafficConfig::new(Some(1), None, 1, 0, 0, 1);
        let config =
            Config::new(traffic_config, registry_path).with_data_source(DataSource::Synthetic);

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let receiver = ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node("fake_receiver_drain"),
            node_config,
            test_runtime.config(),
        );

        let drain_scenario =
            move |ctx: TestContext<OtapPdata>| -> Pin<Box<dyn Future<Output = ()>>> {
                Box::pin(async move {
                    // Let the receiver start and enter its rate-limit sleep.
                    sleep(Duration::from_millis(200)).await;
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    ctx.send_control_msg(NodeControlMsg::DrainIngress {
                        deadline,
                        reason: "test drain".to_owned(),
                    })
                    .await
                    .expect("Failed to send DrainIngress");
                })
            };

        let drain_validation =
            |_ctx: NotSendValidateContext<OtapPdata>| -> Pin<Box<dyn Future<Output = ()>>> {
                Box::pin(async {})
            };

        test_runtime
            .set_receiver(receiver)
            .run_test(drain_scenario)
            .run_validation(drain_validation);
    }

    /// Scenario: receiver-first shutdown reaches the pre-generated hot path
    /// while it is sending many batches in one iteration.
    /// Guarantees: the generated send loop yields often enough for the outer
    /// control select to observe `DrainIngress` promptly instead of timing out
    /// behind a long uncapped send burst.
    #[test]
    fn test_drain_ingress_exits_promptly_during_high_throughput_send_loop() {
        let test_runtime = TestRuntime::new();

        let registry_path = config::vendored_registry_path();

        let traffic_config = TrafficConfig::new(Some(1000), None, 1, 0, 0, 1);
        let config = Config::new(traffic_config, registry_path)
            .with_data_source(DataSource::Synthetic)
            .with_generation_strategy(GenerationStrategy::PreGenerated);

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let receiver = ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node("fake_receiver_hot_drain"),
            node_config,
            test_runtime.config(),
        );

        let drain_scenario =
            move |ctx: TestContext<OtapPdata>| -> Pin<Box<dyn Future<Output = ()>>> {
                Box::pin(async move {
                    sleep(Duration::from_millis(200)).await;
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    ctx.send_control_msg(NodeControlMsg::DrainIngress {
                        deadline,
                        reason: "test hot drain".to_owned(),
                    })
                    .await
                    .expect("Failed to send DrainIngress");
                })
            };

        let drain_validation =
            |_ctx: NotSendValidateContext<OtapPdata>| -> Pin<Box<dyn Future<Output = ()>>> {
                Box::pin(async {})
            };

        test_runtime
            .set_receiver(receiver)
            .run_test(drain_scenario)
            .run_validation(drain_validation);
    }

    /// Regression test: verifies that a non-terminal control message
    /// (CollectTelemetry) arriving during the rate-limit sleep does NOT
    /// break the sleep early - the receiver should still respect the
    /// original wait_till deadline.
    #[test]
    fn test_non_terminal_ctrl_msg_does_not_break_rate_limit_sleep() {
        let test_runtime = TestRuntime::new();

        let registry_path = config::vendored_registry_path();

        // signals_per_second=1 with a single log per iteration means the
        // receiver will sleep ~1s between sends. If the non-terminal control
        // message breaks the sleep, we'd see more than 2 batches in 1.5s.
        let traffic_config = TrafficConfig::new(Some(1), None, 1, 0, 0, 1);
        let config =
            Config::new(traffic_config, registry_path).with_data_source(DataSource::Synthetic);

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle.clone());
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let receiver = ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node("fake_receiver_ctrl_sleep"),
            node_config,
            test_runtime.config(),
        );

        let ctrl_scenario =
            move |ctx: TestContext<OtapPdata>| -> Pin<Box<dyn Future<Output = ()>>> {
                Box::pin(async move {
                    // Let the receiver start and enter its rate-limit sleep.
                    sleep(Duration::from_millis(200)).await;
                    // Fire a CollectTelemetry message mid-sleep. This is a
                    // non-terminal control message and must NOT break the
                    // rate-limit sleep.
                    let (_rx, metrics_reporter) =
                        otel_arrow_dfe_telemetry::reporter::MetricsReporter::create_new_and_receiver(1);
                    ctx.send_control_msg(NodeControlMsg::CollectTelemetry { metrics_reporter })
                        .await
                        .expect("Failed to send CollectTelemetry");

                    // Wait long enough for the first sleep to expire plus a
                    // small margin, but NOT long enough for a third iteration.
                    sleep(Duration::from_millis(1300)).await;

                    ctx.send_shutdown(std::time::Instant::now(), "Test")
                        .await
                        .expect("Failed to send Shutdown");
                })
            };

        let ctrl_validation =
            |mut ctx: NotSendValidateContext<OtapPdata>| -> Pin<Box<dyn Future<Output = ()>>> {
                Box::pin(async move {
                    let mut received_batches: u64 = 0;

                    while let Ok(_received_signal) = ctx.recv().await {
                        received_batches += 1;
                    }

                    // With 1 signal/sec and ~1.5s total runtime we expect at
                    // most 2 batches. If the non-terminal control message
                    // broke the sleep, we would see 3+.
                    assert!(
                        received_batches <= 2,
                        "Non-terminal control message broke the rate-limit sleep: \
                         expected at most 2 batches, got {received_batches}"
                    );
                })
            };

        test_runtime
            .set_receiver(receiver)
            .run_test(ctrl_scenario)
            .run_validation(ctrl_validation);
    }

    /// Verifies that pdata messages contain transport headers with fixed values
    /// when `transport_headers` is configured with explicit values.
    #[test]
    fn test_fake_data_transport_headers_fixed_value() {
        let test_runtime = TestRuntime::new();

        let registry_path = config::vendored_registry_path();

        let traffic_config = TrafficConfig::new(
            Some(MESSAGE_PER_SECOND),
            Some(MAX_SIGNALS),
            MAX_BATCH,
            0,
            0,
            1,
        );
        let config = Config::new(traffic_config, registry_path)
            .with_data_source(DataSource::Synthetic)
            .with_generation_strategy(GenerationStrategy::Fresh)
            .with_transport_headers(HashMap::from([(
                context_name("x-tenant-id"),
                Some("acme".to_string()),
            )]));

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let receiver = ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node("fake_receiver_transport_headers"),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                sleep(Duration::from_millis(RUN_TILL_SHUTDOWN)).await;
                ctx.send_shutdown(std::time::Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = ctx.recv().await.expect("should receive at least one pdata");

                let headers = captured_headers(pdata.metadata())
                    .expect("pdata should have transport headers");
                let tenant: Vec<_> = headers.find_by_name("x-tenant-id").collect();
                assert_eq!(
                    tenant.len(),
                    1,
                    "should have exactly one x-tenant-id header"
                );
                assert_eq!(
                    tenant[0].value_as_str(),
                    Some("acme"),
                    "fixed header value should be 'acme'"
                );
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_receiver(receiver)
            .run_test(scenario)
            .run_validation(validation);
    }

    /// Scenario: a pipeline exporter selects a composite with a `uuid7`
    /// randomness member, and the generator emits two payloads.
    /// Guarantees: each payload carries the composite with its own UUID, so
    /// generated payloads never share a context formed once at start.
    #[test]
    fn test_payloads_get_distinct_randomness() {
        let test_runtime = TestRuntime::new();
        let traffic_config = TrafficConfig::new(None, Some(2), 1, 0, 0, 1);
        let config = Config::new(traffic_config, config::vendored_registry_path())
            .with_data_source(DataSource::Synthetic)
            .with_generation_strategy(GenerationStrategy::Fresh);
        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let controller_ctx = ControllerContext::new(TelemetryRegistryHandle::new());
        let mut pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        // Composite declarations resolve only through the full engine spec.
        let mut resolved = otel_arrow_dfe_config::engine::OtelDataflowSpec::from_yaml(&format!(
            r#"
version: otel_dataflow/v1
engine: {{}}
groups:
  grp:
    pipelines:
      pipeline:
        policies:
          context:
            entries:
              idempotency:
                - {{type: randomness, name: id, value: uuid7}}
        nodes:
          traffic_generator:
            type: "{TRAFFIC_GENERATOR_RECEIVER_URN}"
            config: {generator}
          exporter:
            type: "{perf}"
            header_propagation:
              default:
                selector: {{type: named, named: ["idempotency:id"]}}
                name: stored_name
            config: {{}}
        connections:
          - from: traffic_generator
            to: exporter
"#,
            generator = serde_json::to_string(&config).expect("serializable config"),
            perf = crate::exporters::perf_exporter::OTAP_PERF_EXPORTER_URN,
        ))
        .expect("valid pipeline YAML")
        .resolve();
        // The observability pipeline's receiver is not registered in this crate.
        resolved.pipelines.retain(|pipeline| {
            pipeline.role == otel_arrow_dfe_config::engine::ResolvedPipelineRole::Regular
        });
        pipeline_ctx.set_compiled_context_bindings(
            OTAP_PIPELINE_FACTORY
                .compile_initial_context(&resolved)
                .expect("context bindings compile")
                .bindings,
        );
        let receiver = ReceiverWrapper::local(
            traffic_receiver_for(pipeline_ctx, config),
            test_node("traffic_generator"),
            node_config,
            test_runtime.config(),
        );

        // Shutdown is sent by the validation only after both payloads arrive,
        // so the outcome does not depend on scheduling speed.
        let scenario = |_ctx: TestContext<OtapPdata>| {
            Box::pin(async move {}) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let mut ids = Vec::new();
                for _ in 0..2 {
                    let pdata = ctx.recv().await.expect("generator emits two payloads");
                    let member = materialized_member(pdata.metadata(), "idempotency", "id")
                        .expect("payload carries the idempotency composite");
                    ids.push(member.values[0].bytes.clone());
                }
                ctx.send_control_msg(NodeControlMsg::Shutdown {
                    deadline: std::time::Instant::now(),
                    reason: "Test complete".to_owned(),
                })
                .await
                .expect("Failed to send shutdown");
                assert_ne!(ids[0], ids[1], "each payload gets its own uuid7");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_receiver(receiver)
            .run_test(scenario)
            .run_validation_concurrent(validation);
    }

    /// Verifies that pdata messages contain transport headers with random values
    /// when `transport_headers` is configured with null values.
    #[test]
    fn test_fake_data_transport_headers_random_value() {
        let test_runtime = TestRuntime::new();

        let registry_path = config::vendored_registry_path();

        let traffic_config = TrafficConfig::new(
            Some(MESSAGE_PER_SECOND),
            Some(MAX_SIGNALS),
            MAX_BATCH,
            0,
            0,
            1,
        );
        let config = Config::new(traffic_config, registry_path)
            .with_data_source(DataSource::Synthetic)
            .with_generation_strategy(GenerationStrategy::Fresh)
            .with_transport_headers(HashMap::from([(context_name("x-request-id"), None)]));

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let receiver = ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node("fake_receiver_random_headers"),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                sleep(Duration::from_millis(RUN_TILL_SHUTDOWN)).await;
                ctx.send_shutdown(std::time::Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = ctx.recv().await.expect("should receive at least one pdata");

                let headers = captured_headers(pdata.metadata())
                    .expect("pdata should have transport headers");
                let request_id: Vec<_> = headers.find_by_name("x-request-id").collect();
                assert_eq!(
                    request_id.len(),
                    1,
                    "should have exactly one x-request-id header"
                );
                assert_eq!(
                    request_id[0].value.bytes.len(),
                    16,
                    "random value should be 16 bytes"
                );
                assert_eq!(
                    request_id[0].value.value_kind,
                    ValueKind::Text,
                    "non-bin key should produce a Text header"
                );
                assert!(
                    request_id[0].value_as_str().is_some(),
                    "text header random value should be valid UTF-8 (printable)"
                );
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_receiver(receiver)
            .run_test(scenario)
            .run_validation(validation);
    }

    /// Verifies that pdata messages contain binary transport headers with random
    /// values when `transport_headers` is configured with null values and keys
    /// ending in `-bin`.
    #[test]
    fn test_fake_data_transport_headers_binary_random_value() {
        let test_runtime = TestRuntime::new();

        let registry_path = config::vendored_registry_path();

        let traffic_config = TrafficConfig::new(
            Some(MESSAGE_PER_SECOND),
            Some(MAX_SIGNALS),
            MAX_BATCH,
            0,
            0,
            1,
        );
        let config = Config::new(traffic_config, registry_path)
            .with_data_source(DataSource::Synthetic)
            .with_generation_strategy(GenerationStrategy::Fresh)
            .with_transport_headers(HashMap::from([(context_name("x-trace-bin"), None)]));

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let receiver = ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node("fake_receiver_binary_headers"),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                sleep(Duration::from_millis(RUN_TILL_SHUTDOWN)).await;
                ctx.send_shutdown(std::time::Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = ctx.recv().await.expect("should receive at least one pdata");

                let headers = captured_headers(pdata.metadata())
                    .expect("pdata should have transport headers");
                let trace_bin: Vec<_> = headers.find_by_name("x-trace-bin").collect();
                assert_eq!(
                    trace_bin.len(),
                    1,
                    "should have exactly one x-trace-bin header"
                );
                assert_eq!(
                    trace_bin[0].value.bytes.len(),
                    16,
                    "random binary value should be 16 bytes"
                );
                assert_eq!(
                    trace_bin[0].value.value_kind,
                    ValueKind::Binary,
                    "-bin key should produce a Binary header"
                );
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_receiver(receiver)
            .run_test(scenario)
            .run_validation(validation);
    }

    /// Verifies that pdata messages do NOT have transport headers when
    /// `transport_headers` is absent from the config.
    #[test]
    fn test_fake_data_transport_headers_empty_by_default() {
        let test_runtime = TestRuntime::new();

        let registry_path = config::vendored_registry_path();

        let traffic_config = TrafficConfig::new(
            Some(MESSAGE_PER_SECOND),
            Some(MAX_SIGNALS),
            MAX_BATCH,
            0,
            0,
            1,
        );
        let config = Config::new(traffic_config, registry_path)
            .with_data_source(DataSource::Synthetic)
            .with_generation_strategy(GenerationStrategy::Fresh);

        let node_config = Arc::new(NodeUserConfig::new_receiver_config(
            TRAFFIC_GENERATOR_RECEIVER_URN,
        ));
        let telemetry_registry_handle = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(telemetry_registry_handle);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let receiver = ReceiverWrapper::local(
            traffic_receiver(pipeline_ctx, config),
            test_node("fake_receiver_no_headers"),
            node_config,
            test_runtime.config(),
        );

        let scenario = move |ctx: TestContext<OtapPdata>| {
            Box::pin(async move {
                sleep(Duration::from_millis(RUN_TILL_SHUTDOWN)).await;
                ctx.send_shutdown(std::time::Instant::now(), "Test complete")
                    .await
                    .expect("Failed to send shutdown");
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        let validation = |mut ctx: NotSendValidateContext<OtapPdata>| {
            Box::pin(async move {
                let pdata = ctx.recv().await.expect("should receive at least one pdata");

                assert!(
                    captured_headers(pdata.metadata()).is_none(),
                    "pdata should NOT have transport headers when config has no transport_headers"
                );
            }) as Pin<Box<dyn Future<Output = ()>>>
        };

        test_runtime
            .set_receiver(receiver)
            .run_test(scenario)
            .run_validation(validation);
    }

    /// Scenario: a generator configures several transport headers.
    /// Guarantees: one declaration lists the sorted names, matching the headers it forms.
    #[test]
    fn traffic_gen_declaration_sorted_headers() {
        let config = serde_json::json!({
            "traffic_config": {
                "signals_per_second": 10,
                "max_batch_size": 5,
                "metric_weight": 0,
                "trace_weight": 0,
                "log_weight": 1
            },
            "data_source": "synthetic",
            "generation_strategy": "fresh",
            "transport_headers": {
                "x-tenant-id": "acme",
                "X-Request-Id": null,
                "a-first": "val"
            }
        });
        let decls = (TRAFFIC_GENERATOR_RECEIVER
            .context_declarations
            .expect("traffic generator should declare context")
            .declarations)(&config)
        .unwrap();
        let names = produced_names(&decls);
        assert_eq!(names, vec!["X-Request-Id", "a-first", "x-tenant-id"]);

        let config: Config = serde_json::from_value(config).unwrap();
        let context = generator_context(&config);
        let mut runtime_names = captured_headers(&context)
            .expect("configured headers produce transport headers")
            .iter()
            .map(|header| header.name.as_str().to_owned())
            .collect::<Vec<_>>();
        runtime_names.sort_unstable();
        assert_eq!(runtime_names, names);
    }

    /// Returns the entry names of the single `Produces` declaration.
    fn produced_names(declarations: &NodeContextDeclarations) -> Vec<String> {
        let declarations = declarations.iter().collect::<Vec<_>>();
        let [ContextDeclaration::Produces { entries }] = declarations.as_slice() else {
            panic!("expected exactly one Produces declaration: {declarations:?}");
        };
        entries
            .iter()
            .map(|entry| entry.as_str().to_owned())
            .collect()
    }

    /// Creates the generator through the engine and returns the context
    /// it attaches to generated payloads.
    fn generator_context(config: &Config) -> Metadata {
        let controller_ctx = ControllerContext::new(TelemetryRegistryHandle::new());
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let receiver = traffic_receiver(pipeline_ctx, config.clone());
        receiver
            .build_context()
            .expect("configured headers form a context")
    }

    /// Scenario: generated header names use mixed case.
    /// Guarantees: stored names and case-sensitive binary suffix detection remain unchanged.
    #[test]
    fn traffic_gen_headers_preserve_logical_names() {
        let config_headers = HashMap::from([
            (context_name("X-Request-Id"), Some("request".to_string())),
            (context_name("X-Trace-Bin"), Some("trace".to_string())),
        ]);
        let config = Config::new(
            TrafficConfig::new(
                Some(MESSAGE_PER_SECOND),
                Some(MAX_SIGNALS),
                MAX_BATCH,
                0,
                0,
                1,
            ),
            config::vendored_registry_path(),
        )
        .with_transport_headers(config_headers);
        let context = generator_context(&config);
        let headers =
            captured_headers(&context).expect("configured headers produce transport headers");
        let request_header = headers
            .iter()
            .find(|header| header.name.as_str() == "X-Request-Id")
            .expect("request header is present");
        let trace_header = headers
            .iter()
            .find(|header| header.name.as_str() == "X-Trace-Bin")
            .expect("trace header is present");

        assert_eq!(request_header.name.as_str(), "X-Request-Id");
        assert_eq!(request_header.value.value_kind, ValueKind::Text);
        assert_eq!(trace_header.name.as_str(), "X-Trace-Bin");
        assert_eq!(trace_header.value.value_kind, ValueKind::Text);
    }

    /// Scenario: a generator configures no transport headers.
    /// Guarantees: it still declares one context production, with no entries.
    #[test]
    fn traffic_gen_declaration_no_headers() {
        let config = serde_json::json!({
            "traffic_config": {
                "signals_per_second": 10,
                "max_batch_size": 5,
                "metric_weight": 0,
                "trace_weight": 0,
                "log_weight": 1
            },
            "data_source": "synthetic",
            "generation_strategy": "fresh"
        });
        let decls = (TRAFFIC_GENERATOR_RECEIVER
            .context_declarations
            .expect("traffic generator should declare context")
            .declarations)(&config)
        .unwrap();
        assert!(produced_names(&decls).is_empty());
    }

    /// Scenario: configured header names differ only by case.
    /// Guarantees: declaration collection preserves both case-sensitive stored names.
    #[test]
    fn traffic_gen_declaration_preserves_case_distinct_headers() {
        let config = serde_json::json!({
            "traffic_config": {
                "signals_per_second": 10,
                "max_batch_size": 5,
                "metric_weight": 0,
                "trace_weight": 0,
                "log_weight": 1
            },
            "data_source": "synthetic",
            "generation_strategy": "fresh",
            "transport_headers": {
                "X-Tenant-Id": "acme",
                "x-tenant-id": "contoso"
            }
        });

        let declarations = (TRAFFIC_GENERATOR_RECEIVER
            .context_declarations
            .expect("traffic generator should declare context")
            .declarations)(&config)
        .expect("case-distinct names should remain valid");
        assert_eq!(
            produced_names(&declarations),
            vec!["X-Tenant-Id", "x-tenant-id"]
        );
    }

    /// Scenario: Receiver config validation accepts configs with at least one non-zero signal weight and rejects configs where all weights are zero.
    /// Guarantees: validate_config returns Ok for a valid config and InvalidUserConfig for an all-zero-weight config.
    #[test]
    fn test_config_validation() {
        let valid_config = json!({
            "traffic_config": {
                "max_signal_count": 1,
                "max_batch_size": 1,
                "signals_per_second": 1,
                "log_weight": 1,
            }
        });

        let invalid_config = json!({
            "traffic_config": {
                "max_signal_count": 1,
                "max_batch_size": 1,
                "signals_per_second": 1,
                // missing log_weight, metric_weight and trace_weight
            }
        });

        assert!(
            (TRAFFIC_GENERATOR_RECEIVER.validate_config)(&valid_config).is_ok(),
            "traffic_generator_receiver factory should call validate_config"
        );

        assert!(
            (TRAFFIC_GENERATOR_RECEIVER.validate_config)(&invalid_config).is_err(),
            "traffic_generator_receiver factory should call validate_config"
        );
    }
}
