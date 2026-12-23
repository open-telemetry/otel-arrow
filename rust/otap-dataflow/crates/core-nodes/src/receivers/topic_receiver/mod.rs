// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Topic receiver.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = TOPIC_RECEIVER_URN,
    target = "otel.receiver.topic",
);

mod metrics;
use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_channel::error::SendError;
use otel_arrow_dfe_config::TopicName;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_config::topic::{
    SubscriptionGroupName, TopicAckPropagationMode, TopicBroadcastOnLagPolicy,
};
use otel_arrow_dfe_engine::ReceiverFactory;
use otel_arrow_dfe_engine::config::ReceiverConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::control::{CallData, Context8u8, NodeControlMsg};
use otel_arrow_dfe_engine::error::Error;
use otel_arrow_dfe_engine::local::receiver as local;
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_engine::topic::{
    Delivery, RecvDelivery, SubscriberOptions, Subscription, SubscriptionMode,
};
use otel_arrow_dfe_engine::{
    Interests, MessageSourceLocalEffectHandlerExtension, ProducerEffectHandlerExtension,
};
use otel_arrow_dfe_otap::OTAP_RECEIVER_FACTORIES;
use otel_arrow_dfe_otap::pdata::OtapPdata;

use metrics::{
    BridgeControl, BridgeResult, LagEventAttributes, LagEventType, TopicReceiverMetrics,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use smallvec::smallvec;
use std::collections::HashSet;
use std::future::{self, Future};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

/// URN for the topic receiver.
pub const TOPIC_RECEIVER_URN: &str = "urn:otel:receiver:topic";

/// Topic receiver configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopicReceiverConfig {
    /// Topic name to subscribe to.
    pub topic: TopicName,
    /// Subscription options for this receiver.
    #[serde(default)]
    pub subscription: TopicSubscriptionConfig,
}

/// Subscription mode for a topic receiver.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum TopicSubscriptionConfig {
    /// Each subscriber receives all messages.
    Broadcast {},
    /// Subscribers in the same consumer group share the stream.
    Balanced {
        /// Balanced consumer-group identifier.
        group: SubscriptionGroupName,
    },
}

impl Default for TopicSubscriptionConfig {
    fn default() -> Self {
        Self::Broadcast {}
    }
}

/// Receiver for topic subscriptions.
pub struct TopicReceiver {
    config: TopicReceiverConfig,
    subscription: Subscription<OtapPdata>,
    ack_propagation_mode: TopicAckPropagationMode,
    broadcast_on_lag: Option<TopicBroadcastOnLagPolicy>,
    metrics: TopicReceiverMetrics,
}

/// Message received from the topic runtime but not yet admitted to the
/// downstream pipeline.
struct PendingForward {
    delivery: Delivery<OtapPdata>,
    tracked_message_id: Option<u64>,
    send_started_at: Instant,
    future: Pin<
        Box<dyn Future<Output = Result<(), otel_arrow_dfe_engine::error::TypedError<OtapPdata>>>>,
    >,
}

/// Declares the topic receiver as a local receiver factory.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Receiver)]
#[distributed_slice(OTAP_RECEIVER_FACTORIES)]
pub static TOPIC_RECEIVER: ReceiverFactory<OtapPdata> = ReceiverFactory {
    name: TOPIC_RECEIVER_URN,
    create:
        |pipeline: PipelineContext,
         node: NodeId,
         node_config: Arc<NodeUserConfig>,
         receiver_config: &ReceiverConfig,
         _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities| {
            let config = TopicReceiver::parse_config(&node_config.config)?;
            let topic_set = pipeline.topic_set::<OtapPdata>().ok_or_else(|| {
                ConfigError::InvalidUserConfig {
                    error: "Topic set is not available in pipeline context".to_owned(),
                }
            })?;
            let topic_binding = topic_set.get_required(&config.topic).map_err(|_| {
                ConfigError::InvalidUserConfig {
                    error: format!(
                        "Unknown topic `{}` for topic receiver (pipeline `{}`/`{}`)",
                        config.topic,
                        pipeline.pipeline_group_id(),
                        pipeline.pipeline_id(),
                    ),
                }
            })?;
            let mode = match &config.subscription {
                TopicSubscriptionConfig::Broadcast {} => SubscriptionMode::Broadcast,
                TopicSubscriptionConfig::Balanced { group } => SubscriptionMode::Balanced {
                    group: group.clone(),
                },
            };
            let subscription = topic_binding
                .subscribe(mode, SubscriberOptions::default())
                .map_err(|e| ConfigError::InvalidUserConfig {
                    error: format!(
                        "Failed to subscribe topic receiver to `{}`: {e}",
                        config.topic
                    ),
                })?;
            let ack_propagation_mode = topic_binding.default_ack_propagation_mode();
            let is_broadcast =
                matches!(&config.subscription, TopicSubscriptionConfig::Broadcast {});
            let broadcast_on_lag = is_broadcast.then(|| topic_binding.broadcast_on_lag_policy());
            let metrics = TopicReceiverMetrics::register_for_subscription(
                &pipeline,
                topic_binding.name().to_string(),
                is_broadcast,
            );
            Ok(ReceiverWrapper::local(
                TopicReceiver {
                    config,
                    subscription,
                    ack_propagation_mode,
                    broadcast_on_lag,
                    metrics,
                },
                node,
                node_config,
                receiver_config,
            ))
        },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
    validate_config: |config| TopicReceiver::parse_config(config).map(|_| ()),
};

impl TopicReceiver {
    /// Parses and validates topic receiver configuration.
    pub fn parse_config(config: &Value) -> Result<TopicReceiverConfig, ConfigError> {
        serde_json::from_value(config.clone()).map_err(|e| ConfigError::InvalidUserConfig {
            error: format!("Failed to parse topic receiver config: {e}"),
        })
    }

    fn decode_topic_message_id(calldata: &CallData) -> Option<u64> {
        calldata.first().map(|value| u64::from(*value))
    }

    fn report_metrics(
        metrics: &mut TopicReceiverMetrics,
        subscription: &Subscription<OtapPdata>,
        metrics_reporter: &mut otel_arrow_dfe_telemetry::reporter::MetricsReporter,
    ) {
        if metrics.broadcast_subscriber.is_some()
            && let Some(unread) = subscription.broadcast_unread_messages()
        {
            metrics.set_broadcast_unread_messages(unread);
        }
        _ = metrics.report(metrics_reporter);
    }

