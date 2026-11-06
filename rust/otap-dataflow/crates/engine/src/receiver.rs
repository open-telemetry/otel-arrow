// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Receiver wrapper used to provide a unified interface to the pipeline engine that abstracts over
//! the fact that receiver implementations may be `!Send` or `Send`.
//!
//! For more details on the `!Send` implementation of a receiver, see [`local::Receiver`].
//! See [`shared::Receiver`] for the Send implementation.

use crate::Interests;
use crate::channel_metrics::ChannelMetricsRegistry;
use crate::channel_mode::{LocalMode, SharedMode, wrap_node_control_channel_metrics};
use crate::config::ReceiverConfig;
use crate::context::PipelineContext;
use crate::control::{
    Controllable, NodeControlMsg, PipelineCompletionMsgSender, RuntimeCtrlMsgSender,
};
use crate::effect_handler::SourceTagging;
use crate::entity_context::NodeTelemetryGuard;
use crate::error::{Error, ReceiverErrorKind};
use crate::local::message::{LocalReceiver, LocalSender};
use crate::local::receiver as local;
use crate::message::{Receiver, Sender};
use crate::node::{Node, NodeId, NodeWithPDataSender};
use crate::pdata_context::{ContextMaterializationPlan, NodeBindings};
use crate::readiness::{ReadinessProbe, ReadinessSignaller};
use crate::runtime_services::PipelineRuntimeServices;
use crate::shared::message::{SharedReceiver, SharedSender};
use crate::shared::receiver as shared;
use crate::terminal_state::{TerminalMetricsDeadline, TerminalState};
use otel_arrow_dfe_channel::error::SendError;
use otel_arrow_dfe_channel::mpsc;
use otel_arrow_dfe_config::PortName;
#[cfg(any(test, feature = "test-utils"))]
use otel_arrow_dfe_config::context::authorized_identity::AuthorizedIdentityPolicy;
#[cfg(any(test, feature = "test-utils"))]
use otel_arrow_dfe_config::context::transport_policy::CompiledHeaderCapturePolicy;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use std::collections::HashMap;
use std::sync::Arc;

/// Data-type-specific materialization installed on receiver effect handlers.
pub struct ReceiverContextMaterialization<PData> {
    pub(crate) plan: ContextMaterializationPlan,
    materialize: fn(&mut PData, &ContextMaterializationPlan),
}

impl<PData> Clone for ReceiverContextMaterialization<PData> {
    fn clone(&self) -> Self {
        Self {
            plan: self.plan.clone(),
            materialize: self.materialize,
        }
    }
}

impl<PData> ReceiverContextMaterialization<PData> {
    pub(crate) fn new(
        plan: ContextMaterializationPlan,
        materialize: fn(&mut PData, &ContextMaterializationPlan),
    ) -> Self {
        Self { plan, materialize }
    }

    pub(crate) fn apply(&self, data: &mut PData) {
        (self.materialize)(data, &self.plan);
    }
}

/// Returns bindings for the legacy policy setters, creating handler-local
/// bindings that retain any installed materialization plan.
///
/// TODO(4541): This will be removed in migration step 5.
#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn legacy_bindings_mut<'a, PData>(
    bindings: &'a mut Option<Arc<NodeBindings>>,
    materialization: Option<&ReceiverContextMaterialization<PData>>,
) -> &'a mut NodeBindings {
    Arc::make_mut(bindings.get_or_insert_with(|| {
        let mut bindings = NodeBindings::default();
        if let Some(materialization) = materialization {
            bindings.set_materialization_plan(materialization.plan.clone());
        }
        Arc::new(bindings)
    }))
}

/// Engine-managed startup-readiness state carried by a receiver wrapper.
///
/// Receiver factories opt in through [`ReceiverWrapper::with_startup_readiness`];
/// callers do not construct this state directly.
pub struct ReceiverStartupReadiness {
    probe: Option<ReadinessProbe>,
    signaller: ReadinessSignaller,
}

/// A wrapper for the receiver that allows for both `Send` and `!Send` receivers.
///
/// Note: This is useful for creating a single interface for the receiver regardless of their
/// 'sendability'.
pub enum ReceiverWrapper<PData> {
    /// A receiver with a `!Send` implementation.
    Local {
        /// Index node identifier.
        node_id: NodeId,
        /// The user configuration for the node, including its name and channel settings.
        user_config: Arc<NodeUserConfig>,
        /// The runtime configuration for the node.
        runtime_config: ReceiverConfig,
        /// The receiver instance.
        receiver: Box<dyn local::Receiver<PData>>,
        /// A sender for control messages.
        control_sender: LocalSender<NodeControlMsg<PData>>,
        /// A receiver for control messages.
        control_receiver: LocalReceiver<NodeControlMsg<PData>>,
        /// Senders for PData messages per output port.
        /// Uses the generic `Sender` so local receivers can still target shared channels when
        /// mixed local/shared wiring requires it.
        pdata_senders: HashMap<PortName, Sender<PData>>,
        /// A receiver for pdata messages.
        pdata_receiver: Option<LocalReceiver<PData>>,
        /// Telemetry guard for node lifecycle cleanup.
        telemetry: Option<NodeTelemetryGuard>,
        /// Whether outgoing messages need source node tagging.
        source_tag: SourceTagging,
        /// Pipeline plan for materializing selected composites.
        context_materialization_plan: Option<ReceiverContextMaterialization<PData>>,
        /// Runtime bindings: compiler-owned when constructed by the pipeline factory,
        /// or wrapper-local when created by the legacy policy builders.
        node_bindings: Option<Arc<NodeBindings>>,
        /// Optional startup-readiness gate for runtime initialization.
        readiness: Option<ReceiverStartupReadiness>,
    },
    /// A receiver with a `Send` implementation.
    Shared {
        /// Index node identifier.
        node_id: NodeId,
        /// The user configuration for the node, including its name and channel settings.
        user_config: Arc<NodeUserConfig>,
        /// The runtime configuration for the node.
        runtime_config: ReceiverConfig,
        /// The receiver instance.
        receiver: Box<dyn shared::Receiver<PData>>,
        /// A sender for control messages.
        control_sender: SharedSender<NodeControlMsg<PData>>,
        /// A receiver for control messages.
        control_receiver: SharedReceiver<NodeControlMsg<PData>>,
        /// Senders for PData messages per output port.
        /// Uses `SharedSender` to keep the shared receiver `Send` for multi-threaded execution.
        pdata_senders: HashMap<PortName, SharedSender<PData>>,
        /// A receiver for pdata messages.
        pdata_receiver: Option<SharedReceiver<PData>>,
        /// Telemetry guard for node lifecycle cleanup.
        telemetry: Option<NodeTelemetryGuard>,
        /// Whether outgoing messages need source node tagging.
        source_tag: SourceTagging,
        /// Pipeline plan for materializing selected composites.
        context_materialization_plan: Option<ReceiverContextMaterialization<PData>>,
        /// Runtime bindings: compiler-owned when constructed by the pipeline factory,
        /// or wrapper-local when created by the legacy policy builders.
        node_bindings: Option<Arc<NodeBindings>>,
        /// Optional startup-readiness gate for runtime initialization.
        readiness: Option<ReceiverStartupReadiness>,
    },
}

