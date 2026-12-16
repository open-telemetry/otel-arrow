// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
#[path = "work_coordinator_tests.rs"]
mod work_coordinator_tests;
use async_trait::async_trait;
use otel_arrow_dfe_config::ContextEntryName;
use otel_arrow_dfe_config::engine::ResolvedPipelineRole;
use otel_arrow_dfe_config::observed_state::ObservedStateSettings;
use otel_arrow_dfe_config::settings::telemetry::logs::LogLevel;
use otel_arrow_dfe_engine::config::{ExporterConfig, ProcessorConfig, ReceiverConfig};
use otel_arrow_dfe_engine::control::{
    NodeControlMsg, RuntimeControlMsg, RuntimeCtrlMsgReceiver, runtime_ctrl_msg_channel,
};
use otel_arrow_dfe_engine::error::Error as EngineError;
use otel_arrow_dfe_engine::exporter::ExporterWrapper;
use otel_arrow_dfe_engine::listener_group::ListenerProtocol;
use otel_arrow_dfe_engine::local::{exporter, receiver};
use otel_arrow_dfe_engine::message::{ExporterInbox, Message};
use otel_arrow_dfe_engine::pdata_context::{
    ConfigNodeContextDeclaration, ContextConsumerSelector, ContextDeclaration,
    ContextDeclarationProvider, ContextDomain, ContextEntrySelector, ContextEntrySelectorForm,
    ContextEntryTake, ContextEntryTarget, ContextNameMatching, NodeContextDeclarations,
};
use otel_arrow_dfe_engine::processor::ProcessorWrapper;
use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_engine::topic::{
    PipelineTopicBinding, RecvItem, SubscriberOptions, SubscriptionMode,
};
use otel_arrow_dfe_engine::topology::NumaTopology;
use otel_arrow_dfe_engine::wiring_contract::WiringContract;
use otel_arrow_dfe_engine::{ExporterFactory, ProcessorFactory, ReceiverFactory};
use otel_arrow_dfe_state::pipeline_status::PipelineStatus;
use otel_arrow_dfe_telemetry::TracingSetup;
use otel_arrow_dfe_telemetry::event::EngineEvent;
use otel_arrow_dfe_telemetry::log_filter::{RuntimeLogFilter, RuntimeLogFilterHandle};
use otel_arrow_dfe_telemetry::metrics::MetricSetSnapshot;
use otel_arrow_dfe_telemetry::tracing_init::ProviderSetup;
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio_util::sync::CancellationToken;
use tracing::{Event, Subscriber};
use tracing_subscriber::Registry;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

struct CountingLayer(Arc<AtomicUsize>);

impl<S: Subscriber> Layer<S> for CountingLayer {
    fn on_event(&self, _event: &Event<'_>, _context: Context<'_, S>) {
        _ = self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn available_core_ids() -> Vec<CoreId> {
    vec![
        CoreId { id: 0 },
        CoreId { id: 1 },
        CoreId { id: 2 },
        CoreId { id: 3 },
        CoreId { id: 4 },
        CoreId { id: 5 },
        CoreId { id: 6 },
        CoreId { id: 7 },
    ]
}

fn test_validate_config(
    _config: &serde_json::Value,
) -> Result<(), otel_arrow_dfe_config::error::Error> {
    Ok(())
}

const CONTEXT_BINDINGS_TEST_RECEIVER_URN: &str = "urn:test:receiver:context-bindings";
static CONTEXT_BINDINGS_TEST_LOCK: Mutex<()> = Mutex::new(());
static CONTEXT_BINDINGS_TEST_CAPTURE: Mutex<Option<std::sync::Weak<CompiledContextBindings>>> =
    Mutex::new(None);
static CONTEXT_BINDINGS_TEST_RUNTIME: Mutex<Option<std::sync::Weak<ControllerRuntime<()>>>> =
    Mutex::new(None);
static CONTEXT_BINDINGS_TEST_DECLARATION_CALLS: AtomicUsize = AtomicUsize::new(0);

fn reset_context_bindings_test_capture() {
    *CONTEXT_BINDINGS_TEST_CAPTURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn wait_for_context_bindings_test_capture() -> std::sync::Weak<CompiledContextBindings> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(policy) = CONTEXT_BINDINGS_TEST_CAPTURE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return policy;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for context binding installation"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[derive(Deserialize)]
struct ContextBindingsTestConfig {
    /// Produced entry; without one the receiver declares arrival.
    #[serde(default)]
    produces: Option<ContextEntryName>,
    #[serde(default)]
    probe_controller_lock: bool,
}

impl ConfigNodeContextDeclaration for ContextBindingsTestConfig {
    fn context_declarations(
        &self,
    ) -> Result<NodeContextDeclarations, otel_arrow_dfe_config::error::Error> {
        Ok(std::iter::once(match &self.produces {
            Some(entry) => ContextDeclaration::Produces {
                entries: Box::new([entry.clone()]),
            },
            None => ContextDeclaration::Arrival,
        })
        .collect())
    }
}

/// Test exporter configuration that reads one transport-header entry.
#[derive(Deserialize)]
struct ContextReadTestConfig {
    /// Entry to read.
    consumes: ContextEntryName,
    /// `false` takes `Exists`, `true` takes `All`.
    all: bool,
}

impl ConfigNodeContextDeclaration for ContextReadTestConfig {
    fn context_declarations(
        &self,
    ) -> Result<NodeContextDeclarations, otel_arrow_dfe_config::error::Error> {
        Ok(std::iter::once(ContextDeclaration::Consumes {
            selector: ContextConsumerSelector::Entries {
                entries: Box::new([ContextEntrySelector {
                    target: ContextEntryTarget::Primitive {
                        domain: ContextDomain::TransportHeader,
                        name: self.consumes.clone(),
                        matching: ContextNameMatching::Exact,
                    },
                    form: ContextEntrySelectorForm::Value,
                    take: if self.all {
                        ContextEntryTake::All
                    } else {
                        ContextEntryTake::Exists
                    },
                }]),
            },
        })
        .collect())
    }
}

fn context_bindings_test_declarations(
    value: &serde_json::Value,
) -> Result<NodeContextDeclarations, otel_arrow_dfe_config::error::Error> {
    let config: ContextBindingsTestConfig =
        serde_json::from_value(value.clone()).map_err(|error| {
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: error.to_string(),
            }
        })?;
    if config.probe_controller_lock {
        let runtime = CONTEXT_BINDINGS_TEST_RUNTIME
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        if let Some(runtime) = runtime {
            let _state = runtime.state.try_lock().map_err(|_| {
                otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: "context declarations compiled while controller state was locked"
                        .to_owned(),
                }
            })?;
            let _ = CONTEXT_BINDINGS_TEST_DECLARATION_CALLS.fetch_add(1, Ordering::Relaxed);
        }
    }
    config.context_declarations()
}

fn context_bindings_test_receiver_create(
    pipeline_ctx: PipelineContext,
    node: otel_arrow_dfe_engine::node::NodeId,
    node_config: Arc<NodeUserConfig>,
    receiver_config: &ReceiverConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
    let config: ContextBindingsTestConfig = serde_json::from_value(node_config.config.clone())
        .map_err(
            |error| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: error.to_string(),
            },
        )?;
    config.validate_context_declarations(&pipeline_ctx)?;
    let policy = pipeline_ctx.compiled_context_bindings();
    *CONTEXT_BINDINGS_TEST_CAPTURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::downgrade(policy));
    Ok(ReceiverWrapper::local(
        RecoveryTestReceiver,
        node,
        node_config,
        receiver_config,
    ))
}

fn test_receiver_create(
    _pipeline_ctx: PipelineContext,
    _node: otel_arrow_dfe_engine::node::NodeId,
    _node_config: Arc<NodeUserConfig>,
    _receiver_config: &ReceiverConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
    panic!("test receiver factory should not be constructed")
}

fn test_exporter_create(
    _pipeline_ctx: PipelineContext,
    _node: otel_arrow_dfe_engine::node::NodeId,
    _node_config: Arc<NodeUserConfig>,
    _exporter_config: &ExporterConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ExporterWrapper<()>, otel_arrow_dfe_config::error::Error> {
    panic!("test exporter factory should not be constructed")
}

fn test_processor_create(
    _pipeline_ctx: PipelineContext,
    _node: otel_arrow_dfe_engine::node::NodeId,
    _node_config: Arc<NodeUserConfig>,
    _processor_config: &ProcessorConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ProcessorWrapper<()>, otel_arrow_dfe_config::error::Error> {
    panic!("test processor factory should not be constructed")
}

struct RecoveryTestReceiver;

#[async_trait(?Send)]
impl receiver::Receiver<()> for RecoveryTestReceiver {
    async fn start(
        self: Box<Self>,
        mut ctrl_chan: receiver::ControlChannel<()>,
        effect_handler: receiver::EffectHandler<()>,
    ) -> Result<TerminalState, EngineError> {
        loop {
            match ctrl_chan.recv().await? {
                NodeControlMsg::DrainIngress { deadline, .. } => {
                    effect_handler.notify_receiver_drained().await?;
                    return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, []));
                }
                NodeControlMsg::Shutdown { deadline, .. } => {
                    return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, []));
                }
                _ => {}
            }
        }
    }
}

struct StartupFailingReceiver;

struct FailOnDrainReceiver;

#[async_trait(?Send)]
impl receiver::Receiver<()> for FailOnDrainReceiver {
    async fn start(
        self: Box<Self>,
        mut ctrl: receiver::ControlChannel<()>,
        effects: receiver::EffectHandler<()>,
    ) -> Result<TerminalState, EngineError> {
        loop {
            if matches!(
                ctrl.recv().await?,
                NodeControlMsg::DrainIngress { .. } | NodeControlMsg::Shutdown { .. }
            ) {
                return Err(EngineError::ReceiverError {
                    receiver: effects.receiver_id(),
                    kind: otel_arrow_dfe_engine::error::ReceiverErrorKind::Other,
                    error: "simulated worker failure during drain".into(),
                    source_detail: String::new(),
                });
            }
        }
    }
}

#[async_trait(?Send)]
impl receiver::Receiver<()> for StartupFailingReceiver {
    async fn start(
        self: Box<Self>,
        _ctrl_chan: receiver::ControlChannel<()>,
        effect_handler: receiver::EffectHandler<()>,
    ) -> Result<TerminalState, EngineError> {
        Err(EngineError::ReceiverError {
            receiver: effect_handler.receiver_id(),
            kind: otel_arrow_dfe_engine::error::ReceiverErrorKind::Connect,
            error: "simulated receiver bind failure".to_owned(),
            source_detail: String::new(),
        })
    }
}

struct ReadyThenFailingReceiver;

#[async_trait(?Send)]
impl receiver::Receiver<()> for ReadyThenFailingReceiver {
    async fn start(
        self: Box<Self>,
        _ctrl_chan: receiver::ControlChannel<()>,
        effect_handler: receiver::EffectHandler<()>,
    ) -> Result<TerminalState, EngineError> {
        effect_handler.signal_ready();
        tokio::time::sleep(Duration::from_millis(100)).await;
        Err(EngineError::ReceiverError {
            receiver: effect_handler.receiver_id(),
            kind: otel_arrow_dfe_engine::error::ReceiverErrorKind::Other,
            error: "simulated failure after readiness".to_owned(),
            source_detail: String::new(),
        })
    }
}

static DELAYED_READY_RECEIVER_STARTED: AtomicBool = AtomicBool::new(false);
static DELAYED_READY_RECEIVER_RELEASED: AtomicBool = AtomicBool::new(false);
static DELAYED_READY_RECEIVER_SIGNALLED: AtomicBool = AtomicBool::new(false);
static DELAYED_READY_TEST_LOCK: Mutex<()> = Mutex::new(());

struct DelayedReadyReceiver;

async fn hold_test_receiver_before_readiness() {
    DELAYED_READY_RECEIVER_STARTED.store(true, Ordering::SeqCst);
    while !DELAYED_READY_RECEIVER_RELEASED.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[async_trait(?Send)]
impl receiver::Receiver<()> for DelayedReadyReceiver {
    async fn start(
        self: Box<Self>,
        mut ctrl_chan: receiver::ControlChannel<()>,
        effect_handler: receiver::EffectHandler<()>,
    ) -> Result<TerminalState, EngineError> {
        hold_test_receiver_before_readiness().await;
        effect_handler.signal_ready();
        DELAYED_READY_RECEIVER_SIGNALLED.store(true, Ordering::SeqCst);

        loop {
            match ctrl_chan.recv().await? {
                NodeControlMsg::DrainIngress { deadline, .. } => {
                    effect_handler.notify_receiver_drained().await?;
                    return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, []));
                }
                NodeControlMsg::Shutdown { deadline, .. } => {
                    return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, []));
                }
                _ => {}
            }
        }
    }
}

struct RecoveryTestExporter;

#[async_trait(?Send)]
impl exporter::Exporter<()> for RecoveryTestExporter {
    async fn start(
        self: Box<Self>,
        mut inbox: ExporterInbox<()>,
        _effect_handler: exporter::EffectHandler<()>,
    ) -> Result<TerminalState, EngineError> {
        loop {
            if let Message::Control(NodeControlMsg::Shutdown { deadline, .. }) =
                inbox.recv().await?
            {
                return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, []));
            }
        }
    }
}

fn recovery_test_receiver_create(
    _pipeline_ctx: PipelineContext,
    node: otel_arrow_dfe_engine::node::NodeId,
    node_config: Arc<NodeUserConfig>,
    receiver_config: &ReceiverConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
    Ok(ReceiverWrapper::local(
        RecoveryTestReceiver,
        node,
        node_config,
        receiver_config,
    ))
}

fn startup_failing_receiver_create(
    _pipeline_ctx: PipelineContext,
    node: otel_arrow_dfe_engine::node::NodeId,
    node_config: Arc<NodeUserConfig>,
    receiver_config: &ReceiverConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
    Ok(
        ReceiverWrapper::local(StartupFailingReceiver, node, node_config, receiver_config)
            .with_startup_readiness(),
    )
}

fn ready_then_failing_receiver_create(
    _pipeline_ctx: PipelineContext,
    node: otel_arrow_dfe_engine::node::NodeId,
    node_config: Arc<NodeUserConfig>,
    receiver_config: &ReceiverConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
    Ok(
        ReceiverWrapper::local(ReadyThenFailingReceiver, node, node_config, receiver_config)
            .with_startup_readiness(),
    )
}

fn delayed_ready_receiver_create(
    _pipeline_ctx: PipelineContext,
    node: otel_arrow_dfe_engine::node::NodeId,
    node_config: Arc<NodeUserConfig>,
    receiver_config: &ReceiverConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
    Ok(
        ReceiverWrapper::local(DelayedReadyReceiver, node, node_config, receiver_config)
            .with_startup_readiness(),
    )
}

fn recovery_test_exporter_create(
    _pipeline_ctx: PipelineContext,
    node: otel_arrow_dfe_engine::node::NodeId,
    node_config: Arc<NodeUserConfig>,
    exporter_config: &ExporterConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ExporterWrapper<()>, otel_arrow_dfe_config::error::Error> {
    Ok(ExporterWrapper::local(
        RecoveryTestExporter,
        node,
        node_config,
        exporter_config,
    ))
}

static TEST_RECEIVER_FACTORIES: &[ReceiverFactory<()>] = &[
    ReceiverFactory {
        name: "urn:test:receiver:example",
        create: test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:otel:receiver:topic",
        create: test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:otel:receiver:otlp",
        create: test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:otel:receiver:internal_telemetry",
        create: test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
];

static TEST_PROCESSOR_FACTORIES: &[ProcessorFactory<()>] = &[ProcessorFactory {
    name: "urn:otel:processor:type_router",
    create: test_processor_create,
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: test_validate_config,
}];

static TEST_EXPORTER_FACTORIES: &[ExporterFactory<()>] = &[
    ExporterFactory {
        name: "urn:test:exporter:example",
        create: test_exporter_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ExporterFactory {
        name: "urn:otel:exporter:topic",
        create: test_exporter_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ExporterFactory {
        name: "urn:otel:exporter:console",
        create: test_exporter_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ExporterFactory {
        name: "urn:otel:exporter:noop",
        create: test_exporter_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
];

static TEST_PIPELINE_FACTORY: PipelineFactory<()> = PipelineFactory::new(
    TEST_RECEIVER_FACTORIES,
    TEST_PROCESSOR_FACTORIES,
    TEST_EXPORTER_FACTORIES,
    &[],
);

static CONTEXT_BINDINGS_TEST_RECEIVER_FACTORIES: &[ReceiverFactory<()>] = &[
    ReceiverFactory {
        name: CONTEXT_BINDINGS_TEST_RECEIVER_URN,
        create: context_bindings_test_receiver_create,
        work_coordinators: None,
        context_declarations: Some(ContextDeclarationProvider {
            declarations: context_bindings_test_declarations,
        }),
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: otel_arrow_dfe_config::validation::validate_typed_config::<
            ContextBindingsTestConfig,
        >,
    },
    ReceiverFactory {
        name: "urn:otel:receiver:internal_telemetry",
        create: test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
];

static CONTEXT_BINDINGS_TEST_EXPORTER_FACTORIES: &[ExporterFactory<()>] = &[
    ExporterFactory {
        name: "urn:test:exporter:example",
        create: recovery_test_exporter_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ExporterFactory {
        name: "urn:test:exporter:context-reads",
        create: recovery_test_exporter_create,
        work_coordinators: None,
        context_declarations: Some(ContextDeclarationProvider::from_typed_config::<
            ContextReadTestConfig,
        >()),
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: otel_arrow_dfe_config::validation::validate_typed_config::<
            ContextReadTestConfig,
        >,
    },
    ExporterFactory {
        name: "urn:otel:exporter:console",
        create: test_exporter_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ExporterFactory {
        name: "urn:otel:exporter:noop",
        create: test_exporter_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
];

static CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY: PipelineFactory<()> = PipelineFactory::new(
    CONTEXT_BINDINGS_TEST_RECEIVER_FACTORIES,
    TEST_PROCESSOR_FACTORIES,
    CONTEXT_BINDINGS_TEST_EXPORTER_FACTORIES,
    &[],
);

static RECOVERY_TEST_RECEIVER_FACTORIES: &[ReceiverFactory<()>] = &[
    ReceiverFactory {
        name: "urn:test:receiver:example",
        create: recovery_test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:otel:receiver:internal_telemetry",
        create: recovery_test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
];

static RECOVERY_TEST_EXPORTER_FACTORIES: &[ExporterFactory<()>] = &[
    ExporterFactory {
        name: "urn:test:exporter:example",
        create: recovery_test_exporter_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ExporterFactory {
        name: "urn:otel:exporter:console",
        create: recovery_test_exporter_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ExporterFactory {
        name: "urn:otel:exporter:noop",
        create: recovery_test_exporter_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
];

static RECOVERY_TEST_PIPELINE_FACTORY: PipelineFactory<()> = PipelineFactory::new(
    RECOVERY_TEST_RECEIVER_FACTORIES,
    TEST_PROCESSOR_FACTORIES,
    RECOVERY_TEST_EXPORTER_FACTORIES,
    &[],
);

static STARTUP_FAILING_RECEIVER_FACTORIES: &[ReceiverFactory<()>] = &[
    ReceiverFactory {
        name: "urn:test:receiver:example",
        create: startup_failing_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:otel:receiver:internal_telemetry",
        create: recovery_test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
];

static STARTUP_FAILING_PIPELINE_FACTORY: PipelineFactory<()> = PipelineFactory::new(
    STARTUP_FAILING_RECEIVER_FACTORIES,
    TEST_PROCESSOR_FACTORIES,
    RECOVERY_TEST_EXPORTER_FACTORIES,
    &[],
);

static READY_THEN_FAILING_RECEIVER_FACTORIES: &[ReceiverFactory<()>] = &[
    ReceiverFactory {
        name: "urn:test:receiver:example",
        create: ready_then_failing_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:otel:receiver:internal_telemetry",
        create: recovery_test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
];

static READY_THEN_FAILING_PIPELINE_FACTORY: PipelineFactory<()> = PipelineFactory::new(
    READY_THEN_FAILING_RECEIVER_FACTORIES,
    TEST_PROCESSOR_FACTORIES,
    RECOVERY_TEST_EXPORTER_FACTORIES,
    &[],
);

static DELAYED_READY_RECEIVER_FACTORIES: &[ReceiverFactory<()>] = &[
    ReceiverFactory {
        name: "urn:test:receiver:example",
        create: delayed_ready_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:otel:receiver:internal_telemetry",
        create: recovery_test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
];

static DELAYED_READY_PIPELINE_FACTORY: PipelineFactory<()> = PipelineFactory::new(
    DELAYED_READY_RECEIVER_FACTORIES,
    TEST_PROCESSOR_FACTORIES,
    RECOVERY_TEST_EXPORTER_FACTORIES,
    &[],
);

pub(super) fn test_runtime(config: &OtelDataflowSpec) -> Arc<ControllerRuntime<()>> {
    test_runtime_with_factory_and_topology(config, &TEST_PIPELINE_FACTORY, NumaTopology::unknown())
}

fn test_runtime_with_topology(
    config: &OtelDataflowSpec,
    topology: NumaTopology,
) -> Arc<ControllerRuntime<()>> {
    test_runtime_with_factory_and_topology(config, &TEST_PIPELINE_FACTORY, topology)
}

fn test_runtime_with_factory(
    config: &OtelDataflowSpec,
    pipeline_factory: &'static PipelineFactory<()>,
) -> Arc<ControllerRuntime<()>> {
    test_runtime_with_factory_and_topology(config, pipeline_factory, NumaTopology::unknown())
}

fn test_runtime_with_factory_and_topology(
    config: &OtelDataflowSpec,
    pipeline_factory: &'static PipelineFactory<()>,
    topology: NumaTopology,
) -> Arc<ControllerRuntime<()>> {
    test_runtime_with_log_filter_and_topology(config, pipeline_factory, topology).0
}

fn test_runtime_with_log_filter(
    config: &OtelDataflowSpec,
    pipeline_factory: &'static PipelineFactory<()>,
) -> (
    Arc<ControllerRuntime<()>>,
    RuntimeLogFilterHandle,
    RuntimeLogFilter,
) {
    test_runtime_with_log_filter_and_topology(config, pipeline_factory, NumaTopology::unknown())
}

fn test_runtime_with_log_filter_and_topology(
    config: &OtelDataflowSpec,
    pipeline_factory: &'static PipelineFactory<()>,
    topology: NumaTopology,
) -> (
    Arc<ControllerRuntime<()>>,
    RuntimeLogFilterHandle,
    RuntimeLogFilter,
) {
    let (log_filter, log_filter_handle) =
        RuntimeLogFilter::new(config.engine.telemetry.logs.level.as_ref());
    test_runtime_with_supplied_log_filter_and_topology(
        config,
        pipeline_factory,
        topology,
        log_filter,
        log_filter_handle,
    )
}

fn test_runtime_with_supplied_log_filter_and_topology(
    config: &OtelDataflowSpec,
    pipeline_factory: &'static PipelineFactory<()>,
    topology: NumaTopology,
    log_filter: RuntimeLogFilter,
    log_filter_handle: RuntimeLogFilterHandle,
) -> (
    Arc<ControllerRuntime<()>>,
    RuntimeLogFilterHandle,
    RuntimeLogFilter,
) {
    let registry = TelemetryRegistryHandle::new();
    let observed_state_store =
        ObservedStateStore::new(&ObservedStateSettings::default(), registry.clone());
    let observed_state_handle = observed_state_store.handle();
    let engine_event_reporter = observed_state_store.reporter(Default::default());
    let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(8);
    let declared_topics =
        Controller::<()>::declare_topics(config).expect("declared topics should be valid");
    let (memory_pressure_tx, _memory_pressure_rx) =
        tokio::sync::watch::channel(MemoryPressureChanged::initial());
    let resolved = config.resolve();
    let context = pipeline_factory
        .compile_initial_context(&resolved)
        .expect("test context bindings should compile");
    let cpu_pools = if resolved
        .pipelines
        .iter()
        .any(|p| p.policies.resources.core_allocation.pool.is_some())
    {
        Controller::<()>::preflight_pipeline_placement(
            &resolved.into_parts().1,
            &available_core_ids(),
            &topology,
            config.policies.cpu_pools(),
        )
        .expect("test pools must fit")
        .pools
    } else {
        CpuPoolPlacements::default()
    };

    (
        Arc::new(ControllerRuntime::new(
            pipeline_factory,
            ControllerContext::new(registry),
            observed_state_store,
            observed_state_handle,
            engine_event_reporter,
            metrics_reporter,
            declared_topics,
            context.runtime_requirements,
            context.bindings,
            available_core_ids(),
            topology,
            cpu_pools,
            TracingSetup::new(ProviderSetup::Noop, LogLevel::default(), engine_context)
                .with_log_filter(log_filter.clone()),
            log_filter_handle.clone(),
            Duration::from_secs(1),
            memory_pressure_tx,
            config.clone(),
        )),
        log_filter_handle,
        log_filter,
    )
}

struct ObservedStateRunner {
    cancel: CancellationToken,
    join: Option<thread::JoinHandle<()>>,
}

impl ObservedStateRunner {
    fn start(runtime: &ControllerRuntime<()>) -> Self {
        let cancel = CancellationToken::new();
        let store = runtime.observed_state_store.clone();
        let cancel_clone = cancel.clone();
        let join = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .name("observed-state-test")
                .build_local(tokio::runtime::LocalOptions::default())
                .expect("observed-state test local runtime should build");
            runtime
                .block_on(store.run(cancel_clone))
                .expect("observed-state consumer should exit cleanly");
        });
        Self {
            cancel,
            join: Some(join),
        }
    }
}

impl Drop for ObservedStateRunner {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(join) = self.join.take() {
            join.join()
                .expect("observed-state consumer thread should join cleanly");
        }
    }
}

fn deployed_key(
    pipeline_group_id: &str,
    pipeline_id: &str,
    core_id: usize,
    generation: u64,
) -> DeployedPipelineKey {
    DeployedPipelineKey {
        pipeline_group_id: pipeline_group_id.to_owned().into(),
        pipeline_id: pipeline_id.to_owned().into(),
        core_id,
        deployment_generation: generation,
    }
}

fn report_ready(runtime: &ControllerRuntime<()>, key: DeployedPipelineKey) {
    runtime
        .engine_event_reporter
        .report(EngineEvent::admitted(key.clone(), None));
    runtime
        .engine_event_reporter
        .report(EngineEvent::ready(key, None));
}

fn report_stopped(runtime: &ControllerRuntime<()>, key: DeployedPipelineKey) {
    runtime
        .engine_event_reporter
        .report(EngineEvent::admitted(key.clone(), None));
    runtime
        .engine_event_reporter
        .report(EngineEvent::ready(key.clone(), None));
    runtime
        .engine_event_reporter
        .report(EngineEvent::shutdown_requested(key.clone(), None));
    runtime
        .engine_event_reporter
        .report(EngineEvent::drained(key, None));
}

fn wait_for_observed_status<F>(
    runtime: &ControllerRuntime<()>,
    pipeline_key: &PipelineKey,
    predicate: F,
) -> PipelineStatus
where
    F: Fn(&PipelineStatus) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = runtime.observed_state_handle.pipeline_status(pipeline_key)
            && predicate(&status)
        {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for observed status predicate on {}:{}",
            pipeline_key.pipeline_group_id(),
            pipeline_key.pipeline_id()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_recovery_candidate_generation(
    runtime: &ControllerRuntime<()>,
    pipeline_key: &PipelineKey,
    core_id: usize,
) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let candidate_generation = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .runtime_recoveries
            .get(&(pipeline_key.clone(), core_id))
            .filter(|recovery| recovery.worker_id.is_some())
            .and_then(|recovery| recovery.candidate_generation);
        if let Some(candidate_generation) = candidate_generation {
            return candidate_generation;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for recovery candidate on {}:{} core {}",
            pipeline_key.pipeline_group_id(),
            pipeline_key.pipeline_id(),
            core_id
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn engine_config_with_pipeline(pipeline_yaml: &str) -> OtelDataflowSpec {
    OtelDataflowSpec::from_yaml(&format!(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      p1:
{pipeline_yaml}
"#
    ))
    .expect("engine config should parse")
}

fn engine_config_with_context_entries(
    engine_entries: Option<&str>,
    group_entries: Option<&str>,
) -> OtelDataflowSpec {
    let mut yaml = "version: otel_dataflow/v1\n".to_owned();
    if let Some(entries) = engine_entries {
        yaml.push_str(&format!("policies:\n  context:\n    entries: {entries}\n"));
    }
    yaml.push_str("groups:\n  g1:\n");
    if let Some(entries) = group_entries {
        yaml.push_str(&format!(
            "    policies:\n      context:\n        entries: {entries}\n"
        ));
    }
    yaml.push_str(
        r#"    pipelines:
      p1:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    OtelDataflowSpec::from_yaml(&yaml).expect("context engine config should parse")
}

fn engine_config_with_group_policy_and_pipeline() -> OtelDataflowSpec {
    OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
    g1:
        policies:
            channel_capacity:
                control:
                    node: 257
        pipelines:
            p1:
                nodes:
                    receiver:
                        type: "urn:test:receiver:example"
                        config: null
                    exporter:
                        type: "urn:test:exporter:example"
                        config: null
                connections:
                    - { from: receiver, to: exporter }
"#,
    )
    .expect("engine config with group policy should parse")
}

fn empty_engine_config() -> OtelDataflowSpec {
    OtelDataflowSpec::from_yaml("version: otel_dataflow/v1\n")
        .expect("empty engine config should parse")
}

fn empty_pipeline_group_config() -> OtelDataflowSpec {
    OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines: {}
"#,
    )
    .expect("empty pipeline group config should parse")
}

fn reconcile_request(
    config: OtelDataflowSpec,
    delete_missing: bool,
) -> EngineConfigReconcileRequest {
    EngineConfigReconcileRequest {
        config,
        step_timeout_secs: 5,
        drain_timeout_secs: 5,
        delete_timeout_secs: 5,
        delete_missing,
    }
}

fn simple_pipeline_yaml() -> &'static str {
    r#"
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#
}

fn cpu_pool_config(definitions: &str, allocation: &str) -> OtelDataflowSpec {
    let pipeline = simple_pipeline_yaml();
    OtelDataflowSpec::from_yaml(&format!(
        "\
version: otel_dataflow/v1
policies:
  resources:
    cpu_pools: {definitions}
    core_allocation: {allocation}
groups:
  g1:
    pipelines:
      p1: {pipeline}
  g2:
    pipelines:
      p2: {pipeline}
"
    ))
    .unwrap()
}

fn cpu_pool_placements(config: &OtelDataflowSpec, ids: &[usize]) -> Result<Vec<Vec<usize>>, Error> {
    let visible: Vec<_> = ids.iter().map(|&id| CoreId { id }).collect();
    let (_, pipelines, _) = config.resolve().into_parts();
    Ok(Controller::<()>::preflight_pipeline_placement(
        &pipelines,
        &visible,
        &NumaTopology::unknown(),
        config.policies.cpu_pools(),
    )?
    .pipelines
    .into_iter()
    .map(|pipeline| pipeline.cores.iter().map(|core| core.core_id.id).collect())
    .collect())
}

fn cpu_pool_override(allocation: &str) -> PipelineConfig {
    PipelineConfig::from_yaml("g1".into(), "p1".into(), &format!(
        "        policies:\n          resources:\n            core_allocation: {allocation}\n{}",
        simple_pipeline_yaml()
    )).unwrap()
}

/// Scenario: two pipelines in different groups inherit a fixed CPU pool across a host change.
/// Guarantees: each runs on both selected visible CPUs, sharing one reservation on either host.
#[test]
fn cpu_pool_follows_process_visible_ids_after_restart() {
    let config = cpu_pool_config(
        "{telemetry: {size: 2}}",
        "{type: core_set, pool: telemetry}",
    );
    for (visible, expected) in [([8, 2, 5], [2, 5]), ([4, 7, 1], [1, 4])] {
        assert_eq!(
            cpu_pool_placements(&config, &visible).unwrap(),
            [expected, expected]
        );
    }
}

/// Scenario: one pipeline selects a pool directly and another inherits it on a host with sparse CPU IDs.
/// Guarantees: placement matches explicit core sets and pipeline details report the effective pool without rewriting the declared config.
#[test]
fn cpu_pool_members_match_explicit_core_sets() {
    let topology = NumaTopology::from_node_cpulists(&[(1, "1,3,5,7".into())]);
    for (pool, explicit) in [
        (
            "named",
            "{type: core_set, set: [{start: 1, end: 1}, {start: 5, end: 5}]}",
        ),
        (
            "auto",
            "{type: core_set, set: [{start: 1, end: 1}, {start: 5, end: 5}, {start: 7, end: 7}]}",
        ),
    ] {
        let config = |allocation: &str| {
            let mut config = cpu_pool_config("{named: {size: 2}}", allocation);
            let group = config.groups.get_mut("g1").unwrap();
            _ = group
                .pipelines
                .insert("p1".into(), cpu_pool_override(allocation));
            _ = group.pipelines.insert(
                "pin".into(),
                cpu_pool_override("{type: core_set, set: [{start: 3, end: 3}]}"),
            );
            config
        };
        let preflight = |config: &OtelDataflowSpec| {
            Controller::<()>::preflight_pipeline_placement(
                &config.resolve().into_parts().1,
                &available_core_ids(),
                &topology,
                config.policies.cpu_pools(),
            )
            .unwrap()
            .pipelines
        };
        let pooled = config(&format!("{{type: core_set, pool: {pool}}}"));
        let expected = preflight(&config(explicit));
        assert_eq!(preflight(&pooled), expected, "{pool} startup");

        let runtime = test_runtime_with_topology(&pooled, topology.clone());
        for pipeline in pooled.resolve().into_parts().1 {
            let placement = runtime.pipeline_placement_for_resolved(&pipeline).unwrap();
            let group = pipeline.pipeline_group_id.clone();
            let id = pipeline.pipeline_id.clone();
            assert!(
                expected.contains(&placement),
                "{pool} live placement: {placement:?}"
            );
            let allocation = pipeline.policies.resources.core_allocation.clone();
            register_committed_pipeline(&runtime, pipeline, placement, 0);
            let details = runtime
                .pipeline_details_snapshot(&PipelineKey::new(group.clone(), id.clone()))
                .unwrap()
                .unwrap();
            assert_eq!(details.pipeline, pooled.groups[&group].pipelines[&id]);
            assert_eq!(details.effective_core_allocation, Some(allocation));
        }
        assert_eq!(runtime.engine_config_snapshot(), pooled);
    }
}

/// Scenario: two active fixed pools compete after an explicit set has reserved a CPU.
/// Guarantees: selection uses pool-name order, ignores unused pools, and rejects a shortfall.
#[test]
fn cpu_pool_order_disjointness_and_capacity() {
    for definitions in [
        "{z: {size: 2}, a: {size: 2}, unused: {size: 8}}",
        "{unused: {size: 8}, a: {size: 2}, z: {size: 2}}",
    ] {
        let mut config = cpu_pool_config(definitions, "{type: core_set, pool: z}");
        let mut other = config.groups["g2"].clone();
        other.policies = Some(
            serde_yaml::from_str("resources: {core_allocation: {type: core_set, pool: a}}")
                .unwrap(),
        );
        _ = other.pipelines.insert(
            "pinned".into(),
            cpu_pool_override("{type: core_set, set: [{start: 0, end: 0}]}"),
        );
        _ = config.groups.insert("g2".into(), other);
        assert_eq!(
            cpu_pool_placements(&config, &[0, 1, 2, 3, 4]).unwrap(),
            [vec![3, 4], vec![1, 2], vec![0]]
        );
        let err = cpu_pool_placements(&config, &[0, 1, 2, 3]).unwrap_err();
        assert!(
            matches!(err, Error::InvalidCoreAllocation { alloc, available, .. } if alloc.pool.as_deref() == Some("z") && available == [3])
        );
    }
}

/// Scenario: the host reports no CPUs, or none of its reported CPUs are visible to the process.
/// Guarantees: neither kind of active pool starts empty or falls back to a CPU outside the visible set.
#[test]
fn cpu_pool_rejects_empty_cpu_visibility() {
    for pool in ["named", "auto"] {
        let config = cpu_pool_config(
            "{named: {size: 1}}",
            &format!("{{type: core_set, pool: {pool}}}"),
        );
        let (_, pipelines, _) = config.resolve().into_parts();
        for (host, topology) in [
            (vec![], NumaTopology::unknown()),
            (
                vec![CoreId { id: 3 }],
                NumaTopology::from_node_cpulists(&[(0, "7".into())]),
            ),
        ] {
            let err = Controller::<()>::preflight_pipeline_placement(
                &pipelines,
                &host,
                &topology,
                config.policies.cpu_pools(),
            )
            .unwrap_err();
            assert!(
                matches!(&err, Error::InvalidCoreAllocation { alloc, available, .. }
                if alloc == &CoreAllocation::core_pool(pool) && available.is_empty()),
                "{err}"
            );
        }
    }
}

/// Scenario: two explicit pipelines pin the same CPU before two members request a named or auto pool.
/// Guarantees: overlapping pins reserve only once; members share the last free CPU, but cannot borrow a pinned CPU if none remain.
#[test]
fn cpu_pool_shares_the_last_unreserved_cpu_or_fails() {
    for pool in ["named", "auto"] {
        let mut config = cpu_pool_config(
            "{named: {size: 1}}",
            &format!("{{type: core_set, pool: {pool}}}"),
        );
        for group in config.groups.values_mut() {
            _ = group.pipelines.insert(
                "pin".into(),
                cpu_pool_override("{type: core_set, set: [{start: 3, end: 3}]}"),
            );
        }
        assert_eq!(
            cpu_pool_placements(&config, &[3, 7]).unwrap(),
            [vec![7], vec![3], vec![7], vec![3]],
            "{pool}"
        );
        let err = cpu_pool_placements(&config, &[3]).unwrap_err();
        assert!(
            matches!(&err, Error::InvalidCoreAllocation { alloc, available, .. }
            if alloc == &CoreAllocation::core_pool(pool) && available.is_empty()),
            "{err}"
        );
    }
}

/// Scenario: a fixed pool reserves the first CPU before a second pool or an exclusive count request.
/// Guarantees: each request can take the last CPU, but startup identifies the unsatisfied allocation when the first pool takes everything.
#[test]
fn cpu_pool_exact_fit_and_exhaustion_for_later_allocations() {
    for (selector, reason) in [
        ("{type: core_set, pool: second}", "CPU pool `second`"),
        ("{type: core_set, pool: auto}", "0 are available"),
        ("{type: core_count, count: 1}", "unreserved core set"),
        ("{type: core_count, count: 0}", "no unreserved cores"),
    ] {
        let mut config = cpu_pool_config(
            "{first: {size: 1}, second: {size: 1}}",
            "{type: core_set, pool: first}",
        );
        _ = config
            .groups
            .get_mut("g2")
            .unwrap()
            .pipelines
            .insert("p2".into(), cpu_pool_override(selector));
        assert_eq!(
            cpu_pool_placements(&config, &[3, 7]).unwrap(),
            [vec![3], vec![7]],
            "{selector}"
        );
        let expected: CoreAllocation = serde_yaml::from_str(selector).unwrap();
        let err = cpu_pool_placements(&config, &[3]).unwrap_err();
        assert!(
            matches!(&err, Error::InvalidCoreAllocation { alloc, message, .. }
            if alloc == &expected && message.contains(reason)),
            "{err}"
        );
    }
}

/// Scenario: placement receives resolved pool members without their root declaration catalog.
/// Guarantees: preflight identifies the missing pool and remaining CPUs instead of choosing a fallback placement.
#[test]
fn cpu_pool_preflight_rejects_missing_definition() {
    let config = cpu_pool_config("{named: {size: 1}}", "{type: core_set, pool: named}");
    let (_, pipelines, _) = config.resolve().into_parts();
    let err = Controller::<()>::preflight_pipeline_placement(
        &pipelines,
        &[CoreId { id: 5 }],
        &NumaTopology::unknown(),
        None,
    )
    .unwrap_err();
    assert!(
        matches!(err, Error::InvalidCoreAllocation { alloc, message, available }
        if alloc.pool.as_deref() == Some("named") && message.contains("Unknown CPU pool") && available == [5])
    );
}

/// Scenario: every pipeline overrides a group pool with a positive count request.
/// Guarantees: the unused group default reserves no cores, even when its size exceeds capacity.
#[test]
fn cpu_pool_shadowed_by_nearer_allocation_is_inactive() {
    let mut config = cpu_pool_config("{unused: {size: 8}}", "{type: all_cores}");
    let _ = config.groups.remove("g2");
    let group = config.groups.get_mut("g1").unwrap();
    group.policies = Some(
        serde_yaml::from_str("resources: {core_allocation: {type: core_set, pool: unused}}")
            .unwrap(),
    );
    _ = group.pipelines.insert(
        "p1".into(),
        cpu_pool_override("{type: core_count, count: 4}"),
    );
    assert_eq!(
        cpu_pool_placements(&config, &[0, 2, 5, 9]).unwrap(),
        [vec![0, 2, 5, 9]]
    );
}

/// Scenario: two groups share the built-in remainder, with or without a later count request.
/// Guarantees: auto follows visibility and fixed reservations, never returning an empty or contested set.
#[test]
fn cpu_pool_auto_reserves_the_remainder_once() {
    let mut config = cpu_pool_config("{}", "{type: core_set, pool: auto}");
    assert_eq!(
        cpu_pool_placements(&config, &[2, 5]).unwrap(),
        [vec![2, 5], vec![2, 5]]
    );
    _ = config.groups.get_mut("g2").unwrap().pipelines.insert(
        "traces".into(),
        cpu_pool_override("{type: core_count, count: 2}"),
    );
    for n in [4, 8] {
        let visible: Vec<_> = (0..n).collect();
        let remainder = visible[2..].to_vec();
        assert_eq!(
            cpu_pool_placements(&config, &visible).unwrap(),
            [remainder.clone(), remainder, vec![0, 1]]
        );
    }
    assert!(
        cpu_pool_placements(&config, &[1, 3])
            .unwrap_err()
            .to_string()
            .contains("0 are available")
    );
    _ = config.groups.get_mut("g2").unwrap().pipelines.insert(
        "traces".into(),
        cpu_pool_override("{type: core_count, count: 0}"),
    );
    assert!(
        cpu_pool_placements(&config, &[1, 3])
            .unwrap_err()
            .to_string()
            .contains("conflicts with CPU pool `auto`")
    );
}

/// Scenario: live edits target a pool whose members are configured but have no running workers.
/// Guarantees: stable member rollouts are allowed, but outsiders cannot take pool CPUs or join it.
#[test]
fn cpu_pool_live_placement_honors_startup_reservations() {
    let config = cpu_pool_config(
        "{shared: {size: 2}, spare: {size: 2}}",
        "{type: core_set, pool: shared}",
    );
    let runtime = test_runtime(&config);
    let plan = |id, pipeline| {
        runtime.prepare_rollout_plan(
            "g1",
            id,
            &ReconfigureRequest {
                pipeline,
                step_timeout_secs: 1,
                drain_timeout_secs: 1,
            },
        )
    };
    let member = &config.groups["g1"].pipelines["p1"];
    assert_eq!(
        plan("p1", member.clone()).unwrap().target_assigned_cores,
        [0, 1]
    );
    assert!(matches!(
        plan("other", member.clone()),
        Err(ControlPlaneError::UnsupportedMutation { .. })
    ));
    assert!(matches!(
        plan("p1", cpu_pool_override("{type: all_cores}")),
        Err(ControlPlaneError::UnsupportedMutation { .. })
    ));
    assert!(matches!(
        plan("p1", cpu_pool_override("{type: core_set, pool: spare}")),
        Err(ControlPlaneError::UnsupportedMutation { .. })
    ));
    assert!(
        matches!(plan("other", cpu_pool_override("{type: core_set, set: [{start: 1, end: 1}]}")), Err(ControlPlaneError::InvalidRequest { message }) if message.contains("CPU pool `shared`"))
    );
    assert_eq!(
        plan("other", cpu_pool_override("{type: core_count, count: 1}"))
            .unwrap()
            .target_assigned_cores,
        [2]
    );
}

/// Scenario: a pool owns the only visible CPU and a live reconciliation adds a shared and an exclusive pipeline.
/// Guarantees: all_cores may share that CPU; a positive or remainder count rejects the whole update even with no pool workers running.
#[test]
fn cpu_pool_exhaustion_rejects_live_reconcile_atomically() {
    for pool in ["named", "auto"] {
        let config = cpu_pool_config(
            "{named: {size: 1}}",
            &format!("{{type: core_set, pool: {pool}}}"),
        );
        let runtime = test_runtime_with_topology(
            &config,
            NumaTopology::from_node_cpulists(&[(0, "5".into())]),
        );
        let shared = cpu_pool_override("{type: all_cores}");
        let plan = runtime
            .prepare_rollout_plan(
                "g1",
                "shared",
                &ReconfigureRequest {
                    pipeline: shared.clone(),
                    step_timeout_secs: 1,
                    drain_timeout_secs: 1,
                },
            )
            .unwrap();
        assert_eq!(plan.target_assigned_cores, [5]);

        for (count, reason) in [
            (1, "unreserved core set"),
            (
                0,
                if pool == "auto" {
                    "conflicts with CPU pool `auto`"
                } else {
                    "no unreserved cores"
                },
            ),
        ] {
            let mut desired = config.clone();
            let pipelines = &mut desired.groups.get_mut("g1").unwrap().pipelines;
            _ = pipelines.insert("shared".into(), shared.clone());
            _ = pipelines.insert(
                "exclusive".into(),
                cpu_pool_override(&format!("{{type: core_count, count: {count}}}")),
            );
            let err = runtime
                .reconcile_engine_config(reconcile_request(desired, true))
                .unwrap_err();
            assert!(
                matches!(&err, ControlPlaneError::InvalidRequest { message } if message.contains(reason)),
                "{pool}, count {count}: {err:?}"
            );
            assert_eq!(runtime.engine_config_snapshot(), config);
        }
    }
}

fn pool_config_with_size(name: &str, size: usize) -> OtelDataflowSpec {
    cpu_pool_config(
        &format!("{{{name}: {{size: {size}}}}}"),
        &format!("{{type: core_set, pool: {name}}}"),
    )
}

// Run a competing reconcile on the reporting test thread after an exit has
// been applied, before recovery admission. Other tests and workers are unaffected.
thread_local! {
    pub(super) static BEFORE_EXIT_RECOVERY: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

fn pool_test_runtime(config: &OtelDataflowSpec) -> Arc<ControllerRuntime<()>> {
    test_runtime_with_factory_and_topology(
        config,
        &RECONCILE_CREATE_TEST_PIPELINE_FACTORY,
        NumaTopology::from_node_cpulists(&[(0, "1,3,5".into())]),
    )
}

struct RunningCpuPools {
    runtime: Arc<ControllerRuntime<()>>,
    _observed: ObservedStateRunner,
}

impl RunningCpuPools {
    fn start(config: OtelDataflowSpec) -> Self {
        let runtime = pool_test_runtime(&config);
        let _observed = ObservedStateRunner::start(&runtime);
        let fixture = Self { runtime, _observed };
        let started = fixture
            .runtime
            .reconcile_engine_config(reconcile_request(config, true))
            .unwrap();
        assert_eq!(
            started.state,
            EngineConfigReconcileState::Succeeded,
            "{started:?}"
        );
        fixture
    }
}

impl Drop for RunningCpuPools {
    fn drop(&mut self) {
        let shutdown = self.runtime.request_shutdown_all(5);
        let stopped = self.runtime.wait_for_global_shutdown_completion()
            && self.runtime.all_instances_exited();
        if !thread::panicking() {
            shutdown.expect("pool test workers should accept shutdown");
            assert!(stopped, "pool test workers should exit before the observer");
        }
    }
}

fn assert_pool_member(
    runtime: &ControllerRuntime<()>,
    key: &PipelineKey,
    generation: u64,
    expected: &[usize],
) {
    let workers = runtime.active_runtime_core_state(key, generation);
    assert_eq!(workers.current_generation_cores, expected, "{key:?}");
    assert!(!workers.has_foreign_active_generations, "{key:?}");
}

fn assert_pool_workers(runtime: &ControllerRuntime<()>, expected: &[usize]) {
    for (group, id) in [("g1", "p1"), ("g2", "p2")] {
        assert_pool_member(
            runtime,
            &PipelineKey::new(group.into(), id.into()),
            0,
            expected,
        );
    }
}

// Reconcile releases deferred exits before it returns. Wait for any recovery it
// dispatched, then count actual instances, including duplicates on the same core.
fn workers_after_recovery(runtime: &ControllerRuntime<()>, key: &PipelineKey) -> Vec<usize> {
    let (state, timeout) = runtime
        .state_changed
        .wait_timeout_while(
            runtime.state.lock().unwrap(),
            Duration::from_secs(30),
            |state| {
                state
                    .runtime_recoveries
                    .iter()
                    .any(|((pipeline, _), recovery)| {
                        pipeline == key && recovery.worker_id.is_some()
                    })
            },
        )
        .unwrap();
    assert!(!timeout.timed_out(), "recovery did not settle for {key:?}");
    let mut cores: Vec<_> = state
        .runtime_instances
        .iter()
        .filter_map(|(instance, record)| {
            (&instance.pipeline_group_id == key.pipeline_group_id()
                && &instance.pipeline_id == key.pipeline_id()
                && matches!(record.lifecycle, RuntimeInstanceLifecycle::Active))
            .then_some(instance.core_id)
        })
        .collect();
    cores.sort_unstable();
    cores
}

/// Scenario: a retry drains the baseline-generation worker left on an uncommitted CPU
/// by a failed resize; that worker reports an error while the retry owns recovery.
/// Guarantees: after growth and deferred recovery finish, each CPU runs exactly one worker.
#[test]
fn cpu_pool_interleaving_retry_does_not_duplicate_added_worker() {
    let mut old = pool_config_with_size("shared", 1);
    _ = old.groups.remove("g2");
    let runtime = pool_test_runtime(&old);
    let start = runtime
        .reconcile_engine_config(reconcile_request(old.clone(), true))
        .unwrap();
    assert_eq!(start.state, EngineConfigReconcileState::Succeeded);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let generation = runtime.state.lock().unwrap().logical_pipelines[&key].baseline_generation;
    let residual = deployed_key("g1", "p1", 3, generation);
    let (sender, drain) = notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        residual.clone(),
        sender,
        RuntimeInstanceLifecycle::Active,
    );
    let mut grow = old;
    grow.policies = pool_config_with_size("shared", 2).policies;
    // Let rollout observe readiness directly before the observer processes the
    // old terminal event for the reused key, a permitted delivery order.
    let retry = thread::scope(|scope| {
        let retry = scope.spawn(|| runtime.reconcile_engine_config(reconcile_request(grow, true)));
        _ = drain
            .recv_timeout(Duration::from_secs(30))
            .expect("retry must drain the leftover worker");
        runtime.note_instance_exit(
            residual,
            RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(
                "residual failed during drain".into(),
            )),
        );
        retry.join().unwrap()
    });
    let _fixture = RunningCpuPools {
        _observed: ObservedStateRunner::start(&runtime),
        runtime: Arc::clone(&runtime),
    };
    let retry = retry.unwrap();
    assert_eq!(
        retry.state,
        EngineConfigReconcileState::Succeeded,
        "{retry:?}"
    );
    assert_eq!(
        workers_after_recovery(&runtime, &key),
        [1, 3],
        "stale residual exit launched a duplicate"
    );
}

/// Scenario: a rollout reuses a failed worker's key while its terminal record is
/// retained. The replacement exits normally, either before or after registration.
/// Guarantees: the replacement stays stopped and the old failure cannot launch recovery.
#[test]
fn cpu_pool_interleaving_reused_key_keeps_replacements_own_exit() {
    for early_exit in [false, true] {
        let config = pool_config_with_size("shared", 1);
        let runtime = pool_test_runtime(&config);
        let _fixture = RunningCpuPools {
            _observed: ObservedStateRunner::start(&runtime),
            runtime: Arc::clone(&runtime),
        };
        register_existing_pipeline(&runtime, &config);
        let key = PipelineKey::new("g1".into(), "p1".into());
        let instance = deployed_key("g1", "p1", 1, 0);
        let guard = runtime
            .begin_pipeline_operation_reservation(key.clone(), PipelineOperationKind::Rollout)
            .unwrap();
        let _old =
            register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
        runtime.note_instance_exit(
            instance.clone(),
            RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("old worker failed".into())),
        );
        if early_exit {
            runtime.note_instance_exit(instance.clone(), RuntimeInstanceExit::Success);
        }
        runtime.register_launched_instance(launched_runtime_instance(&runtime, "g1", "p1", 1, 0));
        if !early_exit {
            runtime.note_instance_exit(instance, RuntimeInstanceExit::Success);
        }
        drop(guard);
        let workers = workers_after_recovery(&runtime, &key);
        assert!(
            workers.is_empty(),
            "replacement exit before registration: {early_exit}; unexpected workers: {workers:?}"
        );
    }
}

/// Scenario: an added CPU's old failure reaches the observer while a retry is
/// still draining another residual on that CPU.
/// Guarantees: growth succeeds and both workers report ready, independently of event delivery order.
#[test]
fn cpu_pool_growth_retries_after_observed_failure() {
    let mut old = pool_config_with_size("shared", 1);
    _ = old.groups.remove("g2");
    let fixture = RunningCpuPools::start(old.clone());
    let runtime = &fixture.runtime;
    let key = PipelineKey::new("g1".into(), "p1".into());
    let mut drains = Vec::new();
    for generation in [0, 9] {
        let mut worker = launched_runtime_instance(runtime, "g1", "p1", 3, generation);
        let (sender, drain) = notifying_admin_sender();
        worker.control_sender = sender;
        runtime.register_launched_instance(worker);
        drains.push(drain);
    }
    let failed = deployed_key("g1", "p1", 3, 0);
    report_ready(runtime, failed.clone());
    let mut grow = old;
    grow.policies = pool_config_with_size("shared", 2).policies;
    let retry = thread::scope(|scope| {
        let retry = scope.spawn(|| runtime.reconcile_engine_config(reconcile_request(grow, true)));
        for drain in drains {
            _ = drain
                .recv_timeout(Duration::from_secs(10))
                .expect("retry must drain both residuals");
        }
        runtime.note_instance_exit(
            failed,
            RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("residual failed".into())),
        );
        _ = wait_for_observed_status(runtime, &key, |s| {
            s.instance_status(3, 0)
                .is_some_and(|i| matches!(i.phase(), PipelinePhase::Failed(_)))
        });
        runtime.note_instance_exit(deployed_key("g1", "p1", 3, 9), RuntimeInstanceExit::Success);
        retry.join().unwrap().unwrap()
    });
    assert_eq!(
        retry.state,
        EngineConfigReconcileState::Succeeded,
        "{retry:?}"
    );
    _ = wait_for_observed_status(runtime, &key, |s| s.running_cores() == 2 && s.readiness());
    assert_eq!(workers_after_recovery(runtime, &key), [1, 3]);
    assert_eq!(retry.changes[0].action, ConfigChangeAction::Resize);
    assert_pool_member(runtime, &key, 0, &[1, 3]);
}

/// Scenario: an operator shuts down a pooled member whose last worker is in recovery backoff.
/// Guarantees: shutdown records the stop, and growth that omits the member does not restart it.
#[test]
fn cpu_pool_shutdown_during_backoff_survives_omitted_growth() {
    let mut old = pool_config_with_size("shared", 1);
    _ = old.groups.remove("g2");
    old.groups.get_mut("g1").unwrap().policies = Some(
        serde_yaml::from_str("runtime_recovery: {initial_backoff: 1h, max_backoff: 1h}").unwrap(),
    );
    let runtime = pool_test_runtime(&old);
    let _fixture = RunningCpuPools {
        _observed: ObservedStateRunner::start(&runtime),
        runtime: Arc::clone(&runtime),
    };
    register_existing_pipeline(&runtime, &old);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 1, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("worker exited".into())),
    );
    _ = wait_for_recovery_candidate_generation(&runtime, &key, 1);
    let stop = runtime.request_shutdown_pipeline("g1", "p1", 5).unwrap();
    _ = wait_for_shutdown_state(&runtime, &stop.shutdown_id, "succeeded");
    let mut grow = old;
    grow.policies = pool_config_with_size("shared", 2).policies;
    grow.groups.get_mut("g1").unwrap().pipelines.clear();
    let status = runtime
        .reconcile_engine_config(reconcile_request(grow, false))
        .unwrap();
    assert_eq!(
        status.state,
        EngineConfigReconcileState::Succeeded,
        "{status:?}"
    );
    assert!(workers_after_recovery(&runtime, &key).is_empty());
}

struct RecoveryDrainGate {
    first: Mutex<Option<std::sync::mpsc::Sender<std::sync::mpsc::Sender<bool>>>>,
    actual: Arc<dyn PipelineAdminSender>,
}

impl PipelineAdminSender for RecoveryDrainGate {
    fn try_send_shutdown(&self, deadline: Instant, reason: String) -> Result<(), EngineError> {
        let first = self.first.lock().unwrap().take();
        if let Some(first) = first {
            let (reply, answer) = std::sync::mpsc::channel();
            first.send(reply).unwrap();
            if !answer
                .recv_timeout(Duration::from_secs(30))
                .expect("test must resolve the drain")
            {
                return Err(EngineError::RuntimeMsgError {
                    error: "candidate refused shutdown".into(),
                });
            }
        }
        self.actual.try_send_shutdown(deadline, reason)
    }
}

struct InterceptedRecovery {
    runtime: Arc<ControllerRuntime<()>>,
    generation: u64,
    drain: std::sync::mpsc::Receiver<std::sync::mpsc::Sender<bool>>,
}

fn intercept_pool_recovery(size: usize) -> InterceptedRecovery {
    let mut config = pool_config_with_size("shared", size);
    config.groups.get_mut("g1").unwrap().policies =
        Some(serde_yaml::from_str("runtime_recovery: {startup_timeout: 1h}").unwrap());
    let runtime = pool_test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 1, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("worker exited".into())),
    );

    // Hold readiness events until recovery has acknowledged cancellation. Intercept
    // the drain so its worker cannot release its token before the operation ends.
    let generation = wait_for_recovery_candidate_generation(&runtime, &key, 1);
    let candidate = deployed_key("g1", "p1", 1, generation);
    let (request, drain) = std::sync::mpsc::channel();
    {
        let (mut state, _) = runtime
            .state_changed
            .wait_timeout_while(
                runtime.state.lock().unwrap(),
                Duration::from_secs(30),
                |state| !state.runtime_instances.contains_key(&candidate),
            )
            .unwrap();
        let sender = &mut state
            .runtime_instances
            .get_mut(&candidate)
            .expect("recovery candidate must launch")
            .control_sender;
        *sender = Some(Arc::new(RecoveryDrainGate {
            first: Mutex::new(Some(request)),
            actual: sender.take().unwrap(),
        }));
    }
    InterceptedRecovery {
        runtime,
        generation,
        drain,
    }
}

/// Scenario: an unrelated engine operation ends while a recovery candidate is draining.
/// Guarantees: the failed pool member still gets a ready replacement after the operation's handoff.
#[test]
fn cpu_pool_recovery_outlives_unrelated_engine_operation() {
    let InterceptedRecovery {
        runtime,
        generation,
        drain,
    } = intercept_pool_recovery(1);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let guard = runtime
        .begin_named_engine_operation("unrelated operation".into())
        .unwrap();
    let answer = drain
        .recv_timeout(Duration::from_secs(30))
        .expect("recovery must drain its unpromoted candidate");
    drop(guard);
    answer.send(true).unwrap();
    let _fixture = RunningCpuPools {
        _observed: ObservedStateRunner::start(&runtime),
        runtime: Arc::clone(&runtime),
    };
    _ = wait_for_observed_status(&runtime, &key, |status| {
        status
            .serving_generations()
            .get(&1)
            .is_some_and(|&g| g > generation)
            && status.readiness()
    });
    assert_eq!(workers_after_recovery(&runtime, &key), [1]);
}

/// Scenario: a cancelled candidate refuses shutdown after the competing operation has finished.
/// Guarantees: recovery reports cleanup failure rather than launching a second worker on that CPU.
#[test]
fn cpu_pool_recovery_does_not_retry_over_live_candidate() {
    let InterceptedRecovery {
        runtime,
        generation,
        drain,
    } = intercept_pool_recovery(1);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let guard = runtime
        .begin_named_engine_operation("unrelated operation".into())
        .unwrap();
    let answer = drain.recv_timeout(Duration::from_secs(30)).unwrap();
    drop(guard);
    let _fixture = RunningCpuPools {
        _observed: ObservedStateRunner::start(&runtime),
        runtime: Arc::clone(&runtime),
    };
    answer.send(false).unwrap();
    let (state, _) = runtime
        .state_changed
        .wait_timeout_while(
            runtime.state.lock().unwrap(),
            Duration::from_secs(30),
            |s| {
                s.first_error.is_none()
                    && s.runtime_recoveries[&(key.clone(), 1)].serving_generation <= generation
            },
        )
        .unwrap();
    let error = state.first_error.clone();
    let launches = state.runtime_recoveries[&(key, 1)].restart_count;
    drop(state);
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.contains("candidate refused shutdown")),
        "unretired candidate was not reported; launches={launches}"
    );
    assert_eq!(launches, 1);
}

/// Scenario: global shutdown is joining a recovery candidate when a second serving core fails.
/// Guarantees: recovery admission closes before the join, but healthy producers
/// still receive their entire drain window after it completes.
#[test]
fn cpu_pool_global_shutdown_fences_recovery_admission() {
    let InterceptedRecovery { runtime, drain, .. } = intercept_pool_recovery(3);
    let _second =
        register_runtime_instance(&runtime, "g1", "p1", 3, 0, RuntimeInstanceLifecycle::Active);
    let producer = deployed_key("g1", "p1", 5, 0);
    let (sender, dispatched) = deadline_notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        producer.clone(),
        sender,
        RuntimeInstanceLifecycle::Active,
    );
    let before = runtime.state.lock().unwrap().next_recovery_id;
    thread::scope(|scope| {
        let shutdown = scope.spawn(|| runtime.request_shutdown_all(5));
        let answer = drain.recv_timeout(Duration::from_secs(30)).unwrap();
        runtime.note_instance_exit(
            deployed_key("g1", "p1", 3, 0),
            RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("second core failed".into())),
        );
        let after = runtime.state.lock().unwrap().next_recovery_id;
        let earliest_producer_deadline = Instant::now() + Duration::from_secs(5);
        answer.send(true).unwrap();
        let _runner = ObservedStateRunner::start(&runtime);
        let (_, deadline) = dispatched.recv_timeout(Duration::from_secs(30)).unwrap();
        runtime.note_instance_exit(producer, RuntimeInstanceExit::Success);
        shutdown.join().unwrap().unwrap();
        assert!(runtime.wait_for_global_shutdown_completion());
        assert!(
            deadline >= earliest_producer_deadline,
            "joining recovery consumed the producer drain window"
        );
        assert_eq!(
            before, after,
            "admitted a worker behind the shutdown barrier"
        );
    });
}

/// Scenario: a recovered predecessor drains and its candidate fails before rollback selects it.
/// Guarantees: neither immediate selection nor downtime past reset_after renews the restart budget.
#[test]
fn cpu_pool_rollback_preserves_unexpired_restart_budget() {
    for downtime in [Duration::ZERO, Duration::from_secs(7200)] {
        check_rollback_recovery_budget(downtime);
    }
}

fn check_rollback_recovery_budget(downtime: Duration) {
    let mut config = pool_config_with_size("shared", 1);
    config.groups.get_mut("g1").unwrap().policies =
        Some(serde_yaml::from_str("runtime_recovery: {max_restarts: 1, reset_after: 1h}").unwrap());
    let runtime = pool_test_runtime(&config);
    let _fixture = RunningCpuPools {
        _observed: ObservedStateRunner::start(&runtime),
        runtime: Arc::clone(&runtime),
    };
    register_existing_pipeline(&runtime, &config);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let _first =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    let failure = || {
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(
            "serving worker failed".into(),
        ))
    };
    runtime.note_instance_exit(deployed_key("g1", "p1", 1, 0), failure());
    assert_eq!(workers_after_recovery(&runtime, &key), [1]);
    let rollout = runtime
        .begin_pipeline_operation_reservation(key.clone(), PipelineOperationKind::Rollout)
        .unwrap();
    runtime
        .shutdown_instance(&deployed_key("g1", "p1", 1, 1), 5, "cutover")
        .unwrap();
    let _candidate =
        register_runtime_instance(&runtime, "g1", "p1", 1, 2, RuntimeInstanceLifecycle::Active);
    runtime.note_instance_exit(deployed_key("g1", "p1", 1, 2), failure());
    runtime.keep_rollback_candidate(&key, 1, 2, Instant::now() + downtime);
    drop(rollout);
    assert!(
        workers_after_recovery(&runtime, &key).is_empty(),
        "failed rollback renewed the restart budget"
    );
    assert!(runtime.global_shutdown_requested());
}

fn pool_member_past_shutdown_deadline() -> (RunningCpuPools, OtelDataflowSpec, DeployedPipelineKey)
{
    let mut old = pool_config_with_size("shared", 1);
    _ = old.groups.remove("g2");
    let runtime = pool_test_runtime(&old);
    register_existing_pipeline(&runtime, &old);
    let mut worker = launched_runtime_instance(&runtime, "g1", "p1", 1, 0);
    let key = worker.pipeline_key.clone();
    worker.startup_ready.store(true, Ordering::Release);
    worker.control_sender = recording_admin_sender(None).0;
    runtime.register_launched_instance(worker);
    let stop = runtime.request_shutdown_pipeline("g1", "p1", 1).unwrap();
    assert!(
        wait_for_shutdown_state(&runtime, &stop.shutdown_id, "failed")
            .failure_reason
            .unwrap()
            .contains("timed out")
    );
    (
        RunningCpuPools {
            _observed: ObservedStateRunner::start(&runtime),
            runtime,
        },
        old,
        key,
    )
}

/// Scenario: a previously ready worker is still draining when growth explicitly requests its CPU.
/// Guarantees: growth cannot succeed and then lose the retained CPU when the accepted stop completes.
#[test]
fn cpu_pool_growth_cannot_retain_a_draining_worker() {
    let (fixture, mut grow, old) = pool_member_past_shutdown_deadline();
    let runtime = &fixture.runtime;
    grow.policies = pool_config_with_size("shared", 2).policies;
    let mut request = reconcile_request(grow, true);
    request.drain_timeout_secs = 1;
    let result = runtime.reconcile_engine_config(request);
    runtime.note_instance_exit(old, RuntimeInstanceExit::Success);
    let result = result.unwrap();
    let workers = workers_after_recovery(runtime, &PipelineKey::new("g1".into(), "p1".into()));
    assert!(
        result.state != EngineConfigReconcileState::Succeeded || workers == [1, 3],
        "{result:?}; actual CPUs: {workers:?}"
    );
}

/// Scenario: a pooled worker drains cleanly after its operator shutdown has already timed out.
/// Guarantees: partial growth updates the reservation without restarting the omitted pipeline.
#[test]
fn cpu_pool_omitted_member_stays_stopped_after_late_exit() {
    let (fixture, mut grow, old) = pool_member_past_shutdown_deadline();
    let runtime = &fixture.runtime;
    runtime.note_instance_exit(old, RuntimeInstanceExit::Success);
    grow.policies = pool_config_with_size("shared", 2).policies;
    grow.groups.get_mut("g1").unwrap().pipelines.clear();
    let result = runtime
        .reconcile_engine_config(reconcile_request(grow, false))
        .unwrap();
    assert_eq!(result.state, EngineConfigReconcileState::Succeeded);
    assert!(
        workers_after_recovery(runtime, &PipelineKey::new("g1".into(), "p1".into())).is_empty()
    );
}

/// Scenario: a stopped, omitted pool member inherits a new group codec but its own pool is unchanged.
/// Guarantees: its deployed settings update without starting workers until it is explicitly requested.
#[test]
fn cpu_pool_omitted_codec_change_preserves_stop() {
    let old = pool_config_with_size("shared", 1);
    let fixture = RunningCpuPools::start(old.clone());
    let runtime = &fixture.runtime;
    let key = PipelineKey::new("g1".into(), "p1".into());
    let previous = runtime.state.lock().unwrap().logical_pipelines[&key]
        .resolved
        .codecs
        .clone();
    let stop = runtime.request_shutdown_pipeline("g1", "p1", 5).unwrap();
    _ = wait_for_shutdown_state(runtime, &stop.shutdown_id, "succeeded");
    let mut target = old;
    target.groups.get_mut("g1").unwrap().codecs = Some(
        serde_yaml::from_str("bindings: {otlp-bytes: {decode: {validation: strict}}}").unwrap(),
    );
    let mut partial = target.clone();
    partial.groups.get_mut("g1").unwrap().pipelines.clear();
    let result = runtime
        .reconcile_engine_config(reconcile_request(partial, false))
        .unwrap();
    assert_eq!(
        result.state,
        EngineConfigReconcileState::Succeeded,
        "{result:?}"
    );
    assert_ne!(
        runtime.state.lock().unwrap().logical_pipelines[&key]
            .resolved
            .codecs,
        previous
    );
    assert!(workers_after_recovery(runtime, &key).is_empty());
    let result = runtime
        .reconcile_engine_config(reconcile_request(target, true))
        .unwrap();
    assert_eq!(result.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(workers_after_recovery(runtime, &key), [1]);
}

/// Scenario: a non-pool resize restarts a missing incumbent, then an added CPU fails startup.
/// Guarantees: rollback resumes recovery for the incumbent and leaves the healthy CPU untouched.
#[test]
fn non_pool_growth_rollback_recovers_repaired_incumbent() {
    let mut config = engine_config_with_pipeline(simple_pipeline_yaml());
    let set = |count: usize| {
        let entries = [1, 3, 5]
            .into_iter()
            .take(count)
            .map(|id| format!("{{start: {id}, end: {id}}}"))
            .collect::<Vec<_>>()
            .join(",");
        let yaml = simple_pipeline_yaml().replace(
            "urn:test:receiver:example",
            "urn:test:receiver:fail_on_cpu_5",
        );
        PipelineConfig::from_yaml("g1".into(), "p1".into(), &format!("        policies:\n          resources:\n            core_allocation: {{type: core_set, set: [{entries}]}}\n{yaml}")).unwrap()
    };
    _ = config
        .groups
        .get_mut("g1")
        .unwrap()
        .pipelines
        .insert("p1".into(), set(2));
    let fixture = RunningCpuPools::start(config.clone());
    let runtime = &fixture.runtime;
    let key = PipelineKey::new("g1".into(), "p1".into());
    let incumbent = deployed_key("g1", "p1", 3, 0);
    runtime
        .request_instance_shutdown(&incumbent, 5, "retire test worker")
        .unwrap();
    _ = wait_for_observed_status(runtime, &key, |_| {
        !runtime
            .state
            .lock()
            .unwrap()
            .runtime_instances
            .contains_key(&incumbent)
    });
    let _worker =
        register_runtime_instance(runtime, "g1", "p1", 3, 0, RuntimeInstanceLifecycle::Active);
    let mut grow = config.clone();
    _ = grow
        .groups
        .get_mut("g1")
        .unwrap()
        .pipelines
        .insert("p1".into(), set(3));
    let reconcile = Arc::clone(runtime);
    BEFORE_EXIT_RECOVERY.set(Some(Box::new(move || {
        let failed = reconcile
            .reconcile_engine_config(reconcile_request(grow, true))
            .unwrap();
        assert_eq!(
            failed.state,
            EngineConfigReconcileState::Failed,
            "{failed:?}"
        );
        assert_eq!(failed.changes[0].action, ConfigChangeAction::Resize);
    })));
    runtime.note_instance_exit(
        incumbent,
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("incumbent failed".into())),
    );
    assert_eq!(runtime.engine_config_snapshot(), config);
    assert_eq!(workers_after_recovery(runtime, &key), [1, 3]);
    assert_eq!(
        runtime
            .active_runtime_core_state(&key, 0)
            .current_generation_cores,
        [1]
    );
}

/// Scenario: a listener-free explicit core set grows while one incumbent is missing.
/// Guarantees: the resize repairs the missing core without replacing the healthy common worker.
#[test]
fn non_pool_growth_retains_healthy_worker_while_repairing_gap() {
    let mut config = engine_config_with_pipeline(simple_pipeline_yaml());
    let group = config.groups.get_mut("g1").unwrap();
    _ = group.pipelines.insert(
        "p1".into(),
        cpu_pool_override("{type: core_set, set: [{start: 1, end: 1}, {start: 3, end: 3}]}"),
    );
    let runtime = pool_test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _incumbent =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    let target = cpu_pool_override(
        "{type: core_set, set: [{start: 1, end: 1}, {start: 3, end: 3}, {start: 5, end: 5}]}",
    );
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: target,
                step_timeout_secs: 5,
                drain_timeout_secs: 5,
            },
        )
        .unwrap();
    assert_eq!(plan.action, RolloutAction::Resize);
    assert_eq!(plan.resize_start_cores, [3, 5]);
}

/// Scenario: an incomplete restore leaves a never-ready baseline worker with no serving override.
/// Guarantees: an unchanged pool request cannot report success while this is its only worker.
#[test]
fn cpu_pool_never_ready_restore_is_not_a_healthy_noop() {
    let mut config = pool_config_with_size("shared", 1);
    _ = config.groups.remove("g2");
    let runtime = pool_test_runtime(&config);
    let _fixture = RunningCpuPools {
        _observed: ObservedStateRunner::start(&runtime),
        runtime: Arc::clone(&runtime),
    };
    register_existing_pipeline(&runtime, &config);
    let stuck = deployed_key("g1", "p1", 1, 0);
    let (sender, _) = recording_admin_sender(Some("restored worker cannot drain"));
    register_runtime_instance_with_sender(
        &runtime,
        stuck.clone(),
        sender,
        RuntimeInstanceLifecycle::Active,
    );
    let result = runtime.reconcile_engine_config(reconcile_request(config, true));
    runtime.note_instance_exit(stuck, RuntimeInstanceExit::Success);
    let result = result.unwrap();
    assert_eq!(
        result.state,
        EngineConfigReconcileState::Failed,
        "{result:?}"
    );
}

/// Scenario: growth explicitly restarts a stopped member. Its original-CPU worker
/// then fails after commit, before a sibling failure forces compensation.
/// Guarantees: releasing the deferred exit cannot restart the compensated, stopped member.
#[test]
fn cpu_pool_interleaving_compensated_stop_survives_deferred_exit() {
    let mut old = pool_config_with_size("shared", 1);
    set_pool_test_receiver(
        &mut old,
        "g1",
        "p1",
        "urn:test:receiver:fail_on_grown_drain",
    );
    let fixture = RunningCpuPools::start(old.clone());
    let runtime = &fixture.runtime;
    let key = PipelineKey::new("g1".into(), "p1".into());
    let stop = runtime.request_shutdown_pipeline("g1", "p1", 5).unwrap();
    _ = wait_for_shutdown_state(runtime, &stop.shutdown_id, "succeeded");

    // Hold the sibling at residual cleanup until the first member has committed
    // and its transient worker has really exited. Then let the failing receiver start.
    let residual = deployed_key("g2", "p2", 5, 9);
    let (sender, drain) = notifying_admin_sender();
    register_runtime_instance_with_sender(
        runtime,
        residual.clone(),
        sender,
        RuntimeInstanceLifecycle::Active,
    );
    let mut grow = old.clone();
    grow.policies = pool_config_with_size("shared", 2).policies;
    set_pool_test_receiver(&mut grow, "g2", "p2", "urn:test:receiver:failing");
    let result = thread::scope(|scope| {
        let mut request = reconcile_request(grow, true);
        request.drain_timeout_secs = 30;
        let reconcile = scope.spawn(|| runtime.reconcile_engine_config(request));
        _ = drain
            .recv_timeout(Duration::from_secs(30))
            .expect("sibling must enter cleanup");
        _ = wait_for_observed_status(runtime, &key, |_| {
            runtime.state.lock().unwrap().logical_pipelines[&key]
                .placement
                .cores
                .len()
                == 2
        });
        let generation = runtime.state.lock().unwrap().logical_pipelines[&key].baseline_generation;
        let transient = deployed_key("g1", "p1", 1, generation);
        runtime
            .request_instance_shutdown(&transient, 5, "trigger receiver failure")
            .unwrap();
        _ = wait_for_observed_status(runtime, &key, |_| {
            runtime
                .state
                .lock()
                .unwrap()
                .deferred_runtime_recoveries
                .contains_key(&transient)
        });
        runtime.note_instance_exit(residual, RuntimeInstanceExit::Success);
        reconcile.join().unwrap().unwrap()
    });
    assert_eq!(
        result.state,
        EngineConfigReconcileState::Failed,
        "{result:?}"
    );
    assert_eq!(runtime.engine_config_snapshot(), old);
    assert!(runtime.state.lock().unwrap().logical_pipelines[&key].operator_stopped);
    let workers = workers_after_recovery(runtime, &key);
    assert!(
        workers.is_empty(),
        "recovery restarted the stopped member on {workers:?}"
    );
}

/// Scenario: a serving worker exits and is pruned just before growth captures
/// the rollback footprint; its exit reporter resumes after sibling failure and compensation.
/// Guarantees: once exit processing finishes, the old member again serves its original CPU.
#[test]
fn cpu_pool_interleaving_compensation_does_not_lose_unqueued_exit() {
    let old = pool_config_with_size("shared", 1);
    let runtime = pool_test_runtime(&old);
    let _fixture = RunningCpuPools {
        _observed: ObservedStateRunner::start(&runtime),
        runtime: Arc::clone(&runtime),
    };
    register_pipeline(&runtime, &old, "g1", "p1");
    register_pipeline(&runtime, &old, "g2", "p2");
    let key = PipelineKey::new("g1".into(), "p1".into());
    let _worker =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    let mut grow = old.clone();
    grow.policies = pool_config_with_size("shared", 2).policies;
    set_pool_test_receiver(&mut grow, "g2", "p2", "urn:test:receiver:failing");
    let reconciling = Arc::clone(&runtime);
    BEFORE_EXIT_RECOVERY.set(Some(Box::new(move || {
        let status = reconciling
            .reconcile_engine_config(reconcile_request(grow, true))
            .unwrap();
        assert_eq!(
            status.state,
            EngineConfigReconcileState::Failed,
            "{status:?}"
        );
        assert!(
            status.changes.iter().any(|change| change
                .pipeline_group_id
                .as_ref()
                .is_some_and(|id| id.as_ref() == "g1")
                && change
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("restored"))),
            "{status:?}"
        );
    })));
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 1, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(
            "serving worker failed".into(),
        )),
    );
    assert!(
        BEFORE_EXIT_RECOVERY.take().is_none(),
        "exit/reconcile interleaving did not run"
    );
    assert_eq!(runtime.engine_config_snapshot(), old);
    assert_eq!(
        workers_after_recovery(&runtime, &key),
        [1],
        "compensation lost the failed serving worker"
    );
}

/// Scenario: a rollback-selected ready candidate fails before the revived, never-ready
/// predecessor exits. The operator retries the unchanged committed configuration.
/// Guarantees: repair cannot report success with only a never-ready predecessor left.
#[test]
fn cpu_pool_interleaving_repair_after_serving_candidate_exits_first() {
    let mut old = pool_config_with_size("shared", 1);
    _ = old.groups.remove("g2");
    let runtime = pool_test_runtime(&old);
    let _fixture = RunningCpuPools {
        _observed: ObservedStateRunner::start(&runtime),
        runtime: Arc::clone(&runtime),
    };
    register_existing_pipeline(&runtime, &old);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let predecessor = deployed_key("g1", "p1", 1, 0);
    let target = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: old.groups["g1"].pipelines["p1"].clone(),
                step_timeout_secs: 5,
                drain_timeout_secs: 5,
            },
        )
        .unwrap()
        .rollout
        .target_generation;
    let (stuck, _) = recording_admin_sender(Some("predecessor cannot drain"));
    register_runtime_instance_with_sender(
        &runtime,
        predecessor.clone(),
        stuck,
        RuntimeInstanceLifecycle::Active,
    );
    let launched = launched_runtime_instance(&runtime, "g1", "p1", 1, target);
    launched.startup_ready.store(true, Ordering::Release);
    let candidate = launched.pipeline_key.clone();
    runtime.register_launched_instance(launched);
    runtime.keep_rollback_candidate(&key, 1, target, Instant::now());
    report_ready(&runtime, candidate.clone());
    _ = wait_for_observed_status(&runtime, &key, |s| {
        s.serving_generations().get(&1) == Some(&target) && s.readiness()
    });
    runtime.note_instance_exit(
        candidate,
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(
            "serving candidate failed".into(),
        )),
    );
    let recovered = workers_after_recovery(&runtime, &key);
    let repaired = runtime.reconcile_engine_config(reconcile_request(old, true));
    let serving = runtime
        .active_runtime_core_state(&key, 0)
        .serving_generations;
    let ready = serving.get(&1).is_some_and(|generation| {
        runtime
            .state
            .lock()
            .unwrap()
            .runtime_instances
            .get(&deployed_key("g1", "p1", 1, *generation))
            .is_some_and(|r| r.startup_ready.load(Ordering::Acquire))
    });
    runtime.note_instance_exit(predecessor, RuntimeInstanceExit::Success);
    assert_eq!(
        recovered,
        [1, 1],
        "the selected candidate must be recovered even while the unready predecessor is stuck"
    );
    let repaired = repaired.unwrap();
    assert!(
        repaired.state != EngineConfigReconcileState::Succeeded || ready,
        "repair reported success with no ready worker: {repaired:?}"
    );
}

/// Scenario: both pipelines inherit a fixed pool that is renamed without resizing.
/// Guarantees: the new selector commits for both members without restarting any worker,
/// and a subsequent growth request can use the new name.
#[test]
fn cpu_pool_rename_keeps_workers_on_their_generation() {
    let fixture = RunningCpuPools::start(pool_config_with_size("shared", 2));
    let runtime = &fixture.runtime;
    let renamed = pool_config_with_size("renamed", 2);
    let mut partial = renamed.clone();
    _ = partial.groups.remove("g2");
    let result = runtime
        .reconcile_engine_config(reconcile_request(partial, false))
        .unwrap();
    assert_eq!(
        result.state,
        EngineConfigReconcileState::Succeeded,
        "{result:?}"
    );
    assert_eq!(result.changes.len(), 2);
    for member in result.changes {
        assert_eq!(member.action, ConfigChangeAction::Noop);
        assert!(member.rollout.unwrap().cores.is_empty());
    }
    assert_pool_workers(runtime, &[1, 3]);
    assert_eq!(runtime.engine_config_snapshot(), renamed);

    let grown = pool_config_with_size("renamed", 3);
    let result = runtime
        .reconcile_engine_config(reconcile_request(grown, true))
        .unwrap();
    assert_eq!(
        result.state,
        EngineConfigReconcileState::Succeeded,
        "{result:?}"
    );
    assert_pool_workers(runtime, &[1, 3, 5]);
}

/// Scenario: two running members grow from two CPUs to three with only one CPU free, with or without a rename.
/// Guarantees: even an omitted, inheriting member gains the same last CPU; retained workers keep their generation, and repeating the request is a noop.
#[test]
fn cpu_pool_live_growth_reuses_two_cpus_and_adds_only_the_third() {
    for name in ["shared", "larger"] {
        let fixture = RunningCpuPools::start(pool_config_with_size("shared", 2));
        let runtime = &fixture.runtime;
        assert_pool_workers(runtime, &[1, 3]);
        let target = pool_config_with_size(name, 3);
        let mut partial = target.clone();
        let _ = partial.groups.remove("g2");
        let result = runtime
            .reconcile_engine_config(reconcile_request(partial, false))
            .unwrap();
        assert_eq!(
            result.state,
            EngineConfigReconcileState::Succeeded,
            "{result:?}"
        );
        assert_eq!(result.changes.len(), 2);
        for change in result.changes {
            assert_eq!(change.action, ConfigChangeAction::Resize);
            let cores = change.rollout.unwrap().cores;
            assert_eq!(cores.len(), 1);
            assert_eq!(cores[0].core_id, 5);
        }
        assert_pool_workers(runtime, &[1, 3, 5]);
        assert_eq!(runtime.engine_config_snapshot(), target);
        let repeat = runtime
            .reconcile_engine_config(reconcile_request(target, true))
            .unwrap();
        assert!(
            repeat
                .changes
                .iter()
                .all(|c| c.action == ConfigChangeAction::Noop)
        );
    }
}

/// Scenario: growth competes with an explicit reservation, then a replacement member fails before readiness.
/// Guarantees: insufficient capacity never disturbs existing workers; a sibling that already grew rolls back, and a corrected request can reuse the freed CPU.
#[test]
fn cpu_pool_failed_live_replacement_restores_old_pool_and_can_retry() {
    let fixture = RunningCpuPools::start(pool_config_with_size("shared", 2));
    let runtime = &fixture.runtime;
    let old = runtime.engine_config_snapshot();
    let mut target = pool_config_with_size("larger", 3);
    let mut conflict = target.clone();
    _ = conflict.groups.get_mut("g1").unwrap().pipelines.insert(
        "pin".into(),
        cpu_pool_override("{type: core_set, set: [{start: 5, end: 5}]}"),
    );
    let err = runtime
        .reconcile_engine_config(reconcile_request(conflict, true))
        .unwrap_err();
    assert!(
        matches!(err, ControlPlaneError::InvalidRequest { message } if message.contains("additional unreserved"))
    );
    assert_eq!(runtime.engine_config_snapshot(), old);
    assert_pool_workers(runtime, &[1, 3]);

    let mut failing = target.clone();
    let broken =
        simple_pipeline_yaml().replace("urn:test:receiver:example", "urn:test:receiver:failing");
    _ = failing.groups.get_mut("g2").unwrap().pipelines.insert(
        "p2".into(),
        PipelineConfig::from_yaml("g2".into(), "p2".into(), &broken).unwrap(),
    );
    let result = runtime
        .reconcile_engine_config(reconcile_request(failing, true))
        .unwrap();
    assert_eq!(
        result.state,
        EngineConfigReconcileState::Failed,
        "{result:?}"
    );
    assert!(
        result
            .changes
            .iter()
            .any(|c| c.action == ConfigChangeAction::Resize
                && c.detail.as_deref().is_some_and(|d| d.contains("restored")))
    );
    assert_eq!(runtime.engine_config_snapshot(), old);
    assert_pool_workers(runtime, &[1, 3]);
    let updated = simple_pipeline_yaml().replacen("config: null", "config: {revision: 2}", 1);
    _ = target.groups.get_mut("g2").unwrap().pipelines.insert(
        "p2".into(),
        PipelineConfig::from_yaml("g2".into(), "p2".into(), &updated).unwrap(),
    );
    let retry = runtime
        .reconcile_engine_config(reconcile_request(target, true))
        .unwrap();
    assert_eq!(
        retry.state,
        EngineConfigReconcileState::Succeeded,
        "{retry:?}"
    );
    let replacement = retry
        .changes
        .into_iter()
        .find(|c| c.action == ConfigChangeAction::Replace)
        .unwrap()
        .rollout
        .unwrap();
    assert_eq!(replacement.pipeline_id.as_ref(), "p2");
    assert!(replacement.target_generation > 0);
    let active = runtime.active_runtime_core_state(
        &PipelineKey::new("g2".into(), "p2".into()),
        replacement.target_generation,
    );
    assert_eq!(active.current_generation_cores, [1, 3, 5]);
    assert!(!active.has_foreign_active_generations);
}

/// Scenario: a member awaiting recovery starts on the larger pool, but a sibling
/// fails and the controller must compensate the growth.
/// Guarantees: compensation brings back the old CPU's worker and original settings;
/// a temporarily empty serving set is not restored as a permanent shutdown.
#[test]
fn cpu_pool_compensation_restores_member_that_was_awaiting_recovery() {
    let mut old = pool_config_with_size("shared", 1);
    // Keep recovery in backoff until the reconcile takes ownership of it.
    old.groups.get_mut("g1").unwrap().policies = Some(
        serde_yaml::from_str("runtime_recovery: {initial_backoff: 1h, max_backoff: 1h}").unwrap(),
    );
    let runtime = test_runtime_with_factory_and_topology(
        &old,
        &RECONCILE_CREATE_TEST_PIPELINE_FACTORY,
        NumaTopology::from_node_cpulists(&[(0, "1,3".into())]),
    );
    let _fixture = RunningCpuPools {
        _observed: ObservedStateRunner::start(&runtime),
        runtime: Arc::clone(&runtime),
    };
    register_pipeline(&runtime, &old, "g1", "p1");
    register_pipeline(&runtime, &old, "g2", "p2");
    let key = PipelineKey::new("g1".into(), "p1".into());
    let _worker =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 1, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("test worker exited".into())),
    );
    assert!(
        runtime.state.lock().unwrap().runtime_recoveries[&(key.clone(), 1)]
            .worker_id
            .is_some()
    );

    let mut desired = old.clone();
    let before = startup::canonical_codec_configuration(
        &runtime.state.lock().unwrap().logical_pipelines[&key]
            .resolved
            .codecs,
    )
    .unwrap();
    desired.policies = pool_config_with_size("shared", 2).policies;
    desired.groups.get_mut("g1").unwrap().codecs = Some(
        serde_yaml::from_str("bindings: {otlp-bytes: {decode: {validation: strict}}}").unwrap(),
    );
    set_pool_test_receiver(&mut desired, "g2", "p2", "urn:test:receiver:failing");
    let requested = desired
        .resolve()
        .pipelines
        .into_iter()
        .find(|p| p.pipeline_id.as_ref() == "p1")
        .unwrap();
    assert_ne!(
        before,
        startup::canonical_codec_configuration(&requested.codecs).unwrap()
    );
    let status = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .unwrap();
    assert_eq!(status.state, EngineConfigReconcileState::Failed);
    assert!(
        status.changes.iter().any(
            |change| change.pipeline_id.as_ref() == Some(key.pipeline_id())
                && change.state == "succeeded"
                && change
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("restored"))
        ),
        "{status:?}"
    );
    assert_eq!(runtime.engine_config_snapshot(), old);
    let restored = runtime.state.lock().unwrap().logical_pipelines[&key].clone();
    assert_eq!(restored.resolved.codecs, before);
    assert_pool_member(&runtime, &key, restored.baseline_generation, &[1]);
}

fn set_pool_test_receiver(spec: &mut OtelDataflowSpec, group: &str, id: &str, receiver: &str) {
    let yaml = simple_pipeline_yaml().replace("urn:test:receiver:example", receiver);
    _ = spec.groups.get_mut(group).unwrap().pipelines.insert(
        id.to_owned().into(),
        PipelineConfig::from_yaml(group.to_owned().into(), id.to_owned().into(), &yaml).unwrap(),
    );
}

/// Scenario: inherited codec settings commit for one member before a sibling fails,
/// then another partial reconcile grows the pool and rolls that member back.
/// Guarantees: compensation preserves the codec actually serving before pool growth,
/// even when the last successful group declaration describes a different codec.
#[test]
fn cpu_pool_compensation_keeps_previously_committed_codec() {
    let old = pool_config_with_size("shared", 1);
    let fixture = RunningCpuPools::start(old.clone());
    let runtime = &fixture.runtime;
    let key = PipelineKey::new("g1".into(), "p1".into());
    let deployed = || runtime.state.lock().unwrap().logical_pipelines[&key].clone();
    let initial_codecs = deployed().resolved.codecs;
    let mut desired = old.clone();
    desired.groups.get_mut("g1").unwrap().codecs = Some(
        serde_yaml::from_str("bindings: {otlp-bytes: {decode: {validation: strict}}}").unwrap(),
    );
    set_pool_test_receiver(&mut desired, "g2", "p2", "urn:test:receiver:failing");
    let failed = runtime
        .reconcile_engine_config(reconcile_request(desired.clone(), true))
        .unwrap();
    assert_eq!(failed.state, EngineConfigReconcileState::Failed);
    assert_eq!(runtime.engine_config_snapshot(), old);
    let before = deployed();
    assert_ne!(before.resolved.codecs, initial_codecs);
    desired.policies = pool_config_with_size("shared", 2).policies;
    let failed = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .unwrap();
    assert_eq!(failed.state, EngineConfigReconcileState::Failed);
    assert_eq!(deployed().placement, before.placement);
    assert_eq!(deployed().resolved.codecs, before.resolved.codecs);
}

/// Scenario: a stopped member is either omitted or explicitly requested during growth,
/// and a sibling fails before the new pool size can be committed.
/// Guarantees: rollback leaves the receiver stopped in both cases. A successful retry
/// updates its reservation but starts workers only for an explicitly requested member.
#[test]
fn cpu_pool_compensation_preserves_stopped_member() {
    for explicit in [false, true] {
        let old = pool_config_with_size("shared", 1);
        let fixture = RunningCpuPools::start(old.clone());
        let runtime = &fixture.runtime;
        let stop = runtime.request_shutdown_pipeline("g1", "p1", 5).unwrap();
        _ = wait_for_shutdown_state(runtime, &stop.shutdown_id, "succeeded");
        let key = PipelineKey::new("g1".into(), "p1".into());
        let serving = || {
            runtime
                .active_runtime_core_state(&key, 0)
                .serving_generations
        };
        assert!(serving().is_empty());

        let mut grow = pool_config_with_size("shared", 2);
        let group = grow.groups.get_mut("g1").unwrap();
        if !explicit {
            group.pipelines.clear();
        }
        group.codecs = Some(
            serde_yaml::from_str("bindings: {otlp-bytes: {decode: {validation: strict}}}").unwrap(),
        );
        let mut fail = grow.clone();
        set_pool_test_receiver(&mut fail, "g2", "p2", "urn:test:receiver:failing");
        let failed = runtime
            .reconcile_engine_config(reconcile_request(fail, false))
            .unwrap();
        assert_eq!(failed.state, EngineConfigReconcileState::Failed);
        assert_eq!(runtime.engine_config_snapshot(), old);
        assert!(
            serving().is_empty(),
            "failed growth restarted the stopped member"
        );
        let result = runtime
            .reconcile_engine_config(reconcile_request(grow, false))
            .unwrap();
        assert_eq!(
            result.state,
            EngineConfigReconcileState::Succeeded,
            "{result:?}"
        );
        assert_eq!(serving().len(), if explicit { 2 } else { 0 });
        assert_eq!(
            runtime.state.lock().unwrap().logical_pipelines[&key]
                .placement
                .cores
                .len(),
            2
        );
    }
}

fn grow_pool_while_receiver_is_in_backoff(
    listener: bool,
    explicit: bool,
) -> (RunningCpuPools, u64) {
    // The initial worker fails on its original placement. Grown workers run
    // normally, including one incorrectly relaunched under the old identity.
    static FACTORY: PipelineFactory<()> = PipelineFactory::new(
        &[
            ReceiverFactory {
                name: "urn:otel:receiver:otlp",
                create: |pipeline, node, config, settings, caps| {
                    if pipeline.num_cores() == 1 && pipeline.deployment_generation() == 0 {
                        startup_failing_receiver_create(pipeline, node, config, settings, caps)
                    } else {
                        recovery_test_receiver_create(pipeline, node, config, settings, caps)
                    }
                },
                work_coordinators: None,
                context_declarations: None,
                wiring_contract: WiringContract::UNRESTRICTED,
                validate_config: test_validate_config,
            },
            ReceiverFactory {
                name: "urn:otel:receiver:internal_telemetry",
                create: recovery_test_receiver_create,
                work_coordinators: None,
                context_declarations: None,
                wiring_contract: WiringContract::UNRESTRICTED,
                validate_config: test_validate_config,
            },
        ],
        TEST_PROCESSOR_FACTORIES,
        RECOVERY_TEST_EXPORTER_FACTORIES,
        &[],
    );
    let mut old = pool_config_with_size("shared", 1);
    _ = old.groups.remove("g2");
    let group = old.groups.get_mut("g1").unwrap();
    group.policies = Some(
        serde_yaml::from_str("runtime_recovery: {initial_backoff: 1h, max_backoff: 1h}").unwrap(),
    );
    let mut yaml =
        simple_pipeline_yaml().replace("urn:test:receiver:example", "urn:otel:receiver:otlp");
    if listener {
        yaml = yaml.replacen("config: null", "config: {listening_addr: '127.0.0.1:0'}", 1);
    }
    _ = group.pipelines.insert(
        "p1".into(),
        PipelineConfig::from_yaml("g1".into(), "p1".into(), &yaml).unwrap(),
    );
    let runtime = test_runtime_with_factory_and_topology(
        &old,
        &FACTORY,
        NumaTopology::from_node_cpulists(&[(0, "1,3".into())]),
    );
    register_existing_pipeline(&runtime, &old);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let deployment = runtime.state.lock().unwrap().logical_pipelines[&key].clone();
    _ = runtime
        .launch_regular_pipeline_instance(&deployment, 1, 0)
        .unwrap();
    _ = wait_for_recovery_candidate_generation(&runtime, &key, 1);
    let next_recovery_id = runtime.state.lock().unwrap().next_recovery_id;
    let mut grow = old;
    grow.policies = pool_config_with_size("shared", 2).policies;
    if !explicit {
        grow.groups.get_mut("g1").unwrap().pipelines.clear();
    }
    // Hold the asynchronous observer behind the rollout. This exercises the
    // legal ordering where readiness is acknowledged before the observer sees
    // the old terminal event, so stale exit replay cannot hide behind a timeout.
    let result = runtime.reconcile_engine_config(reconcile_request(grow, false));
    let fixture = RunningCpuPools {
        _observed: ObservedStateRunner::start(&runtime),
        runtime,
    };
    let result = result.unwrap();
    assert_eq!(
        result.state,
        EngineConfigReconcileState::Succeeded,
        "{result:?}"
    );
    (fixture, next_recovery_id)
}

/// Scenario: partial growth omits a listener whose only worker just failed and is in recovery backoff.
/// Guarantees: growth restores both listener workers on the new placement rather than committing a stopped member.
#[test]
fn cpu_pool_recovery_lifecycle_omitted_listener_restarts_on_grown_pool() {
    let (fixture, _) = grow_pool_while_receiver_is_in_backoff(true, false);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let deployment = fixture.runtime.state.lock().unwrap().logical_pipelines[&key].clone();
    assert_eq!(
        deployment.listener_group_snapshot.plans[0]
            .expected_members
            .len(),
        2
    );
    assert_pool_member(
        &fixture.runtime,
        &key,
        deployment.baseline_generation,
        &[1, 3],
    );
}

/// Scenario: an operator shuts down a listener-free member and then explicitly grows its pool without any other edits.
/// Guarantees: both new workers report readiness under a generation distinct from the stopped worker.
#[test]
fn cpu_pool_recovery_lifecycle_explicit_growth_restarts_stopped_workers() {
    let fixture = RunningCpuPools::start(pool_config_with_size("shared", 1));
    let runtime = &fixture.runtime;
    let key = PipelineKey::new("g1".into(), "p1".into());
    let old_generation = runtime.state.lock().unwrap().logical_pipelines[&key].baseline_generation;
    let stop = runtime.request_shutdown_pipeline("g1", "p1", 5).unwrap();
    _ = wait_for_shutdown_state(runtime, &stop.shutdown_id, "succeeded");
    _ = wait_for_observed_status(runtime, &key, |status| {
        status
            .instance_status(1, old_generation)
            .is_some_and(|instance| matches!(instance.phase(), PipelinePhase::Stopped))
    });
    let result = runtime
        .reconcile_engine_config(reconcile_request(pool_config_with_size("shared", 2), true))
        .unwrap();
    assert_eq!(
        result.state,
        EngineConfigReconcileState::Succeeded,
        "{result:?}"
    );
    let generation = runtime.state.lock().unwrap().logical_pipelines[&key].baseline_generation;
    assert_ne!(generation, old_generation);
    assert_pool_member(runtime, &key, generation, &[1, 3]);
    _ = wait_for_observed_status(runtime, &key, |status| {
        status.running_cores() == 2 && status.readiness()
    });
}

/// Scenario: explicit growth relaunches a failed listener-free worker while its automatic recovery is still in backoff.
/// Guarantees: releasing reconcile ownership leaves both target workers running without dispatching a second recovery for the old exit.
#[test]
fn cpu_pool_recovery_lifecycle_explicit_growth_does_not_replay_recovered_exit() {
    let (fixture, next_recovery_id) = grow_pool_while_receiver_is_in_backoff(false, true);
    let runtime = &fixture.runtime;
    let key = PipelineKey::new("g1".into(), "p1".into());
    let generation = runtime.state.lock().unwrap().logical_pipelines[&key].baseline_generation;
    assert_pool_member(runtime, &key, generation, &[1, 3]);
    assert_eq!(
        runtime.state.lock().unwrap().next_recovery_id,
        next_recovery_id,
        "replaying the retired exit dispatched another recovery for a running core"
    );
}

/// Scenario: a rename partially commits for a publisher whose old receiver cannot
/// be restored, then the publisher is skipped on retry because its consumer fails.
/// Guarantees: compensation never executes a skipped rollout or reverts the
/// publisher's already-serving selector merely because it matches the retry target.
#[test]
fn cpu_pool_compensation_skips_previously_committed_rename_on_retry() {
    let config = |pool: &str, consumer_fails: bool, publisher: &str, other: &str| {
        let mut spec = reconcile_topic_config(&format!(
            r#"
      a_consumer:
        nodes:
          src: {{type: "urn:otel:receiver:topic", config: {{topic: t1, fail_before_subscribe: {consumer_fails}}}}}
          dst: {{type: "urn:test:exporter:example"}}
        connections: [{{from: src, to: dst}}]
      b_publisher:
        nodes:
          src: {{type: "urn:test:receiver:{publisher}"}}
          dst: {{type: "urn:otel:exporter:topic", config: {{topic: t1}}}}
        connections: [{{from: src, to: dst}}]
      c_independent:
        nodes:
          src: {{type: "urn:test:receiver:{other}"}}
          dst: {{type: "urn:test:exporter:example"}}
        connections: [{{from: src, to: dst}}]"#
        ));
        spec.groups.get_mut("g1").unwrap().policies = None;
        spec.policies = pool_config_with_size(pool, 1).policies;
        spec
    };
    let old = config("shared", false, "first_generation_only", "example");
    let fixture = RunningCpuPools::start(old.clone());
    let runtime = &fixture.runtime;
    let first = config("renamed", false, "example", "failing");
    assert!(
        matches!(runtime.reconcile_engine_config(reconcile_request(first, true)),
        Err(ControlPlaneError::Internal { message }) if message.contains("g1:b_publisher:"))
    );
    assert_eq!(runtime.engine_config_snapshot(), old);
    let key = PipelineKey::new("g1".into(), "b_publisher".into());
    let deployed = || runtime.state.lock().unwrap().logical_pipelines[&key].clone();
    let before = deployed();
    assert_eq!(
        before
            .resolved
            .policies
            .resources
            .core_allocation
            .pool
            .as_deref(),
        Some("renamed")
    );
    let retry = config("renamed", true, "example", "example");
    let result = runtime
        .reconcile_engine_config(reconcile_request(retry, true))
        .unwrap();
    assert_eq!(result.state, EngineConfigReconcileState::Failed);
    let skipped = result
        .changes
        .iter()
        .find(|c| c.pipeline_id.as_ref() == Some(key.pipeline_id()))
        .unwrap();
    assert_eq!(skipped.state, "skipped");
    assert!(skipped.rollout.is_none());
    assert!(
        !skipped
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("restored")
    );
    assert_eq!(deployed().baseline_generation, before.baseline_generation);
    assert!(deployed().resolved.runtime_matches(&before.resolved));
}

/// Scenario: two active pools share a host and only the first pool requests more CPUs.
/// Guarantees: growth never borrows another fixed or auto pool's CPUs; a combined change
/// to two declarations or a membership transfer is rejected without moving either pipeline.
#[test]
fn cpu_pool_growth_preserves_other_pool_reservations() {
    let config = |size: usize, sibling: &str| {
        let definitions = if sibling == "auto" {
            format!("{{shared: {{size: {size}}}}}")
        } else {
            format!("{{shared: {{size: {size}}}, {sibling}: {{size: 1}}}}")
        };
        let mut spec = cpu_pool_config(&definitions, "{type: core_set, pool: shared}");
        _ = spec.groups.get_mut("g2").unwrap().pipelines.insert(
            "p2".into(),
            cpu_pool_override(&format!("{{type: core_set, pool: {sibling}}}")),
        );
        spec
    };
    for sibling in ["sibling", "auto"] {
        let old = config(1, sibling);
        let fixture = RunningCpuPools::start(old.clone());
        let runtime = &fixture.runtime;
        let first = PipelineKey::new("g1".into(), "p1".into());
        let second = PipelineKey::new("g2".into(), "p2".into());
        let target = config(2, sibling);
        if sibling == "auto" {
            let err = runtime
                .reconcile_engine_config(reconcile_request(target, true))
                .unwrap_err();
            assert!(
                matches!(err, ControlPlaneError::InvalidRequest { ref message } if message.contains("additional unreserved")),
                "{err:?}"
            );
            assert_eq!(runtime.engine_config_snapshot(), old);
            assert_pool_member(runtime, &first, 0, &[1]);
            assert_pool_member(runtime, &second, 0, &[3, 5]);
        } else {
            let mut transfer = target.clone();
            _ = transfer.groups.get_mut("g2").unwrap().pipelines.insert(
                "p2".into(),
                cpu_pool_override("{type: core_set, pool: shared}"),
            );
            for unsupported in [config(2, "renamed"), transfer] {
                let err = runtime
                    .reconcile_engine_config(reconcile_request(unsupported, true))
                    .unwrap_err();
                assert!(
                    matches!(err, ControlPlaneError::UnsupportedMutation { .. }),
                    "{err:?}"
                );
                assert_eq!(runtime.engine_config_snapshot(), old);
                assert_pool_member(runtime, &first, 0, &[1]);
                assert_pool_member(runtime, &second, 0, &[3]);
            }
            let result = runtime
                .reconcile_engine_config(reconcile_request(target.clone(), true))
                .unwrap();
            assert_eq!(
                result.state,
                EngineConfigReconcileState::Succeeded,
                "{result:?}"
            );
            assert_eq!(runtime.engine_config_snapshot(), target);
            assert_pool_member(runtime, &first, 0, &[1, 5]);
            assert_pool_member(runtime, &second, 0, &[3]);
        }
    }
}

/// Scenario: a rename coincides with a failing topic consumer, its waiting publisher,
/// and an independent pool member that commits the rename without restarting.
/// Guarantees: rollback restores only the committed rename; the skipped publisher is not
/// reported as restored, and all three members keep serving on their original CPUs.
#[test]
fn cpu_pool_failed_rename_distinguishes_committed_and_skipped_noops() {
    let config = |pool: &str, fail: bool| {
        let mut spec = reconcile_topic_config(&format!(
            r#"
      a_consumer:
        nodes:
          src: {{type: "urn:otel:receiver:topic", config: {{topic: t1, fail_before_subscribe: {fail}}}}}
          dst: {{type: "urn:test:exporter:example"}}
        connections: [{{from: src, to: dst}}]
      b_publisher:
        nodes:
          src: {{type: "urn:test:receiver:example"}}
          dst: {{type: "urn:otel:exporter:topic", config: {{topic: t1}}}}
        connections: [{{from: src, to: dst}}]
      c_independent:
        nodes:
          src: {{type: "urn:test:receiver:example"}}
          dst: {{type: "urn:test:exporter:example"}}
        connections: [{{from: src, to: dst}}]"#
        ));
        spec.groups.get_mut("g1").unwrap().policies = None;
        spec.policies = pool_config_with_size(pool, 2).policies;
        spec
    };
    let old = config("shared", false);
    let fixture = RunningCpuPools::start(old.clone());
    let runtime = &fixture.runtime;
    let result = runtime
        .reconcile_engine_config(reconcile_request(config("renamed", true), true))
        .unwrap();
    assert_eq!(
        result.state,
        EngineConfigReconcileState::Failed,
        "{result:?}"
    );
    let expected = [
        ("a_consumer", ConfigChangeAction::Replace, "failed", false),
        ("b_publisher", ConfigChangeAction::Noop, "skipped", false),
        ("c_independent", ConfigChangeAction::Noop, "succeeded", true),
    ];
    assert_eq!(result.changes.len(), expected.len());
    assert_eq!(runtime.engine_config_snapshot(), old);
    for (change, (id, action, state, restored)) in result.changes.iter().zip(expected) {
        assert_eq!(change.pipeline_id.as_ref().unwrap().as_ref(), id);
        assert_eq!(
            (change.action, change.state.as_str()),
            (action, state),
            "{id}"
        );
        assert_eq!(
            change
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("restored")),
            restored,
            "{id}"
        );
        let key = PipelineKey::new("g1".into(), id.into());
        assert_pool_member(runtime, &key, 0, &[1, 3]);
        assert_eq!(
            runtime.state.lock().unwrap().logical_pipelines[&key]
                .resolved
                .policies
                .resources
                .core_allocation
                .pool
                .as_deref(),
            Some("shared"),
            "{id}",
        );
    }
}

/// Scenario: one member cannot restore its old receiver and its sibling cannot retire a candidate.
/// Guarantees: the controller identifies both unrestored members and blocks reuse of the
/// third CPU until a corrective rollout actually returns the running member to two CPUs.
#[test]
fn cpu_pool_failed_rollback_quarantines_extra_cpu_until_repaired() {
    let mut old = pool_config_with_size("shared", 2);
    let receiver = |group: &str, id: &str, urn: &str| {
        PipelineConfig::from_yaml(
            group.to_owned().into(),
            id.to_owned().into(),
            &simple_pipeline_yaml().replace("urn:test:receiver:example", urn),
        )
        .unwrap()
    };
    _ = old.groups.get_mut("g1").unwrap().pipelines.insert(
        "p1".into(),
        receiver("g1", "p1", "urn:test:receiver:first_generation_only"),
    );
    let fixture = RunningCpuPools::start(old.clone());
    let runtime = &fixture.runtime;
    let mut target = pool_config_with_size("larger", 3);
    let (release, gate) = std::sync::mpsc::channel();
    *POOL_ROLLBACK_CONSTRUCTION_GATE.lock().unwrap() = Some(gate);
    _ = target.groups.get_mut("g2").unwrap().pipelines.insert(
        "p2".into(),
        receiver("g2", "p2", "urn:test:receiver:hold_pool_rollback"),
    );
    let mut request = reconcile_request(target, true);
    request.step_timeout_secs = 1;
    request.drain_timeout_secs = 1;
    let err = runtime.reconcile_engine_config(request).unwrap_err();
    release.send(()).unwrap();
    let sibling = PipelineKey::new("g2".into(), "p2".into());
    _ = wait_for_observed_status(runtime, &sibling, |_| {
        !runtime
            .state
            .lock()
            .unwrap()
            .runtime_instances
            .contains_key(&deployed_key("g2", "p2", 5, 1))
    });
    assert!(
        matches!(err, ControlPlaneError::Internal { ref message }
            if message.contains("rollback did not complete") && message.contains("g1:p1:") && message.contains("g2:p2:")),
        "{err:?}"
    );
    assert_eq!(runtime.engine_config_snapshot(), old);
    let pin = || {
        runtime.prepare_rollout_plan(
            "g1",
            "other",
            &ReconfigureRequest {
                pipeline: cpu_pool_override("{type: core_set, set: [{start: 5, end: 5}]}"),
                step_timeout_secs: 5,
                drain_timeout_secs: 5,
            },
        )
    };
    assert!(
        matches!(pin(), Err(ControlPlaneError::InvalidRequest { message }) if message.contains("CPU 5"))
    );
    let key = PipelineKey::new("g1".into(), "p1".into());
    let generation = runtime
        .pipeline_details_snapshot(&key)
        .unwrap()
        .unwrap()
        .active_generation
        .unwrap();
    assert_pool_member(runtime, &key, generation, &[1, 3, 5]);

    let repair = pool_config_with_size("shared", 2);
    let result = runtime
        .reconcile_engine_config(reconcile_request(repair.clone(), true))
        .unwrap();
    assert_eq!(
        result.state,
        EngineConfigReconcileState::Succeeded,
        "{result:?}"
    );
    assert_eq!(runtime.engine_config_snapshot(), repair);
    assert_pool_member(runtime, &key, generation, &[1, 3]);
    assert_eq!(pin().unwrap().target_assigned_cores, [5]);
}

/// Scenario: a non-member launched on the only spare CPU but its rollout never committed.
/// Guarantees: growth respects the worker's launch policy until exit, including sharing for all_cores.
#[test]
fn cpu_pool_ownership_growth_respects_uncommitted_launch_policy() {
    let old = pool_config_with_size("shared", 2);
    let target = pool_config_with_size("shared", 3);
    for (allocation, shared) in [
        ("{type: core_count, count: 1}", false),
        ("{type: core_set, set: [{start: 5, end: 5}]}", false),
        ("{type: all_cores}", true),
    ] {
        let fixture = RunningCpuPools::start(old.clone());
        let runtime = &fixture.runtime;
        let plan = runtime
            .prepare_rollout_plan(
                "g1",
                "other",
                &ReconfigureRequest {
                    pipeline: cpu_pool_override(allocation),
                    step_timeout_secs: 5,
                    drain_timeout_secs: 5,
                },
            )
            .unwrap();
        let worker = runtime
            .launch_regular_pipeline_instance(&plan.target_deployment, 5, 0)
            .unwrap();
        runtime
            .wait_for_pipeline_ready(&worker, Instant::now() + Duration::from_secs(5))
            .unwrap();
        let result = runtime.reconcile_engine_config(reconcile_request(target.clone(), false));
        if shared {
            assert_eq!(result.unwrap().state, EngineConfigReconcileState::Succeeded);
            assert_pool_workers(runtime, &[1, 3, 5]);
        } else {
            assert!(
                matches!(result, Err(ControlPlaneError::InvalidRequest { ref message }) if message.contains("additional unreserved")),
                "{allocation}: {result:?}"
            );
            assert_eq!(runtime.engine_config_snapshot(), old);
            assert_pool_workers(runtime, &[1, 3]);
            runtime
                .request_instance_shutdown(&worker, 5, "release CPU")
                .unwrap();
            let _ = wait_for_observed_status(runtime, &plan.pipeline_key, |_| {
                !runtime
                    .state
                    .lock()
                    .unwrap()
                    .runtime_instances
                    .contains_key(&worker)
            });
            let retry = runtime
                .reconcile_engine_config(reconcile_request(target.clone(), false))
                .unwrap();
            assert_eq!(retry.state, EngineConfigReconcileState::Succeeded);
            assert_pool_workers(runtime, &[1, 3, 5]);
        }
    }
}

/// Scenario: an exclusive non-member commits a resize to all_cores, retaining its original worker.
/// Guarantees: growth may use the retained CPU once its serving worker has committed to sharing it.
#[test]
fn cpu_pool_ownership_growth_after_release_to_all_cores() {
    let config = |size, allocation| {
        let mut config = pool_config_with_size("shared", size);
        _ = config
            .groups
            .get_mut("g1")
            .unwrap()
            .pipelines
            .insert("other".into(), cpu_pool_override(allocation));
        config
    };
    let fixture = RunningCpuPools::start(config(1, "{type: core_count, count: 1}"));
    let runtime = &fixture.runtime;
    for size in [1, 3] {
        let shared = config(size, "{type: all_cores}");
        let result = runtime
            .reconcile_engine_config(reconcile_request(shared, true))
            .unwrap();
        assert_eq!(
            result.state,
            EngineConfigReconcileState::Succeeded,
            "{result:?}"
        );
    }
    assert_pool_workers(runtime, &[1, 3, 5]);
}

/// Scenario: a member still occupies the last spare CPU when its own pool retries growth.
/// Guarantees: the pool may reclaim its own CPU, without leaving an uncommitted worker beside its new deployment.
#[test]
fn cpu_pool_ownership_growth_reclaims_same_pool_cpu() {
    let fixture = RunningCpuPools::start(pool_config_with_size("shared", 2));
    let runtime = &fixture.runtime;
    let key = PipelineKey::new("g1".into(), "p1".into());
    let mut previous = runtime.state.lock().unwrap().logical_pipelines[&key].clone();
    previous.placement.cores.push(CorePlacement::from_core_id(
        CoreId { id: 5 },
        &runtime.topology,
    ));
    let extra = runtime
        .launch_regular_pipeline_instance(&previous, 5, 9)
        .unwrap();
    runtime
        .wait_for_pipeline_ready(&extra, Instant::now() + Duration::from_secs(5))
        .unwrap();
    let result = runtime
        .reconcile_engine_config(reconcile_request(pool_config_with_size("shared", 3), true))
        .unwrap();
    assert_eq!(
        result.state,
        EngineConfigReconcileState::Succeeded,
        "{result:?}"
    );
    assert_pool_member(runtime, &key, 0, &[1, 3, 5]);
}

/// Scenario: cleanup left multiple generations on a CPU outside the committed pool and one refuses shutdown.
/// Guarantees: repair cannot succeed until all extras exit, and a retry can reclaim the CPU without changing the pool.
#[test]
fn cpu_pool_ownership_repair_drains_every_extra_generation() {
    let old = pool_config_with_size("shared", 2);
    let fixture = RunningCpuPools::start(old.clone());
    let runtime = &fixture.runtime;
    let key = PipelineKey::new("g1".into(), "p1".into());
    let mut previous = runtime.state.lock().unwrap().logical_pipelines[&key].clone();
    previous.placement.cores.push(CorePlacement::from_core_id(
        CoreId { id: 5 },
        &runtime.topology,
    ));
    let extra = runtime
        .launch_regular_pipeline_instance(&previous, 5, 0)
        .unwrap();
    runtime
        .wait_for_pipeline_ready(&extra, Instant::now() + Duration::from_secs(5))
        .unwrap();
    let stuck = deployed_key("g1", "p1", 5, 9);
    let (sender, shutdowns) = recording_admin_sender(Some("refused shutdown"));
    register_runtime_instance_with_sender(
        runtime,
        stuck.clone(),
        sender,
        RuntimeInstanceLifecycle::Active,
    );

    let first = runtime
        .reconcile_engine_config(reconcile_request(old.clone(), true))
        .unwrap();
    runtime.note_instance_exit(stuck, RuntimeInstanceExit::Success);
    assert_eq!(first.state, EngineConfigReconcileState::Failed, "{first:?}");
    assert!(!shutdowns.lock().unwrap().is_empty());
    let retry = runtime
        .reconcile_engine_config(reconcile_request(old, true))
        .unwrap();
    assert_eq!(
        retry.state,
        EngineConfigReconcileState::Succeeded,
        "{retry:?}"
    );
    assert_pool_member(runtime, &key, 0, &[1, 3]);
}

/// Scenario: replace rollback kept a ready candidate serving beside a revived predecessor
/// that never readied and still refuses to drain.
/// Guarantees: repair preserves the candidate until it can replace it with a worker
/// running the committed config, even when the requested spec has not changed.
#[test]
fn cpu_pool_serving_repair_preserves_candidate_until_safe_cutover() {
    let mut config = pool_config_with_size("shared", 1);
    _ = config.groups.remove("g2");
    let fixture = RunningCpuPools::start(config.clone());
    let runtime = &fixture.runtime;
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: PipelineConfig::from_yaml(
                    "g1".into(),
                    "p1".into(),
                    &simple_pipeline_yaml()
                        .replace("urn:test:exporter:example", "urn:otel:exporter:noop"),
                )
                .unwrap(),
                step_timeout_secs: 5,
                drain_timeout_secs: 5,
            },
        )
        .unwrap();
    assert_eq!(plan.action, RolloutAction::Replace);
    let predecessor = deployed_key("g1", "p1", 1, 0);
    runtime
        .request_instance_shutdown(&predecessor, 5, "old worker drained before rollback")
        .unwrap();
    _ = wait_for_observed_status(runtime, &plan.pipeline_key, |_| {
        !runtime
            .state
            .lock()
            .unwrap()
            .runtime_instances
            .contains_key(&predecessor)
    });
    let candidate = runtime
        .launch_regular_pipeline_instance(
            &plan.target_deployment,
            1,
            plan.rollout.target_generation,
        )
        .unwrap();
    runtime
        .wait_for_pipeline_ready(&candidate, Instant::now() + Duration::from_secs(5))
        .unwrap();
    let (sender, stops) = recording_admin_sender(Some("predecessor still stuck"));
    register_runtime_instance_with_sender(
        runtime,
        predecessor.clone(),
        sender,
        RuntimeInstanceLifecycle::Active,
    );
    runtime.keep_rollback_candidate(
        &plan.pipeline_key,
        1,
        candidate.deployment_generation,
        Instant::now(),
    );

    let blocked = runtime.reconcile_engine_config(reconcile_request(config.clone(), true));
    runtime.note_instance_exit(
        predecessor,
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(
            "stuck predecessor failed".into(),
        )),
    );
    let blocked = blocked.unwrap();
    assert_eq!(
        blocked.state,
        EngineConfigReconcileState::Failed,
        "{blocked:?}"
    );
    assert!(!stops.lock().unwrap().is_empty());
    assert_eq!(
        workers_after_recovery(runtime, &plan.pipeline_key),
        [1],
        "a non-serving predecessor must not trigger recovery"
    );
    assert_pool_member(
        runtime,
        &plan.pipeline_key,
        candidate.deployment_generation,
        &[1],
    );

    let repaired = runtime
        .reconcile_engine_config(reconcile_request(config, true))
        .unwrap();
    assert_eq!(
        repaired.state,
        EngineConfigReconcileState::Succeeded,
        "{repaired:?}"
    );
    let rollout = repaired.changes[0].rollout.as_ref().unwrap();
    assert_eq!(repaired.changes[0].action, ConfigChangeAction::Replace);
    assert_ne!(rollout.target_generation, candidate.deployment_generation);
    assert_pool_member(runtime, &plan.pipeline_key, rollout.target_generation, &[1]);
}

/// Scenario: two known duplicates exit and are pruned between planning and admission;
/// one instance is relaunched under the same key before its rollout executes.
/// Guarantees: the absent duplicate is already retired but the live duplicate still
/// has to drain, and unrelated unknown keys are not acknowledged as stopped.
#[test]
fn cpu_pool_serving_repair_accepts_pruned_residual_but_drains_relaunch() {
    let config = pool_config_with_size("shared", 1);
    let fixture = RunningCpuPools::start(config.clone());
    let runtime = &fixture.runtime;
    let key = PipelineKey::new("g1".into(), "p1".into());
    let duplicates = [
        deployed_key("g1", "p1", 1, 8),
        deployed_key("g1", "p1", 1, 9),
    ];
    for duplicate in &duplicates {
        _ = register_runtime_instance(
            runtime,
            "g1",
            "p1",
            1,
            duplicate.deployment_generation,
            RuntimeInstanceLifecycle::Active,
        );
    }
    let plan = runtime.prepare_rollout_plan(
        "g1",
        "p1",
        &ReconfigureRequest {
            pipeline: config.groups["g1"].pipelines["p1"].clone(),
            step_timeout_secs: 5,
            drain_timeout_secs: 5,
        },
    );
    for duplicate in &duplicates {
        runtime.note_instance_exit(duplicate.clone(), RuntimeInstanceExit::Success);
    }
    let plan = plan.unwrap();
    assert!(
        duplicates
            .iter()
            .all(|key| plan.residual_instances.contains(key))
    );
    {
        let state = runtime.state.lock().unwrap();
        assert!(
            duplicates
                .iter()
                .all(|key| !state.runtime_instances.contains_key(key))
        );
    }
    let relaunched = runtime
        .launch_regular_pipeline_instance(plan.current_deployment.as_ref().unwrap(), 1, 9)
        .unwrap();
    runtime
        .wait_for_pipeline_ready(&relaunched, Instant::now() + Duration::from_secs(5))
        .unwrap();

    let id = plan.rollout.rollout_id.clone();
    runtime.insert_rollout_plan(&plan).unwrap();
    Arc::clone(runtime).run_rollout(plan);
    let result = runtime.rollout_status_snapshot(&id).unwrap();
    assert_eq!(
        result.state,
        ApiPipelineRolloutState::Succeeded,
        "{result:?}"
    );
    assert_pool_member(runtime, &key, 0, &[1]);
    assert!(
        runtime
            .request_instance_shutdown(&deployed_key("g1", "p1", 1, 99), 5, "unknown")
            .is_err()
    );
}

/// Scenario: automatic recovery promoted a replacement on a member before its fixed pool is renamed.
/// Guarantees: the rename commits without a restart, retaining the generation used for health and future recovery.
#[test]
fn cpu_pool_ownership_rename_preserves_promoted_recovery() {
    let single_member_pool = |name| {
        let mut config = pool_config_with_size(name, 1);
        _ = config.groups.remove("g2");
        config
    };
    let config = single_member_pool("shared");
    let runtime = test_runtime_with_factory_and_topology(
        &config,
        &RECONCILE_CREATE_TEST_PIPELINE_FACTORY,
        NumaTopology::from_node_cpulists(&[(0, "1,3,5".into())]),
    );
    let _fixture = RunningCpuPools {
        _observed: ObservedStateRunner::start(&runtime),
        runtime: Arc::clone(&runtime),
    };
    register_existing_pipeline(&runtime, &config);
    let _failed =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 1, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("recover".to_owned())),
    );
    let key = PipelineKey::new("g1".into(), "p1".into());
    let _ = wait_for_observed_status(&runtime, &key, |status| {
        status.serving_generations().get(&1) == Some(&1) && status.readiness()
    });
    let renamed = single_member_pool("renamed");
    let result = runtime
        .reconcile_engine_config(reconcile_request(renamed.clone(), true))
        .unwrap();
    assert_eq!(
        result.state,
        EngineConfigReconcileState::Succeeded,
        "{result:?}"
    );
    assert_eq!(result.changes[0].action, ConfigChangeAction::Noop);
    assert_eq!(runtime.engine_config_snapshot(), renamed);
    assert_pool_member(&runtime, &key, 1, &[1]);
    assert_eq!(
        runtime.state.lock().unwrap().runtime_recoveries[&(key.clone(), 1)].serving_generation,
        1
    );
    assert_eq!(
        runtime
            .observed_state_handle
            .pipeline_status(&key)
            .unwrap()
            .serving_generations()
            .get(&1),
        Some(&1)
    );
}

/// Scenario: a pool rename encounters an unpromoted generation, either alone or beside a serving worker.
/// Guarantees: a successful rename leaves exactly one worker on the core, never adopting the stale candidate.
#[test]
fn cpu_pool_ownership_rename_does_not_keep_duplicate_candidate() {
    for stop_incumbent in [false, true] {
        let fixture = RunningCpuPools::start(pool_config_with_size("shared", 1));
        let runtime = &fixture.runtime;
        let key = PipelineKey::new("g1".into(), "p1".into());
        if stop_incumbent {
            let stop = runtime.request_shutdown_pipeline("g1", "p1", 5).unwrap();
            _ = wait_for_shutdown_state(runtime, &stop.shutdown_id, "succeeded");
        }
        let deployment = runtime.state.lock().unwrap().logical_pipelines[&key].clone();
        let stale = runtime
            .launch_regular_pipeline_instance(&deployment, 1, 9)
            .unwrap();
        runtime
            .wait_for_pipeline_ready(&stale, Instant::now() + Duration::from_secs(5))
            .unwrap();
        let result = runtime
            .reconcile_engine_config(reconcile_request(pool_config_with_size("renamed", 1), true))
            .unwrap();
        assert_eq!(
            result.state,
            EngineConfigReconcileState::Succeeded,
            "{result:?}"
        );
        let generation = runtime.state.lock().unwrap().logical_pipelines[&key].baseline_generation;
        assert_ne!(generation, 9);
        assert_pool_member(runtime, &key, generation, &[1]);
    }
}

/// Scenario: a pool member still has a worker on the extra CPU after its committed allocation returned to two CPUs.
/// Guarantees: an outsider cannot pin or count that CPU until the worker exits, even though it is no longer in the declared pool.
#[test]
fn cpu_pool_failed_cleanup_keeps_live_cpu_reserved_until_exit() {
    let config = pool_config_with_size("shared", 2);
    let runtime = test_runtime_with_topology(
        &config,
        NumaTopology::from_node_cpulists(&[(0, "1,3,5".into())]),
    );
    register_pipeline(&runtime, &config, "g1", "p1");
    let _worker =
        register_runtime_instance(&runtime, "g1", "p1", 5, 1, RuntimeInstanceLifecycle::Active);
    let outsider = |allocation| {
        runtime.prepare_rollout_plan(
            "g1",
            "other",
            &ReconfigureRequest {
                pipeline: cpu_pool_override(allocation),
                step_timeout_secs: 1,
                drain_timeout_secs: 1,
            },
        )
    };
    let pin = "{type: core_set, set: [{start: 5, end: 5}]}";
    let count = "{type: core_count, count: 1}";
    for allocation in [pin, count] {
        assert!(matches!(
            outsider(allocation),
            Err(ControlPlaneError::InvalidRequest { .. })
        ));
    }
    runtime.note_instance_exit(deployed_key("g1", "p1", 5, 1), RuntimeInstanceExit::Success);
    for allocation in [pin, count] {
        assert_eq!(outsider(allocation).unwrap().target_assigned_cores, [5]);
    }
}

/// Scenario: a running auto member reconciles between an omitted root policy and an empty catalog.
/// Guarantees: both directions preserve workers, but adding a definition or leaving auto still requires a restart.
#[test]
fn cpu_pool_live_empty_catalog_is_equivalent_to_no_catalog() {
    let mut absent = engine_config_with_pipeline(simple_pipeline_yaml());
    absent.groups.get_mut("g1").unwrap().policies = Some(
        serde_yaml::from_str("resources: {core_allocation: {type: core_set, pool: auto}}").unwrap(),
    );
    let mut empty = absent.clone();
    empty.policies = serde_yaml::from_str("resources: {cpu_pools: {}}").unwrap();

    let fixture = RunningCpuPools::start(absent.clone());
    let runtime = &fixture.runtime;
    let member = PipelineKey::new("g1".into(), "p1".into());
    for desired in [&empty, &absent] {
        let result = runtime
            .reconcile_engine_config(reconcile_request(desired.clone(), true))
            .unwrap();
        assert_eq!(
            result.state,
            EngineConfigReconcileState::Succeeded,
            "{result:?}"
        );
        assert_eq!(result.changes.len(), 1);
        assert_eq!(result.changes[0].action, ConfigChangeAction::Noop);
        assert_eq!(runtime.engine_config_snapshot(), *desired);
        assert_pool_member(runtime, &member, 0, &[1, 3, 5]);
    }

    let mut leaves_auto = empty.clone();
    _ = leaves_auto
        .groups
        .get_mut("g1")
        .unwrap()
        .pipelines
        .insert("p1".into(), cpu_pool_override("{type: all_cores}"));
    let mut adds_pool = absent.clone();
    adds_pool.policies = serde_yaml::from_str("resources: {cpu_pools: {new: {size: 1}}}").unwrap();
    for desired in [leaves_auto, adds_pool] {
        assert!(matches!(
            runtime.reconcile_engine_config(reconcile_request(desired, true)),
            Err(ControlPlaneError::UnsupportedMutation { .. })
        ));
        assert_eq!(runtime.engine_config_snapshot(), absent);
        assert_pool_member(runtime, &member, 0, &[1, 3, 5]);
    }
}

/// Scenario: a mixed group or full-engine update would remove pool members or shrink a pool.
/// Guarantees: both delete APIs and reconciliation reject before any unrelated deletion or commit.
#[test]
fn cpu_pool_live_membership_mutations_are_atomic() {
    let mut config = cpu_pool_config("{shared: {size: 2}}", "{type: core_set, pool: shared}");
    _ = config
        .groups
        .get_mut("g1")
        .unwrap()
        .pipelines
        .insert("first".into(), cpu_pool_override("{type: all_cores}"));
    let runtime = test_runtime(&config);
    assert!(matches!(
        runtime.request_delete_pipeline("g1", "p1", 1),
        Err(ControlPlaneError::UnsupportedMutation { .. })
    ));
    assert!(matches!(
        runtime.request_delete_group("g1", 1),
        Err(ControlPlaneError::UnsupportedMutation { .. })
    ));
    let mut desired = config.clone();
    _ = desired.groups.remove("g1");
    assert!(matches!(
        runtime.reconcile_engine_config(reconcile_request(desired, true)),
        Err(ControlPlaneError::UnsupportedMutation { .. })
    ));
    let desired = cpu_pool_config("{shared: {size: 1}}", "{type: core_set, pool: shared}");
    assert!(matches!(
        runtime.reconcile_engine_config(reconcile_request(desired, true)),
        Err(ControlPlaneError::UnsupportedMutation { .. })
    ));
    assert_eq!(runtime.engine_config_snapshot(), config);
}

/// Scenario: explicit, fixed, count, shared remainder, and all-core allocations coexist on a restricted NUMA topology.
/// Guarantees: fixed pools use NUMA packing, auto excludes every reservation, and all_cores ignores reservations but not visibility.
#[test]
fn cpu_pool_mixed_placement_respects_topology_and_allocation_precedence() {
    let mut config = cpu_pool_config("{fixed: {size: 2}}", "{type: core_set, pool: auto}");
    let group = config.groups.get_mut("g1").unwrap();
    for (id, allocation) in [
        ("all", "{type: all_cores}"),
        ("count", "{type: core_count, count: 1}"),
        ("fixed", "{type: core_set, pool: fixed}"),
        ("pin", "{type: core_set, set: [{start: 2, end: 2}]}"),
    ] {
        _ = group
            .pipelines
            .insert(id.into(), cpu_pool_override(allocation));
    }
    let topology = NumaTopology::from_node_cpulists(&[(0, "2,4,6".into()), (1, "1,3,5,7".into())]);
    let (_, pipelines, _) = config.resolve().into_parts();
    let placement = Controller::<()>::preflight_pipeline_placement(
        &pipelines,
        &available_core_ids(),
        &topology,
        config.policies.cpu_pools(),
    )
    .unwrap();
    let cores: BTreeMap<_, Vec<_>> = placement
        .pipelines
        .into_iter()
        .map(|p| {
            (
                p.pipeline_id,
                p.cores.into_iter().map(|c| c.core_id.id).collect(),
            )
        })
        .collect();
    assert_eq!(cores["pin"], [2]);
    assert_eq!(cores["fixed"], [4, 6]);
    assert_eq!(cores["count"], [1]);
    assert_eq!(cores["p1"], [3, 5, 7]);
    assert_eq!(cores["p2"], cores["p1"]);
    assert_eq!(cores["all"], [1, 2, 3, 4, 5, 6, 7]);
}

/// Scenario: a count-based pipeline is deleted after sharing the machine with an auto pool.
/// Guarantees: auto keeps its startup CPUs; freed CPUs can serve exact requests but do not make count: 0 legal.
#[test]
fn cpu_pool_auto_does_not_expand_when_an_unrelated_reservation_is_released() {
    let mut config = cpu_pool_config("{}", "{type: core_set, pool: auto}");
    _ = config.groups.get_mut("g1").unwrap().pipelines.insert(
        "reserved".into(),
        cpu_pool_override("{type: core_count, count: 2}"),
    );
    let runtime = test_runtime(&config);
    let deleted = runtime
        .request_delete_pipeline("g1", "reserved", 5)
        .unwrap();
    assert_eq!(deleted.state, "succeeded");
    let plan = |id, pipeline| {
        runtime.prepare_rollout_plan(
            "g1",
            id,
            &ReconfigureRequest {
                pipeline,
                step_timeout_secs: 5,
                drain_timeout_secs: 5,
            },
        )
    };
    assert_eq!(
        plan("p1", config.groups["g1"].pipelines["p1"].clone())
            .unwrap()
            .target_assigned_cores,
        [2, 3, 4, 5, 6, 7]
    );
    assert_eq!(
        plan("other", cpu_pool_override("{type: core_count, count: 2}"))
            .unwrap()
            .target_assigned_cores,
        [0, 1]
    );
    assert!(
        matches!(plan("other",cpu_pool_override("{type: core_count, count: 0}")), Err(ControlPlaneError::InvalidRequest { message }) if message.contains("conflicts with CPU pool `auto`"))
    );
}

/// Scenario: a partial reconciliation updates an explicitly pinned pipeline alongside serving pool members.
/// Guarantees: two explicit sets may overlap outside the pool; retargeting either into the pool rejects the entire update.
#[test]
fn cpu_pool_partial_reconcile_preserves_running_placements() {
    let mut config = cpu_pool_config("{shared: {size: 2}}", "{type: core_set, pool: shared}");
    let explicit = cpu_pool_override("{type: core_set, set: [{start: 4, end: 4}]}");
    let group = config.groups.get_mut("g1").unwrap();
    for id in ["a", "b"] {
        _ = group.pipelines.insert(id.into(), explicit.clone());
    }
    let runtime = test_runtime(&config);
    let mut receivers = Vec::new();
    let running = [
        ("g1", "a", &[4][..]),
        ("g1", "b", &[4]),
        ("g1", "p1", &[0, 1]),
        ("g2", "p2", &[0, 1]),
    ];
    for (group, id, cores) in running {
        register_pipeline(&runtime, &config, group, id);
        for &core in cores {
            receivers.push(register_runtime_instance(
                &runtime,
                group,
                id,
                core,
                0,
                RuntimeInstanceLifecycle::Active,
            ));
        }
    }
    let mut partial = config.clone();
    _ = partial.groups.remove("g2");
    let group = partial.groups.get_mut("g1").unwrap();
    let _ = group.pipelines.remove("p1");
    let status = runtime
        .reconcile_engine_config(reconcile_request(partial.clone(), false))
        .unwrap();
    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(status.changes.len(), 2);
    assert!(
        status
            .changes
            .iter()
            .all(|c| c.action == ConfigChangeAction::Noop)
    );
    let pipelines = &mut partial.groups.get_mut("g1").unwrap().pipelines;
    _ = pipelines.insert(
        "a".into(),
        cpu_pool_override("{type: core_set, set: [{start: 3, end: 3}]}"),
    );
    _ = pipelines.insert(
        "b".into(),
        cpu_pool_override("{type: core_set, set: [{start: 1, end: 1}]}"),
    );
    assert!(
        matches!(runtime.reconcile_engine_config(reconcile_request(partial, false)), Err(ControlPlaneError::InvalidRequest {message}) if message.contains("CPU pool `shared`"))
    );
    assert_eq!(runtime.engine_config_snapshot(), config);
    for (group, id, cores) in running {
        let state =
            runtime.active_runtime_core_state(&PipelineKey::new(group.into(), id.into()), 0);
        assert_eq!(state.current_generation_cores, cores);
        assert!(!state.has_foreign_active_generations);
    }
}

/// Scenario: every pipeline overrides a root auto selector, one with a fixed pool and one with count: 0.
/// Guarantees: inactive auto does not compete for the remainder; the ordinary count request excludes the active pool.
#[test]
fn cpu_pool_inactive_auto_allows_an_exclusive_remainder() {
    let mut config = cpu_pool_config("{fixed: {size: 2}}", "{type: core_set, pool: auto}");
    _ = config.groups.get_mut("g1").unwrap().pipelines.insert(
        "p1".into(),
        cpu_pool_override("{type: core_count, count: 0}"),
    );
    _ = config.groups.get_mut("g2").unwrap().pipelines.insert(
        "p2".into(),
        cpu_pool_override("{type: core_set, pool: fixed}"),
    );
    assert_eq!(
        cpu_pool_placements(&config, &[1, 2, 4, 7]).unwrap(),
        [vec![4, 7], vec![1, 2]]
    );
}

fn rollback_test_pipeline_yaml(core_count: usize, replacement_shape: bool) -> String {
    let (receiver, exporter) = if replacement_shape {
        ("input", "output")
    } else {
        ("receiver", "exporter")
    };
    format!(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: {core_count}
        nodes:
          {receiver}:
            type: "urn:test:receiver:example"
            config: null
          {exporter}:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: {receiver}
            to: {exporter}
"#
    )
}

fn rollback_test_pipeline_config(core_count: usize, replacement_shape: bool) -> PipelineConfig {
    engine_config_with_pipeline(&rollback_test_pipeline_yaml(core_count, replacement_shape))
        .groups
        .get(&PipelineGroupId::from("g1"))
        .and_then(|group| group.pipelines.get(&PipelineId::from("p1")))
        .cloned()
        .expect("rollback test pipeline should exist")
}

fn prepare_rollback_test_plan(
    runtime: &Arc<ControllerRuntime<()>>,
    pipeline: PipelineConfig,
    step_timeout_secs: u64,
    drain_timeout_secs: u64,
) -> CandidateRolloutPlan {
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline,
                step_timeout_secs,
                drain_timeout_secs,
            },
        )
        .expect("rollback test rollout should be accepted");
    runtime
        .insert_rollout(&plan.pipeline_key, plan.rollout.clone())
        .expect("rollback test rollout should register");
    plan
}

fn register_existing_pipeline(runtime: &ControllerRuntime<()>, config: &OtelDataflowSpec) {
    register_pipeline(runtime, config, "g1", "p1");
}

fn register_pipeline(
    runtime: &ControllerRuntime<()>,
    config: &OtelDataflowSpec,
    group_id: &str,
    pipeline_id: &str,
) {
    let resolved = config
        .resolve()
        .pipelines
        .into_iter()
        .find(|pipeline| {
            pipeline.role == ResolvedPipelineRole::Regular
                && pipeline.pipeline_group_id.as_ref() == group_id
                && pipeline.pipeline_id.as_ref() == pipeline_id
        })
        .expect("resolved pipeline should exist");
    let placement = runtime
        .pipeline_placement_for_resolved(&resolved)
        .expect("resolved pipeline placement should exist");
    register_committed_pipeline(runtime, resolved, placement, 0);
}

fn register_committed_pipeline(
    runtime: &ControllerRuntime<()>,
    resolved: ResolvedPipelineConfig,
    placement: PipelinePlacement,
    generation: u64,
) {
    let context_bindings = {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(&state.latest_context_bindings)
    };
    let listener_group_snapshot = Arc::new(listener_group::snapshot_for_pipeline(
        &resolved, &placement, 0,
    ));
    let deployment = LogicalPipelineDeployment::new(
        resolved,
        context_bindings,
        generation,
        placement,
        listener_group_snapshot,
    );
    runtime.register_committed_pipeline(&deployment);
}

fn register_runtime_instance(
    runtime: &ControllerRuntime<()>,
    pipeline_group_id: &str,
    pipeline_id: &str,
    core_id: usize,
    generation: u64,
    lifecycle: RuntimeInstanceLifecycle,
) -> RuntimeCtrlMsgReceiver<()> {
    let (tx, rx) = runtime_ctrl_msg_channel::<()>(4);
    let control_sender: Arc<dyn PipelineAdminSender> = Arc::new(tx.clone());
    let is_active = matches!(&lifecycle, RuntimeInstanceLifecycle::Active);
    let mut state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let context_bindings = Arc::clone(&state.latest_context_bindings);
    _ = state.runtime_instances.insert(
        DeployedPipelineKey {
            pipeline_group_id: pipeline_group_id.to_owned().into(),
            pipeline_id: pipeline_id.to_owned().into(),
            core_id,
            deployment_generation: generation,
        },
        RuntimeInstanceRecord {
            core_allocation_strategy: CoreAllocationStrategy::AllCores,
            coordinator_owner: None,
            control_sender: Some(control_sender),
            context_bindings,
            startup_ready: Arc::new(AtomicBool::new(false)),
            lifecycle,
        },
    );
    if is_active {
        state.active_instances += 1;
    }
    rx
}

fn register_runtime_instance_with_sender(
    runtime: &ControllerRuntime<()>,
    pipeline_key: DeployedPipelineKey,
    control_sender: Arc<dyn PipelineAdminSender>,
    lifecycle: RuntimeInstanceLifecycle,
) {
    let is_active = matches!(&lifecycle, RuntimeInstanceLifecycle::Active);
    let mut state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let context_bindings = Arc::clone(&state.latest_context_bindings);
    _ = state.runtime_instances.insert(
        pipeline_key,
        RuntimeInstanceRecord {
            core_allocation_strategy: CoreAllocationStrategy::AllCores,
            coordinator_owner: None,
            control_sender: Some(control_sender),
            context_bindings,
            startup_ready: Arc::new(AtomicBool::new(false)),
            lifecycle,
        },
    );
    if is_active {
        state.active_instances += 1;
    }
}

struct RetryingPipelineAdminSender {
    calls: Arc<Mutex<Vec<String>>>,
    failures_remaining: Arc<AtomicUsize>,
}

impl PipelineAdminSender for RetryingPipelineAdminSender {
    fn try_send_shutdown(&self, _deadline: Instant, reason: String) -> Result<(), EngineError> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(reason);
        let remaining = self.failures_remaining.load(Ordering::SeqCst);
        if remaining > 0 {
            self.failures_remaining
                .store(remaining - 1, Ordering::SeqCst);
            Err(EngineError::RuntimeMsgError {
                error: "simulated send failure".to_owned(),
            })
        } else {
            Ok(())
        }
    }
}

fn retrying_admin_sender(
    initial_failures: usize,
) -> (Arc<dyn PipelineAdminSender>, Arc<Mutex<Vec<String>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sender = Arc::new(RetryingPipelineAdminSender {
        calls: Arc::clone(&calls),
        failures_remaining: Arc::new(AtomicUsize::new(initial_failures)),
    });
    (sender, calls)
}

struct RecordingPipelineAdminSender {
    calls: Arc<Mutex<Vec<String>>>,
    failure: Option<String>,
}

impl PipelineAdminSender for RecordingPipelineAdminSender {
    fn try_send_shutdown(&self, _deadline: Instant, reason: String) -> Result<(), EngineError> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(reason);
        if let Some(failure) = &self.failure {
            Err(EngineError::RuntimeMsgError {
                error: failure.clone(),
            })
        } else {
            Ok(())
        }
    }
}

fn recording_admin_sender(
    failure: Option<&str>,
) -> (Arc<dyn PipelineAdminSender>, Arc<Mutex<Vec<String>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sender = Arc::new(RecordingPipelineAdminSender {
        calls: Arc::clone(&calls),
        failure: failure.map(ToOwned::to_owned),
    });
    (sender, calls)
}

struct NotifyingPipelineAdminSender {
    notification: std::sync::mpsc::Sender<String>,
}

impl PipelineAdminSender for NotifyingPipelineAdminSender {
    fn try_send_shutdown(&self, _deadline: Instant, reason: String) -> Result<(), EngineError> {
        self.notification
            .send(reason)
            .map_err(|error| EngineError::RuntimeMsgError {
                error: error.to_string(),
            })
    }
}

fn notifying_admin_sender() -> (
    Arc<dyn PipelineAdminSender>,
    std::sync::mpsc::Receiver<String>,
) {
    let (notification, receiver) = std::sync::mpsc::channel();
    (
        Arc::new(NotifyingPipelineAdminSender { notification }),
        receiver,
    )
}

struct DeadlineNotifyingPipelineAdminSender {
    notification: std::sync::mpsc::Sender<(String, Instant)>,
}

impl PipelineAdminSender for DeadlineNotifyingPipelineAdminSender {
    fn try_send_shutdown(&self, deadline: Instant, reason: String) -> Result<(), EngineError> {
        self.notification
            .send((reason, deadline))
            .map_err(|error| EngineError::RuntimeMsgError {
                error: error.to_string(),
            })
    }
}

fn deadline_notifying_admin_sender() -> (
    Arc<dyn PipelineAdminSender>,
    std::sync::mpsc::Receiver<(String, Instant)>,
) {
    let (notification, receiver) = std::sync::mpsc::channel();
    (
        Arc::new(DeadlineNotifyingPipelineAdminSender { notification }),
        receiver,
    )
}

fn launched_runtime_instance(
    runtime: &ControllerRuntime<()>,
    pipeline_group_id: &str,
    pipeline_id: &str,
    core_id: usize,
    generation: u64,
) -> LaunchedPipelineThread<()> {
    let (tx, _rx) = runtime_ctrl_msg_channel::<()>(4);
    let control_sender: Arc<dyn PipelineAdminSender> = Arc::new(tx);
    let context_bindings = {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(&state.latest_context_bindings)
    };
    LaunchedPipelineThread {
        core_allocation_strategy: CoreAllocationStrategy::AllCores,
        coordinator_owner: None,
        pipeline_key: DeployedPipelineKey {
            pipeline_group_id: pipeline_group_id.to_owned().into(),
            pipeline_id: pipeline_id.to_owned().into(),
            core_id,
            deployment_generation: generation,
        },
        control_sender,
        context_bindings,
        startup_ready: Arc::new(AtomicBool::new(false)),
        _marker: std::marker::PhantomData,
    }
}

fn wait_for_shutdown_state(
    runtime: &ControllerRuntime<()>,
    shutdown_id: &str,
    expected_state: &str,
) -> ShutdownStatus {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = runtime
            .shutdown_status_snapshot(shutdown_id)
            .expect("shutdown should exist");
        if status.state == expected_state {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for shutdown {shutdown_id} to reach state {expected_state}, current state: {}",
            status.state
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_shutdown_message(receiver: &mut RuntimeCtrlMsgReceiver<()>) -> RuntimeControlMsg<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Ok(message) = receiver.try_recv() {
            return message;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for shutdown control message"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn complete_instance_exit_on_shutdown(
    runtime: Arc<ControllerRuntime<()>>,
    mut receiver: RuntimeCtrlMsgReceiver<()>,
    deployed_key: DeployedPipelineKey,
    expected_reason: &'static str,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        assert!(matches!(
            wait_for_shutdown_message(&mut receiver),
            RuntimeControlMsg::Shutdown { reason, .. } if reason == expected_reason
        ));
        runtime.note_instance_exit(deployed_key, RuntimeInstanceExit::Success);
    })
}

fn complete_instance_error_on_shutdown(
    runtime: Arc<ControllerRuntime<()>>,
    mut receiver: RuntimeCtrlMsgReceiver<()>,
    deployed_key: DeployedPipelineKey,
    expected_reason: &'static str,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        assert!(matches!(
            wait_for_shutdown_message(&mut receiver),
            RuntimeControlMsg::Shutdown { reason, .. } if reason == expected_reason
        ));
        runtime.note_instance_exit(
            deployed_key,
            RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(
                "simulated shutdown error".to_owned(),
            )),
        );
    })
}

#[derive(Clone, Copy)]
enum UndesiredInstanceScenario {
    AlreadyExitedWithError,
    ExitsWithErrorAfterShutdown,
    RemainsActive,
}

struct UndesiredInstanceHarness {
    _receiver: Option<RuntimeCtrlMsgReceiver<()>>,
    exit_thread: Option<thread::JoinHandle<()>>,
}

impl UndesiredInstanceHarness {
    fn join(self) {
        if let Some(exit_thread) = self.exit_thread {
            exit_thread
                .join()
                .expect("undesired instance exit helper should not panic");
        }
    }
}

fn install_undesired_instance(
    runtime: &Arc<ControllerRuntime<()>>,
    key: &DeployedPipelineKey,
    scenario: UndesiredInstanceScenario,
    shutdown_reason: &'static str,
) -> UndesiredInstanceHarness {
    let lifecycle = match scenario {
        UndesiredInstanceScenario::AlreadyExitedWithError => {
            RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Error(
                RuntimeInstanceError::runtime("simulated preexisting error exit".to_owned()),
            ))
        }
        UndesiredInstanceScenario::ExitsWithErrorAfterShutdown
        | UndesiredInstanceScenario::RemainsActive => RuntimeInstanceLifecycle::Active,
    };
    let receiver = register_runtime_instance(
        runtime,
        key.pipeline_group_id.as_ref(),
        key.pipeline_id.as_ref(),
        key.core_id,
        key.deployment_generation,
        lifecycle,
    );

    match scenario {
        UndesiredInstanceScenario::AlreadyExitedWithError => UndesiredInstanceHarness {
            _receiver: None,
            exit_thread: None,
        },
        UndesiredInstanceScenario::ExitsWithErrorAfterShutdown => UndesiredInstanceHarness {
            _receiver: None,
            exit_thread: Some(complete_instance_error_on_shutdown(
                Arc::clone(runtime),
                receiver,
                key.clone(),
                shutdown_reason,
            )),
        },
        UndesiredInstanceScenario::RemainsActive => UndesiredInstanceHarness {
            _receiver: Some(receiver),
            exit_thread: None,
        },
    }
}

fn terminal_rollout_record(
    pipeline_group_id: &str,
    pipeline_id: &str,
    rollout_id: &str,
) -> RolloutRecord {
    let mut rollout = RolloutRecord::new(
        rollout_id.to_owned(),
        pipeline_group_id.to_owned().into(),
        pipeline_id.to_owned().into(),
        RolloutAction::Replace,
        1,
        Some(0),
        60,
        CoreAllocationStrategy::CoreCount,
        PipelinePlacement {
            pipeline_group_id: pipeline_group_id.to_owned().into(),
            pipeline_id: pipeline_id.to_owned().into(),
            cores: Vec::new(),
        },
        Vec::new(),
    );
    rollout.state = RolloutLifecycleState::Succeeded;
    rollout
}

fn terminal_shutdown_record(
    pipeline_group_id: &str,
    pipeline_id: &str,
    shutdown_id: &str,
) -> ShutdownRecord {
    let mut shutdown = ShutdownRecord::new(
        shutdown_id.to_owned(),
        pipeline_group_id.to_owned().into(),
        pipeline_id.to_owned().into(),
        None,
        Vec::new(),
    );
    shutdown.state = ShutdownLifecycleState::Succeeded;
    shutdown
}

/// Scenario: a reconfigure request changes only the effective core
/// allocation from one assigned core to two.
/// Guarantees: rollout planning classifies the change as a resize, starts only
/// the added core, keeps the active generation unchanged, and assigns a fresh
/// placement generation.
#[test]
fn prepare_rollout_plan_accepts_core_allocation_scale_up() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _receiver =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 2
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("replacement should parse");

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("core allocation changes should be planned");

    assert_eq!(plan.action, RolloutAction::Resize);
    assert_eq!(plan.current_assigned_cores, vec![0]);
    assert_eq!(plan.target_assigned_cores, vec![0, 1]);
    assert_eq!(plan.common_assigned_cores, vec![0]);
    assert_eq!(plan.added_assigned_cores, vec![1]);
    assert!(plan.removed_assigned_cores.is_empty());
    assert_eq!(plan.resize_start_cores, vec![1]);
    assert!(plan.resize_stop_cores.is_empty());
    assert_eq!(plan.target_deployment.baseline_generation, 0);
    assert_eq!(plan.target_deployment.listener_group_snapshot.generation, 1);
    assert_eq!(
        plan.rollout
            .cores
            .iter()
            .map(|core| core.core_id)
            .collect::<Vec<_>>(),
        vec![1]
    );
}

#[test]
fn prepare_rollout_plan_reserves_other_committed_pipeline_cores() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      p1:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 4
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
      p2:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 4
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("engine config should parse");
    let runtime = test_runtime(&config);
    let mut resolved = config.resolve().pipelines;
    resolved.sort_by(|left, right| left.pipeline_id.as_ref().cmp(right.pipeline_id.as_ref()));
    let placement_snapshot = Controller::<()>::preflight_pipeline_placement(
        &resolved,
        &available_core_ids(),
        &NumaTopology::unknown(),
        None,
    )
    .expect("startup placement should resolve");

    for (pipeline, placement) in resolved.iter().cloned().zip(placement_snapshot.pipelines) {
        register_committed_pipeline(&runtime, pipeline, placement, 0);
    }
    for core_id in 4..=7 {
        let _receiver = register_runtime_instance(
            &runtime,
            "g1",
            "p2",
            core_id,
            0,
            RuntimeInstanceLifecycle::Active,
        );
    }

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p2".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 2
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("replacement should parse");

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p2",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("core allocation changes should be planned");

    assert_eq!(plan.current_assigned_cores, vec![4, 5, 6, 7]);
    assert_eq!(plan.target_assigned_cores, vec![4, 5]);
    assert_eq!(plan.resize_stop_cores, vec![6, 7]);
    assert!(plan.resize_start_cores.is_empty());
}

#[test]
fn prepare_rollout_plan_does_not_reserve_committed_all_cores_pipeline() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      p1:
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
      p2:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("engine config should parse");
    let runtime = test_runtime(&config);
    let mut resolved = config.resolve().pipelines;
    resolved.sort_by(|left, right| left.pipeline_id.as_ref().cmp(right.pipeline_id.as_ref()));
    let placement_snapshot = Controller::<()>::preflight_pipeline_placement(
        &resolved,
        &available_core_ids(),
        &NumaTopology::unknown(),
        None,
    )
    .expect("startup placement should resolve");

    for (pipeline, placement) in resolved.iter().cloned().zip(placement_snapshot.pipelines) {
        register_committed_pipeline(&runtime, pipeline, placement, 0);
    }
    for core_id in 0..=1 {
        let _receiver = register_runtime_instance(
            &runtime,
            "g1",
            "p2",
            core_id,
            0,
            RuntimeInstanceLifecycle::Active,
        );
    }

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p2".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 3
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("replacement should parse");

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p2",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("all_cores committed pipeline should not reserve every core");

    assert_eq!(plan.target_assigned_cores, vec![0, 1, 2]);
}

#[test]
fn prepare_rollout_plan_rejects_core_count_all_when_no_unreserved_cores_remain() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_set
              set:
                - start: 0
                  end: 7
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let p2_create = PipelineConfig::from_yaml(
        "g1".into(),
        "p2".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 0
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("p2 create should parse");

    let err = runtime
        .prepare_rollout_plan(
            "g1",
            "p2",
            &ReconfigureRequest {
                pipeline: p2_create,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect_err("live planning should reject empty effective core_count placement");

    assert!(matches!(
        err,
        ControlPlaneError::InvalidRequest { message }
            if message.contains("no unreserved cores are available")
    ));
}

#[test]
fn prepare_rollout_plan_reserves_active_rollout_target_cores() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      p1:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
      p2:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("engine config should parse");
    let runtime = test_runtime(&config);
    let mut resolved = config.resolve().pipelines;
    resolved.sort_by(|left, right| left.pipeline_id.as_ref().cmp(right.pipeline_id.as_ref()));
    let placement_snapshot = Controller::<()>::preflight_pipeline_placement(
        &resolved,
        &available_core_ids(),
        &NumaTopology::unknown(),
        None,
    )
    .expect("startup placement should resolve");

    for (pipeline, placement) in resolved.iter().cloned().zip(placement_snapshot.pipelines) {
        register_committed_pipeline(&runtime, pipeline, placement, 0);
    }
    for core_id in 2..=3 {
        let _receiver = register_runtime_instance(
            &runtime,
            "g1",
            "p2",
            core_id,
            0,
            RuntimeInstanceLifecycle::Active,
        );
    }

    let p2_resize = PipelineConfig::from_yaml(
        "g1".into(),
        "p2".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 4
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("p2 resize should parse");
    let p2_plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p2",
            &ReconfigureRequest {
                pipeline: p2_resize,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("p2 resize should be planned");

    assert_eq!(p2_plan.target_assigned_cores, vec![2, 3, 4, 5]);
    runtime
        .insert_rollout(&p2_plan.pipeline_key, p2_plan.rollout.clone())
        .expect("p2 rollout should insert");

    let p3_create = PipelineConfig::from_yaml(
        "g1".into(),
        "p3".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 2
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("p3 create should parse");
    let p3_plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p3",
            &ReconfigureRequest {
                pipeline: p3_create,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("p3 create should be planned");

    assert_eq!(p3_plan.target_assigned_cores, vec![6, 7]);
}

#[test]
fn insert_rollout_rejects_stale_plan_conflicting_with_active_target_cores() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      p1:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
      p2:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("engine config should parse");
    let runtime = test_runtime(&config);
    let mut resolved = config.resolve().pipelines;
    resolved.sort_by(|left, right| left.pipeline_id.as_ref().cmp(right.pipeline_id.as_ref()));
    let placement_snapshot = Controller::<()>::preflight_pipeline_placement(
        &resolved,
        &available_core_ids(),
        &NumaTopology::unknown(),
        None,
    )
    .expect("startup placement should resolve");

    for (pipeline, placement) in resolved.iter().cloned().zip(placement_snapshot.pipelines) {
        register_committed_pipeline(&runtime, pipeline, placement, 0);
    }

    let p2_resize = PipelineConfig::from_yaml(
        "g1".into(),
        "p2".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 4
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("p2 resize should parse");
    let p2_plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p2",
            &ReconfigureRequest {
                pipeline: p2_resize,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("p2 resize should be planned");

    let p3_create = PipelineConfig::from_yaml(
        "g1".into(),
        "p3".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 2
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("p3 create should parse");
    let p3_plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p3",
            &ReconfigureRequest {
                pipeline: p3_create,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("p3 create should be planned before p2 inserts");

    assert_eq!(p2_plan.target_assigned_cores, vec![2, 3, 4, 5]);
    assert_eq!(p3_plan.target_assigned_cores, vec![4, 5]);

    runtime
        .insert_rollout(&p2_plan.pipeline_key, p2_plan.rollout.clone())
        .expect("p2 rollout should insert");
    assert!(matches!(
        runtime.insert_rollout(&p3_plan.pipeline_key, p3_plan.rollout.clone()),
        Err(ControlPlaneError::RolloutConflict)
    ));
}

#[test]
fn insert_rollout_rejects_core_set_overlapping_active_core_count_target() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      p1:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
      p2:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("engine config should parse");
    let runtime = test_runtime(&config);
    let mut resolved = config.resolve().pipelines;
    resolved.sort_by(|left, right| left.pipeline_id.as_ref().cmp(right.pipeline_id.as_ref()));
    let placement_snapshot = Controller::<()>::preflight_pipeline_placement(
        &resolved,
        &available_core_ids(),
        &NumaTopology::unknown(),
        None,
    )
    .expect("startup placement should resolve");

    for (pipeline, placement) in resolved.iter().cloned().zip(placement_snapshot.pipelines) {
        register_committed_pipeline(&runtime, pipeline, placement, 0);
    }

    let p2_resize = PipelineConfig::from_yaml(
        "g1".into(),
        "p2".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 4
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("p2 resize should parse");
    let p2_plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p2",
            &ReconfigureRequest {
                pipeline: p2_resize,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("p2 resize should be planned");

    runtime
        .insert_rollout(&p2_plan.pipeline_key, p2_plan.rollout.clone())
        .expect("p2 rollout should insert");

    let p3_create = PipelineConfig::from_yaml(
        "g1".into(),
        "p3".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_set
      set:
        - start: 4
          end: 5
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("p3 create should parse");
    let p3_plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p3",
            &ReconfigureRequest {
                pipeline: p3_create,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("p3 create should be planned");

    assert_eq!(p2_plan.target_assigned_cores, vec![2, 3, 4, 5]);
    assert_eq!(p3_plan.target_assigned_cores, vec![4, 5]);
    assert!(matches!(
        runtime.insert_rollout(&p3_plan.pipeline_key, p3_plan.rollout.clone()),
        Err(ControlPlaneError::RolloutConflict)
    ));
}

#[test]
fn insert_rollout_rejects_stale_plan_conflicting_with_new_committed_pipeline() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let p2_create = PipelineConfig::from_yaml(
        "g1".into(),
        "p2".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 2
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("p2 create should parse");
    let p2_plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p2",
            &ReconfigureRequest {
                pipeline: p2_create,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("p2 create should be planned");
    assert_eq!(p2_plan.target_assigned_cores, vec![2, 3]);

    let mut config_with_p3 = config.clone();
    let group_id: PipelineGroupId = "g1".to_owned().into();
    let pipeline_id: PipelineId = "p3".to_owned().into();
    _ = config_with_p3
        .groups
        .get_mut(&group_id)
        .expect("g1 should exist")
        .pipelines
        .insert(
            pipeline_id,
            PipelineConfig::from_yaml(
                "g1".into(),
                "p3".into(),
                r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 2
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
            )
            .expect("p3 config should parse"),
        );
    let p3_resolved = config_with_p3
        .resolve()
        .pipelines
        .into_iter()
        .find(|pipeline| {
            pipeline.role == ResolvedPipelineRole::Regular
                && pipeline.pipeline_group_id.as_ref() == "g1"
                && pipeline.pipeline_id.as_ref() == "p3"
        })
        .expect("p3 should resolve");
    register_committed_pipeline(
        &runtime,
        p3_resolved,
        PipelinePlacement {
            pipeline_group_id: "g1".to_owned().into(),
            pipeline_id: "p3".to_owned().into(),
            cores: [2, 3]
                .into_iter()
                .map(|core_id| {
                    CorePlacement::from_core_id(CoreId { id: core_id }, &NumaTopology::unknown())
                })
                .collect(),
        },
        0,
    );

    assert!(matches!(
        runtime.insert_rollout(&p2_plan.pipeline_key, p2_plan.rollout.clone()),
        Err(ControlPlaneError::RolloutConflict)
    ));
}

#[test]
fn insert_rollout_rejects_plan_after_committed_config_revision_changes() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let resize_to_three = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 3
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("resize to three should parse");
    let stale_plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: resize_to_three,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("resize to three should be planned");

    let resize_to_four = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 4
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("resize to four should parse");
    let committed_plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: resize_to_four,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("resize to four should be planned");
    runtime
        .commit_pipeline_deployment(&committed_plan)
        .expect("commit");

    assert!(matches!(
        runtime.insert_rollout_plan(&stale_plan),
        Err(ControlPlaneError::RolloutConflict)
    ));
}

#[test]
fn insert_rollout_rejects_core_set_overlapping_committed_core_count_pipeline() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let p2_create = PipelineConfig::from_yaml(
        "g1".into(),
        "p2".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_set
      set:
        - start: 1
          end: 2
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("p2 create should parse");
    let p2_plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p2",
            &ReconfigureRequest {
                pipeline: p2_create,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("p2 create should be planned");

    assert_eq!(p2_plan.target_assigned_cores, vec![1, 2]);
    assert!(matches!(
        runtime.insert_rollout(&p2_plan.pipeline_key, p2_plan.rollout.clone()),
        Err(ControlPlaneError::RolloutConflict)
    ));
}

#[test]
fn insert_rollout_allows_core_set_overlapping_committed_core_set_pipeline() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_set
              set:
                - start: 1
                  end: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let p2_create = PipelineConfig::from_yaml(
        "g1".into(),
        "p2".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_set
      set:
        - start: 2
          end: 3
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("p2 create should parse");
    let p2_plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p2",
            &ReconfigureRequest {
                pipeline: p2_create,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("p2 create should be planned");

    assert_eq!(p2_plan.target_assigned_cores, vec![2, 3]);
    runtime
        .insert_rollout(&p2_plan.pipeline_key, p2_plan.rollout.clone())
        .expect("explicit core_set overlap should be allowed");
}

/// Scenario: live-control accepts a new pipeline with listener bind config on
/// cores mapped to a known NUMA node.
/// Guarantees: placement and listener metadata are resolved during planning,
/// before any runtime worker is launched.
#[test]
fn prepare_rollout_plan_resolves_live_numa_and_listener_metadata() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let topology = NumaTopology::from_node_cpulists(&[(0, "0-3".into()), (1, "4-7".into())]);
    let runtime = test_runtime_with_topology(&config, topology);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_set
      set:
        - start: 4
          end: 5
nodes:
  receiver:
    type: "urn:otel:receiver:otlp"
    config:
      protocols:
        grpc:
          listening_addr: "127.0.0.1:4317"
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("replacement should parse");

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("listener pipeline should be planned");

    assert_eq!(plan.target_assigned_cores, vec![4, 5]);
    assert_eq!(plan.target_deployment.placement.core_count(), 2);
    assert_eq!(
        plan.target_deployment
            .placement
            .cores
            .iter()
            .map(|core| (core.core_id.id, core.known_numa_node_id))
            .collect::<Vec<_>>(),
        vec![(4, Some(1)), (5, Some(1))]
    );

    let snapshot = &plan.target_deployment.listener_group_snapshot;
    assert_eq!(snapshot.generation, 1);
    assert_eq!(snapshot.plans.len(), 1);
    let listener_plan = snapshot
        .plan_for(
            "receiver",
            "127.0.0.1:4317".parse().unwrap(),
            ListenerProtocol::Tcp,
        )
        .expect("grpc listener group should be planned");
    assert_eq!(
        listener_plan
            .expected_members
            .iter()
            .map(|member| (member.core_id, member.numa_node_id))
            .collect::<Vec<_>>(),
        vec![(4, Some(1)), (5, Some(1))]
    );
}

/// Scenario: A moves its OTLP listener from 4317 to 4318 while B claims 4317 in the same reconcile.
/// Guarantees: preflight rejects the transfer before starting B or changing A's serving generation or listener.
#[test]
fn reconcile_rejects_listener_handoff_before_starting_either_rollout() {
    let otlp = |port: u16| {
        reconcile_create_pipeline_yaml("urn:otel:receiver:otlp").replacen(
            "config: null",
            &format!("config: {{protocols: {{grpc: {{listening_addr: '127.0.0.1:{port}'}}}}}}"),
            1,
        )
    };
    let config = reconcile_create_config(&[("a", otlp(4317))]);
    let runtime = test_runtime(&config);
    register_pipeline(&runtime, &config, "g1", "a");
    let mut incumbent =
        register_runtime_instance(&runtime, "g1", "a", 0, 0, RuntimeInstanceLifecycle::Active);
    let desired = reconcile_create_config(&[("a", otlp(4318)), ("b", otlp(4317))]);
    let error = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .unwrap_err();
    assert!(
        matches!(error, ControlPlaneError::InvalidRequest { ref message } if message.contains("tcp listener 127.0.0.1:4317 from g1:a to g1:b") && message.contains("move the original listener first")),
        "{error:?}"
    );
    let state = runtime.state.lock().unwrap();
    assert!(state.rollouts.is_empty());
    assert_eq!(state.logical_pipelines.len(), 1);
    let a = &state.logical_pipelines[&PipelineKey::new("g1".into(), "a".into())];
    assert_eq!(a.baseline_generation, 0);
    assert!(
        a.listener_group_snapshot
            .plan_for(
                "receiver",
                "127.0.0.1:4317".parse().unwrap(),
                ListenerProtocol::Tcp
            )
            .is_some()
    );
    assert!(matches!(
        state.runtime_instances[&deployed_key("g1", "a", 0, 0)].lifecycle,
        RuntimeInstanceLifecycle::Active
    ));
    assert!(
        incumbent.try_recv().is_err(),
        "A should receive no stop request"
    );
}

/// Scenario: a socket receiver grows its `core_count` while retaining workers
/// whose immutable listener snapshots contain the old membership.
/// Guarantees: planning uses replacement so every worker receives the same new
/// listener membership and placement generation.
#[test]
fn prepare_rollout_plan_replaces_listener_pipeline_on_scale_up() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:otel:receiver:otlp"
            config:
              protocols:
                grpc:
                  listening_addr: "127.0.0.1:4317"
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let resize = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 3
nodes:
  receiver:
    type: "urn:otel:receiver:otlp"
    config:
      protocols:
        grpc:
          listening_addr: "127.0.0.1:4317"
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("resize should parse");

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: resize,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("resize should be planned");

    assert_eq!(plan.action, RolloutAction::Replace);
    assert_eq!(plan.target_deployment.baseline_generation, 1);
    assert!(plan.resize_start_cores.is_empty());
    assert!(plan.resize_stop_cores.is_empty());
    assert_eq!(plan.target_deployment.listener_group_snapshot.generation, 1);
    let listener_plan = plan.target_deployment.listener_group_snapshot.plans[0].clone();
    assert_eq!(
        listener_plan
            .expected_members
            .iter()
            .map(|member| member.core_id)
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
}

/// Scenario: a socket receiver shrinks its `core_count` while retaining workers
/// whose immutable listener snapshots still include the removed core.
/// Guarantees: planning uses replacement so retained workers cannot keep stale
/// listener membership after the removed worker exits.
#[test]
fn prepare_rollout_plan_replaces_listener_pipeline_on_scale_down() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 3
        nodes:
          receiver:
            type: "urn:otel:receiver:otlp"
            config:
              protocols:
                grpc:
                  listening_addr: "127.0.0.1:4317"
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 2
nodes:
  receiver:
    type: "urn:otel:receiver:otlp"
    config:
      protocols:
        grpc:
          listening_addr: "127.0.0.1:4317"
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("replacement should parse");

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("listener scale-down should be planned");

    assert_eq!(plan.action, RolloutAction::Replace);
    assert_eq!(plan.target_deployment.baseline_generation, 1);
    assert_eq!(plan.current_assigned_cores, vec![0, 1, 2]);
    assert_eq!(plan.target_assigned_cores, vec![0, 1]);
    assert_eq!(plan.removed_assigned_cores, vec![2]);
    assert!(plan.resize_start_cores.is_empty());
    assert!(plan.resize_stop_cores.is_empty());
    assert_eq!(plan.target_deployment.listener_group_snapshot.generation, 1);
    assert_eq!(
        plan.target_deployment.listener_group_snapshot.plans[0]
            .expected_members
            .iter()
            .map(|member| member.core_id)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
}

/// Scenario: a reconfigure request changes only the effective core
/// allocation from two assigned cores to one.
/// Guarantees: rollout planning classifies the change as a resize, stops only
/// the removed core, keeps the active generation unchanged, and assigns a fresh
/// placement generation.
#[test]
fn prepare_rollout_plan_accepts_core_allocation_scale_down() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _receiver0 =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let _receiver1 =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("replacement should parse");

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("core allocation changes should be planned");

    assert_eq!(plan.action, RolloutAction::Resize);
    assert_eq!(plan.current_assigned_cores, vec![0, 1]);
    assert_eq!(plan.target_assigned_cores, vec![0]);
    assert_eq!(plan.common_assigned_cores, vec![0]);
    assert!(plan.added_assigned_cores.is_empty());
    assert_eq!(plan.removed_assigned_cores, vec![1]);
    assert!(plan.resize_start_cores.is_empty());
    assert_eq!(plan.resize_stop_cores, vec![1]);
    assert_eq!(plan.target_deployment.baseline_generation, 0);
    assert_eq!(plan.target_deployment.listener_group_snapshot.generation, 1);
    assert_eq!(
        plan.rollout
            .cores
            .iter()
            .map(|core| core.core_id)
            .collect::<Vec<_>>(),
        vec![1]
    );
}

/// Scenario: the submitted pipeline config is effectively identical to the
/// committed active pipeline and serving footprint.
/// Guarantees: rollout planning short-circuits to `NoOp` rather than
/// scheduling a replace or resize operation.
#[test]
fn prepare_rollout_plan_returns_noop_for_identical_active_pipeline() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _receiver =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("replacement should parse");

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("identical updates should be planned");

    assert_eq!(plan.action, RolloutAction::NoOp);
    assert_eq!(plan.target_deployment.baseline_generation, 0);
    assert_eq!(plan.target_deployment.listener_group_snapshot.generation, 0);
    assert!(plan.rollout.cores.is_empty());
    assert!(plan.resize_start_cores.is_empty());
    assert!(plan.resize_stop_cores.is_empty());
}

/// Scenario: an active pipeline's node configuration is unchanged while a pipeline-level
/// composite context definition changes, either in a member the exporter propagates or in
/// an unused definition.
/// Guarantees: a change to a selected composite replaces the running generation so it
/// receives new context bindings, while a change to an unused definition remains a no-op.
#[test]
fn prepare_rollout_plan_replaces_active_pipeline_when_selected_composite_changes() {
    let pipeline_yaml = |environment: &str, unused: &str| {
        format!(
            r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
  context:
    entries:
      tenant:
        - type: transport_header
          name: workspace
          store_as: workspace_id
        - type: transport_header_match
          name: environment
          value: {environment}
      unused:
        - type: transport_header
          name: {unused}
nodes:
  receiver:
    type: "urn:test:receiver:context-bindings"
    config: {{}}
  exporter:
    type: "urn:test:exporter:example"
    header_propagation:
      default:
        selector:
          type: named
          named: ["tenant:workspace_id"]
        name: stored_name
    config: null
connections:
  - from: receiver
    to: exporter
"#
        )
    };
    let config = engine_config_with_pipeline(
        &pipeline_yaml("production", "region").replace('\n', "\n        "),
    );
    let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    register_existing_pipeline(&runtime, &config);
    let _receiver =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    for (environment, unused, expected) in [
        ("production", "zone", RolloutAction::NoOp),
        ("staging", "region", RolloutAction::Replace),
    ] {
        let plan = runtime
            .prepare_rollout_plan(
                "g1",
                "p1",
                &ReconfigureRequest {
                    pipeline: PipelineConfig::from_yaml(
                        "g1".into(),
                        "p1".into(),
                        &pipeline_yaml(environment, unused),
                    )
                    .expect("replacement should parse"),
                    step_timeout_secs: 60,
                    drain_timeout_secs: 60,
                },
            )
            .expect("composite definition changes should be planned");
        assert_eq!(
            plan.action, expected,
            "environment={environment} unused={unused}"
        );
    }
}

/// Scenario: a stable core count resolves to a different non-monotonic NUMA placement.
/// Guarantees: placement divergence triggers replacement on the newly selected cores.
#[test]
fn prepare_rollout_plan_replaces_divergent_non_monotonic_numa_placement() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 6
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let topology = NumaTopology::from_node_cpulists(&[(0, "4-7".into()), (1, "0-3".into())]);
    let runtime = test_runtime_with_topology(&config, topology);
    register_existing_pipeline(&runtime, &config);
    for core_id in [4, 5, 6, 7, 0, 1] {
        let _rx = register_runtime_instance(
            &runtime,
            "g1",
            "p1",
            core_id,
            0,
            RuntimeInstanceLifecycle::Active,
        );
    }

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 6
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("replacement should parse");

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("divergent non-monotonic NUMA update should be planned");

    assert_eq!(plan.target_assigned_cores, vec![0, 1, 2, 3, 4, 5]);
    assert_eq!(plan.action, RolloutAction::Replace);
}

/// Scenario: an unchanged effective limiter map moves from engine scope to the
/// pipeline being reconfigured.
/// Guarantees: declaration scope alone is a V1 planning no-op, so the controller
/// does not replace the pipeline and reset otherwise identical receiver buckets.
#[test]
fn prepare_rollout_plan_returns_noop_for_rate_limiter_scope_only_change() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
policies:
  resources:
    memory_limiter:
      mode: enforce
      source: auto
    rate_limiters:
      ingress:
        enforcement: enforce
        aggregation: receiver_instance
        unit: request_bytes
        pressure: soft
        token_bucket: { allow: 1024, interval: 1s, burst: 1024 }
groups:
  g1:
    pipelines:
      p1:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("engine-scoped limiter config should parse");
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _receiver =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
    rate_limiters:
      ingress:
        enforcement: enforce
        aggregation: receiver_instance
        unit: request_bytes
        pressure: soft
        token_bucket: { allow: 1024, interval: 1s, burst: 1024 }
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("pipeline-scoped limiter config should parse");

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("scope-only limiter change should be planned");

    assert_eq!(plan.action, RolloutAction::NoOp);
    assert_eq!(plan.target_deployment.baseline_generation, 0);
    assert!(plan.rollout.cores.is_empty());
}

/// Scenario: the controller executes a rollout plan that has already been
/// classified as `NoOp`.
/// Guarantees: the controller returns an immediate successful rollout
/// snapshot, preserves the committed generation, and leaves no in-flight
/// rollout summary behind.
#[test]
fn spawn_rollout_returns_immediate_success_for_noop() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _receiver =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("replacement should parse");

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("identical updates should be planned");

    let status = runtime
        .spawn_rollout(plan)
        .expect("noop rollout should succeed");

    assert_eq!(status.action, "noop");
    assert_eq!(status.state, ApiPipelineRolloutState::Succeeded);
    assert_eq!(status.target_generation, 0);
    assert!(status.cores.is_empty());

    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    let details = runtime
        .pipeline_details_snapshot(&pipeline_key)
        .expect("group should exist")
        .expect("pipeline should exist");
    assert_eq!(details.active_generation, Some(0));
    assert!(details.rollout.is_none());

    let rollout = runtime
        .rollout_status_snapshot(&status.rollout_id)
        .expect("completed rollout should remain queryable");
    assert_eq!(rollout.state, ApiPipelineRolloutState::Succeeded);
}

/// Scenario: a reconfigure request changes the runtime graph shape while
/// also changing the resource footprint.
/// Guarantees: planning keeps the safer replace path instead of collapsing
/// the update into a resource-only resize.
#[test]
fn prepare_rollout_plan_keeps_replace_when_runtime_shape_changes() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _receiver =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 2
nodes:
  input:
    type: "urn:test:receiver:example"
    config: null
  output:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: input
    to: output
"#,
    )
    .expect("replacement should parse");

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("runtime shape changes should still be planned");

    assert_eq!(plan.action, RolloutAction::Replace);
    assert_eq!(plan.target_deployment.baseline_generation, 1);
    assert_eq!(plan.common_assigned_cores, vec![0]);
    assert_eq!(plan.added_assigned_cores, vec![1]);
    assert!(plan.resize_start_cores.is_empty());
    assert!(plan.resize_stop_cores.is_empty());
    assert_eq!(
        plan.rollout
            .cores
            .iter()
            .map(|core| core.core_id)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
}

/// Scenario: a reconfigure request would require a runtime topic-broker
/// mutation for an existing logical pipeline.
/// Guarantees: planning rejects the request before rollout starts and
/// surfaces an invalid-request error to the caller.
#[test]
fn prepare_rollout_plan_rejects_topic_runtime_mutation() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
topics:
  shared: {}
groups:
  g1:
    pipelines:
      p1:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          to_topic:
            type: "urn:otel:exporter:topic"
            config:
              topic: shared
        connections:
          - from: receiver
            to: to_topic
"#,
    )
    .expect("config should parse");
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
nodes:
  from_topic:
    type: "urn:otel:receiver:topic"
    config:
      topic: shared
      subscription:
        mode: balanced
        group: workers
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: from_topic
    to: exporter
"#,
    )
    .expect("replacement should parse");

    let err = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect_err("topic runtime changes should be rejected");

    match err {
        ControlPlaneError::UnsupportedMutation { message } => {
            assert!(message.contains("topic broker configuration"));
            assert!(message.contains("restart required"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

/// Scenario: a second rollout is requested for a logical pipeline that
/// already has an active rollout record.
/// Guarantees: planning rejects the new request with a rollout conflict
/// instead of interleaving two rollout state machines.
#[test]
fn prepare_rollout_plan_rejects_concurrent_rollout_for_same_pipeline() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
nodes:
  input:
    type: "urn:test:receiver:example"
    config: null
  output:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: input
    to: output
"#,
    )
    .expect("replacement should parse");
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement.clone(),
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("first rollout plan should be accepted");
    runtime
        .insert_rollout(&plan.pipeline_key, plan.rollout.clone())
        .expect("rollout should register");

    let err = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect_err("second rollout should conflict");

    assert_eq!(err, ControlPlaneError::RolloutConflict);
}

/// Scenario: a new rollout has been registered for a logical pipeline but
/// has not yet committed its candidate config.
/// Guarantees: pipeline details still return the committed config while
/// exposing the pending rollout summary separately.
#[test]
fn pipeline_details_returns_committed_config_while_rollout_is_pending() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
nodes:
  input:
    type: "urn:test:receiver:example"
    config: null
  output:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: input
    to: output
"#,
    )
    .expect("replacement should parse");
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement.clone(),
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("rollout plan should be accepted");
    runtime
        .insert_rollout(&plan.pipeline_key, plan.rollout.clone())
        .expect("rollout should register");

    let details = runtime
        .pipeline_details_snapshot(&PipelineKey::new("g1".into(), "p1".into()))
        .expect("group should exist")
        .expect("pipeline details should exist");

    let mut committed_nodes = details
        .pipeline
        .node_iter()
        .map(|(node_id, _)| node_id.as_ref().to_owned())
        .collect::<Vec<_>>();
    committed_nodes.sort();
    assert_eq!(
        committed_nodes,
        vec!["exporter".to_owned(), "receiver".to_owned()]
    );
    assert_eq!(details.active_generation, Some(0));
    assert_eq!(
        details
            .rollout
            .expect("pending rollout summary should be present")
            .target_generation,
        1
    );
}

/// Scenario: panic diagnostics are captured for a worker panic with explicit
/// thread metadata.
/// Guarantees: the short summary stays operator-friendly while the detailed
/// form includes thread context and a captured backtrace.
#[test]
fn panic_report_formats_summary_and_detail() {
    let report = PanicReport::capture(
        "rollout worker",
        Box::new("boom"),
        Some("rollout-g1-p1".to_owned()),
        Some(17),
        Some(3),
    );

    assert_eq!(report.summary_message(), "rollout worker panicked: boom");
    let detail = report.detail_message();
    assert!(detail.contains("rollout worker panicked: boom"));
    assert!(detail.contains("thread_name=rollout-g1-p1"));
    assert!(detail.contains("thread_id=17"));
    assert!(detail.contains("core_id=3"));
    assert!(detail.contains("backtrace:"));
}

/// Scenario: a panic is raised with a non-string payload.
/// Guarantees: the captured panic summary stays readable and avoids the older
/// generic placeholder text.
#[test]
fn panic_report_non_string_payload_has_useful_fallback() {
    let report = PanicReport::capture("shutdown worker", Box::new(7usize), None, None, None);

    assert_eq!(
        report.summary_message(),
        "shutdown worker panicked: non-string panic payload"
    );
    assert!(
        !report
            .summary_message()
            .contains("panic payload was not a string")
    );
}

/// Scenario: a detached rollout worker panics before it reaches the normal
/// terminal-state bookkeeping path.
/// Guarantees: the rollout is forced into a failed terminal state and the
/// logical pipeline no longer stays blocked by a stale active-rollout entry.
#[test]
fn rollout_worker_panic_marks_failed_and_clears_conflict() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
nodes:
  input:
    type: "urn:test:receiver:example"
    config: null
  output:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: input
    to: output
"#,
    )
    .expect("replacement should parse");
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement.clone(),
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("rollout plan should be accepted");
    runtime
        .insert_rollout(&plan.pipeline_key, plan.rollout.clone())
        .expect("rollout should register");

    runtime.handle_rollout_worker_panic(
        &plan.pipeline_key,
        &plan.rollout.rollout_id,
        "rollout-g1-p1".to_owned(),
        Box::new("boom"),
    );

    let status = runtime
        .rollout_status_snapshot(&plan.rollout.rollout_id)
        .expect("rollout should remain queryable");
    assert_eq!(status.state, ApiPipelineRolloutState::Failed);
    assert!(
        status
            .failure_reason
            .as_deref()
            .is_some_and(|message| message.contains("rollout worker panicked: boom"))
    );
    assert!(
        status
            .failure_reason
            .as_deref()
            .is_some_and(|message| !message.contains("backtrace:"))
    );

    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(!state.active_rollouts.contains_key(&plan.pipeline_key));
    drop(state);

    let _next_plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("rollout conflict should be cleared after panic cleanup");
}

/// Scenario: a rollout worker panics after launching an uncommitted candidate
/// generation.
/// Guarantees: panic cleanup requests shutdown for the candidate generation
/// before clearing the active rollout, avoiding active orphan instances.
#[test]
fn rollout_worker_panic_requests_shutdown_for_uncommitted_candidate_generation() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
nodes:
  input:
    type: "urn:test:receiver:example"
    config: null
  output:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: input
    to: output
"#,
    )
    .expect("replacement should parse");
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("rollout plan should be accepted");
    runtime
        .insert_rollout(&plan.pipeline_key, plan.rollout.clone())
        .expect("rollout should register");

    let candidate_key = deployed_key("g1", "p1", 0, plan.target_deployment.baseline_generation);
    let mut candidate_rx = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        0,
        plan.target_deployment.baseline_generation,
        RuntimeInstanceLifecycle::Active,
    );

    runtime.handle_rollout_worker_panic(
        &plan.pipeline_key,
        &plan.rollout.rollout_id,
        "rollout-g1-p1".to_owned(),
        Box::new("boom"),
    );

    assert!(matches!(
        wait_for_shutdown_message(&mut candidate_rx),
        RuntimeControlMsg::Shutdown { reason, .. } if reason == "rollout panic cleanup"
    ));

    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(
        state
            .runtime_instances
            .get(&candidate_key)
            .expect("candidate instance should still be tracked until exit")
            .control_sender
            .is_none(),
        "panic cleanup should release the retained sender after shutdown dispatch"
    );
    assert!(!state.active_rollouts.contains_key(&plan.pipeline_key));
}

/// Scenario: a rollout worker panics after the target generation was already
/// committed as serving.
/// Guarantees: panic cleanup does not shut down the committed generation,
/// which would turn a late bookkeeping panic into runtime outage.
#[test]
fn rollout_worker_panic_does_not_shutdown_committed_target_generation() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
nodes:
  input:
    type: "urn:test:receiver:example"
    config: null
  output:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: input
    to: output
"#,
    )
    .expect("replacement should parse");
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("rollout plan should be accepted");
    runtime
        .insert_rollout(&plan.pipeline_key, plan.rollout.clone())
        .expect("rollout should register");
    runtime.commit_pipeline_deployment(&plan).expect("commit");

    let mut candidate_rx = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        0,
        plan.target_deployment.baseline_generation,
        RuntimeInstanceLifecycle::Active,
    );

    runtime.handle_rollout_worker_panic(
        &plan.pipeline_key,
        &plan.rollout.rollout_id,
        "rollout-g1-p1".to_owned(),
        Box::new("boom"),
    );

    assert!(
        candidate_rx.try_recv().is_err(),
        "committed target generation must not receive panic-cleanup shutdown"
    );
}

/// Scenario: a receiver returns a non-panic runtime error before signaling startup readiness.
/// Guarantees: reconciliation fails deterministically with the receiver's original error and does
/// not commit the candidate pipeline.
#[test]
fn receiver_failure_before_readiness_preserves_error() {
    let desired = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime =
        test_runtime_with_factory(&empty_engine_config(), &STARTUP_FAILING_PIPELINE_FACTORY);

    let status = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .expect("reconciliation should report receiver failure");

    assert_eq!(status.state, EngineConfigReconcileState::Failed);
    assert!(
        status
            .failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("simulated receiver bind failure")),
        "unexpected startup reconciliation failure: {:?}",
        status.failure_reason
    );
    assert!(
        !runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .logical_pipelines
            .contains_key(&PipelineKey::new("g1".into(), "p1".into())),
        "failed candidate must not be committed"
    );
    assert_eq!(
        runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_instances,
        0,
        "failed candidate must be rolled back"
    );
}

/// Scenario: a receiver remains in fallible initialization before explicitly signaling ready.
/// Guarantees: reconciliation does not commit or complete until the receiver crosses its
/// startup-readiness boundary.
#[test]
fn reconciliation_waits_for_receiver_readiness_signal() {
    let _delayed_lock = DELAYED_READY_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    reset_delayed_ready_receiver();

    let desired = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime =
        test_runtime_with_factory(&empty_engine_config(), &DELAYED_READY_PIPELINE_FACTORY);
    let _observed_state_runner = ObservedStateRunner::start(&runtime);
    let reconcile_runtime = Arc::clone(&runtime);
    let reconcile = thread::spawn(move || {
        reconcile_runtime
            .reconcile_engine_config(reconcile_request(desired, true))
            .expect("reconciliation should complete")
    });

    let start_deadline = Instant::now() + Duration::from_secs(5);
    while !DELAYED_READY_RECEIVER_STARTED.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < start_deadline,
            "receiver did not enter startup"
        );
        thread::sleep(Duration::from_millis(10));
    }

    thread::sleep(Duration::from_millis(100));
    assert!(
        !reconcile.is_finished(),
        "reconciliation must still be waiting for receiver readiness"
    );
    assert!(
        !runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .logical_pipelines
            .contains_key(&PipelineKey::new("g1".into(), "p1".into())),
        "pipeline must not be committed before receiver readiness"
    );

    DELAYED_READY_RECEIVER_RELEASED.store(true, Ordering::SeqCst);
    let reconcile_status = reconcile
        .join()
        .expect("reconciliation thread should not panic");
    assert!(
        DELAYED_READY_RECEIVER_SIGNALLED.load(Ordering::SeqCst),
        "receiver did not call signal_ready"
    );
    assert_eq!(
        reconcile_status.state,
        EngineConfigReconcileState::Succeeded,
        "unexpected reconciliation result: {:?}",
        reconcile_status.failure_reason
    );

    runtime
        .request_shutdown_all(1)
        .expect("ready pipeline should accept shutdown");
    assert!(runtime.wait_for_global_shutdown_completion());
}

/// Scenario: a rollout waits for a candidate that never reports ready while the
/// engine starts a global shutdown.
/// Guarantees: the wait returns a shutdown error immediately instead of holding
/// the rollout until its readiness deadline.
#[test]
fn wait_for_pipeline_ready_returns_on_global_shutdown() {
    let runtime = test_runtime(&empty_engine_config());
    let deployed_key = deployed_key("g1", "p1", 0, 0);
    let _notifications =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .global_shutdown_requested = true;

    let err = runtime
        .wait_for_pipeline_ready(&deployed_key, Instant::now() + Duration::from_secs(3600))
        .expect_err("shutdown should end the readiness wait");
    assert!(err.contains("engine shutdown requested"), "{err}");
}

/// Scenario: a runtime exits immediately after crossing the startup-readiness boundary.
/// Guarantees: the recorded readiness boundary wins over the later exit so rollout can commit and
/// hand the failure to runtime recovery.
#[test]
fn startup_readiness_marker_wins_over_later_runtime_exit() {
    let runtime = test_runtime(&empty_engine_config());
    let deployed_key = deployed_key("g1", "p1", 0, 0);
    let _notifications = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        0,
        0,
        RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Error(
            RuntimeInstanceError::runtime("failure after ready".to_owned()),
        )),
    );
    runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .runtime_instances
        .get(&deployed_key)
        .expect("runtime instance should be registered")
        .startup_ready
        .store(true, Ordering::Release);

    runtime
        .wait_for_pipeline_ready(&deployed_key, Instant::now())
        .expect("readiness marker should win over a later runtime exit");
}

fn run_create_undesired_instance_scenario(
    scenario: UndesiredInstanceScenario,
) -> Result<(), RolloutExecutionError> {
    let runtime = test_runtime(&empty_pipeline_group_config());
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(1, false), 1, 1);
    assert_eq!(plan.action, RolloutAction::Create);
    let key = deployed_key(
        "g1",
        "p1",
        plan.target_assigned_cores[0],
        plan.target_deployment.baseline_generation,
    );
    let harness = install_undesired_instance(&runtime, &key, scenario, "candidate cleanup");
    let result = runtime.rollback_create_rollout(&plan, &[key], "original failure".to_owned());
    harness.join();
    result
}

fn run_resize_undesired_instance_scenario(
    scenario: UndesiredInstanceScenario,
) -> Result<(), RolloutExecutionError> {
    let config = engine_config_with_pipeline(&rollback_test_pipeline_yaml(1, false));
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _existing =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(2, false), 1, 1);
    assert_eq!(plan.action, RolloutAction::Resize);
    let core_id = plan.resize_start_cores[0];
    let key = deployed_key(
        "g1",
        "p1",
        core_id,
        plan.target_deployment.baseline_generation,
    );
    let harness = install_undesired_instance(&runtime, &key, scenario, "rollback cleanup");
    let result =
        runtime.rollback_resize_rollout(&plan, &[core_id], &[], "original failure".to_owned());
    harness.join();
    result
}

fn run_replace_undesired_instance_scenario(
    scenario: UndesiredInstanceScenario,
) -> Result<(), RolloutExecutionError> {
    let config = engine_config_with_pipeline(&rollback_test_pipeline_yaml(1, false));
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _existing =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(2, true), 1, 1);
    assert_eq!(plan.action, RolloutAction::Replace);
    let core_id = plan.added_assigned_cores[0];
    let key = deployed_key(
        "g1",
        "p1",
        core_id,
        plan.target_deployment.baseline_generation,
    );
    let harness = install_undesired_instance(&runtime, &key, scenario, "rollback cleanup");
    let result = runtime.rollback_replace_rollout(
        &plan,
        &[],
        &[core_id],
        &[],
        "original failure".to_owned(),
    );
    harness.join();
    result
}

/// Scenario: create rollback finds an undesired instance already terminated with an error.
/// Guarantees: confirmed termination satisfies cleanup and preserves the original rollout failure.
#[test]
fn create_rollback_accepts_already_terminal_undesired_instance() {
    assert!(matches!(
        run_create_undesired_instance_scenario(
            UndesiredInstanceScenario::AlreadyExitedWithError
        ),
        Err(RolloutExecutionError::Failed(reason)) if reason == "original failure"
    ));
}

/// Scenario: an undesired create candidate exits with an error after rollback requests shutdown.
/// Guarantees: the confirmed terminal state satisfies cleanup despite the exit error.
#[test]
fn create_rollback_accepts_undesired_instance_error_exit_after_shutdown() {
    assert!(matches!(
        run_create_undesired_instance_scenario(
            UndesiredInstanceScenario::ExitsWithErrorAfterShutdown
        ),
        Err(RolloutExecutionError::Failed(reason)) if reason == "original failure"
    ));
}

/// Scenario: an undesired create candidate remains active through its shutdown completion window.
/// Guarantees: create rollback reports rollback failure because termination was not confirmed.
#[test]
fn create_rollback_fails_when_undesired_instance_remains_active() {
    assert!(matches!(
        run_create_undesired_instance_scenario(UndesiredInstanceScenario::RemainsActive),
        Err(RolloutExecutionError::RollbackFailed(_))
    ));
}

/// Scenario: create rollback cannot confirm the first candidate has stopped while a later
/// candidate is already terminal.
/// Guarantees: rollback keeps going after the failed cleanup, marks that core
/// `rollback_failed` with the cleanup error, still rolls back the later core, and reports
/// `RollbackFailed` carrying both the original failure and the cleanup error. Status is
/// truthful per core: only the failed core is blamed, and the candidate that did not stop
/// remains tracked as an active instance.
#[test]
fn create_rollback_continues_after_cleanup_failure() {
    let runtime = test_runtime(&empty_pipeline_group_config());
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(2, false), 1, 1);
    assert_eq!(plan.action, RolloutAction::Create);
    let first_key = deployed_key(
        "g1",
        "p1",
        plan.target_assigned_cores[0],
        plan.target_deployment.baseline_generation,
    );
    let second_key = deployed_key(
        "g1",
        "p1",
        plan.target_assigned_cores[1],
        plan.target_deployment.baseline_generation,
    );
    let first_harness = install_undesired_instance(
        &runtime,
        &first_key,
        UndesiredInstanceScenario::RemainsActive,
        "candidate cleanup",
    );
    let second_harness = install_undesired_instance(
        &runtime,
        &second_key,
        UndesiredInstanceScenario::AlreadyExitedWithError,
        "candidate cleanup",
    );

    let result = runtime.rollback_create_rollout(
        &plan,
        &[first_key.clone(), second_key.clone()],
        "original failure".to_owned(),
    );
    assert!(matches!(
        &result,
        Err(RolloutExecutionError::RollbackFailed(reason))
            if reason.starts_with("original failure; candidate cleanup failed")
    ));

    let status = runtime
        .rollout_status_snapshot(&plan.rollout.rollout_id)
        .expect("rollback status should remain queryable");
    let first_core = status
        .cores
        .iter()
        .find(|core| core.core_id == first_key.core_id)
        .expect("first core status should exist");
    let second_core = status
        .cores
        .iter()
        .find(|core| core.core_id == second_key.core_id)
        .expect("second core status should exist");
    assert_eq!(first_core.state, "rollback_failed");
    assert!(first_core.detail.is_some());
    assert_eq!(second_core.state, "rolled_back");
    assert!(second_core.detail.is_none());

    // Only the core that failed cleanup is blamed in the rollback failure.
    let Err(RolloutExecutionError::RollbackFailed(reason)) = &result else {
        unreachable!("checked above");
    };
    assert!(reason.contains(&format!("core={}", first_key.core_id)));
    assert!(!reason.contains(&format!("core={}", second_key.core_id)));

    // The candidate that would not stop is still tracked as running; it is not
    // forgotten just because rollback moved on to the next core.
    {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(matches!(
            state
                .runtime_instances
                .get(&first_key)
                .map(|instance| &instance.lifecycle),
            Some(RuntimeInstanceLifecycle::Active)
        ));
        assert!(matches!(
            state
                .runtime_instances
                .get(&second_key)
                .map(|instance| &instance.lifecycle),
            Some(RuntimeInstanceLifecycle::Exited(_))
        ));
        assert_eq!(state.active_instances, 1);
    }

    first_harness.join();
    second_harness.join();
}

/// Scenario: one candidate already accepted shutdown and another exits after a failed stop dispatch during batch cleanup.
/// Guarantees: rollback honors the pending stop and confirmed exits instead of reporting a stale dispatch error.
#[test]
fn create_rollback_waits_for_previously_requested_shutdown() {
    let runtime = test_runtime(&empty_pipeline_group_config());
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(3, false), 1, 1);
    let first = deployed_key("g1", "p1", 0, plan.target_deployment.baseline_generation);
    let second = deployed_key("g1", "p1", 1, plan.target_deployment.baseline_generation);
    let third = deployed_key("g1", "p1", 2, plan.target_deployment.baseline_generation);
    let mut stopped = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        0,
        first.deployment_generation,
        RuntimeInstanceLifecycle::Active,
    );
    runtime
        .request_instance_shutdown(&first, 5, "global shutdown")
        .unwrap();
    assert!(matches!(
        wait_for_shutdown_message(&mut stopped),
        RuntimeControlMsg::Shutdown { .. }
    ));
    let (failing, _) = recording_admin_sender(Some("stop dispatch failed"));
    register_runtime_instance_with_sender(
        &runtime,
        second.clone(),
        failing,
        RuntimeInstanceLifecycle::Active,
    );
    let mut fresh = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        2,
        third.deployment_generation,
        RuntimeInstanceLifecycle::Active,
    );
    let result = thread::scope(|scope| {
        let _exit = scope.spawn(|| {
            // Dispatch to the last candidate proves the earlier stop error
            // was recorded while both earlier candidates were still active.
            assert!(matches!(
                wait_for_shutdown_message(&mut fresh),
                RuntimeControlMsg::Shutdown { .. }
            ));
            runtime.note_instance_exit(second.clone(), RuntimeInstanceExit::Success);
            runtime.note_instance_exit(first.clone(), RuntimeInstanceExit::Success);
            runtime.note_instance_exit(third.clone(), RuntimeInstanceExit::Success);
        });
        runtime.rollback_create_rollout(
            &plan,
            &[first.clone(), second.clone(), third.clone()],
            "original failure".into(),
        )
    });
    assert!(
        matches!(result, Err(RolloutExecutionError::Failed(reason)) if reason == "original failure")
    );
}

/// Scenario: create rollback must clean up two candidates that both ignore shutdown.
/// Guarantees: both candidates are asked to stop with the same drain deadline before
/// rollback waits on either, so stuck candidates share one timeout instead of each adding
/// its own, and both cores are still reported `rollback_failed`.
#[test]
fn create_rollback_stops_all_candidates_under_one_deadline() {
    let runtime = test_runtime(&empty_pipeline_group_config());
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(2, false), 1, 1);
    assert_eq!(plan.action, RolloutAction::Create);
    let keys = plan
        .target_assigned_cores
        .iter()
        .map(|core_id| {
            deployed_key(
                "g1",
                "p1",
                *core_id,
                plan.target_deployment.baseline_generation,
            )
        })
        .collect::<Vec<_>>();
    let harnesses = keys
        .iter()
        .map(|key| {
            install_undesired_instance(
                &runtime,
                key,
                UndesiredInstanceScenario::RemainsActive,
                "candidate cleanup",
            )
        })
        .collect::<Vec<_>>();

    assert!(matches!(
        runtime.rollback_create_rollout(&plan, &keys, "original failure".to_owned()),
        Err(RolloutExecutionError::RollbackFailed(_))
    ));

    let deadlines = harnesses
        .into_iter()
        .map(|harness| {
            let mut receiver = harness
                ._receiver
                .expect("stuck candidate should keep its control receiver");
            match wait_for_shutdown_message(&mut receiver) {
                RuntimeControlMsg::Shutdown { deadline, reason } => {
                    assert_eq!(reason, "candidate cleanup");
                    deadline
                }
                other => panic!("unexpected control message: {other:?}"),
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(deadlines[0], deadlines[1]);

    let status = runtime
        .rollout_status_snapshot(&plan.rollout.rollout_id)
        .expect("rollback status should remain queryable");
    for key in &keys {
        let core = status
            .cores
            .iter()
            .find(|core| core.core_id == key.core_id)
            .expect("core status should exist");
        assert_eq!(core.state, "rollback_failed");
    }
}
/// Guarantees: confirmed termination satisfies cleanup and preserves the original rollout failure.
#[test]
fn resize_rollback_accepts_already_terminal_undesired_instance() {
    assert!(matches!(
        run_resize_undesired_instance_scenario(
            UndesiredInstanceScenario::AlreadyExitedWithError
        ),
        Err(RolloutExecutionError::Failed(reason)) if reason == "original failure"
    ));
}

/// Scenario: an undesired resize candidate exits with an error after rollback requests shutdown.
/// Guarantees: the confirmed terminal state satisfies cleanup despite the exit error.
#[test]
fn resize_rollback_accepts_undesired_instance_error_exit_after_shutdown() {
    assert!(matches!(
        run_resize_undesired_instance_scenario(
            UndesiredInstanceScenario::ExitsWithErrorAfterShutdown
        ),
        Err(RolloutExecutionError::Failed(reason)) if reason == "original failure"
    ));
}

/// Scenario: an undesired resize candidate remains active through its shutdown completion window.
/// Guarantees: resize rollback reports rollback failure because termination was not confirmed.
#[test]
fn resize_rollback_fails_when_undesired_instance_remains_active() {
    assert!(matches!(
        run_resize_undesired_instance_scenario(UndesiredInstanceScenario::RemainsActive),
        Err(RolloutExecutionError::RollbackFailed(_))
    ));
}

/// Scenario: replace rollback finds an undesired instance already terminated with an error.
/// Guarantees: confirmed termination satisfies cleanup and preserves the original rollout failure.
#[test]
fn replace_rollback_accepts_already_terminal_undesired_instance() {
    assert!(matches!(
        run_replace_undesired_instance_scenario(
            UndesiredInstanceScenario::AlreadyExitedWithError
        ),
        Err(RolloutExecutionError::Failed(reason)) if reason == "original failure"
    ));
}

/// Scenario: an undesired replace candidate exits with an error after rollback requests shutdown.
/// Guarantees: the confirmed terminal state satisfies cleanup despite the exit error.
#[test]
fn replace_rollback_accepts_undesired_instance_error_exit_after_shutdown() {
    assert!(matches!(
        run_replace_undesired_instance_scenario(
            UndesiredInstanceScenario::ExitsWithErrorAfterShutdown
        ),
        Err(RolloutExecutionError::Failed(reason)) if reason == "original failure"
    ));
}

/// Scenario: an undesired replace candidate remains active through its shutdown completion window.
/// Guarantees: replace rollback reports rollback failure because termination was not confirmed.
#[test]
fn replace_rollback_fails_when_undesired_instance_remains_active() {
    assert!(matches!(
        run_replace_undesired_instance_scenario(UndesiredInstanceScenario::RemainsActive),
        Err(RolloutExecutionError::RollbackFailed(_))
    ));
}

/// Scenario: an added core misses the rollback drain deadline and exits later.
/// Guarantees: it never counts against committed readiness, and a delayed drain
/// notification cannot recreate its status after the exited core is removed.
#[test]
fn replace_rollback_does_not_count_draining_added_core_as_serving() {
    assert_rollback_compacts_late_exit(RuntimeInstanceExit::Success);
}

/// Scenario: a retired rollback candidate reports a runtime error after its drain deadline.
/// Guarantees: delivering the error after compaction does not recreate a pending instance.
#[test]
fn replace_rollback_compacts_draining_added_core_on_error_exit() {
    assert_rollback_compacts_late_exit(RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(
        "drain failed".to_owned(),
    )));
}

fn assert_rollback_compacts_late_exit(exit: RuntimeInstanceExit) {
    let config = engine_config_with_pipeline(&rollback_test_pipeline_yaml(1, false));
    let runtime = test_runtime(&config);
    let runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let _existing =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(2, true), 1, 1);
    assert_eq!(plan.action, RolloutAction::Replace);
    let core_id = plan.added_assigned_cores[0];
    let target_generation = plan.target_deployment.baseline_generation;
    let key = deployed_key("g1", "p1", core_id, target_generation);
    let harness = install_undesired_instance(
        &runtime,
        &key,
        UndesiredInstanceScenario::RemainsActive,
        "rollback cleanup",
    );
    report_ready(&runtime, deployed_key("g1", "p1", 0, 0));
    for event in [
        EngineEvent::admitted(key.clone(), None),
        EngineEvent::shutdown_requested(key.clone(), None),
        EngineEvent::ready(key.clone(), None),
    ] {
        runtime.engine_event_reporter.report(event);
    }
    drop(runner);
    let result = runtime.rollback_replace_rollout(
        &plan,
        &[],
        &[core_id],
        &[],
        "original failure".to_owned(),
    );
    harness.join();

    assert!(matches!(
        result,
        Err(RolloutExecutionError::RollbackFailed(_))
    ));
    runtime.finish_rollout(&plan.pipeline_key, &plan.rollout.rollout_id);
    let status = runtime
        .observed_state_handle
        .pipeline_status(&plan.pipeline_key)
        .expect("pipeline status should remain available");
    let draining = status.instance_status(core_id, target_generation).unwrap();
    assert_eq!(draining.phase(), PipelinePhase::Draining);
    assert_eq!(draining.ready_condition().status, ConditionStatus::False);
    assert_eq!(status.total_cores(), 1);
    assert!(status.readiness());
    for event in [
        EngineEvent::ingress_drain_started(key.clone(), None),
        EngineEvent::receivers_drained(key.clone(), None),
        EngineEvent::downstream_shutdown_started(key.clone(), None),
    ] {
        runtime.engine_event_reporter.report(event);
    }
    runtime.note_instance_exit(key, exit);
    // Deliver the drain milestones and completion after exit compacts the instance.
    drop(ObservedStateRunner::start(&runtime));
    let status = runtime
        .observed_state_handle
        .pipeline_status(&plan.pipeline_key)
        .unwrap();
    assert!(status.instance_status(core_id, target_generation).is_none());
    assert_eq!(status.total_cores(), 1);
    assert!(status.readiness());
}

/// Scenario: a common-core candidate fails before cutover and cannot be stopped.
/// Guarantees: rollback keeps the healthy incumbent selected for readiness, and
/// finishing the rollout retains both active instances for diagnostics.
#[test]
fn replace_rollback_preserves_incumbent_when_unready_candidate_cleanup_fails() {
    let config = engine_config_with_pipeline(&rollback_test_pipeline_yaml(1, false));
    let runtime = test_runtime(&config);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let _incumbent =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(1, true), 1, 1);
    let target_generation = plan.target_deployment.baseline_generation;
    let key = deployed_key("g1", "p1", 0, target_generation);
    let harness = install_undesired_instance(
        &runtime,
        &key,
        UndesiredInstanceScenario::RemainsActive,
        "rollback cleanup",
    );
    report_ready(&runtime, deployed_key("g1", "p1", 0, 0));
    runtime
        .engine_event_reporter
        .report(EngineEvent::admitted(key, None));
    let _ = wait_for_observed_status(&runtime, &plan.pipeline_key, |status| {
        status.per_instance().len() == 2 && status.readiness()
    });

    let result = runtime.rollback_replace_rollout(&plan, &[], &[0], &[], "not ready".to_owned());
    harness.join();
    assert!(matches!(
        result,
        Err(RolloutExecutionError::RollbackFailed(_))
    ));
    runtime.finish_rollout(&plan.pipeline_key, &plan.rollout.rollout_id);

    let status = runtime
        .observed_state_handle
        .pipeline_status(&plan.pipeline_key)
        .expect("pipeline status should remain available");
    assert_ne!(
        status.serving_generations().get(&0),
        Some(&target_generation)
    );
    assert!(status.instance_status(0, 0).is_some());
    assert!(status.instance_status(0, target_generation).is_some());
    assert_eq!(status.total_cores(), 1);
    assert!(
        status.readiness(),
        "unready overlap must not replace the incumbent"
    );
}

/// Scenario: replace rollback restores the predecessor but its candidate cannot
/// be stopped.
/// Guarantees: finishing the rollout keeps both generations visible while the
/// restored predecessor, not the stuck candidate, determines readiness.
#[test]
fn replace_rollback_retains_stuck_candidate_after_restoring_predecessor() {
    let config = engine_config_with_pipeline(&rollback_test_pipeline_yaml(1, false));
    let runtime = test_runtime_with_factory(&config, &RECOVERY_TEST_PIPELINE_FACTORY);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let _incumbent =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(1, true), 1, 1);
    runtime.note_instance_exit(deployed_key("g1", "p1", 0, 0), RuntimeInstanceExit::Success);
    let target_generation = plan.target_deployment.baseline_generation;
    let key = deployed_key("g1", "p1", 0, target_generation);
    let harness = install_undesired_instance(
        &runtime,
        &key,
        UndesiredInstanceScenario::RemainsActive,
        "rollback drain",
    );
    runtime
        .engine_event_reporter
        .report(EngineEvent::admitted(key.clone(), None));

    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let result =
            runtime.rollback_replace_rollout(&plan, &[0], &[], &[], "original failure".to_owned());
        runtime.finish_rollout(&plan.pipeline_key, &plan.rollout.rollout_id);
        let status =
            wait_for_observed_status(&runtime, &plan.pipeline_key, PipelineStatus::readiness);
        (result, status)
    }));

    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
    harness.join();
    shut_down_test_instances(&runtime);
    let (result, status) = outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic));

    assert!(matches!(
        result,
        Err(RolloutExecutionError::RollbackFailed(_))
    ));
    assert!(status.instance_status(0, 0).is_some());
    assert!(status.instance_status(0, target_generation).is_some());
    assert_ne!(
        status.serving_generations().get(&0),
        Some(&target_generation)
    );
    assert_eq!(status.total_cores(), 1);
    assert!(status.readiness());
}

/// Scenario: replace rollback restores two switched cores, and the previous
/// instance relaunched on the first core never becomes ready.
/// Guarantees: rollback does not relaunch the previous instance on the next
/// core, so an unresolved overlap stays limited to one core; the skipped core
/// is reported `rollback_failed` with the reason.
#[test]
fn replace_rollback_stops_restoring_after_unresolved_overlap() {
    check_replace_restore_after_readiness_failure(RestoreFailure::Stuck);
}

/// Scenario: the predecessor exits before readiness while restoring switched cores.
/// Guarantees: confirmed exit does not block the restore attempt on the next core.
#[test]
fn replace_rollback_continues_after_confirmed_predecessor_exit() {
    check_replace_restore_after_readiness_failure(RestoreFailure::Exited);
}

/// Scenario: the predecessor misses readiness but terminates in response to rollback's stop request.
/// Guarantees: rollback keeps the candidate serving and attempts the next core after confirming the exit.
#[test]
fn replace_rollback_continues_after_unready_predecessor_drains() {
    check_replace_restore_after_readiness_failure(RestoreFailure::Drains);
}

#[derive(Clone, Copy)]
enum RestoreFailure {
    Exited,
    Drains,
    Stuck,
}

// Only the stuck test config requests this gate. Holding construction prevents
// the runtime from processing even a forced stop until the test releases it.
static STUCK_PREDECESSOR_GATE: Mutex<Option<std::sync::mpsc::Receiver<()>>> = Mutex::new(None);
static RESTORE_TEST_FACTORY: PipelineFactory<()> = PipelineFactory::new(
    &[
        ReceiverFactory {
            name: "urn:test:receiver:example",
            create: |pipeline, node, config, settings, caps| {
                if pipeline.core_id() == 0 {
                    return startup_failing_receiver_create(pipeline, node, config, settings, caps);
                }
                if config.config["hold_construction"] == true {
                    let release = STUCK_PREDECESSOR_GATE.lock().unwrap().take().unwrap();
                    let _ = release.recv_timeout(Duration::from_secs(30));
                }
                Ok(
                    ReceiverWrapper::local(RecoveryTestReceiver, node, config, settings)
                        .with_startup_readiness(),
                )
            },
            work_coordinators: None,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
        },
        ReceiverFactory {
            name: "urn:otel:receiver:internal_telemetry",
            create: recovery_test_receiver_create,
            work_coordinators: None,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
        },
    ],
    TEST_PROCESSOR_FACTORIES,
    RECOVERY_TEST_EXPORTER_FACTORIES,
    &[],
);

fn check_replace_restore_after_readiness_failure(failure: RestoreFailure) {
    let mut yaml = rollback_test_pipeline_yaml(2, false);
    let release = matches!(failure, RestoreFailure::Stuck).then(|| {
        yaml = yaml.replacen("config: null", "config: {hold_construction: true}", 1);
        let (release, gate) = std::sync::mpsc::channel();
        *STUCK_PREDECESSOR_GATE.lock().unwrap() = Some(gate);
        release
    });
    let factory = if matches!(failure, RestoreFailure::Exited) {
        &STARTUP_FAILING_PIPELINE_FACTORY
    } else {
        &RESTORE_TEST_FACTORY
    };
    let config = engine_config_with_pipeline(&yaml);
    let runtime = test_runtime_with_factory(&config, factory);
    register_existing_pipeline(&runtime, &config);
    let _core0 =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let _core1 =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(2, true), 1, 1);
    assert_eq!(plan.action, RolloutAction::Replace);
    let target_generation = plan.target_deployment.baseline_generation;
    let mut candidates = Vec::new();
    {
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for core_id in [0, 1] {
            let removed = state
                .runtime_instances
                .remove(&deployed_key("g1", "p1", core_id, 0));
            assert!(removed.is_some(), "replaced instance should exist");
            state.active_instances -= 1;
        }
    }
    for core_id in [0, 1] {
        candidates.push(register_runtime_instance(
            &runtime,
            "g1",
            "p1",
            core_id,
            target_generation,
            RuntimeInstanceLifecycle::Active,
        ));
    }

    // Switched cores are restored in reverse order, so core 1 goes first.
    let result =
        runtime.rollback_replace_rollout(&plan, &[0, 1], &[], &[], "original failure".to_owned());
    if let Some(release) = release {
        release.send(()).unwrap();
        assert_predecessor_exits_after_pending_stop(&runtime, &deployed_key("g1", "p1", 1, 0));
    }

    assert!(matches!(
        result,
        Err(RolloutExecutionError::RollbackFailed(_))
    ));
    let status = runtime
        .rollout_status_snapshot(&plan.rollout.rollout_id)
        .expect("rollback status should remain queryable");
    let core_status = |core_id: usize| {
        status
            .cores
            .iter()
            .find(|core| core.core_id == core_id)
            .expect("core status should exist")
    };
    assert_eq!(core_status(1).state, "rollback_failed");
    assert!(
        !core_status(1)
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("earlier core still overlaps"))
    );
    assert_eq!(core_status(0).state, "rollback_failed");
    let detail = core_status(0).detail.as_deref().unwrap();
    if matches!(failure, RestoreFailure::Stuck) {
        assert!(detail.contains("earlier core still overlaps"), "{detail}");
        assert!(
            core_status(1)
                .detail
                .as_ref()
                .unwrap()
                .contains("unready predecessor cleanup failed")
        );
    } else {
        assert!(
            detail.contains("simulated receiver bind failure"),
            "{detail}"
        );
        if matches!(failure, RestoreFailure::Drains) {
            assert!(
                runtime
                    .instance_exit(&deployed_key("g1", "p1", 1, 0))
                    .is_some()
            );
        }
    }
}

#[derive(Clone, Copy)]
enum DesiredInstanceScenario {
    FailsAfterReadiness,
    ExitsBeforeReadiness,
    MissesReadinessDeadline,
}

fn desired_instance_factory(scenario: DesiredInstanceScenario) -> &'static PipelineFactory<()> {
    match scenario {
        DesiredInstanceScenario::FailsAfterReadiness => &READY_THEN_FAILING_PIPELINE_FACTORY,
        DesiredInstanceScenario::ExitsBeforeReadiness => &STARTUP_FAILING_PIPELINE_FACTORY,
        DesiredInstanceScenario::MissesReadinessDeadline => &DELAYED_READY_PIPELINE_FACTORY,
    }
}

fn reset_delayed_ready_receiver() {
    DELAYED_READY_RECEIVER_STARTED.store(false, Ordering::SeqCst);
    DELAYED_READY_RECEIVER_RELEASED.store(false, Ordering::SeqCst);
    DELAYED_READY_RECEIVER_SIGNALLED.store(false, Ordering::SeqCst);
}

fn assert_predecessor_exits_after_pending_stop(
    runtime: &ControllerRuntime<()>,
    key: &DeployedPipelineKey,
) {
    let result = runtime.wait_for_instance_exit(key, Instant::now() + Duration::from_secs(5));
    assert!(
        runtime.instance_exit(key).is_some(),
        "unblocked predecessor must exit after rollback requested shutdown: {result:?}"
    );
}

fn release_delayed_ready_receiver(runtime: &Arc<ControllerRuntime<()>>, key: &DeployedPipelineKey) {
    DELAYED_READY_RECEIVER_RELEASED.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !DELAYED_READY_RECEIVER_SIGNALLED.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "delayed rollback receiver did not signal readiness"
        );
        thread::sleep(Duration::from_millis(10));
    }
    runtime
        .shutdown_instance(key, 1, "delayed readiness test cleanup")
        .expect("delayed rollback receiver should shut down during test cleanup");
}

fn run_resize_desired_instance_scenario(
    scenario: DesiredInstanceScenario,
) -> Result<(), RolloutExecutionError> {
    let _delayed_lock =
        matches!(scenario, DesiredInstanceScenario::MissesReadinessDeadline).then(|| {
            DELAYED_READY_TEST_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        });
    if matches!(scenario, DesiredInstanceScenario::MissesReadinessDeadline) {
        reset_delayed_ready_receiver();
    }

    let config = engine_config_with_pipeline(&rollback_test_pipeline_yaml(2, false));
    let runtime = test_runtime_with_factory(&config, desired_instance_factory(scenario));
    register_existing_pipeline(&runtime, &config);
    let _core0 =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let _core1 =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(1, false), 1, 1);
    assert_eq!(plan.action, RolloutAction::Resize);
    let core_id = plan.resize_stop_cores[0];
    {
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = state
            .runtime_instances
            .remove(&deployed_key("g1", "p1", core_id, 0));
        assert!(removed.is_some(), "retired resize instance should exist");
        state.active_instances -= 1;
    }

    let result =
        runtime.rollback_resize_rollout(&plan, &[], &[core_id], "original failure".to_owned());
    if matches!(scenario, DesiredInstanceScenario::MissesReadinessDeadline) {
        release_delayed_ready_receiver(&runtime, &deployed_key("g1", "p1", core_id, 0));
    }
    result
}

fn run_replace_desired_instance_scenario(
    scenario: DesiredInstanceScenario,
) -> Result<(), RolloutExecutionError> {
    let _delayed_lock =
        matches!(scenario, DesiredInstanceScenario::MissesReadinessDeadline).then(|| {
            DELAYED_READY_TEST_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        });
    if matches!(scenario, DesiredInstanceScenario::MissesReadinessDeadline) {
        reset_delayed_ready_receiver();
    }

    let config = engine_config_with_pipeline(&rollback_test_pipeline_yaml(1, false));
    let runtime = test_runtime_with_factory(&config, desired_instance_factory(scenario));
    register_existing_pipeline(&runtime, &config);
    let _old =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(1, true), 1, 1);
    assert_eq!(plan.action, RolloutAction::Replace);
    {
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = state
            .runtime_instances
            .remove(&deployed_key("g1", "p1", 0, 0));
        assert!(removed.is_some(), "replaced instance should exist");
        state.active_instances -= 1;
    }

    let target_key = deployed_key("g1", "p1", 0, plan.target_deployment.baseline_generation);
    let target_rx = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        0,
        plan.target_deployment.baseline_generation,
        RuntimeInstanceLifecycle::Active,
    );
    let target_exit = matches!(scenario, DesiredInstanceScenario::FailsAfterReadiness).then(|| {
        complete_instance_exit_on_shutdown(
            Arc::clone(&runtime),
            target_rx,
            target_key,
            "rollback drain",
        )
    });

    let result =
        runtime.rollback_replace_rollout(&plan, &[0], &[], &[], "original failure".to_owned());
    if let Some(target_exit) = target_exit {
        target_exit
            .join()
            .expect("replacement target exit helper should not panic");
    }
    if matches!(scenario, DesiredInstanceScenario::MissesReadinessDeadline) {
        DELAYED_READY_RECEIVER_RELEASED.store(true, Ordering::SeqCst);
        assert_predecessor_exits_after_pending_stop(&runtime, &deployed_key("g1", "p1", 0, 0));
    }
    result
}

/// Scenario: resize rollback restores a desired instance that fails after signaling readiness.
/// Guarantees: readiness satisfies restoration and the original rollout failure is preserved.
#[test]
fn resize_rollback_accepts_desired_instance_failure_after_readiness() {
    assert!(matches!(
        run_resize_desired_instance_scenario(DesiredInstanceScenario::FailsAfterReadiness),
        Err(RolloutExecutionError::Failed(reason)) if reason == "original failure"
    ));
}

/// Scenario: a desired resize rollback instance exits before signaling readiness.
/// Guarantees: rollback reports rollback failure because restoration never reached readiness.
#[test]
fn resize_rollback_fails_when_desired_instance_exits_before_readiness() {
    assert!(matches!(
        run_resize_desired_instance_scenario(DesiredInstanceScenario::ExitsBeforeReadiness),
        Err(RolloutExecutionError::RollbackFailed(_))
    ));
}

/// Scenario: a desired resize rollback instance remains active without signaling readiness.
/// Guarantees: missing the startup deadline produces rollback failure.
#[test]
fn resize_rollback_fails_when_desired_instance_misses_readiness_deadline() {
    assert!(matches!(
        run_resize_desired_instance_scenario(DesiredInstanceScenario::MissesReadinessDeadline),
        Err(RolloutExecutionError::RollbackFailed(_))
    ));
}

/// Scenario: replace rollback restores a desired instance that fails after signaling readiness.
/// Guarantees: readiness satisfies restoration and the original rollout failure is preserved.
#[test]
fn replace_rollback_accepts_desired_instance_failure_after_readiness() {
    assert!(matches!(
        run_replace_desired_instance_scenario(DesiredInstanceScenario::FailsAfterReadiness),
        Err(RolloutExecutionError::Failed(reason)) if reason == "original failure"
    ));
}

/// Scenario: a desired replace rollback instance exits before signaling readiness.
/// Guarantees: rollback reports rollback failure because restoration never reached readiness.
#[test]
fn replace_rollback_fails_when_desired_instance_exits_before_readiness() {
    assert!(matches!(
        run_replace_desired_instance_scenario(DesiredInstanceScenario::ExitsBeforeReadiness),
        Err(RolloutExecutionError::RollbackFailed(_))
    ));
}

/// Scenario: a desired replace rollback instance remains active without signaling readiness.
/// Guarantees: missing the startup deadline produces rollback failure.
#[test]
fn replace_rollback_fails_when_desired_instance_misses_readiness_deadline() {
    assert!(matches!(
        run_replace_desired_instance_scenario(DesiredInstanceScenario::MissesReadinessDeadline),
        Err(RolloutExecutionError::RollbackFailed(_))
    ));
}

/// Scenario: a create candidate exits before readiness during normal rollout execution.
/// Guarantees: create enters rollback, confirms candidate termination, and preserves the startup
/// failure as the rollout result.
#[test]
fn create_rollout_cleans_undesired_instances_after_candidate_readiness_failure() {
    let runtime = test_runtime_with_factory(
        &empty_pipeline_group_config(),
        &STARTUP_FAILING_PIPELINE_FACTORY,
    );
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(2, false), 1, 1);

    assert!(matches!(
        runtime.run_create_rollout(&plan),
        Err(RolloutExecutionError::Failed(reason))
            if reason.contains("simulated receiver bind failure")
    ));
    assert_eq!(
        runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_instances,
        0
    );
}

/// Scenario: a resize candidate exits before readiness during normal rollout execution.
/// Guarantees: resize enters rollback, confirms candidate termination, and preserves the startup
/// failure as the rollout result.
#[test]
fn resize_rollout_cleans_undesired_instances_after_candidate_readiness_failure() {
    let config = engine_config_with_pipeline(&rollback_test_pipeline_yaml(1, false));
    let runtime = test_runtime_with_factory(&config, &STARTUP_FAILING_PIPELINE_FACTORY);
    register_existing_pipeline(&runtime, &config);
    let _existing =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(2, false), 1, 1);

    assert!(matches!(
        runtime.run_resize_rollout(&plan),
        Err(RolloutExecutionError::Failed(reason))
            if reason.contains("simulated receiver bind failure")
    ));
}

/// Scenario: a replace candidate exits before readiness during normal rollout execution.
/// Guarantees: replace enters rollback, confirms candidate termination, and preserves the startup
/// failure as the rollout result.
#[test]
fn replace_rollout_cleans_undesired_instances_after_candidate_readiness_failure() {
    let config = engine_config_with_pipeline(&rollback_test_pipeline_yaml(1, false));
    let runtime = test_runtime_with_factory(&config, &STARTUP_FAILING_PIPELINE_FACTORY);
    register_existing_pipeline(&runtime, &config);
    let _existing =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(1, true), 1, 1);

    assert!(matches!(
        runtime.run_replace_rollout(&plan),
        Err(RolloutExecutionError::Failed(reason))
            if reason.contains("simulated receiver bind failure")
    ));
}

/// Scenario: create rollback encounters an already-terminal candidate before another candidate
/// that is still running.
/// Guarantees: rollback accepts the terminal error, shuts down the active candidate, marks both
/// cores rolled back, and preserves the original rollout failure.
#[test]
fn create_rollback_cleans_active_candidate_after_already_terminal_candidate() {
    let runtime = test_runtime(&empty_pipeline_group_config());
    let plan = prepare_rollback_test_plan(&runtime, rollback_test_pipeline_config(2, false), 1, 1);
    assert_eq!(plan.action, RolloutAction::Create);
    let terminal_key = deployed_key(
        "g1",
        "p1",
        plan.target_assigned_cores[0],
        plan.target_deployment.baseline_generation,
    );
    let active_key = deployed_key(
        "g1",
        "p1",
        plan.target_assigned_cores[1],
        plan.target_deployment.baseline_generation,
    );
    let _terminal = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        terminal_key.core_id,
        terminal_key.deployment_generation,
        RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Error(
            RuntimeInstanceError::runtime("receiver bind failure".to_owned()),
        )),
    );
    let active_rx = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        active_key.core_id,
        active_key.deployment_generation,
        RuntimeInstanceLifecycle::Active,
    );
    let exit_thread = complete_instance_exit_on_shutdown(
        Arc::clone(&runtime),
        active_rx,
        active_key.clone(),
        "candidate cleanup",
    );

    let result = runtime.rollback_create_rollout(
        &plan,
        &[terminal_key.clone(), active_key.clone()],
        "receiver bind failure".to_owned(),
    );

    assert!(matches!(
        result,
        Err(RolloutExecutionError::Failed(reason)) if reason == "receiver bind failure"
    ));
    exit_thread
        .join()
        .expect("create rollback shutdown helper should join cleanly");
    assert!(matches!(
        runtime.instance_exit(&terminal_key),
        Some(RuntimeInstanceExit::Error(error)) if error.message == "receiver bind failure"
    ));
    assert!(matches!(
        runtime.instance_exit(&active_key),
        Some(RuntimeInstanceExit::Success)
    ));
    let status = runtime
        .rollout_status_snapshot(&plan.rollout.rollout_id)
        .expect("rollback status should remain queryable");
    assert!(
        status.cores.iter().all(|core| core.state == "rolled_back"),
        "both processed candidates should be reported as rolled back"
    );
}

/// Scenario: resize rollback encounters an already-exited candidate before another candidate that
/// is still running.
/// Guarantees: rollback continues cleanup, leaves no candidate running, preserves the previous
/// deployment, and reports the original startup error.
#[test]
fn resize_rollback_cleans_active_candidate_after_already_terminal_candidate() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _existing =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 3
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("replacement should parse");
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("resize rollout plan should be accepted");
    runtime
        .insert_rollout(&plan.pipeline_key, plan.rollout.clone())
        .expect("rollout should register");

    let previous_key = deployed_key("g1", "p1", 0, 0);
    let started_key = deployed_key("g1", "p1", 1, plan.target_deployment.baseline_generation);
    let started_rx = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        1,
        plan.target_deployment.baseline_generation,
        RuntimeInstanceLifecycle::Active,
    );
    let exit_thread = complete_instance_exit_on_shutdown(
        Arc::clone(&runtime),
        started_rx,
        started_key.clone(),
        "rollback cleanup",
    );
    let failed_key = deployed_key("g1", "p1", 2, plan.target_deployment.baseline_generation);
    let _failed = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        2,
        plan.target_deployment.baseline_generation,
        RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Error(
            RuntimeInstanceError::runtime("receiver bind failure".to_owned()),
        )),
    );

    let result =
        runtime.rollback_resize_rollout(&plan, &[1, 2], &[], "receiver bind failure".to_owned());

    assert!(matches!(
        result,
        Err(RolloutExecutionError::Failed(reason)) if reason == "receiver bind failure"
    ));
    exit_thread
        .join()
        .expect("resize rollback shutdown helper should join cleanly");
    assert!(matches!(
        runtime.instance_exit(&started_key),
        Some(RuntimeInstanceExit::Success)
    ));
    assert!(matches!(
        runtime.instance_exit(&failed_key),
        Some(RuntimeInstanceExit::Error(error)) if error.message == "receiver bind failure"
    ));
    assert!(runtime.instance_exit(&previous_key).is_none());
    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(
        state.logical_pipelines[&plan.pipeline_key].baseline_generation,
        0
    );
}

/// Scenario: replace rollback encounters an already-exited candidate before another candidate that
/// is still running.
/// Guarantees: rollback continues cleanup, leaves no candidate running, restores the previous
/// deployment, and reports the original startup error.
#[test]
fn replace_rollback_cleans_active_candidate_after_already_terminal_candidate() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _existing =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 3
nodes:
  input:
    type: "urn:test:receiver:example"
    config: null
  output:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: input
    to: output
"#,
    )
    .expect("replacement should parse");
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            },
        )
        .expect("replace rollout plan should be accepted");
    runtime
        .insert_rollout(&plan.pipeline_key, plan.rollout.clone())
        .expect("rollout should register");

    let previous_key = deployed_key("g1", "p1", 0, 0);
    let added_key = deployed_key("g1", "p1", 1, plan.target_deployment.baseline_generation);
    let added_rx = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        1,
        plan.target_deployment.baseline_generation,
        RuntimeInstanceLifecycle::Active,
    );
    let exit_thread = complete_instance_exit_on_shutdown(
        Arc::clone(&runtime),
        added_rx,
        added_key.clone(),
        "rollback cleanup",
    );
    let failed_key = deployed_key("g1", "p1", 2, plan.target_deployment.baseline_generation);
    let _failed = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        2,
        plan.target_deployment.baseline_generation,
        RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Error(
            RuntimeInstanceError::runtime("receiver bind failure".to_owned()),
        )),
    );

    let result = runtime.rollback_replace_rollout(
        &plan,
        &[],
        &[1, 2],
        &[],
        "receiver bind failure".to_owned(),
    );

    assert!(matches!(
        result,
        Err(RolloutExecutionError::Failed(reason)) if reason == "receiver bind failure"
    ));
    exit_thread
        .join()
        .expect("replace rollback shutdown helper should join cleanly");
    assert!(matches!(
        runtime.instance_exit(&added_key),
        Some(RuntimeInstanceExit::Success)
    ));
    assert!(matches!(
        runtime.instance_exit(&failed_key),
        Some(RuntimeInstanceExit::Error(error)) if error.message == "receiver bind failure"
    ));
    assert!(runtime.instance_exit(&previous_key).is_none());
    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(
        state.logical_pipelines[&plan.pipeline_key].baseline_generation,
        0
    );
}

/// Scenario: a replace rollout starts with one recovered core on generation 1
/// and one sibling on committed generation 0, then fails before switching cores.
/// Guarantees: rollback retains the recovered core's serving override so status
/// and compaction continue to select both pre-rollout runtime instances.
#[test]
fn rollback_replace_rollout_restores_recovered_serving_generation() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let _recovered =
        register_runtime_instance(&runtime, "g1", "p1", 0, 1, RuntimeInstanceLifecycle::Active);
    let _sibling =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    report_ready(&runtime, deployed_key("g1", "p1", 0, 1));
    report_ready(&runtime, deployed_key("g1", "p1", 1, 0));

    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    {
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = state.generation_counters.insert(pipeline_key.clone(), 2);
        let context_bindings = Arc::clone(&state.latest_context_bindings);
        let _ = state.runtime_recoveries.insert(
            (pipeline_key.clone(), 0),
            RuntimeRecoveryState {
                serving_generation: 1,
                rollback_candidate: false,
                context_bindings,
                restart_count: 1,
                ready_since: Some(Instant::now()),
                worker_id: None,
                candidate_generation: None,
                cancel_requested: false,
            },
        );
    }
    runtime
        .observed_state_store
        .set_pipeline_serving_generation(pipeline_key.clone(), 0, 1);
    let _ = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status.total_cores() == 2 && status.running_cores() == 2
    });

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 2
nodes:
  input:
    type: "urn:test:receiver:example"
    config: null
  output:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: input
    to: output
"#,
    )
    .expect("replacement should parse");
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 2,
                drain_timeout_secs: 2,
            },
        )
        .expect("mixed-generation replace rollout should be planned");
    assert_eq!(plan.current_serving_generations.get(&0), Some(&1));
    assert_eq!(plan.current_serving_generations.get(&1), Some(&0));

    let result = runtime.rollback_replace_rollout(&plan, &[], &[], &[], "boom".to_owned());

    assert!(matches!(
        result,
        Err(RolloutExecutionError::Failed(reason)) if reason == "boom"
    ));
    let status = runtime
        .observed_state_handle
        .pipeline_status(&pipeline_key)
        .expect("pipeline status should remain available");
    assert_eq!(status.serving_generations().get(&0), Some(&1));
    assert_eq!(status.total_cores(), 2);
    assert_eq!(status.running_cores(), 2);
    assert!(status.readiness());

    runtime
        .observed_state_store
        .compact_pipeline_instances(&pipeline_key, []);
    let compacted = runtime
        .observed_state_handle
        .pipeline_status(&pipeline_key)
        .expect("compacted pipeline status should remain available");
    assert!(compacted.instance_status(0, 1).is_some());
    assert!(compacted.instance_status(1, 0).is_some());
}

/// Scenario: a shutdown request targets a group id that does not exist in
/// the controller's committed config.
/// Guarantees: per-pipeline shutdown fails fast with `GroupNotFound`
/// instead of creating a shutdown record.
#[test]
fn request_shutdown_pipeline_rejects_missing_group() {
    let config = engine_config_with_pipeline(
        r#"
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);

    let err = runtime
        .request_shutdown_pipeline("missing", "p1", 5)
        .expect_err("missing group should be rejected");

    assert_eq!(err, ControlPlaneError::GroupNotFound);
}

/// Scenario: a shutdown request targets a pipeline id that is not present
/// in an existing group.
/// Guarantees: per-pipeline shutdown rejects the request with
/// `PipelineNotFound` before any runtime instances are touched.
#[test]
fn request_shutdown_pipeline_rejects_missing_pipeline() {
    let config = engine_config_with_pipeline(
        r#"
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);

    let err = runtime
        .request_shutdown_pipeline("g1", "missing", 5)
        .expect_err("missing pipeline should be rejected");

    assert_eq!(err, ControlPlaneError::PipelineNotFound);
}

/// Scenario: a control-plane caller creates a new empty pipeline group after
/// the controller has started with no groups.
/// Guarantees: the group is added to committed live config and can be read
/// back without registering any logical pipelines.
#[test]
fn create_group_adds_empty_group_to_live_config() {
    let config = empty_engine_config();
    let runtime = test_runtime(&config);
    let group = PipelineGroupConfig::new();

    let created = runtime
        .create_group("g1", group.clone())
        .expect("empty group should be created");

    let group_id: PipelineGroupId = "g1".to_string().into();
    assert_eq!(created, group);
    assert_eq!(runtime.group_details_snapshot(&group_id), Some(group));
    let snapshot = runtime.engine_config_snapshot();
    assert!(snapshot.groups.contains_key(&group_id));
    assert!(snapshot.groups[&group_id].pipelines.is_empty());
}

/// Scenario: a control-plane caller attempts to create a group that is already
/// present in committed live config.
/// Guarantees: the runtime rejects the request with a conflict-level error and
/// leaves the existing group unchanged.
#[test]
fn create_group_rejects_duplicate_group() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);

    let err = runtime
        .create_group("g1", PipelineGroupConfig::new())
        .expect_err("duplicate group should be rejected");

    assert_eq!(err, ControlPlaneError::GroupAlreadyExists);
    let group_id: PipelineGroupId = "g1".to_string().into();
    assert!(runtime.group_details_snapshot(&group_id).is_some());
}

/// Scenario: a control-plane caller submits a group-create payload that already
/// contains pipelines.
/// Guarantees: PR1's endpoint boundary stays scoped to empty group creation,
/// leaving pipeline creation to the existing pipeline reconfigure endpoint.
#[test]
fn create_group_rejects_payload_with_pipelines() {
    let config = empty_engine_config();
    let runtime = test_runtime(&config);
    let pipeline = PipelineConfig::from_yaml("g1".into(), "p1".into(), simple_pipeline_yaml())
        .expect("pipeline should parse");
    let mut group = PipelineGroupConfig::new();
    _ = group.pipelines.insert("p1".to_string().into(), pipeline);

    let err = runtime
        .create_group("g1", group)
        .expect_err("non-empty group should be rejected");

    assert!(matches!(
        err,
        ControlPlaneError::InvalidRequest { ref message }
            if message == "pipeline group creation only supports empty groups"
    ));
    let group_id: PipelineGroupId = "g1".to_string().into();
    assert!(runtime.group_details_snapshot(&group_id).is_none());
}

/// Scenario: a control-plane caller deletes a stopped logical pipeline.
/// Guarantees: the pipeline is removed from committed live config and the
/// containing group remains available as an empty group.
#[test]
fn delete_pipeline_removes_stopped_pipeline_from_live_config() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);

    let status = runtime
        .request_delete_pipeline("g1", "p1", 5)
        .expect("stopped pipeline should be deleted");

    assert_eq!(status.state, "succeeded");
    assert!(status.shutdown.is_none());
    let snapshot = runtime.engine_config_snapshot();
    let group_id: PipelineGroupId = "g1".into();
    let pipeline_id: PipelineId = "p1".into();
    assert!(snapshot.groups.contains_key(&group_id));
    assert!(
        !snapshot.groups[&group_id]
            .pipelines
            .contains_key(&pipeline_id)
    );
}

/// Scenario: a pipeline with context declarations is launched and deleted.
/// Guarantees: the runtime receives its policy. Deletion installs bindings with the remaining
/// configuration's declarations and releases the old ones.
#[test]
fn delete_pipeline_recompiles_context_bindings_without_removed_declarations() {
    let _capture_guard = CONTEXT_BINDINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    reset_context_bindings_test_capture();
    let config = engine_config_with_pipeline(
        r#"
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config:
              produces: X-Tenant
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
        "#,
    );
    let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    let _runner = ObservedStateRunner::start(&runtime);
    let initial_bindings = {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(&state.latest_context_bindings)
    };
    let resolved = config
        .resolve()
        .pipelines
        .into_iter()
        .find(|pipeline| {
            pipeline.role == ResolvedPipelineRole::Regular
                && pipeline.pipeline_group_id.as_ref() == "g1"
                && pipeline.pipeline_id.as_ref() == "p1"
        })
        .expect("resolved pipeline should exist");
    let placement = runtime
        .pipeline_placement_for_resolved(&resolved)
        .expect("resolved pipeline placement should exist");
    register_committed_pipeline(&runtime, resolved.clone(), placement, 0);
    let deployment = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .logical_pipelines
        .get(&PipelineKey::new("g1".into(), "p1".into()))
        .cloned()
        .expect("committed deployment should exist");
    let core_id = deployment
        .placement
        .cores
        .first()
        .expect("pipeline should have a core")
        .core_id
        .id;
    let _deployed_key = runtime
        .launch_regular_pipeline_instance(&deployment, core_id, 0)
        .expect("pipeline should launch");
    drop(deployment);
    let installed_bindings = wait_for_context_bindings_test_capture();
    assert!(Arc::ptr_eq(
        &initial_bindings,
        &installed_bindings
            .upgrade()
            .expect("installed policy should be live")
    ));
    drop(initial_bindings);

    let status = runtime
        .request_delete_pipeline("g1", "p1", 5)
        .expect("stopped pipeline should be deleted");
    assert_eq!(status.state, "succeeded");

    let (committed_config, committed_policy) = {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            state.live_config.clone(),
            Arc::clone(&state.latest_context_bindings),
        )
    };
    let expected_bindings = CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY
        .compile_initial_context(&committed_config.resolve())
        .expect("post-delete policy should compile")
        .bindings;

    assert!(committed_policy.declarations_eq(&expected_bindings));
    assert!(
        installed_bindings.upgrade().is_none(),
        "deleted pipeline policy should be released"
    );
}

/// Scenario: deleting a pipeline recompiles declarations for a remaining pipeline.
/// Guarantees: declaration callbacks run without holding the controller state lock.
#[test]
fn delete_pipeline_compiles_context_bindings_outside_controller_lock() {
    let _capture_guard = CONTEXT_BINDINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      delete:
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config:
              produces: delete-marker
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
      remain:
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config:
              produces: remain-marker
              probe_controller_lock: true
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("engine config should parse");
    let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    CONTEXT_BINDINGS_TEST_DECLARATION_CALLS.store(0, Ordering::Relaxed);
    *CONTEXT_BINDINGS_TEST_RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::downgrade(&runtime));

    let status = runtime
        .request_delete_pipeline("g1", "delete", 5)
        .expect("deletion should compile declarations without the state lock");

    *CONTEXT_BINDINGS_TEST_RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    assert_eq!(status.state, "succeeded");
    assert_eq!(
        CONTEXT_BINDINGS_TEST_DECLARATION_CALLS.load(Ordering::Relaxed),
        1
    );
}

/// Scenario: reconfiguration changes a deployed pipeline's context declaration.
/// Guarantees: changed declarations do not force an engine restart when the engine's
/// original-name retention already satisfies the candidate.
#[test]
fn reconfigure_accepts_context_declaration_changes_to_target_pipeline() {
    let config = engine_config_with_pipeline(
        r#"
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config:
              produces: X-Tenant
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
        "#,
    );
    let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    register_existing_pipeline(&runtime, &config);

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "p1".into(),
        r#"
nodes:
  receiver:
    type: "urn:test:receiver:context-bindings"
    config:
      produces: X-Account
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("replacement should parse");
    let _ = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 5,
                drain_timeout_secs: 5,
            },
        )
        .expect("target pipeline context declaration changes should be accepted");
}

/// Scenario: reconfiguration adds a second receiver with a context declaration, and a
/// separate deployment with two declaring receivers removes one of them.
/// Guarantees: adding or removing nodes with context declarations is planned as a live
/// update rather than rejected with a restart requirement.
#[test]
fn reconfigure_accepts_adding_and_removing_context_declaring_nodes() {
    let one_receiver = r#"
nodes:
  receiver:
    type: "urn:test:receiver:context-bindings"
    config:
      produces: X-Tenant
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#;
    let two_receivers = r#"
nodes:
  receiver:
    type: "urn:test:receiver:context-bindings"
    config:
      produces: X-Tenant
  second:
    type: "urn:test:receiver:context-bindings"
    config:
      produces: X-Account
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
  - from: second
    to: exporter
"#;
    for (installed, replacement) in [(one_receiver, two_receivers), (two_receivers, one_receiver)] {
        let config = engine_config_with_pipeline(&installed.replace('\n', "\n        "));
        let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
        register_existing_pipeline(&runtime, &config);
        let _ = runtime
            .prepare_rollout_plan(
                "g1",
                "p1",
                &ReconfigureRequest {
                    pipeline: PipelineConfig::from_yaml("g1".into(), "p1".into(), replacement)
                        .expect("replacement should parse"),
                    step_timeout_secs: 5,
                    drain_timeout_secs: 5,
                },
            )
            .expect("adding or removing a context-declaring node should be accepted");
    }
}

/// Scenario: reconfiguration keeps the same consumed entry but changes its read take from
/// `Exists` to `All`, as when validation switches from a key check to a key-value check.
/// Guarantees: both the unchanged and the changed take are accepted as live updates, since
/// capture retains all values and the change needs no additional captured information.
#[test]
fn reconfigure_accepts_context_read_take_changes_to_target_pipeline() {
    let pipeline_yaml = |all: bool| {
        format!(
            r#"
nodes:
  receiver:
    type: "urn:test:receiver:context-bindings"
    config:
      produces: X-Tenant
  exporter:
    type: "urn:test:exporter:context-reads"
    config:
      consumes: X-Tenant
      all: {all}
connections:
  - from: receiver
    to: exporter
"#
        )
    };
    let config = engine_config_with_pipeline(&pipeline_yaml(false).replace('\n', "\n        "));
    let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    register_existing_pipeline(&runtime, &config);
    let request = |all: bool| ReconfigureRequest {
        pipeline: PipelineConfig::from_yaml("g1".into(), "p1".into(), &pipeline_yaml(all))
            .expect("replacement should parse"),
        step_timeout_secs: 5,
        drain_timeout_secs: 5,
    };

    for all in [false, true] {
        let _ = runtime
            .prepare_rollout_plan("g1", "p1", &request(all))
            .expect("a context read take change should be accepted");
    }
}

/// Scenario: one pipeline starts requiring original names that the engine currently discards.
/// Guarantees: the live update is rejected because the engine-wide representation is immutable.
#[test]
fn reconfigure_rejects_context_bindings_changes_to_other_pipelines() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      capture:
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            header_capture:
              headers:
                - match_names: ["x-tenant-id"]
                  store_as: tenant
            config: {}
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
      propagate:
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config:
              produces: source-marker
          exporter:
            type: "urn:test:exporter:example"
            header_propagation:
              default:
                selector:
                  type: all_captured
                name: stored_name
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("engine config should parse");
    let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    register_pipeline(&runtime, &config, "g1", "capture");
    register_pipeline(&runtime, &config, "g1", "propagate");

    let replacement = PipelineConfig::from_yaml(
        "g1".into(),
        "propagate".into(),
        r#"
nodes:
  receiver:
    type: "urn:test:receiver:context-bindings"
    config:
      produces: source-marker
  exporter:
    type: "urn:test:exporter:example"
    header_propagation:
      default:
        selector:
          type: all_captured
        name: preserve
    config: null
connections:
  - from: receiver
    to: exporter
"#,
    )
    .expect("replacement should parse");

    let error = runtime
        .prepare_rollout_plan(
            "g1",
            "propagate",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 5,
                drain_timeout_secs: 5,
            },
        )
        .expect_err("cross-pipeline context binding changes should be rejected");

    match error {
        ControlPlaneError::InvalidRequest { message } => {
            assert!(
                message.contains("original transport-header names"),
                "{message}"
            );
            assert!(message.contains("restart the engine"), "{message}");
        }
        other => panic!("expected invalid request, got {other:?}"),
    }
}

/// Scenario: deleting the last original-name consumer leaves a capture pipeline deployed.
/// Guarantees: deletion succeeds and the remaining generation keeps preserving original names.
#[test]
fn delete_preserves_installed_context_runtime_requirements() {
    use otel_arrow_dfe_engine::pdata_context::{Arrival, ArrivalHeaders};
    use otel_arrow_dfe_engine::testing::context::captured_headers;

    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      capture:
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            header_capture:
              headers:
                - match_names: ["x-tenant-id"]
                  store_as: tenant
            config: {}
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
      propagate:
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config:
              produces: source-marker
          exporter:
            type: "urn:test:exporter:example"
            header_propagation:
              default:
                selector:
                  type: all_captured
                name: preserve
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("engine config should parse");
    let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    register_pipeline(&runtime, &config, "g1", "capture");
    register_pipeline(&runtime, &config, "g1", "propagate");
    let initial_bindings = {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(&state.latest_context_bindings)
    };

    let status = runtime
        .request_delete_pipeline("g1", "propagate", 5)
        .expect("removing an original-name consumer should remain compatible");

    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(status.state, "succeeded");
    assert!(
        !state.live_config.groups[&PipelineGroupId::from("g1")]
            .pipelines
            .contains_key(&PipelineId::from("propagate"))
    );
    let unpinned_bindings = CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY
        .compile_initial_context(&state.live_config.resolve())
        .expect("remaining config should compile without installed requirements")
        .bindings;
    for (bindings, original_name) in [
        (&initial_bindings, Some("X-Tenant-Id")),
        (&state.latest_context_bindings, Some("X-Tenant-Id")),
        (&unpinned_bindings, None),
    ] {
        let (metadata, _) = bindings
            .node_bindings(
                &PipelineKey::new("g1".into(), "capture".into()),
                &"receiver".into(),
            )
            .expect("capture receiver bindings")
            .arrival()
            .expect("arrival binding")
            .form(Arrival {
                headers: ArrivalHeaders::Pairs(&[("X-Tenant-Id", b"acme")]),
                identity: None,
                peer: None,
            })
            .expect("arrival forms");
        let headers = captured_headers(&metadata).expect("captured headers");
        let header = headers.get(0).expect("captured tenant");
        assert_eq!(header.value.original_name, original_name);
    }
}

/// Scenario: a new pipeline requires an original name already preserved by the engine.
/// Guarantees: the compatible pipeline is accepted without changing deployed bindings.
#[test]
fn reconfigure_accepts_supported_context_runtime_requirements() {
    let config = engine_config_with_pipeline(
        r#"
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config:
              produces: source-marker
          exporter:
            type: "urn:test:exporter:example"
            header_propagation:
              default:
                selector:
                  type: named
                  named: [x-tenant]
                name: preserve
            config: null
        connections:
          - from: receiver
            to: exporter
        "#,
    );
    let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    register_existing_pipeline(&runtime, &config);
    let pipeline =
        config.groups[&PipelineGroupId::from("g1")].pipelines[&PipelineId::from("p1")].clone();

    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p2",
            &ReconfigureRequest {
                pipeline,
                step_timeout_secs: 5,
                drain_timeout_secs: 5,
            },
        )
        .expect("installed original-name requirements should support the new pipeline");

    assert_eq!(plan.action, RolloutAction::Create);
}

/// Scenario: recovery restarts a failed pipeline generation.
/// Guarantees: recovery reuses that generation's binding snapshot.
#[test]
fn runtime_recovery_reuses_context_bindings_snapshot() {
    let _capture_guard = CONTEXT_BINDINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    reset_context_bindings_test_capture();
    let config = engine_config_with_pipeline(
        r#"
        policies:
          runtime_recovery:
            max_restarts: 1
            initial_backoff: 1ms
            max_backoff: 1ms
            startup_timeout: 2s
            reset_after: 1m
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config:
              produces: X-Tenant
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
        "#,
    );
    let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let expected_bindings = {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(&state.latest_context_bindings)
    };
    let _runtime_control =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    report_ready(&runtime, deployed_key("g1", "p1", 0, 0));

    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("boom".to_owned())),
    );

    let recovered_bindings = wait_for_context_bindings_test_capture()
        .upgrade()
        .expect("recovered policy should remain installed");
    assert!(Arc::ptr_eq(&expected_bindings, &recovered_bindings));

    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    let _ = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status
            .instance_status(0, 1)
            .is_some_and(|instance| matches!(instance.phase(), PipelinePhase::Running))
    });
    runtime
        .request_instance_shutdown(
            &deployed_key("g1", "p1", 0, 1),
            2,
            "context binding recovery test cleanup",
        )
        .expect("recovered runtime should accept shutdown");
}

/// Scenario: a control-plane caller deletes a pipeline that cannot be found.
/// Guarantees: missing groups and missing pipelines map to distinct typed
/// errors before any live state is changed.
#[test]
fn delete_pipeline_rejects_missing_targets() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);

    let missing_group = runtime
        .request_delete_pipeline("missing", "p1", 5)
        .expect_err("missing group should be rejected");
    assert_eq!(missing_group, ControlPlaneError::GroupNotFound);

    let missing_pipeline = runtime
        .request_delete_pipeline("g1", "missing", 5)
        .expect_err("missing pipeline should be rejected");
    assert_eq!(missing_pipeline, ControlPlaneError::PipelineNotFound);

    let snapshot = runtime.engine_config_snapshot();
    assert!(
        snapshot.groups[&PipelineGroupId::from("g1")]
            .pipelines
            .contains_key(&PipelineId::from("p1"))
    );
}

/// Scenario: a control-plane caller deletes a pipeline while a shutdown is
/// already active for the same logical pipeline.
/// Guarantees: delete rejects with the same conflict boundary as rollout and
/// shutdown planning.
#[test]
fn delete_pipeline_rejects_active_operation_conflict() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let plan = runtime
        .prepare_shutdown_plan("g1", "p1", 5)
        .expect("shutdown plan should be accepted");
    runtime
        .insert_shutdown(&plan.pipeline_key, plan.shutdown)
        .expect("shutdown should register");

    let err = runtime
        .request_delete_pipeline("g1", "p1", 5)
        .expect_err("active shutdown should block delete");

    assert_eq!(err, ControlPlaneError::RolloutConflict);
}

/// Scenario: deletion drains an active pipeline before removing it.
/// Guarantees: the nested engine-owned shutdown status has no external initiator.
#[test]
fn delete_pipeline_shutdown_has_no_external_initiator() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let mut notifications =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let delete_runtime = Arc::clone(&runtime);
    let delete = thread::spawn(move || delete_runtime.request_delete_pipeline("g1", "p1", 5));

    assert!(matches!(
        wait_for_shutdown_message(&mut notifications),
        RuntimeControlMsg::Shutdown { .. }
    ));
    runtime.note_instance_exit(
        DeployedPipelineKey {
            pipeline_group_id: "g1".into(),
            pipeline_id: "p1".into(),
            core_id: 0,
            deployment_generation: 0,
        },
        RuntimeInstanceExit::Success,
    );

    let status = delete
        .join()
        .expect("delete worker should not panic")
        .expect("pipeline should be deleted");
    assert_eq!(status.state, "succeeded");
    assert_eq!(
        status
            .shutdown
            .expect("active pipeline delete should include shutdown status")
            .initiator,
        None
    );
}

/// Scenario: an engine-scoped lifecycle operation is already active.
/// Guarantees: public config mutation entry points reject instead of
/// interleaving with the active full-engine operation.
#[test]
fn engine_scoped_operation_rejects_public_lifecycle_mutations() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    {
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active_engine_operation = Some("reconcile-42".to_owned());
    }

    let create_err = runtime
        .create_group("g2", PipelineGroupConfig::new())
        .expect_err("active engine operation should block group creation");
    assert_eq!(create_err, ControlPlaneError::RolloutConflict);

    let delete_err = runtime
        .request_delete_pipeline("g1", "p1", 5)
        .expect_err("active engine operation should block pipeline deletion");
    assert_eq!(delete_err, ControlPlaneError::RolloutConflict);

    let rollout_err = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: config.groups[&PipelineGroupId::from("g1")].pipelines
                    [&PipelineId::from("p1")]
                    .clone(),
                step_timeout_secs: 5,
                drain_timeout_secs: 5,
            },
        )
        .expect_err("active engine operation should block rollout planning");
    assert_eq!(rollout_err, ControlPlaneError::RolloutConflict);
}

/// Scenario: a control-plane caller deletes an empty group.
/// Guarantees: the group is removed from committed live config without
/// requiring pipeline shutdown work.
#[test]
fn delete_group_removes_empty_group_from_live_config() {
    let config = empty_engine_config();
    let runtime = test_runtime(&config);
    let _created = runtime
        .create_group("g1", PipelineGroupConfig::new())
        .expect("group should be created");

    let status = runtime
        .request_delete_group("g1", 5)
        .expect("empty group should be deleted");

    assert_eq!(status.state, "succeeded");
    assert!(status.pipelines.is_empty());
    assert!(
        !runtime
            .engine_config_snapshot()
            .groups
            .contains_key(&PipelineGroupId::from("g1"))
    );
}

/// Scenario: a control-plane caller deletes a group containing stopped
/// pipelines.
/// Guarantees: the runtime deletes each pipeline in deterministic order and
/// removes the empty group from committed live config.
#[test]
fn delete_group_removes_stopped_pipelines_and_group() {
    let config = OtelDataflowSpec::from_yaml(&format!(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      p1:
{p1}
      p2:
{p2}
"#,
        p1 = simple_pipeline_yaml(),
        p2 = simple_pipeline_yaml()
    ))
    .expect("config should parse");
    let runtime = test_runtime(&config);

    let status = runtime
        .request_delete_group("g1", 5)
        .expect("group should be deleted");

    assert_eq!(status.state, "succeeded");
    assert_eq!(
        status
            .pipelines
            .iter()
            .map(|pipeline| pipeline.pipeline_id.as_ref().to_owned())
            .collect::<Vec<_>>(),
        vec!["p1".to_owned(), "p2".to_owned()]
    );
    assert!(
        !runtime
            .engine_config_snapshot()
            .groups
            .contains_key(&PipelineGroupId::from("g1"))
    );
}

/// Scenario: a full-config reconciliation request matches the current live
/// pipeline configuration and runtime assignment.
/// Guarantees: reconciliation records a no-op change and leaves committed
/// config intact.
#[test]
fn reconcile_engine_config_reports_noop_for_matching_live_config() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let status = runtime
        .reconcile_engine_config(reconcile_request(config.clone(), true))
        .expect("matching config should reconcile");

    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(status.changes.len(), 1);
    assert_eq!(status.changes[0].action, ConfigChangeAction::Noop);
    assert_eq!(status.changes[0].state, "succeeded");
    assert!(
        runtime
            .engine_config_snapshot()
            .groups
            .contains_key(&PipelineGroupId::from("g1"))
    );
}

/// Scenario: full-config reconciliation adds, edits, and moves an unused context declaration.
/// Guarantees: every declaration-only change is a no-op that preserves the active generation.
#[test]
fn reconcile_engine_config_preserves_generation_for_context_declaration_changes() {
    let config = engine_config_with_context_entries(None, None);
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let first = "{tenant: [{type: transport_header, name: tenant_id}]}";
    let edited = "{tenant: [{type: transport_header, name: customer_id}]}";

    for desired in [
        engine_config_with_context_entries(Some(first), None),
        engine_config_with_context_entries(Some(edited), None),
        engine_config_with_context_entries(None, Some(edited)),
    ] {
        let status = runtime
            .reconcile_engine_config(reconcile_request(desired, true))
            .expect("declaration-only change should reconcile");

        assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
        assert_eq!(status.changes.len(), 1);
        assert_eq!(status.changes[0].action, ConfigChangeAction::Noop);
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
        assert_eq!(
            state.logical_pipelines[&pipeline_key].baseline_generation,
            0
        );
        assert_eq!(state.generation_counters[&pipeline_key], 1);
    }
}

/// Scenario: an operator sets a target directive and later clears it on a running engine.
/// Guarantees: only the log level changes and reset restores the original fallback filter.
#[test]
fn set_log_level_updates_only_the_live_filter_and_resets_to_fallback() {
    let config = empty_pipeline_group_config();
    let (runtime, handle, _) = test_runtime_with_log_filter(&config, &TEST_PIPELINE_FACTORY);
    let fallback = handle.effective_level();
    let level =
        LogLevel::try_from("info,otel.receiver.otlp=debug".to_owned()).expect("valid filter");
    let controller = runtime.control_plane();

    let effective = controller
        .set_log_level(Some(level.clone()))
        .expect("set level");
    assert_eq!(effective, level);
    assert_eq!(handle.effective_level(), level);
    let mut expected = config.clone();
    expected.engine.telemetry.logs.level = Some(level);
    assert_eq!(runtime.engine_config_snapshot(), expected);

    let effective = controller.set_log_level(None).expect("reset level");
    assert_eq!(effective, fallback);
    assert_eq!(handle.effective_level(), fallback);
    assert_eq!(runtime.engine_config_snapshot(), config);
}

/// Scenario: an operator changes the log level while an incompatible engine operation is active.
/// Guarantees: a conflict preserves both the committed config and the effective filter.
#[test]
fn set_log_level_rejects_conflicting_engine_operation() {
    let config = empty_engine_config();
    let (runtime, handle, _) = test_runtime_with_log_filter(&config, &TEST_PIPELINE_FACTORY);
    let before = handle.effective_level();
    let _guard = runtime
        .begin_named_engine_operation("test-reconcile".into())
        .expect("reserve engine");
    let result = runtime.control_plane().set_log_level(Some(
        LogLevel::try_from("debug".to_owned()).expect("valid level"),
    ));

    assert!(matches!(result, Err(ControlPlaneError::RolloutConflict)));
    assert_eq!(handle.effective_level(), before);
    assert_eq!(runtime.engine_config_snapshot(), config);
}

/// Scenario: successful full-config reconciliation changes the configured log level.
/// Guarantees: the shared runtime filter follows warn -> info -> warn without restart.
#[test]
fn reconcile_engine_config_applies_runtime_log_level() {
    let mut config = empty_engine_config();
    config.engine.telemetry.logs.level =
        Some(serde_json::from_value(serde_json::json!("warn")).expect("warn level should parse"));
    let (runtime, log_filter_handle, log_filter) =
        test_runtime_with_log_filter(&config, &TEST_PIPELINE_FACTORY);
    let event_count = Arc::new(AtomicUsize::new(0));
    let dispatch = tracing::Dispatch::new(
        Registry::default()
            .with(log_filter.layer())
            .with(CountingLayer(Arc::clone(&event_count))),
    );
    let emit_info = || otel_info!("test.controller.runtime_filter");

    tracing::dispatcher::with_default(&dispatch, emit_info);
    assert_eq!(event_count.swap(0, Ordering::SeqCst), 0);

    let mut desired = config.clone();
    desired.engine.telemetry.logs.level =
        Some(serde_json::from_value(serde_json::json!("info")).expect("info level should parse"));
    let status = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .expect("info level should reconcile");

    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(log_filter_handle.effective_level().as_str(), "info");
    tracing::dispatcher::with_default(&dispatch, emit_info);
    assert_eq!(event_count.swap(0, Ordering::SeqCst), 1);

    let status = runtime
        .reconcile_engine_config(reconcile_request(config, true))
        .expect("warn level should reconcile");

    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(log_filter_handle.effective_level().as_str(), "warn");
    tracing::dispatcher::with_default(&dispatch, emit_info);
    assert_eq!(event_count.load(Ordering::SeqCst), 0);
}

/// Scenario: an existing shared filter is stricter than an explicit initial engine log level.
/// Guarantees: activation applies the explicit level before pipelines run, and an unchanged
/// reconciliation preserves that effective level.
#[test]
fn initial_config_activation_applies_log_level_before_noop_reconciliation() {
    let mut config = empty_engine_config();
    config.engine.telemetry.logs.level =
        Some(serde_json::from_value(serde_json::json!("info")).expect("info level should parse"));
    let bootstrap_level =
        serde_json::from_value(serde_json::json!("error")).expect("error level should parse");
    let (log_filter, log_filter_handle) = RuntimeLogFilter::new_configured(&bootstrap_level);
    let event_count = Arc::new(AtomicUsize::new(0));
    let dispatch = tracing::Dispatch::new(
        Registry::default()
            .with(log_filter.layer())
            .with(CountingLayer(Arc::clone(&event_count))),
    );
    tracing::dispatcher::with_default(&dispatch, || {
        otel_info!("test.controller.bootstrap_runtime_filter");
    });
    assert_eq!(event_count.swap(0, Ordering::SeqCst), 0);

    let (runtime, log_filter_handle, _log_filter) =
        test_runtime_with_supplied_log_filter_and_topology(
            &config,
            &TEST_PIPELINE_FACTORY,
            NumaTopology::unknown(),
            log_filter,
            log_filter_handle,
        );

    assert_eq!(log_filter_handle.effective_level().as_str(), "info");
    tracing::dispatcher::with_default(&dispatch, || {
        otel_info!("test.controller.activated_runtime_filter");
    });
    assert_eq!(event_count.swap(0, Ordering::SeqCst), 1);

    let status = runtime
        .reconcile_engine_config(reconcile_request(config, true))
        .expect("unchanged config should reconcile");

    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(log_filter_handle.effective_level().as_str(), "info");
    tracing::dispatcher::with_default(&dispatch, || {
        otel_info!("test.controller.reconciled_runtime_filter");
    });
    assert_eq!(event_count.load(Ordering::SeqCst), 1);
}

/// Scenario: a full-config reconciliation request omits a stopped pipeline and
/// its policy-bearing group with `delete_missing` enabled.
/// Guarantees: reconciliation deletes the omitted pipeline and group instead
/// of treating removal of the group's policy declaration as unsupported.
#[test]
fn reconcile_engine_config_deletes_missing_resources_by_default() {
    let config = engine_config_with_group_policy_and_pipeline();
    let runtime = test_runtime(&config);

    let status = runtime
        .reconcile_engine_config(reconcile_request(empty_engine_config(), true))
        .expect("missing resources should be deleted");

    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(
        status
            .changes
            .iter()
            .map(|change| (
                change.pipeline_group_id.as_ref().map(|id| id.as_ref()),
                change.pipeline_id.as_ref().map(|id| id.as_ref()),
                change.action,
                change.state.as_str(),
            ))
            .collect::<Vec<_>>(),
        vec![
            (
                Some("g1"),
                Some("p1"),
                ConfigChangeAction::Delete,
                "succeeded"
            ),
            (Some("g1"), None, ConfigChangeAction::Delete, "succeeded"),
        ]
    );
    assert!(
        !runtime
            .engine_config_snapshot()
            .groups
            .contains_key(&PipelineGroupId::from("g1"))
    );
}

/// Scenario: reconciliation retains one pipeline and omits another pipeline
/// with context declarations while `delete_missing` is enabled.
/// Guarantees: the retained pipeline is a no-op and the omitted pipeline is deleted.
#[test]
fn reconcile_engine_config_deletes_missing_context_pipeline() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    policies:
      resources:
        core_allocation:
          type: core_set
          set:
            - start: 0
              end: 0
    pipelines:
      p1:
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config:
              produces: retained-marker
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
      p2:
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config:
              produces: X-Tenant
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("engine config should parse");
    let mut desired = config.clone();
    _ = desired
        .groups
        .get_mut(&PipelineGroupId::from("g1"))
        .expect("test group should exist")
        .pipelines
        .remove(&PipelineId::from("p2"));
    let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    register_pipeline(&runtime, &config, "g1", "p1");
    register_pipeline(&runtime, &config, "g1", "p2");
    let _p1_runtime =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let status = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .expect("missing context pipeline should be deleted");

    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(
        status
            .changes
            .iter()
            .map(|change| (
                change.pipeline_id.as_ref().map(|id| id.as_ref()),
                change.action,
            ))
            .collect::<Vec<_>>(),
        vec![
            (Some("p1"), ConfigChangeAction::Noop),
            (Some("p2"), ConfigChangeAction::Delete),
        ]
    );
}

/// Scenario: a partial reconciliation requests unchanged pipeline p1 while
/// omitting deployed pipeline p2 with context declarations.
/// Guarantees: `delete_missing=false` plans p1 as a no-op and retains p2.
#[test]
fn reconcile_engine_config_preserves_missing_context_pipeline() {
    let desired_config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_set
              set:
                - start: 0
                  end: 0
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config:
              produces: X-Tenant
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let mut config = desired_config.clone();
    let retained_pipeline =
        config.groups[&PipelineGroupId::from("g1")].pipelines[&PipelineId::from("p1")].clone();
    _ = config
        .groups
        .get_mut(&PipelineGroupId::from("g1"))
        .expect("test group should exist")
        .pipelines
        .insert("p2".into(), retained_pipeline);
    let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    register_existing_pipeline(&runtime, &config);
    register_pipeline(&runtime, &config, "g1", "p2");
    let _p1_runtime =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let _p2_runtime =
        register_runtime_instance(&runtime, "g1", "p2", 0, 0, RuntimeInstanceLifecycle::Active);

    let status = runtime
        .reconcile_engine_config(reconcile_request(desired_config, false))
        .expect("missing resources should be preserved");

    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(status.changes.len(), 1);
    assert_eq!(status.changes[0].action, ConfigChangeAction::Noop);
    let snapshot = runtime.engine_config_snapshot();
    for pipeline_id in ["p1", "p2"] {
        assert!(
            snapshot.groups[&PipelineGroupId::from("g1")]
                .pipelines
                .contains_key(&PipelineId::from(pipeline_id))
        );
    }
}

/// Scenario: Partial reconciliation adds and then clears root and group codec definitions while omitting an existing pipeline.
/// Guarantees: Codec scopes follow the desired config, unused definitions do not restart pipelines, and omitted pipelines remain present.
#[test]
fn reconcile_engine_config_preserves_codec_scopes_and_missing_pipelines() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    let root = serde_yaml::from_str(
        "configurations: {checked: {implementation: otel.otlp, decode: {validation: strict}}}",
    )
    .unwrap();
    let group =
        serde_yaml::from_str("configurations: {ordinary: {implementation: otel.otlp}}").unwrap();
    for (root, group) in [(Some(root), Some(group)), (None, None)] {
        let mut desired = config.clone();
        desired.codecs = root;
        let desired_group = desired
            .groups
            .get_mut(&PipelineGroupId::from("g1"))
            .unwrap();
        desired_group.codecs = group;
        desired_group.pipelines.clear();
        let status = runtime
            .reconcile_engine_config(reconcile_request(desired.clone(), false))
            .expect("partial codec updates must preserve missing pipelines");
        assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
        assert!(
            status
                .changes
                .iter()
                .all(|change| change.action == ConfigChangeAction::Noop)
        );
        let snapshot = runtime.engine_config_snapshot();
        assert_eq!(snapshot.codecs, desired.codecs);
        assert_eq!(
            snapshot.groups[&PipelineGroupId::from("g1")].codecs,
            desired.groups[&PipelineGroupId::from("g1")].codecs,
        );
        assert!(
            snapshot.groups[&PipelineGroupId::from("g1")]
                .pipelines
                .contains_key(&PipelineId::from("p1"))
        );
    }
}

/// Scenario: A partial no-op update adds an invalid unused codec definition at root or group scope.
/// Guarantees: Preflight rejects unknown implementations and invalid options without committing configuration or exposing option values.
#[test]
fn reconcile_rejects_invalid_unused_codecs_before_noop() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    for scope in ["root", "group"] {
        for declaration in [
            "configurations: {unused: {implementation: unknown.codec}}",
            "configurations: {unused: {implementation: otel.otlp, options: {unknown: SECRET_VALUE}}}",
            "bindings: {otlp-bytes: {implementation: unknown.codec}}",
            "bindings: {otlp-bytes: {options: {unknown: SECRET_VALUE}}}",
        ] {
            let codecs = serde_yaml::from_str(declaration).unwrap();
            let mut desired = config.clone();
            let group = desired
                .groups
                .get_mut(&PipelineGroupId::from("g1"))
                .unwrap();
            group.pipelines.clear();
            if scope == "root" {
                desired.codecs = Some(codecs);
            } else {
                group.codecs = Some(codecs);
            }
            let error = runtime
                .reconcile_engine_config(reconcile_request(desired, false))
                .expect_err("invalid unused definitions must fail before a no-op commit");
            assert!(
                matches!(error, ControlPlaneError::InvalidRequest { ref message }
                if !message.contains("SECRET_VALUE"))
            );
            assert_eq!(runtime.engine_config_snapshot(), config);
        }
    }
}

/// Scenario: An empty group declares invalid or inherited valid codec settings at startup and through admin APIs.
/// Guarantees: Invalid unused declarations fail before commit without leaking option values; valid root references remain usable.
#[test]
fn empty_group_codec_validation_precedes_startup_and_live_commit() {
    let mut base = empty_engine_config();
    base.codecs = Some(
        serde_yaml::from_str("configurations: {ordinary: {implementation: otel.otlp}}").unwrap(),
    );
    let reconcile_runtime = test_runtime(&base);
    let create_runtime = test_runtime(&base);
    for declaration in [
        "configurations: {unused: {implementation: unknown.codec}}",
        "configurations: {unused: {implementation: otel.otlp, options: {unknown: SECRET_VALUE}}}",
        "bindings: {unknown-encoding: {}}",
        "bindings: {otlp-bytes: {implementation: unknown.codec}}",
        "bindings: {otlp-bytes: {configuration: missing}}",
    ] {
        let mut group = PipelineGroupConfig::new();
        group.codecs = Some(serde_yaml::from_str(declaration).unwrap());
        let mut desired = base.clone();
        _ = desired.groups.insert("g1".into(), group.clone());
        let error = startup::validate_engine_components(&desired, &TEST_PIPELINE_FACTORY)
            .expect_err("empty group declarations must be validated before startup");
        assert!(error.to_string().contains("empty group=g1"));
        assert!(!error.to_string().contains("SECRET_VALUE"));
        for error in [
            reconcile_runtime
                .reconcile_engine_config(reconcile_request(desired, false))
                .expect_err("invalid empty groups must not be reconciled"),
            create_runtime
                .create_group("g1", group)
                .expect_err("invalid empty groups must not be created"),
        ] {
            assert!(
                matches!(error, ControlPlaneError::InvalidRequest { ref message }
                if message.contains("empty group=g1") && !message.contains("SECRET_VALUE"))
            );
        }
        assert_eq!(reconcile_runtime.engine_config_snapshot(), base);
        assert_eq!(create_runtime.engine_config_snapshot(), base);
    }
    let mut group = PipelineGroupConfig::new();
    group.codecs =
        Some(serde_yaml::from_str("bindings: {otlp-bytes: {configuration: ordinary}}").unwrap());
    let mut desired = base.clone();
    _ = desired.groups.insert("g1".into(), group.clone());
    startup::validate_engine_components(&desired, &TEST_PIPELINE_FACTORY).unwrap();
    assert_eq!(
        reconcile_runtime
            .reconcile_engine_config(reconcile_request(desired.clone(), false))
            .unwrap()
            .state,
        EngineConfigReconcileState::Succeeded
    );
    _ = create_runtime.create_group("g1", group).unwrap();
    assert_eq!(reconcile_runtime.engine_config_snapshot(), desired);
    assert_eq!(create_runtime.engine_config_snapshot(), desired);
}

/// Scenario: A partial update omits a pipeline providing the named configuration referenced by its group.
/// Guarantees: Codec preflight validates the merged scope and preserves a valid retained pipeline without a rollout.
#[test]
fn partial_reconcile_validates_codecs_in_retained_pipeline_scope() {
    let pipeline = format!(
        "        codecs:\n          configurations:\n            ordinary:\n              implementation: otel.otlp\n{}",
        simple_pipeline_yaml(),
    );
    let mut config = engine_config_with_pipeline(&pipeline);
    config
        .groups
        .get_mut(&PipelineGroupId::from("g1"))
        .unwrap()
        .codecs =
        Some(serde_yaml::from_str("bindings: {otlp-bytes: {configuration: ordinary}}").unwrap());
    startup::validate_engine_components(&config, &TEST_PIPELINE_FACTORY).unwrap();
    let runtime = test_runtime(&config);
    let mut desired = config.clone();
    desired
        .groups
        .get_mut(&PipelineGroupId::from("g1"))
        .unwrap()
        .pipelines
        .clear();
    let status = runtime
        .reconcile_engine_config(reconcile_request(desired, false))
        .unwrap();
    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert!(status.changes.is_empty());
    assert_eq!(runtime.engine_config_snapshot(), config);
}

/// Scenario: A root binding changes only the observability pipeline during partial reconciliation.
/// Guarantees: The unsupported effective change requires an engine restart and leaves live configuration unchanged.
#[test]
fn reconcile_rejects_inherited_observability_codec_changes() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    let mut desired = config.clone();
    desired.codecs = Some(
        serde_yaml::from_str("bindings: {otlp-bytes: {decode: {validation: strict}}}").unwrap(),
    );
    desired
        .groups
        .get_mut(&PipelineGroupId::from("g1"))
        .unwrap()
        .pipelines
        .clear();
    let error = runtime
        .reconcile_engine_config(reconcile_request(desired, false))
        .expect_err("observability decoder settings cannot change without restarting it");
    assert!(
        matches!(error, ControlPlaneError::UnsupportedMutation { ref message }
        if message.contains("observability codec settings"))
    );
    assert_eq!(runtime.engine_config_snapshot(), config);
}

/// Scenario: A fixed observability binding shields it from a root change, then switches to an equivalent named declaration.
/// Guarantees: Effective equality permits both updates without changing the observability runtime settings.
#[test]
fn reconcile_preserves_effective_observability_codec_settings() {
    let mut config = empty_engine_config();
    config.engine.observability.pipeline.codecs = Some(
        serde_yaml::from_str("bindings: {otlp-bytes: {decode: {validation: best_effort}}}")
            .unwrap(),
    );
    let runtime = test_runtime(&config);
    let mut desired = config.clone();
    desired.codecs = Some(
        serde_yaml::from_str("bindings: {otlp-bytes: {decode: {validation: strict}}}").unwrap(),
    );
    let status = runtime
        .reconcile_engine_config(reconcile_request(desired.clone(), false))
        .expect("an explicit observability override permits root changes");
    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    desired.engine.observability.pipeline.codecs = Some(serde_yaml::from_str(
        "configurations: {ordinary: {implementation: otel.otlp}}\nbindings: {otlp-bytes: {configuration: ordinary}}",
    ).unwrap());
    let status = runtime
        .reconcile_engine_config(reconcile_request(desired.clone(), false))
        .expect("equivalent named observability settings need no restart");
    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(runtime.engine_config_snapshot(), desired);
}

/// Scenario: A partial update changes inherited codec defaults while retaining an omitted regular pipeline.
/// Guarantees: Changed effective settings schedule that pipeline, while equivalent defaults leave it omitted.
#[test]
fn reconcile_includes_retained_pipelines_with_changed_codec_settings() {
    let mut config = engine_config_with_pipeline(simple_pipeline_yaml());
    config.engine.observability.pipeline.codecs = Some(
        serde_yaml::from_str("bindings: {otlp-bytes: {decode: {validation: best_effort}}}")
            .unwrap(),
    );
    let runtime = test_runtime(&config);
    for (validation, expected) in [("strict", 1), ("best_effort", 0)] {
        let mut desired = config.clone();
        desired.codecs = Some(
            serde_yaml::from_str(&format!(
                "bindings: {{otlp-bytes: {{decode: {{validation: {validation}}}}}}}",
            ))
            .unwrap(),
        );
        desired
            .groups
            .get_mut(&PipelineGroupId::from("g1"))
            .unwrap()
            .pipelines
            .clear();
        // Retain p1 as the reconciliation merge does, then resolve its inherited settings.
        let mut target = config.clone();
        target.codecs = desired.codecs.clone();
        let target =
            startup::resolve_and_validate_engine_components(&target, runtime.pipeline_factory)
                .unwrap();
        let bindings = runtime.compile_context_bindings(&target).unwrap();
        let requests = runtime
            .reconcile_pipeline_requests(&config, &desired, &target, &bindings)
            .unwrap();
        assert_eq!(requests.len(), expected);
        if expected == 1 {
            assert_eq!(requests[0].0, PipelineKey::new("g1".into(), "p1".into()));
        }
    }
}

/// Scenario: A partial update changes an inherited top-level composite definition that an
/// omitted, deployed pipeline propagates, or leaves that definition unchanged.
/// Guarantees: Changed context declarations schedule the omitted pipeline for rollout,
/// while unchanged declarations leave it omitted.
#[test]
fn reconcile_includes_retained_pipelines_with_changed_context_declarations() {
    let engine_yaml = |environment: &str| {
        format!(
            r#"
version: otel_dataflow/v1
policies:
  context:
    entries:
      tenant:
        - type: transport_header
          name: workspace
          store_as: workspace_id
        - type: transport_header_match
          name: environment
          value: {environment}
groups:
  g1:
    pipelines:
      p1:
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config: {{}}
          exporter:
            type: "urn:test:exporter:example"
            header_propagation:
              default:
                selector:
                  type: named
                  named: ["tenant:workspace_id"]
                name: stored_name
            config: null
        connections:
          - from: receiver
            to: exporter
"#
        )
    };
    let config = OtelDataflowSpec::from_yaml(&engine_yaml("production"))
        .expect("engine config should parse");
    let runtime = test_runtime_with_factory(&config, &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    register_existing_pipeline(&runtime, &config);
    for (environment, expected) in [("staging", 1), ("production", 0)] {
        // The target retains p1 as the reconciliation merge does; desired omits it.
        let target = OtelDataflowSpec::from_yaml(&engine_yaml(environment))
            .expect("target config should parse");
        let mut desired = target.clone();
        desired
            .groups
            .get_mut(&PipelineGroupId::from("g1"))
            .unwrap()
            .pipelines
            .clear();
        let target =
            startup::resolve_and_validate_engine_components(&target, runtime.pipeline_factory)
                .unwrap();
        let bindings = runtime.compile_context_bindings(&target).unwrap();
        let requests = runtime
            .reconcile_pipeline_requests(&config, &desired, &target, &bindings)
            .unwrap();
        assert_eq!(requests.len(), expected, "environment={environment}");
        if expected == 1 {
            assert_eq!(requests[0].0, PipelineKey::new("g1".into(), "p1".into()));
        }
    }
}

/// Scenario: the controller compiles context bindings for its installed configuration, whose
/// receiver produces its context, and for a candidate that changes the produced entry.
/// Guarantees: the unchanged configuration reuses the installed bindings, and the changed
/// declaration yields new bindings.
#[test]
fn compile_context_bindings_reuses_installed_bindings_for_equal_declarations() {
    let config = |produces: &str| {
        engine_config_with_pipeline(&format!(
            r#"
        nodes:
          receiver:
            type: "urn:test:receiver:context-bindings"
            config:
              produces: {produces}
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#
        ))
    };
    let runtime =
        test_runtime_with_factory(&config("X-Tenant"), &CONTEXT_BINDINGS_TEST_PIPELINE_FACTORY);
    let installed = Arc::clone(
        &runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .latest_context_bindings,
    );
    for (produces, reused) in [("X-Tenant", true), ("X-Account", false)] {
        let candidate = runtime
            .compile_context_bindings(&config(produces).resolve())
            .expect("candidate context bindings compile");
        assert_eq!(
            Arc::ptr_eq(&installed, &candidate),
            reused,
            "produces={produces}"
        );
    }
}

/// Scenario: An inherited codec rollout commits p1, fails p2, then a revert omits both pipelines.
/// Guarantees: Reconciliation restores p1's committed codec settings instead of mistaking old declarations for its running state.
#[test]
fn reconcile_restores_committed_codecs_after_partial_failure() {
    fn create_receiver(
        ctx: PipelineContext,
        node: otel_arrow_dfe_engine::node::NodeId,
        config: Arc<NodeUserConfig>,
        receiver_config: &ReceiverConfig,
        capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
    ) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
        if config
            .config
            .get("fail_startup")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            startup_failing_receiver_create(ctx, node, config, receiver_config, capabilities)
        } else {
            recovery_test_receiver_create(ctx, node, config, receiver_config, capabilities)
        }
    }
    static RECEIVERS: &[ReceiverFactory<()>] = &[
        ReceiverFactory {
            name: "urn:test:receiver:example",
            create: create_receiver,
            work_coordinators: None,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
        },
        ReceiverFactory {
            name: "urn:otel:receiver:internal_telemetry",
            create: recovery_test_receiver_create,
            work_coordinators: None,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
        },
    ];
    static FACTORY: PipelineFactory<()> = PipelineFactory::new(
        RECEIVERS,
        TEST_PROCESSOR_FACTORIES,
        RECOVERY_TEST_EXPORTER_FACTORIES,
        &[],
    );
    let mut config = engine_config_with_pipeline(&rollback_test_pipeline_yaml(1, false));
    let group = config.groups.get_mut(&PipelineGroupId::from("g1")).unwrap();
    group.codecs = Some(
        serde_yaml::from_str("bindings: {otlp-bytes: {decode: {validation: best_effort}}}")
            .unwrap(),
    );
    _ = group.pipelines.insert(
        "p2".into(),
        group.pipelines[&PipelineId::from("p1")].clone(),
    );
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    let _observed = ObservedStateRunner::start(&runtime);
    // Wait for runtime shutdown before propagating a failed assertion.
    let result = catch_unwind(AssertUnwindSafe(|| {
        let initial = runtime
            .reconcile_engine_config(reconcile_request(config.clone(), false))
            .unwrap();
        assert_eq!(initial.state, EngineConfigReconcileState::Succeeded);
        let key = PipelineKey::new("g1".into(), "p1".into());
        let deployed_codecs = || {
            runtime.state.lock().unwrap().logical_pipelines[&key]
                .resolved
                .codecs
                .clone()
        };
        let original = startup::canonical_codec_configuration(&deployed_codecs()).unwrap();

        let mut desired = config.clone();
        let group = desired
            .groups
            .get_mut(&PipelineGroupId::from("g1"))
            .unwrap();
        group.codecs = Some(
            serde_yaml::from_str("bindings: {otlp-bytes: {decode: {validation: strict}}}").unwrap(),
        );
        let failing = rollback_test_pipeline_yaml(1, false).replacen(
            "config: null",
            "config: {fail_startup: true}",
            1,
        );
        _ = group.pipelines.insert(
            "p2".into(),
            PipelineConfig::from_yaml("g1".into(), "p2".into(), &failing).unwrap(),
        );
        let failed = runtime
            .reconcile_engine_config(reconcile_request(desired, false))
            .unwrap();
        assert_eq!(failed.state, EngineConfigReconcileState::Failed);
        assert_eq!(failed.changes.len(), 2);
        assert_eq!(failed.changes[0].pipeline_id, Some("p1".into()));
        assert_eq!(failed.changes[0].state, "succeeded");
        assert_eq!(failed.changes[1].pipeline_id, Some("p2".into()));
        assert_eq!(failed.changes[1].state, "failed");
        assert_eq!(runtime.engine_config_snapshot(), config);
        assert_ne!(
            startup::canonical_codec_configuration(&deployed_codecs()).unwrap(),
            original
        );

        let mut revert = config.clone();
        revert
            .groups
            .get_mut(&PipelineGroupId::from("g1"))
            .unwrap()
            .pipelines
            .clear();
        let restored = runtime
            .reconcile_engine_config(reconcile_request(revert, false))
            .unwrap();
        assert_eq!(restored.state, EngineConfigReconcileState::Succeeded);
        assert_eq!(restored.changes.len(), 1);
        assert_eq!(restored.changes[0].pipeline_id, Some("p1".into()));
        assert_eq!(restored.changes[0].action, ConfigChangeAction::Replace);
        assert_eq!(
            startup::canonical_codec_configuration(&deployed_codecs()).unwrap(),
            original
        );
        assert_eq!(runtime.engine_config_snapshot(), config);
    }));
    let shutdown = runtime.request_shutdown_all(5);
    let stopped = runtime.wait_for_global_shutdown_completion() && runtime.all_instances_exited();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
    shutdown.unwrap();
    assert!(
        stopped,
        "test runtimes must stop before the observed-state runner exits"
    );
}

/// Scenario: An active pipeline switches from an inline strict binding to its equivalent named configuration.
/// Guarantees: Reconciliation preserves its generation and reports a no-op instead of replacing the runtime.
#[test]
fn reconcile_keeps_generation_for_equivalent_codec_declarations() {
    let resources = "        policies:\n          resources:\n            core_allocation: {type: core_count, count: 1}\n";
    let pipeline = format!(
        "{resources}        codecs:\n          bindings:\n            otlp-bytes:\n              decode: {{validation: strict}}\n{}",
        simple_pipeline_yaml()
    );
    let config = engine_config_with_pipeline(&pipeline);
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let mut desired = config.clone();
    let pipeline = format!(
        "{resources}        codecs:\n          configurations:\n            checked:\n              implementation: otel.otlp\n              decode: {{validation: strict}}\n          bindings:\n            otlp-bytes: {{configuration: checked}}\n{}",
        simple_pipeline_yaml()
    );
    let pipeline = PipelineConfig::from_yaml("g1".into(), "p1".into(), &pipeline).unwrap();
    _ = desired
        .groups
        .get_mut(&PipelineGroupId::from("g1"))
        .unwrap()
        .pipelines
        .insert("p1".into(), pipeline);
    let status = runtime
        .reconcile_engine_config(reconcile_request(desired, false))
        .expect("equivalent codec settings must reconcile without replacement");
    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(status.changes.len(), 1);
    assert_eq!(status.changes[0].action, ConfigChangeAction::Noop);
    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = PipelineKey::new("g1".into(), "p1".into());
    assert_eq!(state.logical_pipelines[&key].baseline_generation, 0);
    assert_eq!(state.generation_counters[&key], 1);
}

/// Scenario: a full-config reconciliation request omits a pipeline and its
/// policy-bearing group with `delete_missing` disabled.
/// Guarantees: reconciliation preserves the omitted pipeline, group, and
/// group policy.
#[test]
fn reconcile_engine_config_preserves_missing_resources_when_requested() {
    let config = engine_config_with_group_policy_and_pipeline();
    let runtime = test_runtime(&config);

    let status = runtime
        .reconcile_engine_config(reconcile_request(empty_engine_config(), false))
        .expect("missing resources should be preserved");

    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert!(status.changes.is_empty());
    let snapshot = runtime.engine_config_snapshot();
    assert!(
        snapshot.groups[&PipelineGroupId::from("g1")]
            .pipelines
            .contains_key(&PipelineId::from("p1"))
    );
    assert!(
        snapshot.groups[&PipelineGroupId::from("g1")]
            .policies
            .is_some()
    );
}

/// Scenario: full-config reconciliation is rejected after validation because a
/// target pipeline already has an active rollout.
/// Guarantees: desired engine-level fields and the active log filter remain
/// unchanged when the request fails before applying all requested changes.
#[test]
fn reconcile_engine_config_does_not_publish_scaffold_on_conflict() {
    let mut config = engine_config_with_pipeline(simple_pipeline_yaml());
    config.engine.telemetry.logs.level =
        Some(serde_json::from_value(serde_json::json!("warn")).expect("warn level should parse"));
    let (runtime, log_filter_handle, _log_filter) =
        test_runtime_with_log_filter(&config, &TEST_PIPELINE_FACTORY);
    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    {
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        _ = state
            .active_rollouts
            .insert(pipeline_key, "rollout-42".to_owned());
    }

    let mut desired = config.clone();
    desired.engine.telemetry.logs.level =
        Some(serde_json::from_value(serde_json::json!("info")).expect("info level should parse"));
    _ = desired
        .engine
        .custom
        .insert("desired".to_owned(), serde_json::json!({"enabled": true}));

    let err = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .expect_err("active rollout should reject full-config reconciliation");

    assert_eq!(err, ControlPlaneError::RolloutConflict);
    assert!(runtime.engine_config_snapshot().engine.custom.is_empty());
    assert_eq!(log_filter_handle.effective_level().as_str(), "warn");
}

/// Scenario: full-config reconciliation is attempted while a pipeline not
/// mentioned in the desired config (and therefore retained under
/// `delete_missing: false`) has an active rollout in flight.
/// Guarantees: reconciliation is rejected before `apply_reconcile_success`
/// can overwrite the live config snapshot, so the in-flight rollout's
/// eventual update to that pipeline cannot be silently reverted.
#[test]
fn reconcile_engine_config_rejects_when_omitted_pipeline_has_active_rollout() {
    let mut config = engine_config_with_pipeline(simple_pipeline_yaml());
    config.engine.telemetry.logs.level =
        Some(serde_json::from_value(serde_json::json!("warn")).expect("warn level should parse"));
    let (runtime, log_filter_handle, _log_filter) =
        test_runtime_with_log_filter(&config, &TEST_PIPELINE_FACTORY);
    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    {
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        _ = state
            .active_rollouts
            .insert(pipeline_key, "rollout-42".to_owned());
    }

    // The desired config omits g1/p1 entirely; with `delete_missing: false`
    // this pipeline should be retained rather than deleted, but it still
    // must not be silently re-snapshotted while its rollout is in flight.
    let mut desired = empty_engine_config();
    desired.engine.telemetry.logs.level =
        Some(serde_json::from_value(serde_json::json!("info")).expect("info level should parse"));
    _ = desired
        .engine
        .custom
        .insert("desired".to_owned(), serde_json::json!({"enabled": true}));

    let err = runtime
        .reconcile_engine_config(reconcile_request(desired, false))
        .expect_err("active rollout on an omitted pipeline should reject reconciliation");

    assert_eq!(err, ControlPlaneError::RolloutConflict);
    assert!(runtime.engine_config_snapshot().engine.custom.is_empty());
    assert_eq!(log_filter_handle.effective_level().as_str(), "warn");
}

/// Scenario: full-config reconciliation would change an existing topic
/// runtime profile.
/// Guarantees: reconciliation rejects the request before starting rollout or
/// mutating committed live config.
#[test]
fn reconcile_engine_config_rejects_runtime_topic_mutation() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
topics:
  shared: {}
groups:
  g1:
    pipelines:
      p1:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          to_topic:
            type: "urn:otel:exporter:topic"
            config:
              topic: shared
        connections:
          - from: receiver
            to: to_topic
"#,
    )
    .expect("config should parse");
    let desired = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
topics:
  shared: {}
groups:
  g1:
    pipelines:
      p1:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          from_topic:
            type: "urn:otel:receiver:topic"
            config:
              topic: shared
              subscription:
                mode: balanced
                group: workers
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: from_topic
            to: exporter
"#,
    )
    .expect("desired config should parse");
    let runtime = test_runtime(&config);

    let err = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .expect_err("topic runtime changes should be rejected");

    match err {
        ControlPlaneError::UnsupportedMutation { message } => {
            assert!(message.contains("topic broker configuration"));
            assert!(message.contains("restart required"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(runtime.engine_config_snapshot(), config);
}

#[test]
fn reconcile_engine_config_rejects_core_relocation_before_mutating() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let desired = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      p1:
        policies:
          resources:
            core_allocation:
              type: core_set
              set:
                - start: 2
                  end: 3
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
      p2:
        policies:
          resources:
            core_allocation:
              type: core_set
              set:
                - start: 0
                  end: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("desired config should parse");

    let err = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .expect_err("reconcile should reject vacate-before-claim placement");

    match err {
        ControlPlaneError::InvalidRequest { message } => {
            assert!(message.contains("conflicts with committed or in-flight"));
            assert!(message.contains("stage the conflicting delete or resize"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(runtime.engine_config_snapshot(), config);
}

#[test]
fn reconcile_engine_config_phases_inherited_core_allocation() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  a_count:
    policies:
      resources:
        core_allocation:
          type: core_count
          count: 4
    pipelines:
      p1:
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
  b_set:
    policies:
      resources:
        core_allocation:
          type: core_set
          set:
            - start: 0
              end: 3
    pipelines:
      p1:
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("config should parse");
    let runtime = test_runtime(&config);

    for resolved in config
        .resolve()
        .pipelines
        .into_iter()
        .filter(|pipeline| pipeline.role == ResolvedPipelineRole::Regular)
    {
        let assigned_cores = match resolved.pipeline_group_id.as_ref() {
            "a_count" => vec![4, 5, 6, 7],
            "b_set" => vec![0, 1, 2, 3],
            other => panic!("unexpected group: {other}"),
        };
        let placement = PipelinePlacement {
            pipeline_group_id: resolved.pipeline_group_id.clone(),
            pipeline_id: resolved.pipeline_id.clone(),
            cores: assigned_cores
                .iter()
                .copied()
                .map(|id| CorePlacement::from_core_id(CoreId { id }, &NumaTopology::unknown()))
                .collect(),
        };
        let group_id = resolved.pipeline_group_id.as_ref().to_owned();
        let pipeline_id = resolved.pipeline_id.as_ref().to_owned();
        register_committed_pipeline(&runtime, resolved, placement, 0);
        for core_id in assigned_cores {
            let _rx = register_runtime_instance(
                &runtime,
                &group_id,
                &pipeline_id,
                core_id,
                0,
                RuntimeInstanceLifecycle::Active,
            );
        }
    }

    let status = runtime
        .reconcile_engine_config(reconcile_request(config, true))
        .expect("matching inherited placement config should reconcile");

    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(
        status
            .changes
            .iter()
            .map(|change| (
                change.pipeline_group_id.as_ref().map(|id| id.as_ref()),
                change.action,
                change.state.as_str(),
            ))
            .collect::<Vec<_>>(),
        vec![
            (Some("b_set"), ConfigChangeAction::Noop, "succeeded"),
            (Some("a_count"), ConfigChangeAction::Noop, "succeeded"),
        ]
    );
}

struct ReconcileTopicReceiver {
    topic: PipelineTopicBinding<()>,
    hold: bool,
}

#[async_trait(?Send)]
impl receiver::Receiver<()> for ReconcileTopicReceiver {
    async fn start(
        self: Box<Self>,
        ctrl: receiver::ControlChannel<()>,
        effects: receiver::EffectHandler<()>,
    ) -> Result<TerminalState, EngineError> {
        if self.hold {
            hold_test_receiver_before_readiness().await;
        }
        let mut subscription = self
            .topic
            .subscribe(SubscriptionMode::Broadcast, SubscriberOptions::default())?;
        effects.signal_ready();
        let shutdown = Box::new(RecoveryTestReceiver).start(ctrl, effects.clone());
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                result = &mut shutdown => return result,
                record = subscription.recv() => {
                    assert!(matches!(record?, RecvItem::Message(_)));
                    effects.send_message(()).await?;
                }
            }
        }
    }
}

// Factories are function pointers. The two data-path tests hold DELAYED_READY_TEST_LOCK
// through shutdown; only their external receiver and final exporter take these endpoints.
struct DataPathEndpoints {
    input: Option<tokio::sync::oneshot::Receiver<()>>,
    output: Option<std::sync::mpsc::Sender<()>>,
}

static DATA_PATH_ENDPOINTS: Mutex<DataPathEndpoints> = Mutex::new(DataPathEndpoints {
    input: None,
    output: None,
});

fn data_path_channels() -> (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
) {
    let (send, input) = tokio::sync::oneshot::channel();
    let (output, receive) = std::sync::mpsc::channel();
    *DATA_PATH_ENDPOINTS.lock().unwrap() = DataPathEndpoints {
        input: Some(input),
        output: Some(output),
    };
    (send, receive)
}

struct ExternalInput(tokio::sync::oneshot::Receiver<()>);

#[async_trait(?Send)]
impl receiver::Receiver<()> for ExternalInput {
    async fn start(
        self: Box<Self>,
        ctrl: receiver::ControlChannel<()>,
        effects: receiver::EffectHandler<()>,
    ) -> Result<TerminalState, EngineError> {
        let shutdown = Box::new(RecoveryTestReceiver).start(ctrl, effects.clone());
        tokio::pin!(shutdown);
        tokio::select! {
            result = &mut shutdown => return result,
            record = self.0 => {
                if let Ok(data) = record { effects.send_message(data).await?; }
            }
        }
        shutdown.await
    }
}

enum DataPathExporter {
    Topic(PipelineTopicBinding<()>),
    Final(std::sync::mpsc::Sender<()>),
}

#[async_trait(?Send)]
impl exporter::Exporter<()> for DataPathExporter {
    async fn start(
        self: Box<Self>,
        mut inbox: ExporterInbox<()>,
        _: exporter::EffectHandler<()>,
    ) -> Result<TerminalState, EngineError> {
        loop {
            match inbox.recv().await? {
                Message::PData(data) => match &*self {
                    Self::Topic(topic) => topic.publish(Arc::new(data)).await?,
                    Self::Final(output) => output.send(data).unwrap(),
                },
                Message::Control(NodeControlMsg::Shutdown { deadline, .. }) => {
                    return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, []));
                }
                _ => {}
            }
        }
    }
}

// Only the double-rollback test installs this receiver. Hold construction so
// its worker cannot process the already queued shutdown until rollback returns.
static POOL_ROLLBACK_CONSTRUCTION_GATE: Mutex<Option<std::sync::mpsc::Receiver<()>>> =
    Mutex::new(None);

static RECONCILE_CREATE_TEST_RECEIVER_FACTORIES: &[ReceiverFactory<()>] = &[
    ReceiverFactory {
        name: "urn:test:receiver:fail_on_cpu_5",
        work_coordinators: None,
        create: |pipeline, node, config, settings, caps| {
            if pipeline.core_id() == 5 {
                startup_failing_receiver_create(pipeline, node, config, settings, caps)
            } else {
                recovery_test_receiver_create(pipeline, node, config, settings, caps)
            }
        },
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:test:receiver:hold_pool_rollback",
        work_coordinators: None,
        create: |pipeline, node, config, settings, caps| {
            let gate = POOL_ROLLBACK_CONSTRUCTION_GATE
                .lock()
                .unwrap()
                .take()
                .unwrap();
            let _ = gate.recv_timeout(Duration::from_secs(30));
            recovery_test_receiver_create(pipeline, node, config, settings, caps)
        },
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:test:receiver:fail_on_grown_drain",
        work_coordinators: None,
        create: |pipeline, node, config, settings, caps| {
            if pipeline.num_cores() == 2 && pipeline.core_id() == 1 {
                Ok(ReceiverWrapper::local(
                    FailOnDrainReceiver,
                    node,
                    config,
                    settings,
                ))
            } else {
                recovery_test_receiver_create(pipeline, node, config, settings, caps)
            }
        },
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:test:receiver:first_generation_only",
        work_coordinators: None,
        create: |pipeline, node, config, settings, caps| {
            if pipeline.deployment_generation() == 0 {
                recovery_test_receiver_create(pipeline, node, config, settings, caps)
            } else {
                startup_failing_receiver_create(pipeline, node, config, settings, caps)
            }
        },
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:test:receiver:external",
        create: |_, node, config, settings, _| {
            let input = DATA_PATH_ENDPOINTS.lock().unwrap().input.take().unwrap();
            Ok(ReceiverWrapper::local(
                ExternalInput(input),
                node,
                config,
                settings,
            ))
        },
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:otel:receiver:topic",
        create: |pipeline, node, config, settings, caps| {
            if config.config["fail_before_subscribe"] == true {
                return startup_failing_receiver_create(pipeline, node, config, settings, caps);
            }
            let topics = pipeline.topic_set::<()>().unwrap();
            let topic = topics
                .get(config.config["topic"].as_str().unwrap())
                .unwrap();
            let hold = config.config["hold_before_subscribe"] == true;
            Ok(ReceiverWrapper::local(
                ReconcileTopicReceiver { topic, hold },
                node,
                config,
                settings,
            )
            .with_startup_readiness())
        },
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:test:receiver:example",
        create: recovery_test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:test:receiver:failing",
        create: startup_failing_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:test:receiver:delayed_ready",
        create: delayed_ready_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:otel:receiver:internal_telemetry",
        create: recovery_test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
];

static RECONCILE_CREATE_TEST_PIPELINE_FACTORY: PipelineFactory<()> = PipelineFactory::new(
    RECONCILE_CREATE_TEST_RECEIVER_FACTORIES,
    TEST_PROCESSOR_FACTORIES,
    &[
        ExporterFactory {
            name: "urn:otel:exporter:console",
            create: recovery_test_exporter_create,
            work_coordinators: None,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
        },
        ExporterFactory {
            name: "urn:test:exporter:example",
            create: recovery_test_exporter_create,
            work_coordinators: None,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
        },
        ExporterFactory {
            name: "urn:test:exporter:final",
            create: |_, node, config, settings, _| {
                let output = DATA_PATH_ENDPOINTS.lock().unwrap().output.take().unwrap();
                Ok(ExporterWrapper::local(
                    DataPathExporter::Final(output),
                    node,
                    config,
                    settings,
                ))
            },
            work_coordinators: None,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
        },
        ExporterFactory {
            name: "urn:otel:exporter:topic",
            create: |pipeline, node, config, settings, _| {
                let topic = pipeline
                    .topic_set::<()>()
                    .unwrap()
                    .get(config.config["topic"].as_str().unwrap())
                    .unwrap();
                Ok(ExporterWrapper::local(
                    DataPathExporter::Topic(topic),
                    node,
                    config,
                    settings,
                ))
            },
            work_coordinators: None,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
        },
        ExporterFactory {
            name: "urn:otel:exporter:noop",
            create: recovery_test_exporter_create,
            work_coordinators: None,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
        },
    ],
    &[],
);

/// Builds a one-core pipeline whose receiver feeds one exporter.
fn reconcile_create_pipeline_yaml(receiver_urn: &str) -> String {
    format!(
        r#"        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "{receiver_urn}"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#
    )
}

fn reconcile_create_config(pipelines: &[(&str, String)]) -> OtelDataflowSpec {
    let mut yaml = String::from("version: otel_dataflow/v1\ngroups:\n  g1:\n    pipelines:");
    if pipelines.is_empty() {
        yaml.push_str(" {}\n");
    } else {
        yaml.push('\n');
        for (pipeline_id, pipeline_yaml) in pipelines {
            yaml.push_str(&format!("      {pipeline_id}:\n{pipeline_yaml}"));
        }
    }
    OtelDataflowSpec::from_yaml(&yaml).expect("reconcile create config should parse")
}

fn shut_down_test_instances(runtime: &Arc<ControllerRuntime<()>>) {
    runtime
        .request_shutdown_all(5)
        .expect("test instances should accept shutdown");
    let deadline = Instant::now() + Duration::from_secs(10);
    while runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .active_instances
        > 0
    {
        assert!(Instant::now() < deadline, "test instances did not exit");
        thread::sleep(Duration::from_millis(10));
    }
}

struct DelayedReconcileGuard<'a> {
    runtime: &'a Arc<ControllerRuntime<()>>,
    worker: Option<thread::JoinHandle<EngineConfigReconcileStatus>>,
}

impl DelayedReconcileGuard<'_> {
    fn join(&mut self) -> EngineConfigReconcileStatus {
        DELAYED_READY_RECEIVER_RELEASED.store(true, Ordering::SeqCst);
        self.worker
            .take()
            .expect("reconcile worker should still be owned")
            .join()
            .expect("reconcile thread should not panic")
    }
}

impl Drop for DelayedReconcileGuard<'_> {
    fn drop(&mut self) {
        // Release the fixture and join its worker before the caller's lock drops,
        // including when a progress assertion unwinds.
        DELAYED_READY_RECEIVER_RELEASED.store(true, Ordering::SeqCst);
        let shutdown = self.runtime.request_shutdown_all(5);
        let worker = self.worker.take().map(|worker| worker.join());
        let drained = self.runtime.wait_for_global_shutdown_completion()
            && self.runtime.all_instances_exited();
        if !thread::panicking() {
            shutdown.expect("test instances should accept shutdown");
            if let Some(result) = worker {
                let _ = result.expect("reconcile thread should not panic");
            }
            assert!(
                drained,
                "test instances should exit before releasing the fixture"
            );
        }
    }
}

fn reconcile_topic_config(pipelines: &str) -> OtelDataflowSpec {
    OtelDataflowSpec::from_yaml(&format!(
        r#"
version: otel_dataflow/v1
engine:
  topics: {{impl_selection: force_mixed}}
topics: {{t1: {{}}, t2: {{}}}}
groups:
  g1:
    policies:
      resources:
        core_allocation: {{type: core_set, set: [{{start: 0, end: 0}}]}}
    pipelines: {pipelines}
"#
    ))
    .unwrap()
}

/// Scenario: a consumer is held before subscribing while its publisher and an independent pipeline are reconciled.
/// Guarantees: the independent rollout commits during the hold and the subscriber receives the publisher's first and only record.
#[test]
fn reconcile_engine_config_delivers_first_record_to_earlier_consumer() {
    let _lock = DELAYED_READY_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    reset_delayed_ready_receiver();
    let (input, delivered) = data_path_channels();
    input.send(()).unwrap();
    let runtime = test_runtime_with_factory(
        &reconcile_topic_config("{}"),
        &RECONCILE_CREATE_TEST_PIPELINE_FACTORY,
    );
    let desired = reconcile_topic_config(
        r#"
      a_consumer:
        nodes:
          src: {type: "urn:otel:receiver:topic", config: {topic: t1, hold_before_subscribe: true}}
          dst: {type: "urn:test:exporter:final", config: null}
        connections: [{from: src, to: dst}]
      b_publisher:
        nodes:
          src: {type: "urn:test:receiver:external", config: null}
          dst: {type: "urn:otel:exporter:topic", config: {topic: t1}}
        connections: [{from: src, to: dst}]
      c_independent:
        nodes:
          src: {type: "urn:test:receiver:example", config: null}
          dst: {type: "urn:test:exporter:example", config: null}
        connections: [{from: src, to: dst}]"#,
    );
    let runner = runtime.clone();
    let mut reconcile = DelayedReconcileGuard {
        runtime: &runtime,
        worker: Some(thread::spawn(move || {
            let mut request = reconcile_request(desired, true);
            request.step_timeout_secs = 30;
            runner.reconcile_engine_config(request).unwrap()
        })),
    };
    let witness = PipelineKey::new("g1".into(), "c_independent".into());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = runtime.state.lock().unwrap();
        if state.logical_pipelines.contains_key(&witness)
            && DELAYED_READY_RECEIVER_STARTED.load(Ordering::SeqCst)
        {
            // The old loop had already admitted B before it could admit C.
            assert!(
                !state
                    .rollouts
                    .values()
                    .any(|r| r.pipeline_id.as_ref() == "b_publisher")
            );
            break;
        }
        drop(state);
        assert!(
            Instant::now() < deadline,
            "independent rollout did not commit during hold"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        reconcile.join().state,
        EngineConfigReconcileState::Succeeded
    );
    delivered
        .recv_timeout(Duration::from_secs(10))
        .expect("first record must reach the consumer's exporter");
}

/// Scenario: the first T1 consumer fails before subscribing; a T2-to-T1 publisher, a T2 publisher,
/// and an unrelated pipeline are in the same reconcile.
/// Guarantees: both waiting publishers are reported as skipped in plan order without starting a
/// rollout, the consumer's failure is preserved, and the unrelated pipeline still commits.
#[test]
fn reconcile_engine_config_skips_topic_chain_after_consumer_failure() {
    let runtime = test_runtime_with_factory(
        &reconcile_topic_config("{}"),
        &RECONCILE_CREATE_TEST_PIPELINE_FACTORY,
    );
    let desired = reconcile_topic_config(
        r#"
      a_consumer:
        nodes:
          src: {type: "urn:otel:receiver:topic", config: {topic: t1, fail_before_subscribe: true}}
          dst: {type: "urn:test:exporter:example", config: null}
        connections: [{from: src, to: dst}]
      b_forwarder:
        nodes:
          src: {type: "urn:otel:receiver:topic", config: {topic: t2}}
          dst: {type: "urn:otel:exporter:topic", config: {topic: t1}}
        connections: [{from: src, to: dst}]
      c_publisher:
        nodes:
          src: {type: "urn:test:receiver:example", config: null}
          dst: {type: "urn:otel:exporter:topic", config: {topic: t2}}
        connections: [{from: src, to: dst}]
      d_independent:
        nodes:
          src: {type: "urn:test:receiver:example", config: null}
          dst: {type: "urn:test:exporter:example", config: null}
        connections: [{from: src, to: dst}]"#,
    );
    let result = runtime.reconcile_engine_config(reconcile_request(desired, true));
    let live = runtime.engine_config_snapshot();
    shut_down_test_instances(&runtime);

    let status = result.unwrap();
    assert_eq!(status.state, EngineConfigReconcileState::Failed);
    assert!(
        status
            .failure_reason
            .as_deref()
            .unwrap()
            .contains("simulated receiver bind failure")
    );
    let changes: Vec<_> = status
        .changes
        .iter()
        .map(|change| {
            (
                change.pipeline_id.as_ref().unwrap().as_ref(),
                change.state.as_str(),
                change.rollout.is_some(),
            )
        })
        .collect();
    assert_eq!(
        changes,
        [
            ("a_consumer", "failed", true),
            ("b_forwarder", "skipped", false),
            ("c_publisher", "skipped", false),
            ("d_independent", "succeeded", true),
        ]
    );
    let state = runtime.state.lock().unwrap();
    assert!(
        !state
            .rollouts
            .values()
            .any(|rollout| matches!(rollout.pipeline_id.as_ref(), "b_forwarder" | "c_publisher"))
    );
    let pipelines = &live.groups[&PipelineGroupId::from("g1")].pipelines;
    assert_eq!(pipelines.len(), 1);
    assert!(pipelines.contains_key(&PipelineId::from("d_independent")));
}

/// Scenario: A has separate ingress-to-T1 and T2-to-egress paths, while B forwards T1 to T2.
/// Guarantees: after live reconcile deploys both pipelines, A's external record traverses both topics and reaches A's final exporter.
#[test]
fn reconcile_engine_config_accepts_disconnected_topic_paths() {
    let _lock = DELAYED_READY_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (input, delivered) = data_path_channels();
    let runtime = test_runtime_with_factory(
        &reconcile_topic_config("{}"),
        &RECONCILE_CREATE_TEST_PIPELINE_FACTORY,
    );
    let desired = reconcile_topic_config(
        r#"
      a:
        nodes:
          ingress: {type: "urn:test:receiver:external", config: null}
          publish: {type: "urn:otel:exporter:topic", config: {topic: t1}}
          consume: {type: "urn:otel:receiver:topic", config: {topic: t2}}
          egress: {type: "urn:test:exporter:final", config: null}
        connections: [{from: ingress, to: publish}, {from: consume, to: egress}]
      b:
        nodes:
          consume: {type: "urn:otel:receiver:topic", config: {topic: t1}}
          publish: {type: "urn:otel:exporter:topic", config: {topic: t2}}
        connections: [{from: consume, to: publish}]"#,
    );
    let result = runtime.reconcile_engine_config(reconcile_request(desired, true));
    let delivery = result
        .as_ref()
        .ok()
        .filter(|s| s.state == EngineConfigReconcileState::Succeeded)
        .and_then(|_| input.send(()).ok())
        .map(|()| delivered.recv_timeout(Duration::from_secs(10)));
    shut_down_test_instances(&runtime);
    let status = result.unwrap();
    assert_eq!(
        status.state,
        EngineConfigReconcileState::Succeeded,
        "{status:?}"
    );
    assert_eq!(status.changes.len(), 2);
    assert_eq!(
        delivery,
        Some(Ok(())),
        "external -> T1 -> B -> T2 -> final exporter"
    );
}

/// Scenario: one reconcile creates a pipeline that fails before readiness and
/// a healthy pipeline that sorts after it.
/// Guarantees: the failing create does not stop the healthy one; the healthy
/// pipeline is committed, the failing one is rolled back, the request reports
/// `Failed`, and both outcomes appear in the change list in plan order.
#[test]
fn reconcile_engine_config_isolates_failed_create() {
    let runtime = test_runtime_with_factory(
        &reconcile_create_config(&[]),
        &RECONCILE_CREATE_TEST_PIPELINE_FACTORY,
    );
    let desired = reconcile_create_config(&[
        (
            "a_bad",
            reconcile_create_pipeline_yaml("urn:test:receiver:failing"),
        ),
        (
            "b_good",
            reconcile_create_pipeline_yaml("urn:test:receiver:example"),
        ),
    ]);

    let status = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .expect("reconcile should run every create");

    assert_eq!(status.state, EngineConfigReconcileState::Failed);
    assert!(
        status
            .failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("simulated receiver bind failure"))
    );
    assert_eq!(
        status
            .changes
            .iter()
            .map(|change| (
                change.pipeline_id.as_ref().map(|id| id.as_ref()),
                change.state.as_str(),
            ))
            .collect::<Vec<_>>(),
        vec![(Some("a_bad"), "failed"), (Some("b_good"), "succeeded")]
    );
    {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let live_pipelines = &state
            .live_config
            .groups
            .get(&PipelineGroupId::from("g1"))
            .expect("group should stay live")
            .pipelines;
        assert!(live_pipelines.contains_key(&PipelineId::from("b_good")));
        assert!(!live_pipelines.contains_key(&PipelineId::from("a_bad")));
    }
    shut_down_test_instances(&runtime);
}

/// Scenario: one reconcile creates a pipeline whose receiver is held before
/// readiness and a healthy pipeline that sorts after it.
/// Guarantees: the second rollout starts and commits while the first is still
/// held, so creates are not serialized; once released, both succeed and are
/// reported in plan order.
#[test]
fn reconcile_engine_config_starts_rollouts_concurrently() {
    let _delayed_lock = DELAYED_READY_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    reset_delayed_ready_receiver();

    let runtime = test_runtime_with_factory(
        &reconcile_create_config(&[]),
        &RECONCILE_CREATE_TEST_PIPELINE_FACTORY,
    );
    let desired = reconcile_create_config(&[
        (
            "a_held",
            reconcile_create_pipeline_yaml("urn:test:receiver:delayed_ready"),
        ),
        (
            "b_ready",
            reconcile_create_pipeline_yaml("urn:test:receiver:example"),
        ),
    ]);
    let reconcile_runtime = Arc::clone(&runtime);
    let mut reconcile = DelayedReconcileGuard {
        runtime: &runtime,
        worker: Some(thread::spawn(move || {
            reconcile_runtime
                .reconcile_engine_config(reconcile_request(desired, true))
                .expect("reconcile should run every create")
        })),
    };

    let held_key = PipelineKey::new("g1".into(), "a_held".into());
    let ready_key = PipelineKey::new("g1".into(), "b_ready".into());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let committed = {
            let state = runtime
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.logical_pipelines.contains_key(&ready_key)
        };
        if committed && DELAYED_READY_RECEIVER_STARTED.load(Ordering::SeqCst) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "second rollout must commit while the first is held before readiness"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .logical_pipelines
            .contains_key(&held_key),
        "held pipeline must not commit before readiness"
    );
    assert!(
        !reconcile
            .worker
            .as_ref()
            .expect("worker should be owned")
            .is_finished(),
        "reconcile must wait for the held rollout"
    );

    let status = reconcile.join();

    assert_eq!(
        status.state,
        EngineConfigReconcileState::Succeeded,
        "unexpected reconcile result: {:?}",
        status.failure_reason
    );
    assert_eq!(
        status
            .changes
            .iter()
            .map(|change| (
                change.pipeline_id.as_ref().map(|id| id.as_ref()),
                change.state.as_str(),
            ))
            .collect::<Vec<_>>(),
        vec![
            (Some("a_held"), "succeeded"),
            (Some("b_ready"), "succeeded")
        ]
    );
}

/// Scenario: a progress assertion unwinds while a reconcile receiver is held
/// before readiness.
/// Guarantees: the guard releases the receiver, joins reconciliation, and drains
/// the runtime before the shared fixture can be reused.
#[test]
fn reconcile_engine_config_guard_cleans_up_on_unwind() {
    let _delayed_lock = DELAYED_READY_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    reset_delayed_ready_receiver();
    let runtime = test_runtime_with_factory(
        &reconcile_create_config(&[]),
        &RECONCILE_CREATE_TEST_PIPELINE_FACTORY,
    );
    let desired = reconcile_create_config(&[(
        "held",
        reconcile_create_pipeline_yaml("urn:test:receiver:delayed_ready"),
    )]);
    let reconcile_runtime = Arc::clone(&runtime);
    let (completed_tx, completed_rx) = std::sync::mpsc::channel();
    let result = catch_unwind(AssertUnwindSafe(|| {
        let _guard = DelayedReconcileGuard {
            runtime: &runtime,
            worker: Some(thread::spawn(move || {
                let result = reconcile_runtime
                    .reconcile_engine_config(reconcile_request(desired, true))
                    .expect("reconcile should complete during cleanup");
                completed_tx
                    .send(())
                    .expect("completion should be observed");
                result
            })),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !DELAYED_READY_RECEIVER_STARTED.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "receiver must enter startup");
            thread::sleep(Duration::from_millis(10));
        }
        panic!("simulated progress assertion failure");
    }));

    assert_eq!(
        result
            .expect_err("simulated failure should unwind")
            .downcast_ref::<&str>(),
        Some(&"simulated progress assertion failure")
    );
    completed_rx
        .try_recv()
        .expect("reconcile worker must finish");
    assert!(runtime.all_instances_exited());
    assert!(
        runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_rollouts
            .is_empty()
    );
}

/// Scenario: full-config reconciliation changes a startup-owned engine telemetry setting.
/// Guarantees: the request is rejected before committed configuration diverges from runtime behavior.
#[test]
fn reconcile_engine_config_rejects_unsupported_engine_mutation() {
    let config = empty_engine_config();
    let runtime = test_runtime(&config);
    let mut desired = config.clone();
    desired.engine.telemetry.reporting_interval = Duration::from_secs(5);

    let err = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .expect_err("startup-owned engine settings should be rejected");

    match err {
        ControlPlaneError::UnsupportedMutation { message } => {
            assert!(message.contains("engine configuration"));
            assert!(message.contains("restart required"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(runtime.engine_config_snapshot(), config);
}

/// Scenario: one request combines a supported pipeline creation with an unsupported engine change.
/// Guarantees: admission rejects the complete request before recording a rollout or changing config.
#[test]
fn reconcile_engine_config_rejects_mixed_supported_and_unsupported_changes() {
    let config = empty_engine_config();
    let runtime = test_runtime(&config);
    let mut desired = engine_config_with_pipeline(simple_pipeline_yaml());
    desired.engine.telemetry.reporting_interval = Duration::from_secs(5);

    let err = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .expect_err("a partially unsupported request should be rejected as a whole");

    assert!(matches!(err, ControlPlaneError::UnsupportedMutation { .. }));
    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(state.rollouts.is_empty());
    assert_eq!(state.live_config, config);
}

/// Scenario: full reconciliation changes a top-level policy declaration.
/// Guarantees: admission rejects the shared-scope mutation and directs the caller to pipeline scope.
#[test]
fn reconcile_engine_config_rejects_top_level_policy_mutation() {
    let config = empty_engine_config();
    let runtime = test_runtime(&config);
    let desired = OtelDataflowSpec::from_json(
        r#"
{
    "version": "otel_dataflow/v1",
    "policies": {
        "channel_capacity": {
            "control": { "node": 257, "pipeline": 256 },
            "pdata": 128
        }
    }
}
"#,
    )
    .expect("policy config should parse");

    let err = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .expect_err("top-level policy changes should be rejected");

    match err {
        ControlPlaneError::UnsupportedMutation { message } => {
            assert!(message.contains("top-level or group policy"));
            assert!(message.contains("pipeline-level policies"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(runtime.engine_config_snapshot(), config);
}

/// Scenario: full reconciliation creates an empty group with a policy declaration.
/// Guarantees: the metadata-only group is committed because no running pipeline inherits it.
#[test]
fn reconcile_engine_config_accepts_policy_bearing_empty_group() {
    let config = empty_engine_config();
    let runtime = test_runtime(&config);
    let desired = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
    g1:
        policies:
            runtime_recovery:
                max_restarts: 5
                initial_backoff: 1s
                max_backoff: 5s
                startup_timeout: 1s
                reset_after: 1m
"#,
    )
    .expect("group policy should parse");

    let status = runtime
        .reconcile_engine_config(reconcile_request(desired.clone(), true))
        .expect("policy-bearing empty group should reconcile");

    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(runtime.engine_config_snapshot(), desired);
}

/// Scenario: full reconciliation adds a group policy inherited by an existing pipeline.
/// Guarantees: admission rejects the shared-scope runtime mutation before rollout planning.
#[test]
fn reconcile_engine_config_rejects_group_policy_change_for_existing_pipeline() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    let desired = engine_config_with_group_policy_and_pipeline();

    let err = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .expect_err("group policy changes affecting a pipeline should be rejected");

    assert!(matches!(err, ControlPlaneError::UnsupportedMutation { .. }));
    assert_eq!(runtime.engine_config_snapshot(), config);
}

/// Scenario: full-config reconciliation changes only application-owned engine metadata.
/// Guarantees: metadata commits without requiring a runtime subsystem update.
#[test]
fn reconcile_engine_config_accepts_custom_engine_metadata() {
    let config = empty_engine_config();
    let runtime = test_runtime(&config);
    let mut desired = config.clone();
    _ = desired
        .engine
        .custom
        .insert("fleet".to_owned(), serde_json::json!("canary"));

    let status = runtime
        .reconcile_engine_config(reconcile_request(desired.clone(), true))
        .expect("custom engine metadata should reconcile");

    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(runtime.engine_config_snapshot(), desired);
}

/// Scenario: full-config reconciliation changes only a declared topic's description.
/// Guarantees: metadata updates without requiring topic broker mutation or restart.
#[test]
fn reconcile_engine_config_accepts_topic_description_metadata() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
topics:
  shared: {}
"#,
    )
    .expect("topic config should parse");
    let runtime = test_runtime(&config);
    let desired = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
topics:
  shared:
    description: "shared telemetry"
"#,
    )
    .expect("topic metadata should parse");

    let status = runtime
        .reconcile_engine_config(reconcile_request(desired.clone(), true))
        .expect("topic metadata should reconcile");

    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(runtime.engine_config_snapshot(), desired);
}

/// Scenario: full-config reconciliation changes the process-wide memory limiter policy.
/// Guarantees: live reconciliation requires restart before mutating committed config.
#[test]
fn reconcile_engine_config_rejects_runtime_memory_limiter_mutation() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
policies:
  resources:
    memory_limiter:
      mode: enforce
      source: rss
      check_interval: 1s
      soft_limit: "64 MiB"
      hard_limit: "96 MiB"
groups:
  g1:
    pipelines:
      p1:
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("config should parse");
    let desired = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
policies:
  resources:
    memory_limiter:
      mode: enforce
      source: rss
      check_interval: 1s
      soft_limit: "128 MiB"
      hard_limit: "192 MiB"
groups:
  g1:
    pipelines:
      p1:
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("desired config should parse");
    let runtime = test_runtime(&config);

    let err = runtime
        .reconcile_engine_config(reconcile_request(desired, true))
        .expect_err("memory limiter runtime changes should be rejected");

    match err {
        ControlPlaneError::UnsupportedMutation { message } => {
            assert!(message.contains("process memory limiter"));
            assert!(message.contains("restart required"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(runtime.engine_config_snapshot(), config);
}

/// Scenario: a detached shutdown worker panics before it reaches the normal
/// terminal-state bookkeeping path.
/// Guarantees: the shutdown is forced into a failed terminal state and the
/// logical pipeline no longer stays blocked by a stale active-shutdown entry.
#[test]
fn shutdown_worker_panic_marks_failed_and_clears_conflict() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let plan = runtime
        .prepare_shutdown_plan("g1", "p1", 5)
        .expect("shutdown plan should be accepted");
    runtime
        .insert_shutdown(&plan.pipeline_key, plan.shutdown.clone())
        .expect("shutdown should register");

    runtime.handle_shutdown_worker_panic(
        &plan.pipeline_key,
        &plan.shutdown.shutdown_id,
        "shutdown-g1-p1".to_owned(),
        Box::new("boom"),
    );

    let status = runtime
        .shutdown_status_snapshot(&plan.shutdown.shutdown_id)
        .expect("shutdown should remain queryable");
    assert_eq!(status.state, "failed");
    assert!(
        status
            .failure_reason
            .as_deref()
            .is_some_and(|message| message.contains("shutdown worker panicked: boom"))
    );
    assert!(
        status
            .failure_reason
            .as_deref()
            .is_some_and(|message| !message.contains("backtrace:"))
    );

    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(!state.active_shutdowns.contains_key(&plan.pipeline_key));
    drop(state);

    let _next_plan = runtime
        .prepare_shutdown_plan("g1", "p1", 5)
        .expect("shutdown conflict should be cleared after panic cleanup");
}

/// Scenario: a shutdown request arrives while the same logical pipeline is
/// already under rollout.
/// Guarantees: shutdown is rejected with a rollout conflict so the rollout
/// controller remains the single owner of that pipeline's lifecycle.
#[test]
fn request_shutdown_pipeline_rejects_active_rollout() {
    let config = engine_config_with_pipeline(
        r#"
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    let mut state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    _ = state
        .active_rollouts
        .insert(pipeline_key, "rollout-42".to_owned());
    drop(state);

    let err = runtime
        .request_shutdown_pipeline("g1", "p1", 5)
        .expect_err("active rollout should conflict");

    assert_eq!(err, ControlPlaneError::RolloutConflict);
}

/// Scenario: a second shutdown request targets a logical pipeline that
/// already has an active shutdown operation.
/// Guarantees: the controller rejects the duplicate request instead of
/// creating competing shutdown records.
#[test]
fn request_shutdown_pipeline_rejects_active_shutdown() {
    let config = engine_config_with_pipeline(
        r#"
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    let shutdown = ShutdownRecord::new(
        "shutdown-0".to_owned(),
        "g1".into(),
        "p1".into(),
        None,
        vec![ShutdownCoreProgress {
            core_id: 0,
            deployment_generation: 0,
            state: "pending".to_owned(),
            updated_at: timestamp_now(),
            detail: None,
        }],
    );
    runtime
        .insert_shutdown(&pipeline_key, shutdown)
        .expect("shutdown should register");

    let err = runtime
        .request_shutdown_pipeline("g1", "p1", 5)
        .expect_err("active shutdown should conflict");

    assert_eq!(err, ControlPlaneError::RolloutConflict);
}

/// Scenario: a shutdown request targets a committed pipeline that currently
/// has no active runtime instances.
/// Guarantees: the controller rejects the request as an invalid already
/// stopped pipeline instead of synthesizing a no-op shutdown operation.
#[test]
fn request_shutdown_pipeline_rejects_already_stopped_pipeline() {
    let config = engine_config_with_pipeline(
        r#"
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let err = runtime
        .request_shutdown_pipeline("g1", "p1", 5)
        .expect_err("already stopped pipeline should be rejected");

    match err {
        ControlPlaneError::InvalidRequest { message } => {
            assert!(message.contains("already stopped"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

/// Scenario: dfctl explicitly requests shutdown of an active logical pipeline.
/// Guarantees: immediate, polled, and terminal shutdown status retain the dfctl initiator.
#[test]
fn explicit_shutdown_retains_initiator_in_status() {
    let config = engine_config_with_pipeline(
        r#"
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let mut notifications =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let control_plane = runtime.control_plane();

    let initial = control_plane
        .shutdown_pipeline("g1", "p1", 5, PipelineShutdownInitiator::Dfctl)
        .expect("shutdown request should be accepted");

    assert_eq!(initial.initiator, Some(PipelineShutdownInitiator::Dfctl));
    assert_eq!(
        control_plane
            .shutdown_status("g1", "p1", &initial.shutdown_id)
            .expect("shutdown status lookup should succeed")
            .expect("shutdown status should be retained")
            .initiator,
        Some(PipelineShutdownInitiator::Dfctl)
    );
    assert!(matches!(
        wait_for_shutdown_message(&mut notifications),
        RuntimeControlMsg::Shutdown { .. }
    ));

    runtime.note_instance_exit(
        DeployedPipelineKey {
            pipeline_group_id: "g1".into(),
            pipeline_id: "p1".into(),
            core_id: 0,
            deployment_generation: 0,
        },
        RuntimeInstanceExit::Success,
    );
    assert_eq!(
        wait_for_shutdown_state(&runtime, &initial.shutdown_id, "succeeded").initiator,
        Some(PipelineShutdownInitiator::Dfctl)
    );
}

/// Scenario: a worker has closed its shutdown receiver but has not reported its exit.
/// Guarantees: a failed operator stop does not persist stop intent, and cleanup
/// reports an exit timeout rather than treating channel closure as termination.
#[test]
fn closed_shutdown_receiver_is_neither_delivery_nor_exit() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    drop(register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        0,
        0,
        RuntimeInstanceLifecycle::Active,
    ));
    let stop = runtime.request_shutdown_pipeline("g1", "p1", 1).unwrap();
    let failed = wait_for_shutdown_state(&runtime, &stop.shutdown_id, "failed");
    assert!(
        failed
            .failure_reason
            .as_deref()
            .is_some_and(|e| e.contains("Channel is closed"))
    );
    let pipeline = PipelineKey::new("g1".into(), "p1".into());
    assert!(!runtime.state.lock().unwrap().logical_pipelines[&pipeline].operator_stopped);

    let key = deployed_key("g1", "p1", 0, 0);
    let error = runtime.cleanup_instance(&key, 1, "cleanup").unwrap_err();
    assert!(error.contains("timed out waiting"), "{error}");
    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
}

/// Scenario: an instance can only finish after the engine reaches its graceful
/// drain deadline and force-stops unresolved node work.
/// Guarantees: the controller allows bounded post-deadline completion time and
/// does not falsely report the forced runtime exit as a drain timeout.
#[test]
fn shutdown_instance_waits_for_exit_after_graceful_drain_deadline() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let deployed_key = deployed_key("g1", "p1", 0, 0);
    let mut notifications =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    {
        // A rollout retains the terminal runtime record long enough for its
        // worker to observe the exit rather than compacting it immediately.
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        _ = state.active_rollouts.insert(
            PipelineKey::new("g1".into(), "p1".into()),
            "deadline-completion-test".to_owned(),
        );
    }

    let exit_runtime = Arc::clone(&runtime);
    let exit_key = deployed_key.clone();
    let exit_thread = thread::spawn(move || {
        let RuntimeControlMsg::Shutdown { deadline, .. } =
            wait_for_shutdown_message(&mut notifications)
        else {
            panic!("instance should receive shutdown");
        };
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
        exit_runtime.note_instance_exit(exit_key, RuntimeInstanceExit::Success);
    });

    runtime
        .shutdown_instance(&deployed_key, 1, "deadline completion test")
        .expect("forced shutdown should complete during the controller grace period");
    exit_thread.join().expect("exit reporter should not panic");
}

/// Scenario: a shutdown request targets one logical pipeline while other
/// pipelines and exited instances still exist in the runtime registry.
/// Guarantees: only active instances for the requested logical pipeline
/// receive shutdown control messages and relinquish their control senders.
#[test]
fn request_shutdown_pipeline_targets_only_active_instances_for_pipeline() {
    let config = OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
groups:
  g1:
    pipelines:
      p1:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
      p2:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    )
    .expect("config should parse");
    let runtime = test_runtime(&config);
    register_pipeline(&runtime, &config, "g1", "p1");
    register_pipeline(&runtime, &config, "g1", "p2");

    let mut p1_core0 =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let mut p1_core1 =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    let mut p1_exited = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        2,
        0,
        RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Success),
    );
    let mut p2_core0 =
        register_runtime_instance(&runtime, "g1", "p2", 3, 0, RuntimeInstanceLifecycle::Active);

    let _shutdown = runtime
        .request_shutdown_pipeline("g1", "p1", 5)
        .expect("shutdown request should be accepted");

    assert!(matches!(
        wait_for_shutdown_message(&mut p1_core0),
        RuntimeControlMsg::Shutdown { reason, .. } if reason == "pipeline shutdown"
    ));
    assert!(matches!(
        wait_for_shutdown_message(&mut p1_core1),
        RuntimeControlMsg::Shutdown { reason, .. } if reason == "pipeline shutdown"
    ));
    assert!(
        p1_exited.try_recv().is_err(),
        "exited runtime should not receive shutdown"
    );
    assert!(
        p2_core0.try_recv().is_err(),
        "other pipelines must not receive shutdown"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let p1_core0_released = state
            .runtime_instances
            .get(&DeployedPipelineKey {
                pipeline_group_id: "g1".into(),
                pipeline_id: "p1".into(),
                core_id: 0,
                deployment_generation: 0,
            })
            .and_then(|instance| instance.control_sender.as_ref())
            .is_none();
        let p1_core1_released = state
            .runtime_instances
            .get(&DeployedPipelineKey {
                pipeline_group_id: "g1".into(),
                pipeline_id: "p1".into(),
                core_id: 1,
                deployment_generation: 0,
            })
            .and_then(|instance| instance.control_sender.as_ref())
            .is_none();
        let p2_core0_retained = state
            .runtime_instances
            .get(&DeployedPipelineKey {
                pipeline_group_id: "g1".into(),
                pipeline_id: "p2".into(),
                core_id: 3,
                deployment_generation: 0,
            })
            .and_then(|instance| instance.control_sender.as_ref())
            .is_some();
        drop(state);

        if p1_core0_released && p1_core1_released && p2_core0_retained {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for targeted control senders to be released"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

/// Scenario: global shutdown dispatch encounters a send failure for one
/// active runtime instance while other active instances still need the signal.
/// Guarantees: shutdown dispatch is best effort across the whole snapshot:
/// every active sender is attempted, successful sends relinquish their retained
/// control sender, repeated calls do not re-signal instances that already
/// accepted shutdown, and failures are reported only after the full pass.
#[test]
fn request_shutdown_all_attempts_all_active_instances_before_returning_error() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let key0 = deployed_key("g1", "p1", 0, 0);
    let key1 = deployed_key("g1", "p1", 1, 0);
    let key2 = deployed_key("g1", "p1", 2, 0);
    let (sender0, calls0) = recording_admin_sender(None);
    let (sender1, calls1) = recording_admin_sender(Some("simulated send failure"));
    let (sender2, calls2) = recording_admin_sender(None);

    register_runtime_instance_with_sender(
        &runtime,
        key0.clone(),
        sender0,
        RuntimeInstanceLifecycle::Active,
    );
    register_runtime_instance_with_sender(
        &runtime,
        key1.clone(),
        sender1,
        RuntimeInstanceLifecycle::Active,
    );
    register_runtime_instance_with_sender(
        &runtime,
        key2.clone(),
        sender2,
        RuntimeInstanceLifecycle::Active,
    );

    let err = runtime
        .request_shutdown_all(5)
        .expect_err("shutdown-all should report the failed sender after dispatching all sends");

    assert_eq!(
        *calls0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec!["global shutdown".to_owned()]
    );
    assert_eq!(
        *calls1
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec!["global shutdown".to_owned()]
    );
    assert_eq!(
        *calls2
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec!["global shutdown".to_owned()]
    );

    let ControlPlaneError::Internal { message } = err else {
        panic!("unexpected shutdown-all error: {err:?}");
    };
    assert!(message.contains("g1:p1 core=1 generation=0"));
    assert!(message.contains("simulated send failure"));

    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(
        state
            .runtime_instances
            .get(&key0)
            .and_then(|instance| instance.control_sender.as_ref())
            .is_none(),
        "successful shutdown send should release key0 control sender"
    );
    assert!(
        state
            .runtime_instances
            .get(&key1)
            .and_then(|instance| instance.control_sender.as_ref())
            .is_some(),
        "failed shutdown send should retain key1 control sender"
    );
    assert!(
        state
            .runtime_instances
            .get(&key2)
            .and_then(|instance| instance.control_sender.as_ref())
            .is_none(),
        "successful shutdown send should release key2 control sender"
    );
    drop(state);

    // The first pass released the control sender for successful instances, so
    // a retry should only reattempt the instance whose shutdown send failed.
    let err = runtime
        .request_shutdown_all(5)
        .expect_err("shutdown-all retry should still report the failed sender");

    let ControlPlaneError::Internal { message } = err else {
        panic!("unexpected shutdown-all retry error: {err:?}");
    };
    assert!(message.contains("g1:p1 core=1 generation=0"));
    assert!(message.contains("simulated send failure"));
    assert_eq!(
        *calls0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec!["global shutdown".to_owned()]
    );
    assert_eq!(
        *calls1
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec!["global shutdown".to_owned(), "global shutdown".to_owned()]
    );
    assert_eq!(
        *calls2
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec!["global shutdown".to_owned()]
    );
}

/// Scenario: global shutdown includes regular producer instances and the
/// engine's system observability instance.
/// Guarantees: all regular instances receive shutdown first, and the system
/// observability sender is not called until every regular instance reports its
/// terminal exit, preserving their final internal telemetry.
#[test]
fn request_shutdown_all_retries_failed_sends() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let key0 = deployed_key("g1", "p1", 0, 0);

    // Fails on the first try, succeeds on the second try.
    let (sender0, calls0) = retrying_admin_sender(1);

    register_runtime_instance_with_sender(
        &runtime,
        key0.clone(),
        sender0,
        RuntimeInstanceLifecycle::Active,
    );

    // First attempt should fail.
    let err = runtime
        .request_shutdown_all(5)
        .expect_err("shutdown-all should report the failed sender");

    let ControlPlaneError::Internal { message } = err else {
        panic!("unexpected shutdown-all error: {err:?}");
    };
    assert!(message.contains("g1:p1 core=0 generation=0"));
    assert!(message.contains("simulated send failure"));

    // Sender should still be retained because it failed.
    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(
        state
            .runtime_instances
            .get(&key0)
            .and_then(|instance| instance.control_sender.as_ref())
            .is_some(),
        "failed shutdown send should retain control sender"
    );
    drop(state);

    // Second attempt should succeed.
    runtime
        .request_shutdown_all(5)
        .expect("retry should succeed");

    // Sender should now be released.
    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(
        state
            .runtime_instances
            .get(&key0)
            .and_then(|instance| instance.control_sender.as_ref())
            .is_none(),
        "successful shutdown send should release control sender"
    );
    drop(state);

    // Should have been called twice.
    assert_eq!(
        *calls0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec!["global shutdown".to_owned(), "global shutdown".to_owned()]
    );
}

#[test]
fn register_launched_instance_retries_failed_sends() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let key0 = deployed_key("g1", "p1", 0, 0);

    // First request global shutdown.
    let _ = runtime.request_shutdown_all(5);

    // Fails on the first try (during late registration), succeeds on the second try.
    let (sender0, calls0) = retrying_admin_sender(1);

    let context_bindings = {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(&state.latest_context_bindings)
    };

    let launched = LaunchedPipelineThread {
        core_allocation_strategy: CoreAllocationStrategy::AllCores,
        coordinator_owner: None,
        pipeline_key: key0.clone(),
        control_sender: sender0,
        context_bindings,
        startup_ready: Arc::new(AtomicBool::new(false)),
        _marker: std::marker::PhantomData,
    };

    // Late registration should attempt to send shutdown immediately, which will fail.
    runtime.register_launched_instance(launched);

    // Sender should still be retained because it failed.
    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(
        state
            .runtime_instances
            .get(&key0)
            .and_then(|instance| instance.control_sender.as_ref())
            .is_some(),
        "failed late-registration shutdown send should retain control sender"
    );
    drop(state);

    // Second attempt via explicit request_shutdown_all should succeed.
    runtime
        .request_shutdown_all(5)
        .expect("retry should succeed");

    // Sender should now be released.
    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(
        state
            .runtime_instances
            .get(&key0)
            .and_then(|instance| instance.control_sender.as_ref())
            .is_none(),
        "successful shutdown send should release control sender"
    );
    drop(state);

    // Should have been called twice.
    assert_eq!(
        *calls0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![
            "global shutdown (late registration)".to_owned(),
            "global shutdown".to_owned()
        ]
    );
}

#[test]
fn register_launched_instance_respects_global_shutdown_timeout() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let key0 = deployed_key("g1", "p1", 0, 0);

    // First request global shutdown with a specific timeout.
    let _ = runtime.request_shutdown_all(30);

    let (sender0, notifications) = deadline_notifying_admin_sender();
    let context_bindings = {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(&state.latest_context_bindings)
    };

    let launched = LaunchedPipelineThread {
        core_allocation_strategy: CoreAllocationStrategy::AllCores,
        coordinator_owner: None,
        pipeline_key: key0,
        control_sender: sender0,
        context_bindings,
        startup_ready: Arc::new(AtomicBool::new(false)),
        _marker: std::marker::PhantomData,
    };

    // Late registration should immediately receive a shutdown signal.
    runtime.register_launched_instance(launched);

    let (reason, deadline) = notifications
        .recv()
        .expect("should receive shutdown signal");
    assert_eq!(reason, "global shutdown (late registration)");

    // Deadline should be ~30 seconds from now.
    let diff = deadline.duration_since(Instant::now());
    assert!(
        diff.as_secs() > 25 && diff.as_secs() <= 31,
        "deadline should respect the original global shutdown timeout (30s), got {}s",
        diff.as_secs()
    );
}

#[test]
fn request_shutdown_all_stops_observability_after_regular_instances_exit() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let regular_key0 = deployed_key("g1", "p1", 0, 0);
    let regular_key1 = deployed_key("g1", "p1", 1, 0);
    let observability_key = deployed_key(
        SYSTEM_PIPELINE_GROUP_ID,
        SYSTEM_OBSERVABILITY_PIPELINE_ID,
        2,
        0,
    );
    let (regular_sender0, regular_notifications0) = notifying_admin_sender();
    let (regular_sender1, regular_notifications1) = notifying_admin_sender();
    let (observability_sender, observability_notifications) = deadline_notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        regular_key0.clone(),
        regular_sender0,
        RuntimeInstanceLifecycle::Active,
    );
    register_runtime_instance_with_sender(
        &runtime,
        regular_key1.clone(),
        regular_sender1,
        RuntimeInstanceLifecycle::Active,
    );
    register_runtime_instance_with_sender(
        &runtime,
        observability_key.clone(),
        observability_sender,
        RuntimeInstanceLifecycle::Active,
    );

    let shutdown_runtime = Arc::clone(&runtime);
    let (shutdown_result_tx, shutdown_result_rx) = std::sync::mpsc::channel();
    let shutdown_thread = thread::spawn(move || {
        shutdown_result_tx
            .send(shutdown_runtime.request_shutdown_all(5))
            .expect("shutdown result receiver should remain open");
    });

    assert_eq!(
        regular_notifications0
            .recv_timeout(Duration::from_secs(1))
            .expect("first regular instance should receive shutdown"),
        "global shutdown"
    );
    assert_eq!(
        regular_notifications1
            .recv_timeout(Duration::from_secs(1))
            .expect("second regular instance should receive shutdown"),
        "global shutdown"
    );
    shutdown_result_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("shutdown dispatch should return before regular instances exit")
        .expect("initial shutdown dispatch should succeed");
    shutdown_thread
        .join()
        .expect("global shutdown dispatch thread should join");
    assert!(
        observability_notifications.try_recv().is_err(),
        "observability must remain active while regular instances drain"
    );

    runtime.note_instance_exit(regular_key0, RuntimeInstanceExit::Success);
    assert!(
        observability_notifications.try_recv().is_err(),
        "one remaining regular instance must keep observability active"
    );
    runtime.note_instance_exit(regular_key1, RuntimeInstanceExit::Success);

    let (reason, deadline) = observability_notifications
        .recv_timeout(Duration::from_secs(1))
        .expect("observability should receive shutdown after producers exit");
    assert_eq!(reason, "global shutdown");
    assert!(
        deadline.saturating_duration_since(Instant::now()) > Duration::from_secs(4),
        "observability should receive the caller's five-second shutdown budget"
    );
    runtime.note_instance_exit(observability_key, RuntimeInstanceExit::Success);
    assert!(
        runtime.wait_for_global_shutdown_completion(),
        "the phased shutdown coordinator should complete after observability exits"
    );
    assert!(runtime.all_instances_exited());

    runtime
        .request_shutdown_all(5)
        .expect("repeated global shutdown should remain idempotent");
    assert!(regular_notifications0.try_recv().is_err());
    assert!(regular_notifications1.try_recv().is_err());
    assert!(observability_notifications.try_recv().is_err());
}

/// Scenario: regular pipelines have exited but the controller is still reporting final metrics.
/// Guarantees: the main wait wakes without stopping observability, which shuts down only after
/// the controller releases its telemetry guard.
#[test]
fn request_shutdown_all_waits_for_controller_telemetry() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let regular_key = deployed_key("g1", "p1", 0, 0);
    let observability_key = deployed_key(
        SYSTEM_PIPELINE_GROUP_ID,
        SYSTEM_OBSERVABILITY_PIPELINE_ID,
        1,
        0,
    );
    let (regular_sender, _regular_notifications) = notifying_admin_sender();
    let (observability_sender, notifications) = notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        regular_key.clone(),
        regular_sender,
        RuntimeInstanceLifecycle::Active,
    );
    register_runtime_instance_with_sender(
        &runtime,
        observability_key.clone(),
        observability_sender,
        RuntimeInstanceLifecycle::Active,
    );
    let guard = runtime.hold_controller_telemetry();
    runtime.request_shutdown_all(5).expect("shutdown accepted");
    runtime.note_instance_exit(regular_key, RuntimeInstanceExit::Success);

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let waiter_runtime = Arc::clone(&runtime);
    let waiter = thread::spawn(move || {
        waiter_runtime.wait_until_global_shutdown_drains_or_released();
        ready_tx
            .send(())
            .expect("controller wait receiver remains open");
    });
    ready_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("controller can report before observability exits");
    waiter.join().expect("controller wait completes");
    assert!(
        notifications
            .recv_timeout(Duration::from_millis(25))
            .is_err()
    );
    assert!(!runtime.all_instances_exited());

    drop(guard);
    assert_eq!(
        notifications
            .recv_timeout(Duration::from_secs(1))
            .expect("observability shuts down after final reporting"),
        "global shutdown"
    );
    runtime.note_instance_exit(observability_key, RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());
}

/// Scenario: a controller telemetry guard is still held when its deadline expires.
/// Guarantees: the coordinator does not wait indefinitely and guard drop releases subsequent waits.
#[test]
fn controller_telemetry_wait_is_bounded_and_released_on_drop() {
    let runtime = test_runtime(&empty_engine_config());
    let guard = runtime.hold_controller_telemetry();
    assert!(!runtime.wait_for_controller_telemetry(Instant::now()));
    drop(guard);
    assert!(runtime.wait_for_controller_telemetry(Instant::now()));
}

/// Scenario: the coordinator's wait for the controller telemetry guard times out, and the
/// controller releases the guard only after that coordinator has returned.
/// Guarantees: the timeout records no run error and sends observability no shutdown, and
/// a later shutdown request after the guard is released stops observability.
#[test]
fn controller_telemetry_timeout_leaves_observability_for_a_later_request() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let regular_key = deployed_key("g1", "p1", 0, 0);
    let observability_key = deployed_key(
        SYSTEM_PIPELINE_GROUP_ID,
        SYSTEM_OBSERVABILITY_PIPELINE_ID,
        1,
        0,
    );
    let (regular_sender, _regular_notifications) = notifying_admin_sender();
    let (observability_sender, notifications) = notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        regular_key.clone(),
        regular_sender,
        RuntimeInstanceLifecycle::Active,
    );
    register_runtime_instance_with_sender(
        &runtime,
        observability_key.clone(),
        observability_sender,
        RuntimeInstanceLifecycle::Active,
    );
    assert!(!runtime.only_observability_active());
    let guard = runtime.hold_controller_telemetry();
    runtime.request_shutdown_all(1).expect("shutdown accepted");
    runtime.note_instance_exit(regular_key, RuntimeInstanceExit::Success);

    // Returns once the coordinator gives up on the guard (1 s timeout plus the test grace).
    assert!(runtime.wait_for_global_shutdown_completion());
    assert!(
        notifications
            .recv_timeout(Duration::from_millis(25))
            .is_err()
    );
    assert!(runtime.only_observability_active());
    assert!(
        runtime.take_runtime_error().is_none(),
        "a late telemetry handoff is retried, not a run error"
    );

    drop(guard);
    runtime
        .request_shutdown_all(1)
        .expect("a retry after the guard release is accepted");
    assert_eq!(
        notifications
            .recv_timeout(Duration::from_secs(1))
            .expect("observability shuts down once the guard is released"),
        "global shutdown"
    );
    runtime.note_instance_exit(observability_key, RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());
    assert!(runtime.all_instances_exited());
}

/// Scenario: a producer misses its shutdown deadline while observability is still running.
/// Guarantees: observability remains available for bounded terminal reporting before it stops.
#[test]
fn request_shutdown_all_keeps_observability_active_when_producer_times_out() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let regular_key = deployed_key("g1", "p1", 0, 0);
    let observability_key = deployed_key(
        SYSTEM_PIPELINE_GROUP_ID,
        SYSTEM_OBSERVABILITY_PIPELINE_ID,
        1,
        0,
    );
    let (regular_sender, regular_notifications) = notifying_admin_sender();
    let (observability_sender, observability_notifications) = notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        regular_key.clone(),
        regular_sender,
        RuntimeInstanceLifecycle::Active,
    );
    register_runtime_instance_with_sender(
        &runtime,
        observability_key.clone(),
        observability_sender,
        RuntimeInstanceLifecycle::Active,
    );

    runtime
        .request_shutdown_all(1)
        .expect("initial shutdown dispatch should succeed");
    let _ = regular_notifications
        .recv_timeout(Duration::from_secs(1))
        .expect("regular producer should receive shutdown");
    assert!(
        observability_notifications
            .recv_timeout(Duration::from_millis(1_200))
            .is_err(),
        "observability must remain active when a producer misses its deadline"
    );

    runtime.note_instance_exit(regular_key, RuntimeInstanceExit::Success);
    runtime
        .request_shutdown_all(1)
        .expect("a later request should retry the restored observability sender");
    let _ = observability_notifications
        .recv_timeout(Duration::from_secs(1))
        .expect("observability should stop once the producer has exited");
    runtime.note_instance_exit(observability_key, RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());
    assert!(runtime.all_instances_exited());
}

/// Scenario: all targeted runtime instances exit cleanly after a pipeline
/// shutdown request is accepted.
/// Guarantees: the shutdown record reaches `succeeded`, tracks per-core
/// completion, and removes the active shutdown lock for that pipeline.
#[test]
fn request_shutdown_pipeline_tracks_completion() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let mut core0 =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let mut core1 =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);

    let shutdown = runtime
        .request_shutdown_pipeline("g1", "p1", 5)
        .expect("shutdown request should be accepted");
    assert_eq!(shutdown.state, "pending");

    assert!(matches!(
        wait_for_shutdown_message(&mut core0),
        RuntimeControlMsg::Shutdown { reason, .. } if reason == "pipeline shutdown"
    ));
    assert!(matches!(
        wait_for_shutdown_message(&mut core1),
        RuntimeControlMsg::Shutdown { reason, .. } if reason == "pipeline shutdown"
    ));

    runtime.note_instance_exit(
        DeployedPipelineKey {
            pipeline_group_id: "g1".into(),
            pipeline_id: "p1".into(),
            core_id: 0,
            deployment_generation: 0,
        },
        RuntimeInstanceExit::Success,
    );
    {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            state.runtime_instances.contains_key(&DeployedPipelineKey {
                pipeline_group_id: "g1".into(),
                pipeline_id: "p1".into(),
                core_id: 0,
                deployment_generation: 0,
            }),
            "active shutdown should retain exited instances until completion"
        );
    }
    runtime.note_instance_exit(
        DeployedPipelineKey {
            pipeline_group_id: "g1".into(),
            pipeline_id: "p1".into(),
            core_id: 1,
            deployment_generation: 0,
        },
        RuntimeInstanceExit::Success,
    );

    let status = wait_for_shutdown_state(&runtime, &shutdown.shutdown_id, "succeeded");
    assert_eq!(status.cores.len(), 2);
    assert!(status.cores.iter().all(|core| core.state == "exited"));

    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(
        !state
            .active_shutdowns
            .contains_key(&PipelineKey::new("g1".into(), "p1".into()))
    );
    assert!(!state.runtime_instances.contains_key(&DeployedPipelineKey {
        pipeline_group_id: "g1".into(),
        pipeline_id: "p1".into(),
        core_id: 0,
        deployment_generation: 0,
    }));
    assert!(!state.runtime_instances.contains_key(&DeployedPipelineKey {
        pipeline_group_id: "g1".into(),
        pipeline_id: "p1".into(),
        core_id: 1,
        deployment_generation: 0,
    }));
}

/// Scenario: a pipeline shutdown request is accepted but the targeted
/// runtime instance never exits before the shutdown deadline.
/// Guarantees: the shutdown record transitions to `failed`, preserves the
/// timeout reason, and records the failed per-core state for callers.
#[test]
fn request_shutdown_pipeline_tracks_timeout_failure() {
    let config = engine_config_with_pipeline(
        r#"
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let mut core0 =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let shutdown = runtime
        .request_shutdown_pipeline("g1", "p1", 1)
        .expect("shutdown request should be accepted");
    assert!(matches!(
        wait_for_shutdown_message(&mut core0),
        RuntimeControlMsg::Shutdown { reason, .. } if reason == "pipeline shutdown"
    ));

    let status = wait_for_shutdown_state(&runtime, &shutdown.shutdown_id, "failed");
    assert!(
        status
            .failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("timed out waiting"))
    );
    assert_eq!(status.cores.len(), 1);
    assert_eq!(status.cores[0].state, "failed");
}

/// Scenario: terminal rollout history grows beyond the retention cap for one
/// logical pipeline while another pipeline also retains rollout history.
/// Guarantees: eviction is oldest-first and scoped per logical pipeline rather
/// than dropping unrelated rollout history.
#[test]
fn terminal_rollout_history_is_bounded_per_pipeline() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    let other_pipeline_key = PipelineKey::new("g1".into(), "p2".into());

    let mut state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for index in 0..=TERMINAL_ROLLOUT_RETENTION_LIMIT {
        let rollout_id = format!("rollout-{index}");
        _ = state.rollouts.insert(
            rollout_id.clone(),
            terminal_rollout_record("g1", "p1", &rollout_id),
        );
        ControllerRuntime::<()>::record_terminal_rollout_locked(
            &mut state,
            &pipeline_key,
            &rollout_id,
            Instant::now(),
        );
    }

    let other_rollout_id = "rollout-other".to_owned();
    _ = state.rollouts.insert(
        other_rollout_id.clone(),
        terminal_rollout_record("g1", "p2", &other_rollout_id),
    );
    ControllerRuntime::<()>::record_terminal_rollout_locked(
        &mut state,
        &other_pipeline_key,
        &other_rollout_id,
        Instant::now(),
    );

    assert!(!state.rollouts.contains_key("rollout-0"));
    assert!(state.rollouts.contains_key("rollout-1"));
    assert!(state.rollouts.contains_key(&other_rollout_id));
    assert_eq!(
        state
            .terminal_rollouts
            .get(&pipeline_key)
            .map(|queue| queue.len()),
        Some(TERMINAL_ROLLOUT_RETENTION_LIMIT)
    );
    assert_eq!(
        state
            .terminal_rollouts
            .get(&other_pipeline_key)
            .map(|queue| queue.len()),
        Some(1)
    );
}

/// Scenario: terminal shutdown history grows beyond the retention cap for one
/// logical pipeline while another pipeline also retains shutdown history.
/// Guarantees: shutdown eviction is oldest-first and scoped per logical
/// pipeline rather than trimming unrelated shutdown history.
#[test]
fn terminal_shutdown_history_is_bounded_per_pipeline() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    let other_pipeline_key = PipelineKey::new("g1".into(), "p2".into());

    let mut state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for index in 0..=TERMINAL_SHUTDOWN_RETENTION_LIMIT {
        let shutdown_id = format!("shutdown-{index}");
        _ = state.shutdowns.insert(
            shutdown_id.clone(),
            terminal_shutdown_record("g1", "p1", &shutdown_id),
        );
        ControllerRuntime::<()>::record_terminal_shutdown_locked(
            &mut state,
            &pipeline_key,
            &shutdown_id,
            Instant::now(),
        );
    }

    let other_shutdown_id = "shutdown-other".to_owned();
    _ = state.shutdowns.insert(
        other_shutdown_id.clone(),
        terminal_shutdown_record("g1", "p2", &other_shutdown_id),
    );
    ControllerRuntime::<()>::record_terminal_shutdown_locked(
        &mut state,
        &other_pipeline_key,
        &other_shutdown_id,
        Instant::now(),
    );

    assert!(!state.shutdowns.contains_key("shutdown-0"));
    assert!(state.shutdowns.contains_key("shutdown-1"));
    assert!(state.shutdowns.contains_key(&other_shutdown_id));
    assert_eq!(
        state
            .terminal_shutdowns
            .get(&pipeline_key)
            .map(|queue| queue.len()),
        Some(TERMINAL_SHUTDOWN_RETENTION_LIMIT)
    );
    assert_eq!(
        state
            .terminal_shutdowns
            .get(&other_pipeline_key)
            .map(|queue| queue.len()),
        Some(1)
    );
}

/// Scenario: terminal rollout and shutdown ids outlive their retention TTL in
/// the controller's in-memory history.
/// Guarantees: history pruning expires those terminal records and subsequent
/// by-id lookups return not found instead of growing unboundedly.
#[test]
fn terminal_operation_history_expires_after_ttl() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    let rollout_id = "rollout-old".to_owned();
    let shutdown_id = "shutdown-old".to_owned();
    let prune_now = Instant::now()
        .checked_add(TERMINAL_OPERATION_RETENTION_TTL + Duration::from_secs(2))
        .expect("synthetic prune deadline should be representable");
    let expired_at = prune_now
        .checked_sub(TERMINAL_OPERATION_RETENTION_TTL + Duration::from_secs(1))
        .expect("synthetic completed_at should be representable");

    {
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let mut rollout = terminal_rollout_record("g1", "p1", &rollout_id);
        rollout.completed_at = Some(expired_at);
        _ = state.rollouts.insert(rollout_id.clone(), rollout);
        state
            .terminal_rollouts
            .entry(pipeline_key.clone())
            .or_default()
            .push_back(rollout_id.clone());

        let mut shutdown = terminal_shutdown_record("g1", "p1", &shutdown_id);
        shutdown.completed_at = Some(expired_at);
        _ = state.shutdowns.insert(shutdown_id.clone(), shutdown);
        state
            .terminal_shutdowns
            .entry(pipeline_key.clone())
            .or_default()
            .push_back(shutdown_id.clone());

        // Use a synthetic future `now` here instead of relying on
        // `Instant::now() - ttl`, which can underflow on Windows near the
        // monotonic clock origin.
        ControllerRuntime::<()>::prune_terminal_operation_history_locked(&mut state, prune_now);
    }

    assert!(runtime.rollout_status_snapshot(&rollout_id).is_none());
    assert!(runtime.shutdown_status_snapshot(&shutdown_id).is_none());

    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(!state.rollouts.contains_key(&rollout_id));
    assert!(!state.shutdowns.contains_key(&shutdown_id));
    assert!(!state.terminal_rollouts.contains_key(&pipeline_key));
    assert!(!state.terminal_shutdowns.contains_key(&pipeline_key));
}

/// Scenario: an instance exits when there is no active rollout or shutdown for
/// its logical pipeline.
/// Guarantees: the controller does not retain that exited runtime instance as
/// history once no active control-plane operation depends on it.
#[test]
fn exited_runtime_instances_without_active_operation_are_pruned_immediately() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let deployed_key = DeployedPipelineKey {
        pipeline_group_id: "g1".into(),
        pipeline_id: "p1".into(),
        core_id: 0,
        deployment_generation: 0,
    };
    runtime.note_instance_exit(deployed_key.clone(), RuntimeInstanceExit::Success);

    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(!state.runtime_instances.contains_key(&deployed_key));
}

/// Scenario: a runtime thread reports exit before the controller finishes
/// registering the launched instance as active.
/// Guarantees: early exit bookkeeping is reconciled during registration, so
/// active-instance tracking does not leak and the pending-exit entry is cleared.
#[test]
fn register_launched_instance_reconciles_early_exit_without_leaking_active_count() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);

    let deployed_key = deployed_key("g1", "p1", 0, 0);
    runtime.note_instance_exit(deployed_key.clone(), RuntimeInstanceExit::Success);

    runtime.register_launched_instance(launched_runtime_instance(&runtime, "g1", "p1", 0, 0));

    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(state.active_instances, 0);
    assert!(!state.pending_instance_exits.contains_key(&deployed_key));
    assert!(!state.runtime_instances.contains_key(&deployed_key));
}

/// Scenario: a controller extension fails at runtime while a pipeline instance
/// is still active and never drains (e.g. the graceful shutdown request stalls).
/// Guarantees: `release_instance_wait` unblocks `wait_until_all_instances_exit`
/// unconditionally, so the main controller thread proceeds to teardown instead
/// of hanging. Regression test for the removed `thread::park`/`unpark` escape
/// hatch -- the condvar wait is now the only wake path and must honor the latch.
#[test]
fn release_instance_wait_unblocks_wait_with_active_instances() {
    let runtime = test_runtime(&empty_engine_config());

    // Simulate a launched, still-active pipeline instance that never exits.
    runtime.register_launched_instance(launched_runtime_instance(&runtime, "g1", "p1", 0, 0));
    assert_eq!(
        runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_instances,
        1
    );

    let waiter = {
        let runtime = Arc::clone(&runtime);
        thread::spawn(move || runtime.wait_until_all_instances_exit())
    };

    // The waiter must stay blocked while the instance is active and unreleased.
    thread::sleep(Duration::from_millis(100));
    assert!(
        !waiter.is_finished(),
        "waiter should block while an instance is active"
    );

    // Fatal-shutdown escape hatch: release the wait without the instance draining.
    runtime.release_instance_wait();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !waiter.is_finished() {
        assert!(
            Instant::now() < deadline,
            "release_instance_wait did not unblock wait_until_all_instances_exit"
        );
        thread::sleep(Duration::from_millis(25));
    }
    waiter.join().expect("waiter thread should not panic");

    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(
        state.active_instances, 1,
        "release must not fabricate an instance exit"
    );
    assert!(state.instance_wait_released);
}

/// Scenario: standard engine mode has no active pipeline instances and has not received shutdown.
/// Guarantees: the lifecycle wait remains blocked until an explicit global shutdown is requested.
#[test]
fn global_shutdown_wait_keeps_an_empty_engine_alive() {
    let runtime = test_runtime(&empty_engine_config());

    let waiter = {
        let runtime = Arc::clone(&runtime);
        thread::spawn(move || runtime.wait_until_global_shutdown_drains_or_released())
    };

    thread::sleep(Duration::from_millis(100));
    assert!(
        !waiter.is_finished(),
        "an empty engine should remain alive before global shutdown"
    );

    runtime
        .request_shutdown_all(1)
        .expect("empty engine should accept global shutdown");
    waiter.join().expect("lifecycle waiter should not panic");
}

/// Scenario: a completed rollout has advanced the committed active generation,
/// but observed state still contains the older generation for the same core.
/// Guarantees: controller cleanup compacts observed state to the selected
/// active generation so retained instance memory no longer grows with rollout
/// count after completion.
#[test]
fn prune_pipeline_runtime_and_history_compacts_observed_state_to_active_generation() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);

    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    report_ready(&runtime, deployed_key("g1", "p1", 0, 0));
    report_ready(&runtime, deployed_key("g1", "p1", 0, 1));
    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status.per_instance().len() == 2
    });
    assert!(status.instance_status(0, 0).is_some());
    assert!(status.instance_status(0, 1).is_some());

    runtime
        .observed_state_store
        .set_pipeline_active_generation(pipeline_key.clone(), 1);
    runtime.prune_pipeline_runtime_and_history(&pipeline_key);

    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status.per_instance().len() == 1
    });
    assert!(status.instance_status(0, 1).is_some());
    assert!(status.instance_status(0, 0).is_none());
}

/// Scenario: a logical pipeline has fully shut down and observed state still
/// contains an older generation alongside the final stopped generation.
/// Guarantees: controller cleanup keeps the last stopped generation per core so
/// `/status` remains useful after shutdown while superseded generations are
/// released.
#[test]
fn prune_pipeline_runtime_and_history_keeps_last_stopped_generation_view() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);

    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    report_stopped(&runtime, deployed_key("g1", "p1", 0, 0));
    report_stopped(&runtime, deployed_key("g1", "p1", 0, 1));
    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status.per_instance().len() == 2
    });
    assert!(status.instance_status(0, 0).is_some());
    assert!(status.instance_status(0, 1).is_some());

    runtime
        .observed_state_store
        .set_pipeline_active_generation(pipeline_key.clone(), 1);
    runtime.prune_pipeline_runtime_and_history(&pipeline_key);

    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status.per_instance().len() == 1
    });
    assert_eq!(status.total_cores(), 1);
    assert_eq!(status.running_cores(), 0);
    assert!(matches!(
        status
            .instance_status(0, 1)
            .expect("latest stopped generation should remain")
            .phase(),
        PipelinePhase::Stopped
    ));
    assert!(status.instance_status(0, 0).is_none());
}

/// Scenario: a pure resize-down retires one core without changing the active
/// generation, and observed state still retains both core instances on that
/// same generation.
/// Guarantees: controller cleanup compacts observed state to the committed
/// active core footprint so `/status` stops counting the drained core as
/// serving after the resize completes.
#[test]
fn prune_pipeline_runtime_and_history_compacts_resize_down_same_generation() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);

    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    report_ready(&runtime, deployed_key("g1", "p1", 0, 0));
    report_stopped(&runtime, deployed_key("g1", "p1", 1, 0));
    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status.per_instance().len() == 2
    });
    assert_eq!(status.total_cores(), 2);
    assert_eq!(status.running_cores(), 1);
    assert!(status.instance_status(0, 0).is_some());
    assert!(status.instance_status(1, 0).is_some());

    runtime
        .observed_state_store
        .set_pipeline_active_cores(pipeline_key.clone(), [0]);
    runtime.prune_pipeline_runtime_and_history(&pipeline_key);

    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status.per_instance().len() == 1
    });
    assert_eq!(status.total_cores(), 1);
    assert_eq!(status.running_cores(), 1);
    assert!(status.instance_status(0, 0).is_some());
    assert!(status.instance_status(1, 0).is_none());
}

/// Scenario: a runtime instance exits while a shutdown operation for the same
/// logical pipeline is still active and observed state contains overlapping
/// generations.
/// Guarantees: observed state is not compacted early, so controller wait paths
/// can continue reading generation-specific status until the shutdown finishes.
#[test]
fn note_instance_exit_does_not_compact_observed_state_while_shutdown_is_active() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);

    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    report_ready(&runtime, deployed_key("g1", "p1", 0, 0));
    report_ready(&runtime, deployed_key("g1", "p1", 0, 1));
    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status.per_instance().len() == 2
    });
    assert!(status.instance_status(0, 0).is_some());
    assert!(status.instance_status(0, 1).is_some());

    {
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = state
            .active_shutdowns
            .insert(pipeline_key.clone(), "shutdown-0".to_owned());
    }

    runtime.note_instance_exit(deployed_key("g1", "p1", 0, 0), RuntimeInstanceExit::Success);

    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status.per_instance().len() == 2
    });
    assert!(status.instance_status(0, 0).is_some());
    assert!(status.instance_status(0, 1).is_some());
}

/// Scenario: a watched runtime thread panics during an explicit operation after
/// the runtime instance has already been admitted and marked ready.
/// Guarantees: the public runtime error message stays short while the recent
/// event stores richer panic diagnostics in `ErrorSummary::source`.
#[test]
fn runtime_thread_panic_populates_error_source_in_observed_status() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);

    let deployed_key = deployed_key("g1", "p1", 0, 0);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    report_ready(&runtime, deployed_key.clone());

    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    let _ = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        matches!(
            status
                .instance_status(0, 0)
                .map(|instance| instance.phase()),
            Some(PipelinePhase::Running)
        )
    });
    {
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        _ = state
            .active_rollouts
            .insert(pipeline_key.clone(), "diagnostic-test".to_owned());
    }

    runtime.note_instance_exit(
        deployed_key,
        RuntimeInstanceExit::Error(RuntimeInstanceError::from_panic(PanicReport::capture(
            "runtime thread",
            Box::new("boom"),
            Some("pipeline-g1-p1-core-0".to_owned()),
            Some(11),
            Some(0),
        ))),
    );

    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        matches!(
            status
                .instance_status(0, 0)
                .map(|instance| instance.phase()),
            Some(PipelinePhase::Failed(_))
        )
    });
    let json = serde_json::to_value(&status).expect("status should serialize");
    let recent_event = &json["instances"][0]["status"]["recentEvents"][0]["Engine"];
    let error = &recent_event["type"]["Error"]["RuntimeError"]["Pipeline"];
    assert_eq!(
        recent_event["message"],
        "Pipeline encountered a runtime error."
    );
    assert_eq!(error["error_kind"], "panic");
    assert_eq!(error["message"], "runtime thread panicked: boom");
    let source = error["source"]
        .as_str()
        .expect("runtime panic source should be serialized");
    assert!(source.contains("thread_name=pipeline-g1-p1-core-0"));
    assert!(source.contains("thread_id=11"));
    assert!(source.contains("core_id=0"));
    assert!(source.contains("backtrace:"));
}

static LAUNCH_STARTED: AtomicUsize = AtomicUsize::new(0);
static LAUNCH_PROCEED: AtomicBool = AtomicBool::new(true);

fn blocking_create(
    _pipeline_ctx: PipelineContext,
    node: otel_arrow_dfe_engine::node::NodeId,
    node_config: Arc<NodeUserConfig>,
    receiver_config: &ReceiverConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
    if !LAUNCH_PROCEED.load(Ordering::SeqCst) {
        let _ = LAUNCH_STARTED.fetch_add(1, Ordering::SeqCst);
        while !LAUNCH_PROCEED.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(ReceiverWrapper::local(
        RecoveryTestReceiver,
        node,
        node_config,
        receiver_config,
    ))
}

/// Scenario: shutdown is requested while a pipeline instance is still starting
/// and has not yet been registered in the controller's runtime instances map.
/// Guarantees: shutdown completion waits for the launch to finish and register,
/// so it doesn't incorrectly return early with a 200 OK before the instance
/// is even tracked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn has_active_instances_checks_multiple_state_fields() {
    LAUNCH_STARTED.store(0, Ordering::SeqCst);
    LAUNCH_PROCEED.store(false, Ordering::SeqCst);

    let receiver_factories: &'static [ReceiverFactory<()>] = Box::leak(Box::new(vec![
        ReceiverFactory {
            name: "urn:test:receiver:example",
            create: blocking_create,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
            work_coordinators: None,
            context_declarations: None,
        },
        ReceiverFactory {
            name: "urn:otel:receiver:internal_telemetry",
            create: test_receiver_create,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
            work_coordinators: None,
            context_declarations: None,
        },
    ]));
    let test_factory = Box::leak(Box::new(PipelineFactory::new(
        receiver_factories,
        TEST_PROCESSOR_FACTORIES,
        RECOVERY_TEST_EXPORTER_FACTORIES,
        &[],
    )));

    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime_with_factory(&config, test_factory);

    let control_plane = runtime.control_plane();
    let control_plane_clone = control_plane.clone();
    let config_clone = config.clone();

    let _reconcile_task = tokio::spawn(async move {
        let req = reconcile_request(config_clone, false);
        let _ = control_plane_clone.reconcile_engine_config(req).unwrap();
    });

    // Wait for the pipeline creation to begin and block
    let start_wait = Instant::now();
    while LAUNCH_STARTED.load(Ordering::SeqCst) == 0 {
        if start_wait.elapsed() > Duration::from_secs(5) {
            panic!("timeout waiting for launch to start");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // At this point, the instance is launching but NOT yet registered.
    // The "pending lifecycle work" predicate keeps has_active_instances() true.
    assert!(control_plane.has_active_instances());

    // Request shutdown concurrently while launch is paused
    control_plane.shutdown_all(1).unwrap();

    // Verify it does not complete early
    assert!(control_plane.has_active_instances());

    // Allow the launch to finish, which will now register the instance *after* global_shutdown_requested is true.
    LAUNCH_PROCEED.store(true, Ordering::SeqCst);

    // The newly registered instance should immediately receive the shutdown message and exit.
    // We poll has_active_instances until it becomes false (or we timeout).
    let start = Instant::now();
    let mut completed = false;
    while start.elapsed() < Duration::from_secs(5) {
        if !control_plane.has_active_instances() {
            completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        completed,
        "Shutdown did not eventually complete after registration race"
    );
}

/// Scenario: one core in a two-core regular pipeline exits with a runtime error
/// while its sibling remains healthy, then a later rollout is planned.
/// Guarantees: the controller promotes a ready replacement generation only for
/// the failed core, preserves both cores in the serving readiness view, and
/// records each core's actual serving generation for the later rollout.
#[test]
fn runtime_error_recovers_failed_core_on_new_generation() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          runtime_recovery:
            max_restarts: 5
            initial_backoff: 5ms
            max_backoff: 20ms
            startup_timeout: 2s
            reset_after: 50ms
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime_with_factory(&config, &RECOVERY_TEST_PIPELINE_FACTORY);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let _core0_rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let _core1_rx =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    report_ready(&runtime, deployed_key("g1", "p1", 0, 0));
    report_ready(&runtime, deployed_key("g1", "p1", 1, 0));

    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("boom".to_owned())),
    );

    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status
            .instance_status(0, 1)
            .is_some_and(|instance| matches!(instance.phase(), PipelinePhase::Running))
            && status.total_cores() == 2
            && status.running_cores() == 2
    });
    assert!(status.instance_status(1, 0).is_some());
    assert!(status.readiness());

    {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let recovery = state
            .runtime_recoveries
            .get(&(pipeline_key.clone(), 0))
            .expect("recovery state should remain available");
        assert_eq!(recovery.serving_generation, 1);
        assert_eq!(recovery.restart_count, 1);
        assert!(recovery.ready_since.is_some());
        assert!(recovery.worker_id.is_none());
        assert_eq!(state.active_instances, 2);
        assert!(state.first_error.is_none());
    }

    let replacement = config
        .groups
        .get(&PipelineGroupId::from("g1"))
        .and_then(|group| group.pipelines.get(&PipelineId::from("p1")))
        .cloned()
        .expect("replacement pipeline should exist");
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 2,
                drain_timeout_secs: 2,
            },
        )
        .expect("a later rollout should accept mixed serving generations");
    assert_eq!(plan.action, RolloutAction::Replace);
    assert_eq!(plan.current_serving_generations.get(&0), Some(&1));
    assert_eq!(plan.current_serving_generations.get(&1), Some(&0));
    assert!(
        plan.rollout
            .cores
            .iter()
            .any(|core| core.core_id == 0 && core.previous_generation == Some(1))
    );
    assert!(
        plan.rollout
            .cores
            .iter()
            .any(|core| core.core_id == 1 && core.previous_generation == Some(0))
    );

    runtime
        .request_instance_shutdown(
            &deployed_key("g1", "p1", 0, 1),
            2,
            "runtime recovery test cleanup",
        )
        .expect("recovered runtime should accept shutdown");
    runtime.note_instance_exit(deployed_key("g1", "p1", 1, 0), RuntimeInstanceExit::Success);
}

/// Scenario: one serving core fails during rollout reservation and another
/// fails after active rollout insertion, with backoff shorter than both gaps.
/// Guarantees: both recoveries remain deferred through explicit ownership and
/// start only after the rollout releases the pipeline.
#[test]
fn runtime_error_during_rollout_handoff_is_deferred_until_finish() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          runtime_recovery:
            max_restarts: 5
            initial_backoff: 1ms
            max_backoff: 2ms
            startup_timeout: 2s
            reset_after: 1m
          resources:
            core_allocation:
              type: core_count
              count: 2
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime_with_factory(&config, &RECOVERY_TEST_PIPELINE_FACTORY);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let _core0_rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let _core1_rx =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    report_ready(&runtime, deployed_key("g1", "p1", 0, 0));
    report_ready(&runtime, deployed_key("g1", "p1", 1, 0));

    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    let reservation = runtime
        .begin_pipeline_operation_reservation(pipeline_key.clone(), PipelineOperationKind::Rollout)
        .expect("rollout ownership should be reserved");
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("boom".to_owned())),
    );
    thread::sleep(Duration::from_millis(25));

    {
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            state
                .deferred_runtime_recoveries
                .contains_key(&deployed_key("g1", "p1", 0, 0))
        );
        assert!(
            !state
                .runtime_recoveries
                .contains_key(&(pipeline_key.clone(), 0))
        );
        assert_eq!(state.generation_counters.get(&pipeline_key), Some(&1));
        let _ = state
            .active_rollouts
            .insert(pipeline_key.clone(), "rollout-handoff".to_owned());
    }
    drop(reservation);
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 1, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("boom sibling".to_owned())),
    );
    thread::sleep(Duration::from_millis(25));

    {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            state
                .deferred_runtime_recoveries
                .contains_key(&deployed_key("g1", "p1", 0, 0))
        );
        assert!(
            state
                .deferred_runtime_recoveries
                .contains_key(&deployed_key("g1", "p1", 1, 0))
        );
        assert!(
            !state
                .runtime_recoveries
                .contains_key(&(pipeline_key.clone(), 0))
        );
        assert!(
            !state
                .runtime_recoveries
                .contains_key(&(pipeline_key.clone(), 1))
        );
        assert_eq!(state.generation_counters.get(&pipeline_key), Some(&1));
    }

    runtime.finish_rollout(&pipeline_key, "rollout-handoff");
    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status.total_cores() == 2 && status.running_cores() == 2
    });
    assert_eq!(status.total_cores(), 2);
    assert_eq!(status.running_cores(), 2);
    assert!(status.readiness());
    let (core0_generation, core1_generation) = {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(state.deferred_runtime_recoveries.is_empty());
        let core0_generation = state
            .runtime_recoveries
            .get(&(pipeline_key.clone(), 0))
            .expect("core 0 recovery should remain tracked")
            .serving_generation;
        let core1_generation = state
            .runtime_recoveries
            .get(&(pipeline_key.clone(), 1))
            .expect("core 1 recovery should remain tracked")
            .serving_generation;
        (core0_generation, core1_generation)
    };
    let mut generations = [core0_generation, core1_generation];
    generations.sort_unstable();
    assert_eq!(generations, [1, 2]);

    runtime
        .request_instance_shutdown(
            &deployed_key("g1", "p1", 0, core0_generation),
            2,
            "runtime recovery handoff test cleanup",
        )
        .expect("recovered runtime should accept shutdown");
    runtime
        .request_instance_shutdown(
            &deployed_key("g1", "p1", 1, core1_generation),
            2,
            "runtime recovery handoff test cleanup",
        )
        .expect("recovered sibling runtime should accept shutdown");
}

/// Scenario: a failed core already has a recovery worker in long backoff when
/// rollout planning reserves the pipeline and cancels that worker.
/// Guarantees: cancellation preserves the failed serving generation and starts
/// a fresh recovery worker if planning releases ownership without a rollout.
#[test]
fn rollout_reservation_preserves_cancelled_recovery_work() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          runtime_recovery:
            max_restarts: 5
            initial_backoff: 5s
            max_backoff: 5s
            startup_timeout: 1s
            reset_after: 1m
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime_with_factory(&config, &RECOVERY_TEST_PIPELINE_FACTORY);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("boom".to_owned())),
    );

    let reservation = runtime
        .begin_pipeline_operation_reservation(pipeline_key.clone(), PipelineOperationKind::Rollout)
        .expect("rollout ownership should be reserved");
    runtime.cancel_runtime_recoveries_for_pipeline(&pipeline_key);
    {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            state
                .deferred_runtime_recoveries
                .contains_key(&deployed_key("g1", "p1", 0, 0))
        );
        assert!(
            state
                .runtime_recoveries
                .get(&(pipeline_key.clone(), 0))
                .is_some_and(|recovery| recovery.worker_id.is_none())
        );
    }

    drop(reservation);
    {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(state.deferred_runtime_recoveries.is_empty());
        assert!(
            state
                .runtime_recoveries
                .get(&(pipeline_key.clone(), 0))
                .is_some_and(|recovery| recovery.worker_id.is_some())
        );
    }
    runtime
        .request_shutdown_all(1)
        .expect("global shutdown should cancel the replacement worker");
}

/// Scenario: two rollout reservations cancel the same failed core while each
/// recovery worker is waiting in backoff with a two-launch restart budget.
/// Guarantees: cancelled waits consume no restart budget, and the first actual
/// replacement launch is still attempted and charged exactly once.
#[test]
fn cancelled_recovery_backoffs_do_not_consume_restart_budget() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          runtime_recovery:
            max_restarts: 2
            initial_backoff: 250ms
            max_backoff: 250ms
            startup_timeout: 2s
            reset_after: 1m
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime_with_factory(&config, &RECOVERY_TEST_PIPELINE_FACTORY);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    report_ready(&runtime, deployed_key("g1", "p1", 0, 0));

    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("boom".to_owned())),
    );

    let mut cancelled_generations = Vec::new();
    for cancellation in 1..=2 {
        cancelled_generations.push(wait_for_recovery_candidate_generation(
            &runtime,
            &pipeline_key,
            0,
        ));
        let reservation = runtime
            .begin_pipeline_operation_reservation(
                pipeline_key.clone(),
                PipelineOperationKind::Rollout,
            )
            .expect("rollout ownership should be reserved");
        runtime.cancel_runtime_recoveries_for_pipeline(&pipeline_key);
        {
            let state = runtime
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let recovery = state
                .runtime_recoveries
                .get(&(pipeline_key.clone(), 0))
                .expect("cancelled recovery should remain tracked");
            assert_eq!(
                recovery.restart_count, 0,
                "cancellation {cancellation} consumed restart budget"
            );
            assert!(recovery.worker_id.is_none());
            assert!(recovery.candidate_generation.is_none());
            assert!(
                state
                    .deferred_runtime_recoveries
                    .contains_key(&deployed_key("g1", "p1", 0, 0))
            );
        }
        drop(reservation);
    }

    let last_cancelled_generation = *cancelled_generations
        .last()
        .expect("two recovery candidates should have been cancelled");
    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status.running_cores() == 1
            && status
                .serving_generations()
                .get(&0)
                .is_some_and(|generation| *generation > last_cancelled_generation)
    });
    assert!(status.readiness());
    let serving_generation = {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let recovery = state
            .runtime_recoveries
            .get(&(pipeline_key.clone(), 0))
            .expect("successful recovery should remain tracked");
        assert_eq!(recovery.restart_count, 1);
        recovery.serving_generation
    };

    runtime
        .request_instance_shutdown(
            &deployed_key("g1", "p1", 0, serving_generation),
            2,
            "restart budget test cleanup",
        )
        .expect("recovered runtime should accept shutdown");
}

/// Scenario: a serving core fails while an engine-wide operation owns the
/// controller but does not replace or delete that pipeline.
/// Guarantees: the engine operation defers the failure and dropping its guard
/// resumes recovery for the still-serving generation.
#[test]
fn runtime_error_during_engine_operation_recovers_after_guard_release() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          runtime_recovery:
            max_restarts: 5
            initial_backoff: 1ms
            max_backoff: 2ms
            startup_timeout: 2s
            reset_after: 1m
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime_with_factory(&config, &RECOVERY_TEST_PIPELINE_FACTORY);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    report_ready(&runtime, deployed_key("g1", "p1", 0, 0));

    let guard = runtime
        .begin_named_engine_operation("test-engine-operation".to_owned())
        .expect("engine operation should acquire ownership");
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("boom".to_owned())),
    );
    {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            state
                .deferred_runtime_recoveries
                .contains_key(&deployed_key("g1", "p1", 0, 0))
        );
        assert!(
            !state
                .runtime_recoveries
                .contains_key(&(PipelineKey::new("g1".into(), "p1".into()), 0))
        );
    }

    drop(guard);
    let pipeline_key = PipelineKey::new("g1".into(), "p1".into());
    let status = wait_for_observed_status(&runtime, &pipeline_key, |status| {
        status
            .instance_status(0, 1)
            .is_some_and(|instance| matches!(instance.phase(), PipelinePhase::Running))
            && status.total_cores() == 1
            && status.running_cores() == 1
    });
    assert!(status.readiness());
    assert!(
        runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .deferred_runtime_recoveries
            .is_empty()
    );

    runtime
        .request_instance_shutdown(
            &deployed_key("g1", "p1", 0, 1),
            2,
            "engine operation recovery test cleanup",
        )
        .expect("recovered runtime should accept shutdown");
}

/// Scenario: every replacement runtime fails before it becomes ready and the
/// configured restart budget is two attempts.
/// Guarantees: early exit races consume exactly two generations before the
/// controller records a fatal error and requests coordinated engine shutdown.
#[test]
fn runtime_recovery_exhaustion_fails_process_after_bounded_attempts() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          runtime_recovery:
            max_restarts: 2
            initial_backoff: 1ms
            max_backoff: 2ms
            startup_timeout: 200ms
            reset_after: 1s
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    let _runner = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    report_ready(&runtime, deployed_key("g1", "p1", 0, 0));

    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(
            "initial runtime failure".to_owned(),
        )),
    );

    let (state, _) = runtime
        .state_changed
        .wait_timeout_while(
            runtime.state.lock().unwrap(),
            Duration::from_secs(30),
            |s| !s.global_shutdown_requested || s.first_error.is_none(),
        )
        .unwrap();
    assert!(
        state.global_shutdown_requested,
        "recovery did not request shutdown: {:?}",
        state.first_error
    );
    let recovery = state
        .runtime_recoveries
        .get(&(PipelineKey::new("g1".into(), "p1".into()), 0))
        .expect("recovery streak should remain available");
    assert_eq!(recovery.restart_count, 2, "{:?}", state.first_error);
    assert!(recovery.worker_id.is_none());
    assert_eq!(
        state
            .generation_counters
            .get(&PipelineKey::new("g1".into(), "p1".into())),
        Some(&3)
    );
    let error = state.first_error.as_deref().unwrap();
    assert!(error.contains("after 2 restart attempt(s)"), "{error}");
    assert!(!error.contains("failed to retire"), "{error}");
    assert_eq!(state.active_instances, 0);
}

/// Scenario: a regular pipeline disables in-process runtime recovery and its
/// serving core exits unexpectedly while another active instance never drains.
/// Guarantees: no replacement generation is allocated, fatal coordinated
/// shutdown is requested, and the global lifecycle wait is released without
/// fabricating an exit for the non-draining instance.
#[test]
fn disabled_runtime_recovery_fails_without_launching_replacement() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          runtime_recovery:
            enabled: false
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let _non_draining =
        register_runtime_instance(&runtime, "g2", "p2", 1, 0, RuntimeInstanceLifecycle::Active);

    let waiter = {
        let runtime = Arc::clone(&runtime);
        thread::spawn(move || runtime.wait_until_global_shutdown_drains_or_released())
    };

    thread::sleep(Duration::from_millis(100));
    assert!(
        !waiter.is_finished(),
        "global lifecycle wait should block before fatal recovery"
    );

    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("boom".to_owned())),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while !waiter.is_finished() {
        assert!(
            Instant::now() < deadline,
            "fatal runtime recovery did not release the global lifecycle wait"
        );
        thread::sleep(Duration::from_millis(25));
    }
    waiter.join().expect("lifecycle waiter should not panic");

    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(
        state.active_instances, 1,
        "fatal recovery must not fabricate an instance exit"
    );
    assert!(state.instance_wait_released);
    assert!(state.global_shutdown_requested);
    assert_eq!(
        state
            .generation_counters
            .get(&PipelineKey::new("g1".into(), "p1".into())),
        Some(&1)
    );
    assert!(
        state
            .first_error
            .as_deref()
            .is_some_and(|error| error.contains("runtime recovery is disabled"))
    );
}

/// Scenario: an explicit rollout is planned while a failed core is waiting in
/// a long recovery backoff.
/// Guarantees: rollout planning cancels and joins the recovery worker before
/// snapshotting runtime state, preventing a late replacement launch.
#[test]
fn rollout_planning_cancels_scheduled_runtime_recovery() {
    let config = engine_config_with_pipeline(
        r#"
        policies:
          runtime_recovery:
            max_restarts: 5
            initial_backoff: 5s
            max_backoff: 5s
            startup_timeout: 1s
            reset_after: 1m
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#,
    );
    let runtime = test_runtime_with_factory(&config, &RECOVERY_TEST_PIPELINE_FACTORY);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("boom".to_owned())),
    );

    let replacement = config
        .groups
        .get(&PipelineGroupId::from("g1"))
        .and_then(|group| group.pipelines.get(&PipelineId::from("p1")))
        .cloned()
        .expect("replacement pipeline should exist");
    let plan = runtime
        .prepare_rollout_plan(
            "g1",
            "p1",
            &ReconfigureRequest {
                pipeline: replacement,
                step_timeout_secs: 2,
                drain_timeout_secs: 2,
            },
        )
        .expect("rollout planning should cancel recovery");

    assert_eq!(plan.action, RolloutAction::Replace);
    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(
        state
            .runtime_recoveries
            .get(&(PipelineKey::new("g1".into(), "p1".into()), 0))
            .is_some_and(|recovery| recovery.worker_id.is_none())
    );
    assert_eq!(state.active_instances, 0);
    assert!(state.first_error.is_none());
}
/// Scenario: a pipeline instance registers with the controller *after* `request_shutdown_all`
/// has already dispatched shutdown to all known instances and the original producer exits.
/// Guarantees: the observability coordinator waits for the late-registered instance to exit
/// before shutting down observability, preventing lost terminal telemetry.
#[test]
fn request_shutdown_all_waits_for_late_registered_instance_before_stopping_observability() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let regular_key = deployed_key("g1", "p1", 0, 0);
    let observability_key = deployed_key(
        SYSTEM_PIPELINE_GROUP_ID,
        SYSTEM_OBSERVABILITY_PIPELINE_ID,
        2,
        0,
    );
    let (regular_sender, regular_notifications) = notifying_admin_sender();
    let (observability_sender, observability_notifications) = deadline_notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        regular_key.clone(),
        regular_sender,
        RuntimeInstanceLifecycle::Active,
    );
    register_runtime_instance_with_sender(
        &runtime,
        observability_key.clone(),
        observability_sender,
        RuntimeInstanceLifecycle::Active,
    );

    // Start global shutdown - dispatches to the one known producer.
    let shutdown_runtime = Arc::clone(&runtime);
    let (shutdown_result_tx, shutdown_result_rx) = std::sync::mpsc::channel();
    let shutdown_thread = thread::spawn(move || {
        shutdown_result_tx
            .send(shutdown_runtime.request_shutdown_all(5))
            .expect("shutdown result receiver should remain open");
    });

    assert_eq!(
        regular_notifications
            .recv_timeout(Duration::from_secs(1))
            .expect("regular instance should receive shutdown"),
        "global shutdown"
    );
    shutdown_result_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("shutdown dispatch should return")
        .expect("initial shutdown dispatch should succeed");
    _ = shutdown_thread.join();

    // Observability must not have received shutdown yet (original producer still active).
    assert!(
        observability_notifications.try_recv().is_err(),
        "observability must remain active while regular instances drain"
    );

    // Simulate a late registration: a new instance registers after shutdown was dispatched.
    // This mimics a pipeline thread that was still starting when shutdown was requested.
    let late_key = deployed_key("g1", "p1", 1, 0);
    let (late_sender, _late_notifications) = notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        late_key.clone(),
        late_sender,
        RuntimeInstanceLifecycle::Active,
    );

    {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            state.global_shutdown_requested,
            "global shutdown should already be flagged"
        );
    }

    // Exit the original producer - observability should still wait because the
    // late-registered instance is still active.
    runtime.note_instance_exit(regular_key, RuntimeInstanceExit::Success);

    // Give the coordinator thread a moment to check for late registrations.
    thread::sleep(Duration::from_millis(100));

    assert!(
        observability_notifications.try_recv().is_err(),
        "observability must remain active while the late-registered instance is still running"
    );

    // Now exit the late-registered instance.
    runtime.note_instance_exit(late_key, RuntimeInstanceExit::Success);

    // Observability should now receive its shutdown.
    let (reason, _deadline) = observability_notifications
        .recv_timeout(Duration::from_secs(2))
        .expect("observability should receive shutdown after all producers (including late) exit");
    assert_eq!(reason, "global shutdown");

    // Clean up: exit observability and wait for coordinator completion.
    runtime.note_instance_exit(observability_key, RuntimeInstanceExit::Success);
    assert!(
        runtime.wait_for_global_shutdown_completion(),
        "the phased shutdown coordinator should complete after observability exits"
    );
    assert!(runtime.all_instances_exited());
}

/// Scenario: reconciliation or rollout preparation changes state_dir.
/// Guarantees: addition, removal, and replacement fail before state changes.
#[test]
fn state_dir_changes_rejected_by_control_plane_entry_points() {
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
        for delete_missing in [false, true] {
            let mut config = engine_config_with_pipeline(simple_pipeline_yaml());
            config.engine.state_dir = current.clone();
            let runtime = test_runtime(&config);
            register_existing_pipeline(&runtime, &config);
            let mut candidate = config.clone();
            candidate.engine.state_dir = desired.clone();
            let revision = runtime.state.lock().unwrap().config_revision;
            let request = ReconfigureRequest {
                pipeline: candidate.groups[&PipelineGroupId::from("g1")].pipelines
                    [&PipelineId::from("p1")]
                    .clone(),
                step_timeout_secs: 60,
                drain_timeout_secs: 60,
            };
            let rollout_error = match runtime.prepare_rollout_plan_for_engine_operation(
                "g1",
                "p1",
                &request,
                Some(&candidate),
                None,
                None,
                None,
            ) {
                Err(error) => error,
                Ok(_) => panic!("rollout must reject state directory mutation"),
            };
            let reconcile_error = runtime
                .reconcile_engine_config(reconcile_request(candidate, delete_missing))
                .expect_err("reconciliation must reject state directory mutation");
            for error in [rollout_error, reconcile_error] {
                assert!(
                    matches!(error, ControlPlaneError::InvalidRequest { ref message } if message.contains("engine.state_dir")),
                    "{error:?}"
                );
            }
            assert_eq!(runtime.engine_config_snapshot(), config);
            let state = runtime.state.lock().unwrap();
            assert_eq!(state.config_revision, revision);
            assert!(state.active_rollouts.is_empty());
            assert!(state.active_shutdowns.is_empty());
        }
    }
}

/// Scenario: reconciliation and rollout retain the configured root.
/// Guarantees: unchanged state_dir permits ordinary live control.
#[test]
fn unchanged_state_dir_allows_control_plane_operations() {
    let mut config = engine_config_with_pipeline(&format!(
        "        policies:\n          resources:\n            core_allocation:\n              type: core_count\n              count: 1\n{}",
        simple_pipeline_yaml(),
    ));
    config.engine.state_dir = Some(
        if cfg!(windows) {
            r"C:\otel\state"
        } else {
            "/var/lib/otel/state"
        }
        .into(),
    );
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let status = runtime
        .reconcile_engine_config(reconcile_request(config.clone(), true))
        .unwrap();
    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    let request = ReconfigureRequest {
        pipeline: config.groups[&PipelineGroupId::from("g1")].pipelines[&PipelineId::from("p1")]
            .clone(),
        step_timeout_secs: 60,
        drain_timeout_secs: 60,
    };
    let plan = runtime.prepare_rollout_plan("g1", "p1", &request).unwrap();
    assert_eq!(plan.action, RolloutAction::NoOp);
    assert_eq!(runtime.engine_config_snapshot(), config);
}

/// Scenario: startup configures a root on an unsupported platform.
/// Guarantees: startup rejects it before starting consumers.
#[cfg(not(target_os = "linux"))]
#[test]
fn state_dir_unsupported_platform_rejected_at_startup() {
    let mut config = empty_engine_config();
    config.engine.state_dir = Some(
        if cfg!(windows) {
            r"C:\otel\state"
        } else {
            "/var/lib/otel/state"
        }
        .into(),
    );
    let error = Controller::new(&TEST_PIPELINE_FACTORY)
        .run_till_shutdown(config)
        .unwrap_err();
    assert!(matches!(
        error,
        Error::StateDirectory(
            otel_arrow_dfe_engine::state_dir::StateDirectoryError::UnsupportedPlatform { .. }
        )
    ));
}

/// Scenario: startup encounters an untrusted ancestor.
/// Guarantees: startup fails without creating child state.
#[cfg(target_os = "linux")]
#[test]
fn state_dir_untrusted_ancestor_rejected_at_startup() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    // The test deliberately uses a writable ancestor independent of /tmp policy.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let mut config = empty_engine_config();
    config.engine.state_dir = Some(path.clone());
    let error = Controller::new(&TEST_PIPELINE_FACTORY)
        .run_till_shutdown(config)
        .unwrap_err();
    assert!(matches!(error, Error::StateDirectory(_)));
    assert!(!path.exists());
}