    fn terminal_snapshots(
        metrics: &mut TopicReceiverMetrics,
        subscription: &Subscription<OtapPdata>,
    ) -> Vec<otel_arrow_dfe_telemetry::metrics::MetricSetSnapshot> {
        if metrics.broadcast_subscriber.is_some()
            && let Some(unread) = subscription.broadcast_unread_messages()
        {
            metrics.set_broadcast_unread_messages(unread);
        }
        metrics.terminal_snapshots()
    }
}

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for TopicReceiver {
    async fn start(
        self: Box<Self>,
        mut ctrl_msg_recv: local::ControlChannel<OtapPdata>,
        effect_handler: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let TopicReceiver {
            config,
            mut subscription,
            ack_propagation_mode,
            broadcast_on_lag,
            mut metrics,
        } = *self;
        let subscription_mode = match &config.subscription {
            TopicSubscriptionConfig::Broadcast {} => "broadcast".to_owned(),
            TopicSubscriptionConfig::Balanced { group } => format!("balanced(group={})", group),
        };
        let receiver_id = effect_handler.receiver_id();
        otel_info!(
            "topic_receiver.start",
            node = receiver_id.name.as_ref(),
            topic = config.topic.as_ref(),
            subscription = subscription_mode,
            ack_propagation = format!("{ack_propagation_mode:?}"),
            message = "Topic receiver started"
        );
        let mut draining_deadline: Option<Instant> = None;
        let mut draining_reason: Option<String> = None;
        // These represent two different handoff stages:
        // - `pending_forward` is one permitted topic delivery that is still trying
        //   to enter the downstream pipeline and therefore must not be
        //   committed yet.
        // - `pending_tracked_message_ids` are deliveries that were already
        //   forwarded and committed locally, but whose downstream Ack/Nack has
        //   not been bridged back to the topic runtime yet.
        let mut pending_tracked_message_ids = HashSet::new();
        let mut pending_forward: Option<PendingForward> = None;

        let run_result: Result<TerminalState, Error> = async {
            loop {
                if let Some(deadline) = draining_deadline {
                    if let Some(pending) = pending_forward.take()
                        && let Some(reason) = draining_reason.as_deref()
                    {
                            if let Some(message_id) = pending.tracked_message_id {
                                match subscription.nack(message_id, reason) {
                                    Ok(()) => metrics.record_bridge(BridgeControl::Nack, BridgeResult::Success),
                                    Err(Error::MessageNotTracked) => {
                                        metrics.record_bridge(BridgeControl::Nack, BridgeResult::InvalidOrUntrackedId);
                                    }
                                    Err(e) => {
                                        metrics.record_bridge(BridgeControl::Nack, BridgeResult::RuntimeFailure);
                                        otel_warn!(
                                            "topic_receiver.drain_ingress_pending_forward_nack_failed",
                                            node = receiver_id.name.as_ref(),
                                            topic = config.topic.as_ref(),
                                            error = e.to_string(),
                                            message = "Failed to nack an unsent tracked topic message while aborting ingress drain"
                                        );
                                    }
                                }
                            }
                            otel_warn!(
                                "topic_receiver.drain_ingress_drop_pending_forward",
                                node = receiver_id.name.as_ref(),
                                topic = config.topic.as_ref(),
                                tracked = pending.tracked_message_id.is_some(),
                                blocked_ms = pending.send_started_at.elapsed().as_millis() as u64,
                                message = "Topic receiver dropped an unsent topic message while entering ingress drain"
                            );
                        }

                    if pending_tracked_message_ids.is_empty() {
                        effect_handler.notify_receiver_drained().await?;
                        return Ok(TerminalState::new(
                            deadline,
                            Self::terminal_snapshots(&mut metrics, &subscription),
                        ));
                    }

                    if Instant::now() >= deadline {
                        if let Some(reason) = draining_reason.as_deref() {
                            otel_warn!(
                                "topic_receiver.drain_ingress.timeout",
                                node = receiver_id.name.as_ref(),
                                topic = config.topic.as_ref(),
                                pending_tracked = pending_tracked_message_ids.len() as u64,
                                message = "Topic receiver reached the ingress drain deadline with tracked topic outcomes still pending"
                            );
                            for message_id in pending_tracked_message_ids.drain() {
                                match subscription.nack(message_id, reason) {
                                    Ok(()) => metrics.record_bridge(BridgeControl::Nack, BridgeResult::Success),
                                    Err(Error::MessageNotTracked) => {
                                        metrics.record_bridge(BridgeControl::Nack, BridgeResult::InvalidOrUntrackedId);
                                    }
                                    Err(e) => {
                                        metrics.record_bridge(BridgeControl::Nack, BridgeResult::RuntimeFailure);
                                        otel_warn!(
                                            "topic_receiver.drain_ingress_force_nack_failed",
                                            node = receiver_id.name.as_ref(),
                                            topic = config.topic.as_ref(),
                                            error = e.to_string(),
                                            message = "Failed to resolve a tracked topic message while forcing topic receiver drain"
                                        );
                                    }
                                }
                            }
                        }
                        effect_handler.notify_receiver_drained().await?;
                        return Ok(TerminalState::new(
                            deadline,
                            Self::terminal_snapshots(&mut metrics, &subscription),
                        ));
                    }
                }

                if let Some(pending) = pending_forward.as_mut() {
                    let current_draining_deadline = draining_deadline;
                    let mut drain_sleep = std::pin::pin!(async move {
                        if let Some(deadline) = current_draining_deadline {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline))
                                .await;
                        } else {
                            future::pending::<()>().await;
                        }
                    });

                    tokio::select! {
                        biased;

                        ctrl = ctrl_msg_recv.recv() => {
                            match ctrl {
                                Ok(NodeControlMsg::CollectTelemetry {
                                    mut metrics_reporter,
                                }) => {
                                    Self::report_metrics(
                                        &mut metrics,
                                        &subscription,
                                        &mut metrics_reporter,
                                    );
                                }
                                Ok(NodeControlMsg::Ack(ack)) => {
                                    if ack_propagation_mode != TopicAckPropagationMode::Auto {
                                        metrics.record_bridge(BridgeControl::Ack, BridgeResult::IgnoredPropagationDisabled);
                                    } else if let Some(message_id) =
                                        Self::decode_topic_message_id(&ack.unwind.route.calldata)
                                    {
                                        let _ = pending_tracked_message_ids.remove(&message_id);
                                        match subscription.ack(message_id) {
                                            Ok(()) => metrics.record_bridge(BridgeControl::Ack, BridgeResult::Success),
                                            Err(Error::MessageNotTracked) => {
                                                metrics.record_bridge(BridgeControl::Ack, BridgeResult::InvalidOrUntrackedId);
                                                otel_warn!(
                                                    "topic_receiver.bridge_ack_untracked_or_invalid_id",
                                                    node = receiver_id.name.as_ref(),
                                                    topic = config.topic.as_ref(),
                                                    message_id = message_id,
                                                    message = "Failed to ack topic message because the downstream control referenced an untracked or invalid message id"
                                                );
                                            }
                                            Err(e) => {
                                                metrics.record_bridge(BridgeControl::Ack, BridgeResult::RuntimeFailure);
                                                otel_warn!(
                                                    "topic_receiver.bridge_ack_failed",
                                                    node = receiver_id.name.as_ref(),
                                                    topic = config.topic.as_ref(),
                                                    error = e.to_string(),
                                                    message = "Failed to ack topic message from downstream ack control"
                                                );
                                            }
                                        }
                                    } else {
                                        metrics.record_bridge(BridgeControl::Ack, BridgeResult::MissingCalldata);
                                        otel_warn!(
                                            "topic_receiver.bridge_ack_missing_calldata",
                                            node = receiver_id.name.as_ref(),
                                            topic = config.topic.as_ref(),
                                            message = "Downstream ack missing topic message id calldata"
                                        );
                                    }
                                }
                                Ok(NodeControlMsg::DrainIngress { deadline, reason }) => {
                                    if draining_deadline.is_none() {
                                        // Receiver-first shutdown stops polling the topic
                                        // subscription immediately. If Ack/Nack propagation is
                                        // enabled, keep the receiver alive only long enough to bridge
                                        // terminal outcomes for tracked messages that were already
                                        // forwarded downstream.
                                        draining_deadline = Some(deadline);
                                        draining_reason = Some(reason);
                                    }
                                }
                                Ok(NodeControlMsg::Nack(nack)) => {
                                    if ack_propagation_mode != TopicAckPropagationMode::Auto {
                                        metrics.record_bridge(BridgeControl::Nack, BridgeResult::IgnoredPropagationDisabled);
                                    } else if let Some(message_id) =
                                        Self::decode_topic_message_id(&nack.unwind.route.calldata)
                                    {
                                        let _ = pending_tracked_message_ids.remove(&message_id);
                                        match subscription.nack(message_id, nack.reason.as_str()) {
                                            Ok(()) => metrics.record_bridge(BridgeControl::Nack, BridgeResult::Success),
                                            Err(Error::MessageNotTracked) => {
                                                metrics.record_bridge(BridgeControl::Nack, BridgeResult::InvalidOrUntrackedId);
                                                otel_warn!(
                                                    "topic_receiver.bridge_nack_untracked_or_invalid_id",
                                                    node = receiver_id.name.as_ref(),
                                                    topic = config.topic.as_ref(),
                                                    message_id = message_id,
                                                    message = "Failed to nack topic message because the downstream control referenced an untracked or invalid message id"
                                                );
                                            }
                                            Err(e) => {
                                                metrics.record_bridge(BridgeControl::Nack, BridgeResult::RuntimeFailure);
                                                otel_warn!(
                                                    "topic_receiver.bridge_nack_failed",
                                                    node = receiver_id.name.as_ref(),
                                                    topic = config.topic.as_ref(),
                                                    error = e.to_string(),
                                                    message = "Failed to nack topic message from downstream nack control"
                                                );
                                            }
                                        }
                                    } else {
                                        metrics.record_bridge(BridgeControl::Nack, BridgeResult::MissingCalldata);
                                        otel_warn!(
                                            "topic_receiver.bridge_nack_missing_calldata",
                                            node = receiver_id.name.as_ref(),
                                            topic = config.topic.as_ref(),
                                            message = "Downstream nack missing topic message id calldata"
                                        );
                                    }
                                }
                                Ok(NodeControlMsg::Shutdown { deadline, .. }) => {
                                    return Ok(TerminalState::new(
                                        deadline,
                                        Self::terminal_snapshots(&mut metrics, &subscription),
                                    ));
                                }
                                Ok(_) => {}
                                Err(e) => return Err(Error::ChannelRecvError(e)),
                            }
                        }

                        result = pending.future.as_mut() => {
                            let pending = pending_forward
                                .take()
                                .expect("pending forward should still exist");
                            match result {
                                Ok(()) => {
                                    pending.delivery.commit();
                                    if let Some(message_id) = pending.tracked_message_id {
                                        _ = pending_tracked_message_ids.insert(message_id);
                                    }
                                    let blocked_for = pending.send_started_at.elapsed();
                                    if metrics.record_downstream_blocked(blocked_for) {
                                        otel_warn!(
                                            "topic_receiver.downstream_backpressure",
                                            node = receiver_id.name.as_ref(),
                                            topic = config.topic.as_ref(),
                                            blocked_seconds = blocked_for.as_secs_f64(),
                                            message = "Topic receiver blocked while forwarding to downstream pipeline channel"
                                        );
                                    }
                                    tokio::task::consume_budget().await;
                                }
                                Err(e) => {
                                    otel_warn!(
                                        "topic_receiver.forward_failed",
                                        node = receiver_id.name.as_ref(),
                                        topic = config.topic.as_ref(),
                                        error = e.to_string(),
                                        message = "Topic receiver failed forwarding to downstream channel"
                                    );
                                    return Err(Error::from(e));
                                }
                            }
                        }

                        _ = &mut drain_sleep => {}
                    }
                    continue;
                }

                let current_draining_deadline = draining_deadline;
                let mut drain_sleep = std::pin::pin!(async move {
                    if let Some(deadline) = current_draining_deadline {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    } else {
                        future::pending::<()>().await;
                    }
                });

                tokio::select! {
                    biased;

                    ctrl = ctrl_msg_recv.recv() => {
                        match ctrl {
                            Ok(NodeControlMsg::CollectTelemetry {
                                mut metrics_reporter,
                            }) => {
                                Self::report_metrics(
                                    &mut metrics,
                                    &subscription,
                                    &mut metrics_reporter,
                                );
                            }
                            Ok(NodeControlMsg::Ack(ack)) => {
                                if ack_propagation_mode != TopicAckPropagationMode::Auto {
                                    metrics.record_bridge(BridgeControl::Ack, BridgeResult::IgnoredPropagationDisabled);
                                } else if let Some(message_id) =
                                    Self::decode_topic_message_id(&ack.unwind.route.calldata)
                                {
                                    let _ = pending_tracked_message_ids.remove(&message_id);
                                    match subscription.ack(message_id) {
                                        Ok(()) => metrics.record_bridge(BridgeControl::Ack, BridgeResult::Success),
                                        Err(Error::MessageNotTracked) => {
                                            metrics.record_bridge(BridgeControl::Ack, BridgeResult::InvalidOrUntrackedId);
                                            otel_warn!(
                                                "topic_receiver.bridge_ack_untracked_or_invalid_id",
                                                node = receiver_id.name.as_ref(),
                                                topic = config.topic.as_ref(),
                                                message_id = message_id,
                                                message = "Failed to ack topic message because the downstream control referenced an untracked or invalid message id"
                                            );
                                        }
                                        Err(e) => {
                                            metrics.record_bridge(BridgeControl::Ack, BridgeResult::RuntimeFailure);
                                            otel_warn!(
                                                "topic_receiver.bridge_ack_failed",
                                                node = receiver_id.name.as_ref(),
                                                topic = config.topic.as_ref(),
                                                error = e.to_string(),
                                                message = "Failed to ack topic message from downstream ack control"
                                            );
                                        }
                                    }
                                } else {
                                    metrics.record_bridge(BridgeControl::Ack, BridgeResult::MissingCalldata);
                                    otel_warn!(
                                        "topic_receiver.bridge_ack_missing_calldata",
                                        node = receiver_id.name.as_ref(),
                                        topic = config.topic.as_ref(),
                                        message = "Downstream ack missing topic message id calldata"
                                    );
                                }
                            }
                            Ok(NodeControlMsg::DrainIngress { deadline, reason }) => {
                                if draining_deadline.is_none() {
                                    // Receiver-first shutdown stops polling the topic
                                    // subscription immediately. If Ack/Nack propagation is
                                    // enabled, keep the receiver alive only long enough to bridge
                                    // terminal outcomes for tracked messages that were already
                                    // forwarded downstream.
                                    draining_deadline = Some(deadline);
                                    draining_reason = Some(reason);
                                }
                            }
                            Ok(NodeControlMsg::Nack(nack)) => {
                                if ack_propagation_mode != TopicAckPropagationMode::Auto {
                                    metrics.record_bridge(BridgeControl::Nack, BridgeResult::IgnoredPropagationDisabled);
                                } else if let Some(message_id) =
                                    Self::decode_topic_message_id(&nack.unwind.route.calldata)
                                {
                                    let _ = pending_tracked_message_ids.remove(&message_id);
                                    match subscription.nack(message_id, nack.reason.as_str()) {
                                        Ok(()) => metrics.record_bridge(BridgeControl::Nack, BridgeResult::Success),
                                        Err(Error::MessageNotTracked) => {
                                            metrics.record_bridge(BridgeControl::Nack, BridgeResult::InvalidOrUntrackedId);
                                            otel_warn!(
                                                "topic_receiver.bridge_nack_untracked_or_invalid_id",
                                                node = receiver_id.name.as_ref(),
                                                topic = config.topic.as_ref(),
                                                message_id = message_id,
                                                message = "Failed to nack topic message because the downstream control referenced an untracked or invalid message id"
                                            );
                                        }
                                        Err(e) => {
                                            metrics.record_bridge(BridgeControl::Nack, BridgeResult::RuntimeFailure);
                                            otel_warn!(
                                                "topic_receiver.bridge_nack_failed",
                                                node = receiver_id.name.as_ref(),
                                                topic = config.topic.as_ref(),
                                                error = e.to_string(),
                                                message = "Failed to nack topic message from downstream nack control"
                                            );
                                        }
                                    }
                                } else {
                                    metrics.record_bridge(BridgeControl::Nack, BridgeResult::MissingCalldata);
                                    otel_warn!(
                                        "topic_receiver.bridge_nack_missing_calldata",
                                        node = receiver_id.name.as_ref(),
                                        topic = config.topic.as_ref(),
                                        message = "Downstream nack missing topic message id calldata"
                                    );
                                }
                            }
                            Ok(NodeControlMsg::Shutdown { deadline, .. }) => {
                                return Ok(TerminalState::new(
                                    deadline,
                                    Self::terminal_snapshots(&mut metrics, &subscription),
                                ));
                            }
                            Ok(_) => {}
                            Err(e) => return Err(Error::ChannelRecvError(e)),
                        }
                    }

                    recv = subscription.recv_delivery(), if draining_deadline.is_none() => {
                        match recv {
                            Ok(RecvDelivery::Message(delivery)) => {
                                let completed = metrics.boundary.processing().run(|_| {
                                    let signal = delivery.envelope().payload.signal_type();
                                    // Topic hop is a transport boundary: reset in-process
                                    // Ack/Nack routing context before forwarding.
                                    let mut pdata =
                                        delivery.envelope().payload.clone_without_context();
                                    let tracked_message_id =
                                        (ack_propagation_mode == TopicAckPropagationMode::Auto
                                            && delivery.tracked())
                                            .then_some(delivery.message_id());
                                    if tracked_message_id.is_some() {
                                        let topic_message_calldata =
                                            smallvec![Context8u8::from(delivery.message_id())];
                                        effect_handler.subscribe_to(
                                            Interests::ACKS | Interests::NACKS,
                                            topic_message_calldata,
                                            &mut pdata,
                                        );
                                    }
                                    Ok::<_, otel_arrow_dfe_otap::metrics::ErrorWithOutcome<std::convert::Infallible>>((
                                        signal,
                                        (delivery, pdata, tracked_message_id),
                                    ))
                                });
                                let (delivery, pdata, tracked_message_id) = metrics
                                    .boundary
                                    .record(completed)
                                    .expect("topic message processing is infallible");
                                // Use source-tag-aware send so fan-in wiring can attribute source node.
                                match effect_handler.try_send_message_with_source_node(pdata) {
                                    Ok(()) => {
                                        // Commit the topic delivery permit only after the
                                        // downstream pipeline accepts the
                                        // message. That keeps drain precise:
                                        // an unadmitted message can still be
                                        // aborted locally instead of turning
                                        // into tracked in-flight work.
                                        delivery.commit();
                                        if let Some(message_id) = tracked_message_id {
                                            _ = pending_tracked_message_ids.insert(message_id);
                                        }
                                        tokio::task::consume_budget().await;
                                    }
                                    Err(otel_arrow_dfe_engine::error::TypedError::ChannelSendError(
                                        SendError::Full(pdata),
                                    )) => {
                                        let send_started_at = Instant::now();
                                        let effect_handler = effect_handler.clone();
                                        pending_forward = Some(PendingForward {
                                            delivery,
                                            tracked_message_id,
                                            send_started_at,
                                            future: Box::pin(async move {
                                                effect_handler.send_message_with_source_node(pdata).await
                                            }),
                                        });
                                    }
                                    Err(e) => {
                                        otel_warn!(
                                            "topic_receiver.forward_failed",
                                            node = receiver_id.name.as_ref(),
                                            topic = config.topic.as_ref(),
                                            error = e.to_string(),
                                            message = "Topic receiver failed forwarding to downstream channel"
                                        );
                                        return Err(Error::from(e));
                                    }
                                }
                            }
                            Ok(RecvDelivery::Lagged { missed }) => {
                                metrics.lag_events.with(LagEventAttributes { event_type: LagEventType::Notification }).events.add(1);
                                metrics.general.lagged_messages.add(missed);
                                if broadcast_on_lag == Some(TopicBroadcastOnLagPolicy::Disconnect) {
                                    metrics.lag_events.with(LagEventAttributes { event_type: LagEventType::Disconnect }).events.add(1);
                                    otel_warn!(
                                        "topic_receiver.lag_disconnect",
                                        topic = config.topic.as_ref(),
                                        missed = missed,
                                        message = "Topic receiver lagged and will disconnect."
                                    );
                                } else {
                                    otel_warn!(
                                        "topic_receiver.lagged",
                                        topic = config.topic.as_ref(),
                                        missed = missed,
                                        message = "Topic receiver lagged and skipped messages."
                                    );
                                }
                                tokio::task::consume_budget().await;
                            }
                            Err(Error::SubscriptionClosed) => break,
                            Err(e) => return Err(e),
                        }
                    }

                    _ = &mut drain_sleep => {}
                }
            }
            Ok(TerminalState::new(
                draining_deadline
                    .unwrap_or_else(|| Instant::now() + std::time::Duration::from_secs(1)),
                Self::terminal_snapshots(&mut metrics, &subscription),
            ))
        }
        .await;

        run_result
    }
}