#[async_trait::async_trait(?Send)]
impl<PData> Controllable<PData> for ReceiverWrapper<PData> {
    /// Returns the control message sender for the receiver.
    fn control_sender(&self) -> Sender<NodeControlMsg<PData>> {
        match self {
            ReceiverWrapper::Local { control_sender, .. } => Sender::Local(control_sender.clone()),
            ReceiverWrapper::Shared { control_sender, .. } => {
                Sender::Shared(control_sender.clone())
            }
        }
    }
}

impl<PData> ReceiverWrapper<PData> {
    /// Creates a new `ReceiverWrapper` with the given receiver and configuration.
    pub fn local<R>(
        receiver: R,
        node_id: NodeId,
        user_config: Arc<NodeUserConfig>,
        config: &ReceiverConfig,
    ) -> Self
    where
        R: local::Receiver<PData> + 'static,
    {
        let (control_sender, control_receiver) =
            mpsc::Channel::new(config.control_channel.capacity);

        ReceiverWrapper::Local {
            node_id,
            user_config,
            runtime_config: config.clone(),
            receiver: Box::new(receiver),
            control_sender: LocalSender::mpsc(control_sender),
            control_receiver: LocalReceiver::mpsc(control_receiver),
            pdata_senders: HashMap::new(),
            pdata_receiver: None,
            telemetry: None,
            source_tag: SourceTagging::Disabled,
            context_materialization_plan: None,
            node_bindings: None,
            readiness: None,
        }
    }

    /// Creates a new `ReceiverWrapper` with the given receiver and configuration.
    pub fn shared<R>(
        receiver: R,
        node_id: NodeId,
        user_config: Arc<NodeUserConfig>,
        config: &ReceiverConfig,
    ) -> Self
    where
        R: shared::Receiver<PData> + 'static,
    {
        let (control_sender, control_receiver) =
            tokio::sync::mpsc::channel(config.control_channel.capacity);

        ReceiverWrapper::Shared {
            node_id,
            user_config,
            runtime_config: config.clone(),
            receiver: Box::new(receiver),
            control_sender: SharedSender::mpsc(control_sender),
            control_receiver: SharedReceiver::mpsc(control_receiver),
            pdata_senders: HashMap::new(),
            pdata_receiver: None,
            telemetry: None,
            source_tag: SourceTagging::Disabled,
            context_materialization_plan: None,
            node_bindings: None,
            readiness: None,
        }
    }

    /// Opts this receiver into pipeline startup readiness.
    ///
    /// The receiver must call `EffectHandler::signal_ready` after completing
    /// fallible runtime initialization and before entering its main loop.
    #[must_use]
    pub fn with_startup_readiness(mut self) -> Self {
        let (signaller, probe) = ReadinessSignaller::pair_with_external_timeout();
        let readiness = ReceiverStartupReadiness {
            probe: Some(probe),
            signaller,
        };
        match &mut self {
            ReceiverWrapper::Local {
                readiness: slot, ..
            }
            | ReceiverWrapper::Shared {
                readiness: slot, ..
            } => *slot = Some(readiness),
        }
        self
    }

    pub(crate) fn take_startup_readiness_probe(&mut self) -> Option<ReadinessProbe> {
        match self {
            ReceiverWrapper::Local { readiness, .. }
            | ReceiverWrapper::Shared { readiness, .. } => {
                readiness.as_mut().and_then(|state| state.probe.take())
            }
        }
    }

    pub(crate) fn with_node_telemetry_guard(self, guard: NodeTelemetryGuard) -> Self {
        match self {
            ReceiverWrapper::Local {
                node_id,
                user_config,
                runtime_config,
                receiver,
                control_sender,
                control_receiver,
                pdata_senders,
                pdata_receiver,
                source_tag,
                context_materialization_plan,
                node_bindings,
                readiness,
                ..
            } => ReceiverWrapper::Local {
                node_id,
                user_config,
                runtime_config,
                receiver,
                control_sender,
                control_receiver,
                pdata_senders,
                pdata_receiver,
                telemetry: Some(guard),
                source_tag,
                context_materialization_plan,
                node_bindings,
                readiness,
            },
            ReceiverWrapper::Shared {
                node_id,
                user_config,
                runtime_config,
                receiver,
                control_sender,
                control_receiver,
                pdata_senders,
                pdata_receiver,
                source_tag,
                context_materialization_plan,
                node_bindings,
                readiness,
                ..
            } => ReceiverWrapper::Shared {
                node_id,
                user_config,
                runtime_config,
                receiver,
                control_sender,
                control_receiver,
                pdata_senders,
                pdata_receiver,
                telemetry: Some(guard),
                source_tag,
                context_materialization_plan,
                node_bindings,
                readiness,
            },
        }
    }

    pub(crate) const fn take_telemetry_guard(&mut self) -> Option<NodeTelemetryGuard> {
        match self {
            ReceiverWrapper::Local { telemetry, .. } => telemetry.take(),
            ReceiverWrapper::Shared { telemetry, .. } => telemetry.take(),
        }
    }