#[cfg(test)]
mod tests {
    use super::{TOPIC_RECEIVER, TOPIC_RECEIVER_URN, TopicReceiver, TopicSubscriptionConfig};
    use otel_arrow_dfe_config::MetricLevel;
    use otel_arrow_dfe_config::node::NodeUserConfig;
    use otel_arrow_dfe_config::topic::TopicAckPropagationMode;
    use otel_arrow_dfe_engine::config::ReceiverConfig;
    use otel_arrow_dfe_engine::control::{
        AckMsg, Controllable, NodeControlMsg, pipeline_completion_msg_channel,
        runtime_ctrl_msg_channel,
    };
    use otel_arrow_dfe_engine::local::message::LocalSender;
    use otel_arrow_dfe_engine::message::Sender as PDataSender;
    use otel_arrow_dfe_engine::node::NodeWithPDataSender;
    use otel_arrow_dfe_engine::testing::exporter::create_test_pipeline_context;
    use otel_arrow_dfe_engine::testing::{
        create_not_send_channel, set_test_runtime_metrics, setup_test_runtime, test_node,
    };
    use otel_arrow_dfe_engine::topic::{
        PipelineTopicBinding, TopicBroadcastAckMode, TopicBroadcastOnLagPolicy, TopicBroker,
        TopicOptions, TopicSet, TrackedPublishOutcome,
    };
    use otel_arrow_dfe_otap::pdata::OtapPdata;
    use otel_arrow_dfe_otap::testing::{create_test_pdata, next_ack};
    use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn parse_config_defaults_to_broadcast() {
        let cfg = TopicReceiver::parse_config(&json!({"topic": "raw"})).expect("valid config");
        assert_eq!(cfg.topic.as_ref(), "raw");
        assert_eq!(cfg.subscription, TopicSubscriptionConfig::Broadcast {});
    }

    #[test]
    fn parse_config_balanced_requires_group() {
        let err = TopicReceiver::parse_config(&json!({
            "topic": "raw",
            "subscription": { "mode": "balanced" }
        }))
        .expect_err("balanced mode without group should fail");
        assert!(err.to_string().contains("missing field `group`"));
    }

    #[test]
    fn parse_config_broadcast_forbids_group() {
        let err = TopicReceiver::parse_config(&json!({
            "topic": "raw",
            "subscription": { "mode": "broadcast", "group": "workers" }
        }))
        .expect_err("broadcast mode with group should fail");
        assert!(err.to_string().contains("unknown field `group`"));
    }

    #[test]
    fn parse_config_rejects_empty_topic_name() {
        let err = TopicReceiver::parse_config(&json!({"topic": "   "}))
            .expect_err("empty topic name should fail");
        assert!(err.to_string().contains("topic name must be non-empty"));
    }

    #[test]
    fn parse_config_rejects_empty_balanced_group_name() {
        let err = TopicReceiver::parse_config(&json!({
            "topic": "raw",
            "subscription": { "mode": "balanced", "group": "   " }
        }))
        .expect_err("empty group name should fail");
        assert!(
            err.to_string()
                .contains("subscription group name must be non-empty")
        );
    }

    /// Scenario: a topic receiver subscribes to downstream completion notifications.
    /// Guarantees: a downstream ACK is propagated to the corresponding topic delivery outcome.
    #[test]
    fn bridges_downstream_ack_to_topic_outcome_when_enabled() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let broker = TopicBroker::<OtapPdata>::new();
            let topic_name = otel_arrow_dfe_config::TopicName::parse("ingress")
                .expect("topic name should parse");
            let base_handle = broker
                .create_in_memory_topic(
                    topic_name.clone(),
                    TopicOptions::Mixed {
                        balanced_capacity: 16,
                        broadcast_capacity: 16,
                        on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                        ack_mode: TopicBroadcastAckMode::First,
                    },
                )
                .expect("topic should be created");
            let receiver_handle = PipelineTopicBinding::from(base_handle.clone())
                .with_default_ack_propagation_mode(TopicAckPropagationMode::Auto);