    pub(crate) fn with_control_channel_metrics(
        self,
        pipeline_ctx: &PipelineContext,
        channel_metrics: &mut ChannelMetricsRegistry,
        channel_metrics_enabled: bool,
    ) -> Self {
        match self {
            ReceiverWrapper::Local {
                node_id,
                runtime_config,
                control_sender,
                control_receiver,
                user_config,
                receiver,
                pdata_senders,
                pdata_receiver,
                telemetry,
                source_tag,
                context_materialization_plan,
                node_bindings,
                readiness,
                ..
            } => {
                let (control_sender, control_receiver) =
                    wrap_node_control_channel_metrics::<LocalMode, NodeControlMsg<PData>>(
                        node_id.name.as_ref(),
                        pipeline_ctx,
                        channel_metrics,
                        channel_metrics_enabled,
                        runtime_config.control_channel.capacity as u64,
                        control_sender,
                        control_receiver,
                    );

                ReceiverWrapper::Local {
                    node_id,
                    user_config,
                    runtime_config,
                    receiver,
                    control_sender,
                    control_receiver,
                    pdata_senders,
                    pdata_receiver,
                    telemetry,
                    source_tag,
                    context_materialization_plan,
                    node_bindings,
                    readiness,
                }
            }
            ReceiverWrapper::Shared {
                node_id,
                runtime_config,
                control_sender,
                control_receiver,
                user_config,
                receiver,
                pdata_senders,
                pdata_receiver,
                telemetry,
                source_tag,
                context_materialization_plan,
                node_bindings,
                readiness,
                ..
            } => {
                let (control_sender, control_receiver) =
                    wrap_node_control_channel_metrics::<SharedMode, NodeControlMsg<PData>>(
                        node_id.name.as_ref(),
                        pipeline_ctx,
                        channel_metrics,
                        channel_metrics_enabled,
                        runtime_config.control_channel.capacity as u64,
                        control_sender,
                        control_receiver,
                    );

                ReceiverWrapper::Shared {
                    node_id,
                    user_config,
                    runtime_config,
                    receiver,
                    control_sender,
                    control_receiver,
                    pdata_senders,
                    pdata_receiver,
                    telemetry,
                    source_tag,
                    context_materialization_plan,
                    node_bindings,
                    readiness,
                }
            }
        }
    }

    /// Starts the receiver using the services owned by its pipeline runtime.
    #[doc(hidden)]
    pub async fn start(
        self,
        runtime_ctrl_msg_tx: RuntimeCtrlMsgSender<PData>,
        pipeline_completion_msg_tx: PipelineCompletionMsgSender<PData>,
        metrics_reporter: MetricsReporter,
        node_interests: Interests,
        runtime_services: PipelineRuntimeServices,
    ) -> Result<TerminalState, Error> {
        self.start_with_terminal_metrics_deadline(
            runtime_ctrl_msg_tx,
            pipeline_completion_msg_tx,
            metrics_reporter,
            node_interests,
            TerminalMetricsDeadline::default(),
            runtime_services,
        )
        .await
    }

    pub(crate) async fn start_with_terminal_metrics_deadline(
        self,
        runtime_ctrl_msg_tx: RuntimeCtrlMsgSender<PData>,
        pipeline_completion_msg_tx: PipelineCompletionMsgSender<PData>,
        metrics_reporter: MetricsReporter,
        node_interests: Interests,
        terminal_metrics_deadline: TerminalMetricsDeadline,
        runtime_services: PipelineRuntimeServices,
    ) -> Result<TerminalState, Error> {
        match (self, metrics_reporter) {
            (
                ReceiverWrapper::Local {
                    node_id,
                    receiver,
                    control_receiver,
                    pdata_senders,
                    user_config,
                    source_tag,
                    context_materialization_plan,
                    node_bindings,
                    readiness,
                    ..
                },
                metrics_reporter,
            ) => {
                let msg_senders = if pdata_senders.is_empty() {
                    return Err(Error::ReceiverError {
                        receiver: node_id.clone(),
                        kind: ReceiverErrorKind::Configuration,
                        error: "The pdata sender must be defined at this stage".to_owned(),
                        source_detail: String::new(),
                    });
                } else {
                    pdata_senders
                };
                let default_port = user_config.default_output.clone();
                let ctrl_msg_chan = local::ControlChannel::new(Receiver::Local(control_receiver));
                let mut effect_handler = local::EffectHandler::new(
                    node_id,
                    msg_senders,
                    default_port,
                    runtime_ctrl_msg_tx,
                    metrics_reporter,
                    runtime_services.clone(),
                );
                effect_handler.terminal_metrics_deadline = terminal_metrics_deadline;
                effect_handler.set_source_tagging(source_tag);
                effect_handler.set_context_materialization(context_materialization_plan);
                if let Some(bindings) = node_bindings {
                    effect_handler.set_node_bindings(bindings);
                }
                effect_handler.set_readiness_signaller(readiness.map(|state| state.signaller));
                effect_handler
                    .core
                    .set_pipeline_completion_msg_sender(pipeline_completion_msg_tx);
                effect_handler.core.set_node_interests(node_interests);
                receiver.start(ctrl_msg_chan, effect_handler).await
            }
            (
                ReceiverWrapper::Shared {
                    node_id,
                    receiver,
                    control_receiver,
                    pdata_senders,
                    user_config,
                    source_tag,
                    context_materialization_plan,
                    node_bindings,
                    readiness,
                    ..
                },
                metrics_reporter,
            ) => {
                let msg_senders = if pdata_senders.is_empty() {
                    return Err(Error::ReceiverError {
                        receiver: node_id.clone(),
                        kind: ReceiverErrorKind::Configuration,
                        error: "The pdata sender must be defined at this stage".to_owned(),
                        source_detail: String::new(),
                    });
                } else {
                    pdata_senders
                };
                let default_port = user_config.default_output.clone();
                let ctrl_msg_chan = shared::ControlChannel::new(control_receiver);
                let mut effect_handler = shared::EffectHandler::new(
                    node_id,
                    msg_senders,
                    default_port,
                    runtime_ctrl_msg_tx,
                    metrics_reporter,
                    runtime_services,
                );
                effect_handler.set_source_tagging(source_tag);
                effect_handler.set_context_materialization(context_materialization_plan);
                if let Some(bindings) = node_bindings {
                    effect_handler.set_node_bindings(bindings);
                }
                effect_handler.set_readiness_signaller(readiness.map(|state| state.signaller));
                effect_handler
                    .core
                    .set_pipeline_completion_msg_sender(pipeline_completion_msg_tx);
                effect_handler.core.set_node_interests(node_interests);
                receiver.start(ctrl_msg_chan, effect_handler).await
            }
        }
    }

    /// Returns the PData receiver.
    pub const fn take_pdata_receiver(&mut self) -> Receiver<PData> {
        match self {
            ReceiverWrapper::Local { pdata_receiver, .. } => {
                Receiver::Local(pdata_receiver.take().expect("pdata_receiver is None"))
            }
            ReceiverWrapper::Shared { pdata_receiver, .. } => {
                Receiver::Shared(pdata_receiver.take().expect("pdata_receiver is None"))
            }
        }
    }
}