            let receiver_set = TopicSet::new("receiver-set");
            _ = receiver_set.insert(topic_name.clone(), receiver_handle);

            let mut receiver_ctx = create_test_pipeline_context();
            receiver_ctx.set_topic_set(receiver_set);

            let receiver_node = test_node("topic_receiver");
            let mut receiver_user_cfg = NodeUserConfig::new_receiver_config(TOPIC_RECEIVER_URN);
            receiver_user_cfg.config = json!({
                "topic": "ingress",
                "subscription": {
                    "mode": "balanced",
                    "group": "sut-workers"
                }
            });

            let mut receiver = (TOPIC_RECEIVER.create)(
                receiver_ctx,
                receiver_node.clone(),
                Arc::new(receiver_user_cfg),
                &ReceiverConfig::new("topic_receiver"),
                &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
            )
            .expect("topic receiver should be created");

            let (receiver_output_tx, receiver_output_rx) = create_not_send_channel::<OtapPdata>(8);
            receiver
                .set_pdata_sender(
                    receiver_node.clone(),
                    "".into(),
                    PDataSender::Local(LocalSender::mpsc(receiver_output_tx)),
                )
                .expect("receiver output channel should be wired");

            let receiver_ctrl = receiver.control_sender();
            let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel::<OtapPdata>(32);
            let (pipeline_completion_tx, _pipeline_completion_rx) =
                pipeline_completion_msg_channel::<OtapPdata>(32);
            let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(64);
            let receiver_task = tokio::task::spawn_local(async move {
                receiver
                    .start(
                        runtime_ctrl_tx,
                        pipeline_completion_tx,
                        metrics_reporter,
                        otel_arrow_dfe_engine::Interests::empty(),
                        otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                    )
                    .await
            });

            let publisher = base_handle.tracked_publisher();
            let receipt = publisher
                .publish(Arc::new(create_test_pdata()))
                .await
                .expect("publish should succeed");

            let forwarded = tokio::time::timeout(Duration::from_secs(2), receiver_output_rx.recv())
                .await
                .expect("timed out waiting for receiver output")
                .expect("receiver output channel should stay open");

            let (_node_id, ack_for_receiver) = next_ack(AckMsg::new(forwarded))
                .expect("receiver should attach ack calldata for topic bridge");
            receiver_ctrl
                .send(NodeControlMsg::Ack(ack_for_receiver))
                .await
                .expect("failed to send ack control to topic receiver");

            let outcome = tokio::time::timeout(Duration::from_secs(2), receipt.wait_for_outcome())
                .await
                .expect("timed out waiting for tracked topic outcome");
            assert_eq!(outcome, TrackedPublishOutcome::Ack);

            receiver_ctrl
                .send(NodeControlMsg::Shutdown {
                    deadline: Instant::now() + Duration::from_secs(1),
                    reason: "test shutdown".to_owned(),
                })
                .await
                .expect("receiver shutdown should be sent");

            let receiver_result = receiver_task.await.expect("receiver task should join");
            assert!(receiver_result.is_ok(), "receiver should stop cleanly");
        });
    }

    /// Scenario: a broadcast topic receiver is disconnected after excessive lag.
    /// Guarantees: the receiver exits instead of waiting forever on its disconnected subscription.
    #[test]
    fn broadcast_receiver_stops_when_disconnected_on_lag() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let broker = TopicBroker::<OtapPdata>::new();
            let topic_name = otel_arrow_dfe_config::TopicName::parse("ingress")
                .expect("topic name should parse");
            let handle = broker
                .create_in_memory_topic(
                    topic_name.clone(),
                    TopicOptions::BroadcastOnly {
                        capacity: 4,
                        on_lag: TopicBroadcastOnLagPolicy::Disconnect,
                        ack_mode: TopicBroadcastAckMode::First,
                    },
                )
                .expect("topic should be created");

            let receiver_set = TopicSet::new("receiver-set");
            _ = receiver_set.insert(topic_name.clone(), handle.clone());

            let mut receiver_ctx = create_test_pipeline_context();
            receiver_ctx.set_topic_set(receiver_set);

            let receiver_node = test_node("topic_receiver");
            let mut receiver_user_cfg = NodeUserConfig::new_receiver_config(TOPIC_RECEIVER_URN);
            receiver_user_cfg.config = json!({
                "topic": "ingress",
                "subscription": { "mode": "broadcast" }
            });

            let mut receiver = (TOPIC_RECEIVER.create)(
                receiver_ctx,
                receiver_node.clone(),
                Arc::new(receiver_user_cfg),
                &ReceiverConfig::new("topic_receiver"),
                &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
            )
            .expect("topic receiver should be created");

            let (receiver_output_tx, receiver_output_rx) = create_not_send_channel::<OtapPdata>(1);
            receiver
                .set_pdata_sender(
                    receiver_node.clone(),
                    "".into(),
                    PDataSender::Local(LocalSender::mpsc(receiver_output_tx)),
                )
                .expect("receiver output channel should be wired");

            let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel::<OtapPdata>(32);
            let (pipeline_completion_tx, _pipeline_completion_rx) =
                pipeline_completion_msg_channel::<OtapPdata>(32);
            let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(64);
            let receiver_task = tokio::task::spawn_local(async move {
                receiver
                    .start(
                        runtime_ctrl_tx,
                        pipeline_completion_tx,
                        metrics_reporter,
                        otel_arrow_dfe_engine::Interests::empty(),
                        otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                    )
                    .await
            });

            handle
                .publish(Arc::new(create_test_pdata()))
                .await
                .expect("initial publish should succeed");

            let _ = tokio::time::timeout(Duration::from_secs(2), receiver_output_rx.recv())
                .await
                .expect("timed out waiting for initial receiver output")
                .expect("receiver should forward at least one message before lagging");

            for _ in 0..32 {
                handle
                    .publish(Arc::new(create_test_pdata()))
                    .await
                    .expect("publish should succeed");
            }

            let receiver_result = tokio::time::timeout(Duration::from_secs(2), receiver_task)
                .await
                .expect("receiver should stop after lag disconnect")
                .expect("receiver task should join");
            assert!(
                receiver_result.is_ok(),
                "receiver should stop cleanly after lag disconnect"
            );
        });
    }

    /// Scenario: receiver-first shutdown drains a topic receiver whose default
    /// Ack/Nack propagation is disabled.
    /// Guarantees: `DrainIngress` stops subscription polling and the receiver
    /// exits promptly without waiting for downstream terminal outcomes.
    #[test]
    fn drain_ingress_exits_promptly_when_ack_propagation_is_disabled() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let broker = TopicBroker::<OtapPdata>::new();
            let topic_name = otel_arrow_dfe_config::TopicName::parse("ingress")
                .expect("topic name should parse");
            let handle = broker
                .create_in_memory_topic(
                    topic_name.clone(),
                    TopicOptions::Mixed {
                        balanced_capacity: 16,
                        broadcast_capacity: 16,
                        on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                        ack_mode: TopicBroadcastAckMode::First,
                    },
                )
                .expect("topic should be created");

            let receiver_set = TopicSet::new("receiver-set");
            _ = receiver_set.insert(
                topic_name.clone(),
                PipelineTopicBinding::from(handle.clone()),
            );

            let mut receiver_ctx = create_test_pipeline_context();
            receiver_ctx.set_topic_set(receiver_set);

            let receiver_node = test_node("topic_receiver");
            let mut receiver_user_cfg = NodeUserConfig::new_receiver_config(TOPIC_RECEIVER_URN);
            receiver_user_cfg.config = json!({
                "topic": "ingress",
                "subscription": {
                    "mode": "balanced",
                    "group": "sut-workers"
                }
            });

            let mut receiver = (TOPIC_RECEIVER.create)(
                receiver_ctx,
                receiver_node.clone(),
                Arc::new(receiver_user_cfg),
                &ReceiverConfig::new("topic_receiver"),
                &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
            )
            .expect("topic receiver should be created");

            let (receiver_output_tx, _receiver_output_rx) = create_not_send_channel::<OtapPdata>(8);
            receiver
                .set_pdata_sender(
                    receiver_node.clone(),
                    "".into(),
                    PDataSender::Local(LocalSender::mpsc(receiver_output_tx)),
                )
                .expect("receiver output channel should be wired");

            let receiver_ctrl = receiver.control_sender();
            let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel::<OtapPdata>(32);
            let (pipeline_completion_tx, _pipeline_completion_rx) =
                pipeline_completion_msg_channel::<OtapPdata>(32);
            let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(64);
            let receiver_task = tokio::task::spawn_local(async move {
                receiver
                    .start(
                        runtime_ctrl_tx,
                        pipeline_completion_tx,
                        metrics_reporter,
                        otel_arrow_dfe_engine::Interests::empty(),
                        otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                    )
                    .await
            });

            receiver_ctrl
                .send(NodeControlMsg::DrainIngress {
                    deadline: Instant::now() + Duration::from_secs(1),
                    reason: "test drain".to_owned(),
                })
                .await
                .expect("receiver drain should be sent");

            let terminal_state = tokio::time::timeout(Duration::from_secs(2), receiver_task)
                .await
                .expect("receiver should exit promptly after drain ingress")
                .expect("receiver task should join")
                .expect("receiver should stop cleanly");
            assert!(
                terminal_state.deadline() > Instant::now(),
                "receiver should return the drain deadline terminal state"
            );
        });
    }

    /// Scenario: receiver-first shutdown hits a topic receiver after it has
    /// already forwarded a tracked message with Ack/Nack propagation enabled.
    /// Guarantees: the receiver stops polling new topic deliveries, stays alive
    /// until the downstream terminal outcome is bridged, then exits promptly.
    #[test]
    fn drain_ingress_waits_for_forwarded_tracked_message_then_exits() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let broker = TopicBroker::<OtapPdata>::new();
            let topic_name = otel_arrow_dfe_config::TopicName::parse("ingress")
                .expect("topic name should parse");
            let base_handle = broker
                .create_in_memory_topic(
                    topic_name.clone(),
                    TopicOptions::Mixed {
                        balanced_capacity: 16,
                        broadcast_capacity: 16,
                        on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                        ack_mode: TopicBroadcastAckMode::First,
                    },
                )
                .expect("topic should be created");
            let receiver_handle = PipelineTopicBinding::from(base_handle.clone())
                .with_default_ack_propagation_mode(TopicAckPropagationMode::Auto);

            let receiver_set = TopicSet::new("receiver-set");
            _ = receiver_set.insert(topic_name.clone(), receiver_handle);

            let mut receiver_ctx = create_test_pipeline_context();
            receiver_ctx.set_topic_set(receiver_set);

            let receiver_node = test_node("topic_receiver");
            let mut receiver_user_cfg = NodeUserConfig::new_receiver_config(TOPIC_RECEIVER_URN);
            receiver_user_cfg.config = json!({
                "topic": "ingress",
                "subscription": {
                    "mode": "balanced",
                    "group": "sut-workers"
                }
            });

            let mut receiver = (TOPIC_RECEIVER.create)(
                receiver_ctx,
                receiver_node.clone(),
                Arc::new(receiver_user_cfg),
                &ReceiverConfig::new("topic_receiver"),
                &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
            )
            .expect("topic receiver should be created");

            let (receiver_output_tx, receiver_output_rx) = create_not_send_channel::<OtapPdata>(8);
            receiver
                .set_pdata_sender(
                    receiver_node.clone(),
                    "".into(),
                    PDataSender::Local(LocalSender::mpsc(receiver_output_tx)),
                )
                .expect("receiver output channel should be wired");

            let receiver_ctrl = receiver.control_sender();
            let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel::<OtapPdata>(32);
            let (pipeline_completion_tx, _pipeline_completion_rx) =
                pipeline_completion_msg_channel::<OtapPdata>(32);
            let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(64);
            let receiver_task = tokio::task::spawn_local(async move {
                receiver
                    .start(
                        runtime_ctrl_tx,
                        pipeline_completion_tx,
                        metrics_reporter,
                        otel_arrow_dfe_engine::Interests::empty(),
                        otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                    )
                    .await
            });

            let publisher = base_handle.tracked_publisher();
            let receipt = publisher
                .publish(Arc::new(create_test_pdata()))
                .await
                .expect("publish should succeed");

            let forwarded = tokio::time::timeout(Duration::from_secs(2), receiver_output_rx.recv())
                .await
                .expect("timed out waiting for receiver output")
                .expect("receiver output channel should stay open");

            receiver_ctrl
                .send(NodeControlMsg::DrainIngress {
                    deadline: Instant::now() + Duration::from_secs(2),
                    reason: "test drain".to_owned(),
                })
                .await
                .expect("receiver drain should be sent");

            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                !receiver_task.is_finished(),
                "receiver should wait for the already-forwarded tracked message outcome"
            );

            let (_node_id, ack_for_receiver) = next_ack(AckMsg::new(forwarded))
                .expect("receiver should attach ack calldata for topic bridge");
            receiver_ctrl
                .send(NodeControlMsg::Ack(ack_for_receiver))
                .await
                .expect("failed to send ack control to topic receiver");

            let outcome = tokio::time::timeout(Duration::from_secs(2), receipt.wait_for_outcome())
                .await
                .expect("timed out waiting for tracked topic outcome");
            assert_eq!(outcome, TrackedPublishOutcome::Ack);

            let receiver_result = tokio::time::timeout(Duration::from_secs(2), receiver_task)
                .await
                .expect("receiver should exit once the tracked outcome is bridged")
                .expect("receiver task should join");
            assert!(receiver_result.is_ok(), "receiver should stop cleanly");
        });
    }

    /// Scenario: receiver-first shutdown reaches a topic receiver while it is
    /// blocked trying to forward into a full downstream channel.
    /// Guarantees: `DrainIngress` keeps control responsiveness, aborts the
    /// unsent topic message, and exits promptly instead of deadlocking on the
    /// blocked send.
    #[test]
    fn drain_ingress_interrupts_blocked_forward_when_ack_propagation_is_disabled() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let broker = TopicBroker::<OtapPdata>::new();
            let topic_name = otel_arrow_dfe_config::TopicName::parse("ingress")
                .expect("topic name should parse");
            let handle = broker
                .create_in_memory_topic(
                    topic_name.clone(),
                    TopicOptions::Mixed {
                        balanced_capacity: 16,
                        broadcast_capacity: 16,
                        on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                        ack_mode: TopicBroadcastAckMode::First,
                    },
                )
                .expect("topic should be created");

            let receiver_set = TopicSet::new("receiver-set");
            _ = receiver_set.insert(
                topic_name.clone(),
                PipelineTopicBinding::from(handle.clone()),
            );

            let mut receiver_ctx = create_test_pipeline_context();
            receiver_ctx.set_topic_set(receiver_set);

            let receiver_node = test_node("topic_receiver");
            let mut receiver_user_cfg = NodeUserConfig::new_receiver_config(TOPIC_RECEIVER_URN);
            receiver_user_cfg.config = json!({
                "topic": "ingress",
                "subscription": {
                    "mode": "balanced",
                    "group": "sut-workers"
                }
            });

            let mut receiver = (TOPIC_RECEIVER.create)(
                receiver_ctx,
                receiver_node.clone(),
                Arc::new(receiver_user_cfg),
                &ReceiverConfig::new("topic_receiver"),
                &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
            )
            .expect("topic receiver should be created");

            let (receiver_output_tx, _receiver_output_rx) = create_not_send_channel::<OtapPdata>(1);
            receiver
                .set_pdata_sender(
                    receiver_node.clone(),
                    "".into(),
                    PDataSender::Local(LocalSender::mpsc(receiver_output_tx)),
                )
                .expect("receiver output channel should be wired");

            let receiver_ctrl = receiver.control_sender();
            let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel::<OtapPdata>(32);
            let (pipeline_completion_tx, _pipeline_completion_rx) =
                pipeline_completion_msg_channel::<OtapPdata>(32);
            let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(64);
            let receiver_task = tokio::task::spawn_local(async move {
                receiver
                    .start(
                        runtime_ctrl_tx,
                        pipeline_completion_tx,
                        metrics_reporter,
                        otel_arrow_dfe_engine::Interests::empty(),
                        otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                    )
                    .await
            });

            handle
                .publish(Arc::new(create_test_pdata()))
                .await
                .expect("first publish should succeed");
            tokio::time::sleep(Duration::from_millis(100)).await;

            handle
                .publish(Arc::new(create_test_pdata()))
                .await
                .expect("second publish should succeed");
            tokio::time::sleep(Duration::from_millis(100)).await;

            receiver_ctrl
                .send(NodeControlMsg::DrainIngress {
                    deadline: Instant::now() + Duration::from_secs(1),
                    reason: "test drain".to_owned(),
                })
                .await
                .expect("receiver drain should be sent");

            let receiver_result = tokio::time::timeout(Duration::from_secs(2), receiver_task)
                .await
                .expect("receiver should exit promptly after interrupting a blocked forward")
                .expect("receiver task should join");
            assert!(receiver_result.is_ok(), "receiver should stop cleanly");
        });
    }

    /// Scenario: A broadcast `topic_receiver` forwards one message into a full capacity-1 downstream
    /// channel, holds a second message in `pending_forward`, and leaves two more unread in the ring.
    /// Guarantees: `CollectTelemetry` reports `topic.broadcast.subscriber.unread.messages == 2`,
    /// excluding both downstream-delivered and in-flight `pending_forward` messages.
    #[test]
    fn broadcast_receiver_reports_unread_messages_on_collect_telemetry() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let broker = TopicBroker::<OtapPdata>::new();
            let topic_name = otel_arrow_dfe_config::TopicName::parse("broadcast_metrics")
                .expect("topic name should parse");
            let handle = broker
                .create_in_memory_topic(
                    topic_name.clone(),
                    TopicOptions::BroadcastOnly {
                        capacity: 8,
                        on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                        ack_mode: TopicBroadcastAckMode::First,
                    },
                )
                .expect("topic should be created");

            let receiver_set = TopicSet::new("receiver-set");
            _ = receiver_set.insert(
                topic_name.clone(),
                PipelineTopicBinding::from(handle.clone()),
            );

            let mut receiver_ctx = create_test_pipeline_context();
            receiver_ctx.set_topic_set(receiver_set);

            let receiver_node = test_node("topic_receiver");
            let mut receiver_user_cfg = NodeUserConfig::new_receiver_config(TOPIC_RECEIVER_URN);
            receiver_user_cfg.config = json!({
                "topic": "broadcast_metrics",
                "subscription": { "mode": "broadcast" }
            });

            let mut receiver = (TOPIC_RECEIVER.create)(
                receiver_ctx,
                receiver_node.clone(),
                Arc::new(receiver_user_cfg),
                &ReceiverConfig::new("topic_receiver"),
                &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
            )
            .expect("topic receiver should be created");

            // Capacity 1 downstream channel without draining it: message 1 fills the
            // downstream channel, message 2 blocks in pending_forward, and messages 3-4
            // remain unread in the ring.
            let (receiver_output_tx, receiver_output_rx) = create_not_send_channel::<OtapPdata>(1);
            receiver
                .set_pdata_sender(
                    receiver_node,
                    "".into(),
                    PDataSender::Local(LocalSender::mpsc(receiver_output_tx)),
                )
                .expect("receiver output channel should be wired");

            let receiver_ctrl = receiver.control_sender();
            let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel::<OtapPdata>(32);
            let (pipeline_completion_tx, _pipeline_completion_rx) =
                pipeline_completion_msg_channel::<OtapPdata>(32);
            let (metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(64);
            let receiver_task = tokio::task::spawn_local(async move {
                receiver
                    .start(
                        runtime_ctrl_tx,
                        pipeline_completion_tx,
                        metrics_reporter,
                        otel_arrow_dfe_engine::Interests::empty(),
                        otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                    )
                    .await
            });

            async fn collect_unread_messages(
                receiver_ctrl: &otel_arrow_dfe_engine::message::Sender<NodeControlMsg<OtapPdata>>,
            ) -> u64 {
                let (flush_tx, flush_rx) = MetricsReporter::create_new_and_receiver(64);
                receiver_ctrl
                    .send(NodeControlMsg::CollectTelemetry {
                        metrics_reporter: flush_rx,
                    })
                    .await
                    .expect("CollectTelemetry should send");
                let snapshot = tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        let s = flush_tx.recv_async().await.expect("metric snapshot");
                        if s.descriptor().name == "topic.broadcast.subscriber" {
                            break s;
                        }
                    }
                })
                .await
                .expect("timed out waiting for topic.broadcast.subscriber snapshot");
                let metric_idx = snapshot
                    .descriptor()
                    .metrics
                    .iter()
                    .position(|m| m.name == "unread.messages")
                    .expect("unread.messages metric exists");
                snapshot.get_metrics()[metric_idx].to_u64_lossy()
            }

            // Publish message 1 and wait until it occupies the capacity-1 downstream channel.
            handle
                .publish(Arc::new(create_test_pdata()))
                .await
                .expect("first publish should succeed");
            tokio::time::timeout(Duration::from_secs(2), async {
                while receiver_output_rx.is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("first message should fill downstream channel");

            // Publish message 2 and wait until the receiver dequeues it into pending_forward
            // (leaving zero unread messages in the ring and halting ring reads).
            handle
                .publish(Arc::new(create_test_pdata()))
                .await
                .expect("second publish should succeed");
            tokio::time::timeout(Duration::from_secs(2), async {
                while collect_unread_messages(&receiver_ctrl).await != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("second message should enter pending_forward");

            // Publish 2 more messages while the receiver is blocked in pending_forward.
            for _ in 0..2 {
                handle
                    .publish(Arc::new(create_test_pdata()))
                    .await
                    .expect("queued publish should succeed");
            }

            assert_eq!(collect_unread_messages(&receiver_ctrl).await, 2);

            drop(metrics_rx);
            receiver_ctrl
                .send(NodeControlMsg::Shutdown {
                    deadline: Instant::now() + Duration::from_secs(1),
                    reason: "test shutdown".to_owned(),
                })
                .await
                .expect("shutdown should send");
            let receiver_result = tokio::time::timeout(Duration::from_secs(2), receiver_task)
                .await
                .expect("receiver should stop promptly after shutdown")
                .expect("receiver task should join");
            assert!(receiver_result.is_ok(), "receiver should stop cleanly");
        });
    }

    /// Scenario: A broadcast `topic_receiver` with `on_lag: Disconnect` falls behind a 2-slot
    /// ring after 4 publishes, causing its subscription to lag-disconnect and terminate naturally.
    /// Guarantees: The receiver exits cleanly and emits a terminal `topic.broadcast.subscriber`
    /// snapshot with `unread.messages == 0`.
    #[test]
    fn broadcast_receiver_emits_zero_unread_terminal_snapshot_on_disconnect() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let broker = TopicBroker::<OtapPdata>::new();
            let topic_name = otel_arrow_dfe_config::TopicName::parse("broadcast_disconnect")
                .expect("topic name should parse");
            let handle = broker
                .create_in_memory_topic(
                    topic_name.clone(),
                    TopicOptions::BroadcastOnly {
                        capacity: 2,
                        on_lag: TopicBroadcastOnLagPolicy::Disconnect,
                        ack_mode: TopicBroadcastAckMode::First,
                    },
                )
                .expect("topic should be created");

            let receiver_set = TopicSet::new("receiver-set");
            _ = receiver_set.insert(topic_name, PipelineTopicBinding::from(handle.clone()));

            let mut receiver_ctx = create_test_pipeline_context();
            receiver_ctx.set_topic_set(receiver_set);

            let receiver_node = test_node("topic_receiver");
            let mut receiver_user_cfg = NodeUserConfig::new_receiver_config(TOPIC_RECEIVER_URN);
            receiver_user_cfg.config = json!({
                "topic": "broadcast_disconnect",
                "subscription": { "mode": "broadcast" }
            });

            let mut receiver = (TOPIC_RECEIVER.create)(
                receiver_ctx,
                receiver_node.clone(),
                Arc::new(receiver_user_cfg),
                &ReceiverConfig::new("topic_receiver"),
                &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
            )
            .expect("topic receiver should be created");

            let (receiver_output_tx, _receiver_output_rx) = create_not_send_channel::<OtapPdata>(4);
            receiver
                .set_pdata_sender(
                    receiver_node,
                    "".into(),
                    PDataSender::Local(LocalSender::mpsc(receiver_output_tx)),
                )
                .expect("receiver output channel should be wired");

            // Overwrite the 2-slot ring before the receiver starts polling so its
            // subscription observes Lagged + Disconnect and closes naturally.
            for _ in 0..4 {
                handle
                    .publish(Arc::new(create_test_pdata()))
                    .await
                    .expect("publish should succeed");
            }

            let _receiver_ctrl = receiver.control_sender();
            let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel::<OtapPdata>(32);
            let (pipeline_completion_tx, _pipeline_completion_rx) =
                pipeline_completion_msg_channel::<OtapPdata>(32);
            let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(64);
            let terminal = tokio::time::timeout(
                Duration::from_secs(2),
                receiver.start(
                    runtime_ctrl_tx,
                    pipeline_completion_tx,
                    metrics_reporter,
                    otel_arrow_dfe_engine::Interests::empty(),
                    otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                ),
            )
            .await
            .expect("receiver should exit after lag disconnect")
            .expect("receiver should exit cleanly on disconnect");

            let snapshots = terminal.into_metrics();
            let subscriber_snap = snapshots
                .iter()
                .find(|s| s.descriptor().name == "topic.broadcast.subscriber")
                .expect("terminal snapshots must include topic.broadcast.subscriber");
            let unread_idx = subscriber_snap
                .descriptor()
                .metrics
                .iter()
                .position(|m| m.name == "unread.messages")
                .expect("unread.messages metric exists");
            assert_eq!(subscriber_snap.get_metrics()[unread_idx].to_u64_lossy(), 0);
        });
    }

    /// Scenario: A broadcast topic receiver starts with `runtime_metrics: none` while unread
    /// messages sit in the ring, then collects telemetry and shuts down.
    /// Guarantees: Neither periodic telemetry nor terminal snapshots emit
    /// `topic.broadcast.subscriber`.
    #[test]
    fn broadcast_receiver_omits_unread_gauge_when_runtime_metrics_none() {
        let rt = setup_test_runtime();
        rt.block_on(async move {
            let broker = TopicBroker::<OtapPdata>::new();
            let topic_name = otel_arrow_dfe_config::TopicName::parse("broadcast_metrics_none")
                .expect("topic name should parse");
            let handle = broker
                .create_in_memory_topic(
                    topic_name.clone(),
                    TopicOptions::BroadcastOnly {
                        capacity: 4,
                        on_lag: TopicBroadcastOnLagPolicy::DropOldest,
                        ack_mode: TopicBroadcastAckMode::First,
                    },
                )
                .expect("topic should be created");

            let receiver_set = TopicSet::new("receiver-set");
            _ = receiver_set.insert(topic_name, PipelineTopicBinding::from(handle.clone()));

            let mut receiver_ctx = create_test_pipeline_context();
            set_test_runtime_metrics(&mut receiver_ctx, MetricLevel::None);
            receiver_ctx.set_topic_set(receiver_set);

            let receiver_node = test_node("topic_receiver");
            let mut receiver_user_cfg = NodeUserConfig::new_receiver_config(TOPIC_RECEIVER_URN);
            receiver_user_cfg.config = json!({
                "topic": "broadcast_metrics_none",
                "subscription": { "mode": "broadcast" }
            });

            let mut receiver = (TOPIC_RECEIVER.create)(
                receiver_ctx,
                receiver_node.clone(),
                Arc::new(receiver_user_cfg),
                &ReceiverConfig::new("topic_receiver"),
                &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
            )
            .expect("topic receiver should be created");

            let (receiver_output_tx, _receiver_output_rx) = create_not_send_channel::<OtapPdata>(1);
            receiver
                .set_pdata_sender(
                    receiver_node,
                    "".into(),
                    PDataSender::Local(LocalSender::mpsc(receiver_output_tx)),
                )
                .expect("receiver output channel should be wired");

            handle
                .publish(Arc::new(create_test_pdata()))
                .await
                .expect("publish should succeed");

            let receiver_ctrl = receiver.control_sender();
            let (runtime_ctrl_tx, _runtime_ctrl_rx) = runtime_ctrl_msg_channel::<OtapPdata>(32);
            let (pipeline_completion_tx, _pipeline_completion_rx) =
                pipeline_completion_msg_channel::<OtapPdata>(32);
            let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(64);
            let receiver_task = tokio::task::spawn_local(async move {
                receiver
                    .start(
                        runtime_ctrl_tx,
                        pipeline_completion_tx,
                        metrics_reporter,
                        otel_arrow_dfe_engine::Interests::empty(),
                        otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                    )
                    .await
            });

            let (flush_tx, flush_rx) = MetricsReporter::create_new_and_receiver(64);
            receiver_ctrl
                .send(NodeControlMsg::CollectTelemetry {
                    metrics_reporter: flush_rx,
                })
                .await
                .expect("CollectTelemetry should send");
            tokio::time::timeout(Duration::from_secs(2), async {
                while let Ok(s) = flush_tx.recv_async().await {
                    assert_ne!(
                        s.descriptor().name,
                        "topic.broadcast.subscriber",
                        "broadcast unread gauge must not be registered at runtime_metrics: none"
                    );
                }
            })
            .await
            .expect("timed out waiting for CollectTelemetry flush");

            receiver_ctrl
                .send(NodeControlMsg::Shutdown {
                    deadline: Instant::now() + Duration::from_secs(1),
                    reason: "test shutdown".to_owned(),
                })
                .await
                .expect("shutdown should send");
            let terminal = tokio::time::timeout(Duration::from_secs(2), receiver_task)
                .await
                .expect("receiver should stop promptly after shutdown")
                .expect("receiver task should join")
                .expect("receiver should exit cleanly");
            assert!(
                terminal
                    .into_metrics()
                    .iter()
                    .all(|s| s.descriptor().name != "topic.broadcast.subscriber")
            );
        });
    }
}