#[async_trait::async_trait(?Send)]
impl<PData> Node<PData> for ReceiverWrapper<PData> {
    fn is_shared(&self) -> bool {
        match self {
            ReceiverWrapper::Local { .. } => false,
            ReceiverWrapper::Shared { .. } => true,
        }
    }

    fn node_id(&self) -> NodeId {
        match self {
            ReceiverWrapper::Local { node_id, .. } => node_id.clone(),
            ReceiverWrapper::Shared { node_id, .. } => node_id.clone(),
        }
    }

    fn user_config(&self) -> Arc<NodeUserConfig> {
        match self {
            ReceiverWrapper::Local {
                user_config: config,
                ..
            } => config.clone(),
            ReceiverWrapper::Shared {
                user_config: config,
                ..
            } => config.clone(),
        }
    }

    /// Sends a control message to the node.
    async fn send_control_msg(
        &self,
        msg: NodeControlMsg<PData>,
    ) -> Result<(), SendError<NodeControlMsg<PData>>> {
        match self {
            ReceiverWrapper::Local { control_sender, .. } => control_sender.send(msg).await,
            ReceiverWrapper::Shared { control_sender, .. } => control_sender.send(msg).await,
        }
    }
}

impl<PData> NodeWithPDataSender<PData> for ReceiverWrapper<PData> {
    fn set_pdata_sender(
        &mut self,
        node_id: NodeId,
        port: PortName,
        sender: Sender<PData>,
    ) -> Result<(), Error> {
        match (self, sender) {
            (ReceiverWrapper::Local { pdata_senders, .. }, sender) => {
                let _ = pdata_senders.insert(port, sender);
                Ok(())
            }
            (ReceiverWrapper::Shared { pdata_senders, .. }, Sender::Shared(sender)) => {
                let _ = pdata_senders.insert(port, sender);
                Ok(())
            }
            (ReceiverWrapper::Shared { .. }, _) => Err(Error::ReceiverError {
                receiver: node_id,
                kind: ReceiverErrorKind::Configuration,
                error: "Expected a shared sender for PData".to_owned(),
                source_detail: String::new(),
            }),
        }
    }

    fn set_source_tagging(&mut self, value: SourceTagging) {
        match self {
            ReceiverWrapper::Local { source_tag, .. } => *source_tag = value,
            ReceiverWrapper::Shared { source_tag, .. } => *source_tag = value,
        }
    }
}

impl<PData> ReceiverWrapper<PData> {
    /// Returns the wrapper with the given pre-resolved capture engine for
    /// transport header extraction.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn with_capture_policy(
        mut self,
        policy: Option<CompiledHeaderCapturePolicy>,
    ) -> Self {
        self.legacy_bindings_mut().set_header_capture_policy(policy);
        self
    }

    /// Returns the wrapper with the authorized identity claim projection policy.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn with_authorized_identity_policy(
        mut self,
        policy: Option<AuthorizedIdentityPolicy>,
    ) -> Self {
        self.legacy_bindings_mut()
            .set_authorized_identity_policy(policy);
        self
    }

    /// Returns bindings for the legacy policy builders.
    #[cfg(any(test, feature = "test-utils"))]
    fn legacy_bindings_mut(&mut self) -> &mut NodeBindings {
        match self {
            Self::Local {
                node_bindings,
                context_materialization_plan,
                ..
            }
            | Self::Shared {
                node_bindings,
                context_materialization_plan,
                ..
            } => legacy_bindings_mut(node_bindings, context_materialization_plan.as_ref()),
        }
    }

    /// Returns the wrapper with the compiler-owned bindings for this receiver.
    pub(crate) fn with_node_bindings(mut self, bindings: Option<Arc<NodeBindings>>) -> Self {
        match &mut self {
            Self::Local { node_bindings, .. } | Self::Shared { node_bindings, .. } => {
                *node_bindings = bindings;
            }
        }
        self
    }

    /// Returns the wrapper with the pipeline's context materialization plan.
    pub(crate) fn with_context_materialization(
        mut self,
        plan: Option<ContextMaterializationPlan>,
        materialize: Option<fn(&mut PData, &ContextMaterializationPlan)>,
    ) -> Self {
        let new_context_materialization_plan = plan
            .zip(materialize)
            .map(|(plan, materialize)| ReceiverContextMaterialization::new(plan, materialize));
        let (Self::Local { node_bindings, .. } | Self::Shared { node_bindings, .. }) = &mut self;
        if let Some(bindings) = node_bindings {
            Arc::make_mut(bindings).set_materialization_plan(
                new_context_materialization_plan
                    .as_ref()
                    .map(|plan| plan.plan.clone())
                    .unwrap_or_default(),
            );
        }
        match &mut self {
            ReceiverWrapper::Local {
                context_materialization_plan,
                ..
            }
            | ReceiverWrapper::Shared {
                context_materialization_plan,
                ..
            } => *context_materialization_plan = new_context_materialization_plan,
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::ReceiverWrapper;
    use crate::PipelineFactory;
    use crate::capability::registry::Capabilities;
    use crate::context::ControllerContext;
    use crate::exporter::ExporterWrapper;
    use crate::local::receiver as local;
    use crate::node::NodeId;
    use crate::pdata_context::{
        Arrival, ArrivalHeaders, ConfigNodeContextDeclaration, ContextDeclaration,
        ContextDeclarationProvider, ContextMaterializationPlan, Metadata, NodeBindings,
        NodeContextDeclarations,
    };
    use crate::receiver::Error;
    use crate::shared::receiver as shared;
    use crate::terminal_state::TerminalState;
    use crate::testing::receiver::{NotSendValidateContext, TestContext, TestRuntime};
    use crate::testing::{CtrlMsgCounters, TestMsg, test_node};
    use crate::wiring_contract::WiringContract;
    use crate::{ExporterFactory, ReceiverFactory};
    use async_trait::async_trait;
    use otel_arrow_dfe_config::ContextEntryName;
    use otel_arrow_dfe_config::context::policy::{ContextEntryDefinition, ContextEntryPart};
    use otel_arrow_dfe_config::engine::{
        ResolvedOtelDataflowSpec, ResolvedPipelineConfig, ResolvedPipelineRole,
    };
    use otel_arrow_dfe_config::node::{NodeKind, NodeUserConfig};
    use otel_arrow_dfe_config::pipeline::PipelineConfig;
    use otel_arrow_dfe_config::policy::Policies;
    use otel_arrow_dfe_config::topic::TopicScope;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use serde_json::Value;
    use std::collections::HashMap;
    use std::future::Future;
    use std::net::SocketAddr;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::oneshot;
    use tokio::time::{Duration, sleep, timeout};

    const LOCAL_WIRING_RECEIVER_URN: &str = "urn:test:receiver:materializing_local";
    const SHARED_WIRING_RECEIVER_URN: &str = "urn:test:receiver:materializing_shared";
    const UNDECLARED_WIRING_RECEIVER_URN: &str = "urn:test:receiver:materializing_undeclared";
    const PRODUCING_WIRING_RECEIVER_URN: &str = "urn:test:receiver:materializing_producer";
    const WIRING_EXPORTER_URN: &str = "urn:test:exporter:materializing";

    #[derive(serde::Deserialize)]
    struct WiringContextConfig {}

    /// Configuration for a wiring receiver that forms its own context.
    #[derive(serde::Deserialize)]
    struct WiringProducerConfig {}

    impl ConfigNodeContextDeclaration for WiringProducerConfig {
        /// Declares an empty production list.
        fn context_declarations(
            &self,
        ) -> Result<NodeContextDeclarations, otel_arrow_dfe_config::error::Error> {
            Ok(std::iter::once(ContextDeclaration::Produces {
                entries: Box::default(),
            })
            .collect())
        }
    }

    struct WiringReceiver {
        bindings: Arc<NodeBindings>,
    }

    impl WiringReceiver {
        fn check_bindings(&self, bindings: Option<&Arc<NodeBindings>>, metadata: Metadata) {
            assert!(Arc::ptr_eq(
                bindings.expect("handler bindings"),
                &self.bindings
            ));
            let arrival = self.bindings.arrival().expect("receiver arrival binding");
            let (formed, stats) = arrival
                .form(Arrival {
                    headers: ArrivalHeaders::Pairs(&[]),
                    identity: None,
                    peer: None,
                })
                .expect("arrival forms");
            assert!(stats.is_none());
            assert_ne!(
                formed,
                Metadata::default(),
                "constant must be materialized without capture"
            );
            assert_eq!(metadata, formed);
        }
    }

    #[async_trait(?Send)]
    impl local::Receiver<TestMsg> for WiringReceiver {
        async fn start(
            self: Box<Self>,
            mut ctrl_msg_recv: local::ControlChannel<TestMsg>,
            effect_handler: local::EffectHandler<TestMsg>,
        ) -> Result<TerminalState, Error> {
            let (metadata, stats) = effect_handler
                .form_context(Arrival {
                    headers: ArrivalHeaders::Pairs(&[]),
                    identity: None,
                    peer: None,
                })
                .expect("arrival forms");
            assert!(stats.is_none());
            self.check_bindings(effect_handler.node_bindings(), metadata);
            effect_handler
                .send_message(TestMsg("received".to_owned()))
                .await?;
            while !ctrl_msg_recv.recv().await?.is_shutdown() {}
            Ok(TerminalState::default())
        }
    }

    #[async_trait]
    impl shared::Receiver<TestMsg> for WiringReceiver {
        async fn start(
            self: Box<Self>,
            mut ctrl_msg_recv: shared::ControlChannel<TestMsg>,
            effect_handler: shared::EffectHandler<TestMsg>,
        ) -> Result<TerminalState, Error> {
            let (metadata, stats) = effect_handler
                .form_context(Arrival {
                    headers: ArrivalHeaders::Pairs(&[]),
                    identity: None,
                    peer: None,
                })
                .expect("arrival forms");
            assert!(stats.is_none());
            self.check_bindings(effect_handler.node_bindings(), metadata);
            effect_handler
                .send_message(TestMsg("received".to_owned()))
                .await?;
            while !ctrl_msg_recv.recv().await?.is_shutdown() {}
            Ok(TerminalState::default())
        }
    }

    /// Wiring receiver that forms its context through its production binding.
    struct WiringProducer {
        bindings: Arc<NodeBindings>,
    }

    #[async_trait(?Send)]
    impl local::Receiver<TestMsg> for WiringProducer {
        async fn start(
            self: Box<Self>,
            mut ctrl_msg_recv: local::ControlChannel<TestMsg>,
            effect_handler: local::EffectHandler<TestMsg>,
        ) -> Result<TerminalState, Error> {
            assert!(
                effect_handler
                    .node_bindings()
                    .expect("producer bindings")
                    .arrival()
                    .is_none(),
                "producers have no arrival binding"
            );
            let formed = self
                .bindings
                .production()
                .expect("receiver production binding")
                .form([])
                .expect("production forms");
            assert_ne!(
                formed,
                Metadata::default(),
                "constant must be materialized by the production binding"
            );
            effect_handler
                .send_message(TestMsg("received".to_owned()))
                .await?;
            while !ctrl_msg_recv.recv().await?.is_shutdown() {}
            Ok(TerminalState::default())
        }
    }

    fn create_producing_wiring_receiver(
        context: crate::context::PipelineContext,
        node: NodeId,
        node_config: Arc<NodeUserConfig>,
        receiver_config: &crate::config::ReceiverConfig,
        _: &Capabilities,
    ) -> Result<ReceiverWrapper<TestMsg>, otel_arrow_dfe_config::error::Error> {
        Ok(ReceiverWrapper::local(
            WiringProducer {
                bindings: context.node_bindings().expect("compiled receiver bindings"),
            },
            node,
            node_config,
            receiver_config,
        ))
    }

    fn create_local_wiring_receiver(
        context: crate::context::PipelineContext,
        node: NodeId,
        node_config: Arc<NodeUserConfig>,
        receiver_config: &crate::config::ReceiverConfig,
        _: &Capabilities,
    ) -> Result<ReceiverWrapper<TestMsg>, otel_arrow_dfe_config::error::Error> {
        Ok(ReceiverWrapper::local(
            WiringReceiver {
                bindings: context.node_bindings().expect("compiled receiver bindings"),
            },
            node,
            node_config,
            receiver_config,
        ))
    }

    fn create_shared_wiring_receiver(
        context: crate::context::PipelineContext,
        node: NodeId,
        node_config: Arc<NodeUserConfig>,
        receiver_config: &crate::config::ReceiverConfig,
        _: &Capabilities,
    ) -> Result<ReceiverWrapper<TestMsg>, otel_arrow_dfe_config::error::Error> {
        Ok(ReceiverWrapper::shared(
            WiringReceiver {
                bindings: context.node_bindings().expect("compiled receiver bindings"),
            },
            node,
            node_config,
            receiver_config,
        ))
    }

    fn unused_wiring_exporter(
        _: crate::context::PipelineContext,
        _: NodeId,
        _: Arc<NodeUserConfig>,
        _: &crate::config::ExporterConfig,
        _: &Capabilities,
    ) -> Result<ExporterWrapper<TestMsg>, otel_arrow_dfe_config::error::Error> {
        unreachable!("context compilation does not construct the wiring test exporter")
    }

    static WIRING_RECEIVER_FACTORIES: [ReceiverFactory<TestMsg>; 4] = [
        ReceiverFactory {
            name: LOCAL_WIRING_RECEIVER_URN,
            create: create_local_wiring_receiver,
            work_coordinators: None,
            context_declarations: Some(ContextDeclarationProvider::arriving()),
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: otel_arrow_dfe_config::validation::validate_typed_config::<
                WiringContextConfig,
            >,
        },
        ReceiverFactory {
            name: SHARED_WIRING_RECEIVER_URN,
            create: create_shared_wiring_receiver,
            work_coordinators: None,
            context_declarations: Some(ContextDeclarationProvider::arriving()),
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: otel_arrow_dfe_config::validation::validate_typed_config::<
                WiringContextConfig,
            >,
        },
        ReceiverFactory {
            name: UNDECLARED_WIRING_RECEIVER_URN,
            create: create_local_wiring_receiver,
            work_coordinators: None,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: otel_arrow_dfe_config::validation::validate_typed_config::<
                WiringContextConfig,
            >,
        },
        ReceiverFactory {
            name: PRODUCING_WIRING_RECEIVER_URN,
            create: create_producing_wiring_receiver,
            work_coordinators: None,
            context_declarations: Some(ContextDeclarationProvider::from_typed_config::<
                WiringProducerConfig,
            >()),
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: otel_arrow_dfe_config::validation::validate_typed_config::<
                WiringProducerConfig,
            >,
        },
    ];

    static WIRING_EXPORTER_FACTORIES: [ExporterFactory<TestMsg>; 1] = [ExporterFactory {
        name: WIRING_EXPORTER_URN,
        create: unused_wiring_exporter,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: otel_arrow_dfe_config::validation::no_config,
    }];

    fn materialize_wiring_message(data: &mut TestMsg, plan: &ContextMaterializationPlan) {
        assert!(!plan.is_empty(), "factory must install the compiled plan");
        data.0.push_str(" [materialized]");
    }

    fn run_context_materialization_wiring_test(receiver_urn: &str, expected: &'static str) {
        let factory = PipelineFactory::new(
            &WIRING_RECEIVER_FACTORIES,
            &[],
            &WIRING_EXPORTER_FACTORIES,
            &[],
        )
        .with_context_materializer(materialize_wiring_message);
        let yaml = format!(
            r#"
nodes:
  receiver:
    type: "{receiver_urn}"
    config: {{}}
  exporter:
    type: "{WIRING_EXPORTER_URN}"
    header_propagation:
      default:
        selector:
          type: named
          named: [tenant:route]
        name: stored_name
    config: {{}}
connections:
  - from: receiver
    to: exporter
"#
        );
        let pipeline = PipelineConfig::from_yaml("default".into(), "main".into(), &yaml)
            .expect("wiring test pipeline is valid");
        let receiver_config = Arc::clone(
            pipeline
                .nodes()
                .get("receiver")
                .expect("receiver node exists"),
        );
        let mut policies = Policies::resolve(pipeline.policies());
        _ = policies.context.entries.insert(
            ContextEntryName::try_from("tenant").expect("valid composite name"),
            ContextEntryDefinition(vec![ContextEntryPart::Constant {
                name: ContextEntryName::try_from("route").expect("valid member name"),
                value: "dedicated".to_owned(),
            }]),
        );
        let resolved = ResolvedOtelDataflowSpec {
            engine: Default::default(),
            pipelines: vec![ResolvedPipelineConfig {
                pipeline_group_id: "default".into(),
                pipeline_id: "main".into(),
                policies,
                pipeline,
                topic_scope: TopicScope::GLOBAL,
                codecs: Default::default(),
                role: ResolvedPipelineRole::Regular,
            }],
        };
        let controller = ControllerContext::new(TelemetryRegistryHandle::new());
        let mut pipeline_ctx =
            controller.pipeline_context_with("default".into(), "main".into(), 0, 1, 0);
        let bindings = factory
            .compile_initial_context(&resolved)
            .expect("wiring test context compiles");
        pipeline_ctx.set_compiled_context_bindings(bindings.bindings);
        pipeline_ctx = pipeline_ctx.with_node_context(
            "receiver".into(),
            receiver_config.r#type.clone(),
            NodeKind::Receiver,
            HashMap::new(),
        );
        let receiver = factory
            .create_receiver(
                &pipeline_ctx,
                test_node("receiver"),
                receiver_config,
                10,
                10,
                &Capabilities::empty(),
            )
            .expect("factory creates receiver");

        TestRuntime::new()
            .set_receiver(receiver)
            .run_test(|ctx| async move {
                ctx.send_shutdown(Instant::now() + Duration::from_secs(1), "test complete")
                    .await
                    .expect("shutdown is delivered");
            })
            .run_validation(|mut ctx| async move {
                assert_eq!(
                    ctx.recv().await.expect("receiver emits one message"),
                    TestMsg(expected.to_owned())
                );
            });
    }

    /// A test receiver that counts message events.
    /// Works with any type of receiver !Send or Send.
    pub struct TestReceiver {
        /// Counter for different message types
        ctrl_msg_counters: CtrlMsgCounters,
        port_notifier: oneshot::Sender<SocketAddr>,
    }

    impl TestReceiver {
        /// Creates a new test node
        pub fn new(
            ctrl_msg_counters: CtrlMsgCounters,
            port_notifier: oneshot::Sender<SocketAddr>,
        ) -> Self {
            TestReceiver {
                ctrl_msg_counters,
                port_notifier,
            }
        }
    }

    #[async_trait(?Send)]
    impl local::Receiver<TestMsg> for TestReceiver {
        async fn start(
            self: Box<Self>,
            mut ctrl_msg_recv: local::ControlChannel<TestMsg>,
            effect_handler: local::EffectHandler<TestMsg>,
        ) -> Result<TerminalState, Error> {
            // Bind to an ephemeral port.
            let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let listener = effect_handler.tcp_listener(addr)?;
            let local_addr = listener.local_addr().unwrap();

            // Notify the test of the actual bound address.
            let _ = self.port_notifier.send(local_addr);

            loop {
                tokio::select! {
                    // Process incoming control messages.
                    ctrl_msg = ctrl_msg_recv.recv() => {
                        let ctrl_msg = ctrl_msg?;
                        self.ctrl_msg_counters.update_with(&ctrl_msg);
                        if ctrl_msg.is_shutdown() {
                            break;
                        }
                    }

                    // Process incoming TCP connections.
                    accept_result = listener.accept() => {
                        match accept_result {
                            Ok((mut socket, peer_addr)) => {
                                // Clone the effect handler so the spawned task can send messages.
                                let effect_handler = effect_handler.clone();
                                // Spawn a task to handle the connection.
                                // ToDo should be abstract that and expose a method in the effect handler?
                                _ = tokio::task::spawn_local(async move {
                                    let mut buf = [0u8; 1024];
                                    loop {
                                        match socket.read(&mut buf).await {
                                            Ok(0) => {
                                                break;
                                            },
                                            Ok(n) => {
                                                let received = String::from_utf8_lossy(&buf[..n]).to_string();
                                                // Create a TestMsg from the received data and send it.
                                                let msg = TestMsg(received);
                                                if let Err(e) = effect_handler.send_message(msg).await {
                                                    panic!("Error sending message via effect handler: {e}");
                                                }
                                                // Echo back an acknowledgment.
                                                let _ = socket.write_all(b"ack").await;
                                            },
                                            Err(e) => {
                                                panic!("Error reading from {peer_addr}: {e}");
                                            }
                                        }
                                    }
                                });
                            },
                            Err(e) => {
                                panic!("Error accepting connection: {e}");
                            }
                        }
                    }
                    // A timeout branch in case no events occur.
                    () = sleep(Duration::from_secs(1)) => {
                        // You could do periodic tasks here.
                    }
                }

                // For this test, exit the loop after 5 timer ticks.
                if self.ctrl_msg_counters.get_timer_tick_count() >= 5 {
                    break;
                }
            }

            Ok(TerminalState::default())
        }
    }

    #[async_trait]
    impl shared::Receiver<TestMsg> for TestReceiver {
        async fn start(
            self: Box<Self>,
            mut ctrl_msg_recv: shared::ControlChannel<TestMsg>,
            effect_handler: shared::EffectHandler<TestMsg>,
        ) -> Result<TerminalState, Error> {
            // Bind to an ephemeral port.
            let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let listener = effect_handler.tcp_listener(addr)?;
            let local_addr = listener.local_addr().unwrap();

            // Notify the test of the actual bound address.
            let _ = self.port_notifier.send(local_addr);

            loop {
                tokio::select! {
                    // Process incoming control messages.
                    ctrl_msg = ctrl_msg_recv.recv() => {
                        let ctrl_msg = ctrl_msg?;
                        self.ctrl_msg_counters.update_with(&ctrl_msg);
                        if ctrl_msg.is_shutdown() {
                            break;
                        }
                    }

                    // Process incoming TCP connections.
                    accept_result = listener.accept() => {
                        match accept_result {
                            Ok((mut socket, peer_addr)) => {
                                // Clone the effect handler so the spawned task can send messages.
                                let effect_handler = effect_handler.clone();
                                // Spawn a task to handle the connection.
                                // ToDo should be abstract that and expose a method in the effect handler?
                                _ = tokio::task::spawn_local(async move {
                                    let mut buf = [0u8; 1024];
                                    loop {
                                        match socket.read(&mut buf).await {
                                            Ok(0) => {
                                                break;
                                            },
                                            Ok(n) => {
                                                let received = String::from_utf8_lossy(&buf[..n]).to_string();
                                                // Create a TestMsg from the received data and send it.
                                                let msg = TestMsg(received);
                                                if let Err(e) = effect_handler.send_message(msg).await {
                                                    panic!("Error sending message via effect handler: {e}");
                                                }
                                                // Echo back an acknowledgment.
                                                let _ = socket.write_all(b"ack").await;
                                            },
                                            Err(e) => {
                                                panic!("Error reading from {peer_addr}: {e}");
                                            }
                                        }
                                    }
                                });
                            },
                            Err(e) => {
                                panic!("Error accepting connection: {e}");
                            }
                        }
                    }
                    // A timeout branch in case no events occur.
                    () = sleep(Duration::from_secs(1)) => {
                        // You could do periodic tasks here.
                    }
                }

                // For this test, exit the loop after 5 timer ticks.
                if self.ctrl_msg_counters.get_timer_tick_count() >= 5 {
                    break;
                }
            }

            Ok(TerminalState::default())
        }
    }

    /// Test closure that simulates a typical receiver scenario.
    fn scenario(
        port_rx: oneshot::Receiver<SocketAddr>,
    ) -> impl FnOnce(TestContext<TestMsg>) -> Pin<Box<dyn Future<Output = ()>>> {
        move |ctx| {
            Box::pin(async move {
                // Wait for the receiver to send the listening address.
                let addr: SocketAddr = port_rx.await.expect("Failed to receive listening address");

                // Connect to the receiver's socket.
                let mut stream = TcpStream::connect(addr)
                    .await
                    .expect("Failed to connect to receiver");

                // Send some test data.
                stream
                    .write_all(b"Hello from test client")
                    .await
                    .expect("Failed to send data");

                // Optionally, read an echo (acknowledgment) from the receiver.
                let mut buf = [0u8; 1024];
                let len = stream
                    .read(&mut buf)
                    .await
                    .expect("Failed to read response");
                assert_eq!(&buf[..len], b"ack", "Expected acknowledgment from receiver");

                // Send a few TimerTick events from the test.
                for _ in 0..3 {
                    ctx.send_timer_tick()
                        .await
                        .expect("Failed to send TimerTick");
                    ctx.sleep(Duration::from_millis(100)).await;
                }

                ctx.send_config(Value::Null)
                    .await
                    .expect("Failed to send config");

                // Finally, send a Shutdown event to terminate the receiver.
                ctx.send_shutdown(Instant::now() + Duration::from_millis(200), "Test")
                    .await
                    .expect("Failed to send Shutdown");

                // Close the TCP connection.
                let _ = stream.shutdown().await;
            })
        }
    }

    /// Validation closure that checks the received message and counters (!Send context).
    fn validation_procedure()
    -> impl FnOnce(NotSendValidateContext<TestMsg>) -> Pin<Box<dyn Future<Output = ()>>> {
        |mut ctx| {
            Box::pin(async move {
                let received = timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("Timed out waiting for message")
                    .expect("No message received");

                // Assert that the message received is what the test client sent.
                assert!(matches!(received, TestMsg(msg) if msg == "Hello from test client"));
                ctx.counters().assert(3, 0, 1, 1);
            })
        }
    }

    /// Test for the receiver in a `!Send` implementation.
    #[test]
    fn test_receiver_local() {
        let test_runtime = TestRuntime::new();
        let user_config = Arc::new(NodeUserConfig::new_receiver_config("test_receiver"));

        // Create a oneshot channel to receive the listening address from the receiver.
        let (port_tx, port_rx) = oneshot::channel();
        let receiver = ReceiverWrapper::local(
            TestReceiver::new(test_runtime.counters(), port_tx),
            test_node("recv"),
            user_config,
            test_runtime.config(),
        );

        test_runtime
            .set_receiver(receiver)
            .run_test(scenario(port_rx))
            .run_validation(validation_procedure());
    }

    /// Test the receiver with a shared (Send) implementation.
    #[test]
    fn test_receiver_shared() {
        let test_runtime = TestRuntime::new();
        let user_config = Arc::new(NodeUserConfig::new_receiver_config("test_receiver"));

        // Create a oneshot channel to receive the listening address from the receiver.
        let (port_tx, port_rx) = oneshot::channel();
        let receiver = ReceiverWrapper::shared(
            TestReceiver::new(test_runtime.counters(), port_tx),
            test_node("recv"),
            user_config,
            test_runtime.config(),
        );

        test_runtime
            .set_receiver(receiver)
            .run_test(scenario(port_rx))
            .run_validation(validation_procedure());
    }

    /// Scenario: only an exporter selects a constant composite in a pipeline whose local
    /// receiver declares `Arrival`.
    /// Guarantees: the local handler shares the arrival binding, formation materializes the
    /// composite, and send paths do not materialize it a second time.
    #[test]
    fn local_receiver_factory_wires_context_materialization() {
        run_context_materialization_wiring_test(LOCAL_WIRING_RECEIVER_URN, "received");
    }

    /// Scenario: only an exporter selects a constant composite in a pipeline whose shared
    /// receiver declares `Arrival`.
    /// Guarantees: the shared handler shares the arrival binding, formation materializes the
    /// composite, and send paths do not materialize it a second time.
    #[test]
    fn shared_receiver_factory_wires_context_materialization() {
        run_context_materialization_wiring_test(SHARED_WIRING_RECEIVER_URN, "received");
    }

    /// Scenario: only an exporter selects a constant composite in a pipeline whose receiver
    /// has no context declarations.
    /// Guarantees: the undeclared receiver keeps send-time materialization of the compiled plan.
    #[test]
    fn undeclared_receiver_factory_retains_send_materialization() {
        run_context_materialization_wiring_test(
            UNDECLARED_WIRING_RECEIVER_URN,
            "received [materialized]",
        );
    }

    /// Scenario: only an exporter selects a constant composite, and the receiver declares
    /// `Produces` so it forms (and materializes) its own context.
    /// Guarantees: the producer has no arrival binding, its production binding materializes
    /// the composite, and the factory omits send-time materialization, so its output is not
    /// materialized a second time.
    #[test]
    fn producing_receiver_factory_skips_send_time_materialization() {
        run_context_materialization_wiring_test(PRODUCING_WIRING_RECEIVER_URN, "received");
    }

    // -- with_capture_policy tests --------------------------------------------

    use otel_arrow_dfe_config::context::transport_policy::HeaderCapturePolicy;

    #[test]
    fn test_with_capture_policy_none_by_default() {
        let (port_tx, _port_rx) = oneshot::channel();
        let test_runtime = TestRuntime::<TestMsg>::new();
        let wrapper = ReceiverWrapper::local(
            TestReceiver::new(test_runtime.counters(), port_tx),
            test_node("recv"),
            Arc::new(NodeUserConfig::new_receiver_config("test")),
            test_runtime.config(),
        );

        match wrapper {
            ReceiverWrapper::Local { node_bindings, .. } => {
                assert!(node_bindings.is_none(), "should be None by default")
            }
            _ => panic!("expected Local variant"),
        }
    }

    #[test]
    fn test_with_capture_policy_local() {
        let (port_tx, _port_rx) = oneshot::channel();
        let test_runtime = TestRuntime::<TestMsg>::new();
        let wrapper = ReceiverWrapper::local(
            TestReceiver::new(test_runtime.counters(), port_tx),
            test_node("recv"),
            Arc::new(NodeUserConfig::new_receiver_config("test")),
            test_runtime.config(),
        )
        .with_capture_policy(Some(HeaderCapturePolicy::default().compile(|_| true)));

        match wrapper {
            ReceiverWrapper::Local { node_bindings, .. } => assert!(
                node_bindings
                    .as_deref()
                    .and_then(NodeBindings::header_capture_policy)
                    .is_some(),
                "should be set after with_capture_policy"
            ),
            _ => panic!("expected Local variant"),
        }
    }

    #[test]
    fn test_with_capture_policy_shared() {
        let (port_tx, _port_rx) = oneshot::channel();
        let test_runtime = TestRuntime::<TestMsg>::new();
        let wrapper = ReceiverWrapper::shared(
            TestReceiver::new(test_runtime.counters(), port_tx),
            test_node("recv"),
            Arc::new(NodeUserConfig::new_receiver_config("test")),
            test_runtime.config(),
        )
        .with_capture_policy(Some(HeaderCapturePolicy::default().compile(|_| true)));

        match wrapper {
            ReceiverWrapper::Shared { node_bindings, .. } => assert!(
                node_bindings
                    .as_deref()
                    .and_then(NodeBindings::header_capture_policy)
                    .is_some(),
                "should be set after with_capture_policy"
            ),
            _ => panic!("expected Shared variant"),
        }
    }
}
