// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
#[path = "extension_scope_tests.rs"]
mod extension_scope_tests;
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
        ExtensionScopeRegistry::default(),
    )
}

fn test_runtime_with_supplied_log_filter_and_topology(
    config: &OtelDataflowSpec,
    pipeline_factory: &'static PipelineFactory<()>,
    topology: NumaTopology,
    log_filter: RuntimeLogFilter,
    log_filter_handle: RuntimeLogFilterHandle,
    extension_scope_registry: ExtensionScopeRegistry,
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
    let context = pipeline_factory
        .compile_initial_context(&config.resolve())
        .expect("test context bindings should compile");

    (
        Arc::new(ControllerRuntime::new(
            pipeline_factory,
            ControllerContext::new(registry),
            observed_state_store,
            observed_state_handle,
            engine_event_reporter,
            metrics_reporter,
            extension_scope_registry,
            declared_topics,
            context.runtime_requirements,
            context.bindings,
            available_core_ids(),
            topology,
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
    let inherited_extensions =
        runtime.inherited_extensions_for_pipeline(&resolved.pipeline_group_id, &resolved.pipeline);
    let deployment = LogicalPipelineDeployment::new(
        resolved,
        inherited_extensions,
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
            coordinator_owner: None,
            control_sender: Some(control_sender),
            drain_deadline: None,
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
            coordinator_owner: None,
            control_sender: Some(control_sender),
            drain_deadline: None,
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
/// Guarantees: it is visible while draining but never counts against the committed core's readiness.
#[test]
fn replace_rollback_does_not_count_draining_added_core_as_serving() {
    let config = engine_config_with_pipeline(&rollback_test_pipeline_yaml(1, false));
    let runtime = test_runtime(&config);
    let _runner = ObservedStateRunner::start(&runtime);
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
    runtime
        .engine_event_reporter
        .report(EngineEvent::admitted(key.clone(), None));
    let _ = wait_for_observed_status(&runtime, &plan.pipeline_key, |s| {
        s.per_instance().len() == 2
    });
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
    assert!(status.instance_status(core_id, target_generation).is_some());
    assert_eq!(status.total_cores(), 1);
    assert!(status.readiness());
    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
    let status = wait_for_observed_status(&runtime, &plan.pipeline_key, |s| {
        s.instance_status(core_id, target_generation)
            .is_none_or(|instance| matches!(instance.phase(), PipelinePhase::Stopped))
    });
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

/// Scenario: rollback reuses a draining instance's key as soon as its clean exit releases the state lock.
/// Guarantees: the predecessor's terminal event cannot mark the ready replacement stopped or unready.
#[test]
fn same_key_rollback_orders_drained_before_replacement_start() {
    let config = engine_config_with_pipeline(&rollback_test_pipeline_yaml(1, false));
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let runner = ObservedStateRunner::start(&runtime);
    let key = deployed_key("g1", "p1", 0, 0);
    let _old =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    report_ready(&runtime, key.clone());
    runtime
        .engine_event_reporter
        .report(EngineEvent::shutdown_requested(key.clone(), None));

    let replacement = launched_runtime_instance(&runtime, "g1", "p1", 0, 0);
    let relaunch = Arc::downgrade(&runtime);
    *runtime.after_instance_exit.lock().expect("exit hook") = Some(Box::new(move || {
        let runtime = relaunch.upgrade().expect("live runtime");
        let key = replacement.pipeline_key.clone();
        runtime
            .reserve_instance_launch(
                &key,
                Arc::clone(&replacement.context_bindings),
                Arc::clone(&replacement.startup_ready),
            )
            .expect("reuse predecessor key");
        runtime
            .engine_event_reporter
            .report(EngineEvent::start_requested(key.clone(), None));
        report_ready(&runtime, key.clone());
        replacement.startup_ready.store(true, Ordering::Release);
        runtime.register_launched_instance(replacement);
        runtime
            .wait_for_pipeline_ready(&key, Instant::now())
            .expect("rollback sees ready replacement");
    }));
    runtime.note_instance_exit(key.clone(), RuntimeInstanceExit::Success);
    // Join the consumer after it has applied every queued lifecycle event.
    drop(runner);
    let status = runtime
        .observed_state_handle
        .pipeline_status(&PipelineKey::new("g1".into(), "p1".into()))
        .expect("pipeline status");
    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
    assert_eq!(
        status.instance_status(0, 0).expect("replacement").phase(),
        PipelinePhase::Running
    );
    assert!(status.readiness());
}

/// Scenario: replace rollback relaunches a predecessor observed as Stopped but
/// its candidate cannot be stopped.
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
    let predecessor = deployed_key("g1", "p1", 0, 0);
    report_ready(&runtime, predecessor.clone());
    runtime
        .engine_event_reporter
        .report(EngineEvent::shutdown_requested(predecessor.clone(), None));
    runtime.note_instance_exit(predecessor, RuntimeInstanceExit::Success);
    let stopped = wait_for_observed_status(&runtime, &plan.pipeline_key, |s| {
        s.instance_status(0, 0)
            .is_some_and(|instance| instance.phase() == PipelinePhase::Stopped)
    });
    assert!(!stopped.readiness());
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
    assert_runtime_recovery_reuses_context_bindings_snapshot(false);
}

/// Scenario: a reserved pipeline fails before registration after the latest context bindings change.
/// Guarantees: recovery uses the failed launch's binding snapshot, not the controller's latest snapshot.
#[test]
fn launch_failure_before_registration_reuses_context_bindings_snapshot() {
    assert_runtime_recovery_reuses_context_bindings_snapshot(true);
}

fn assert_runtime_recovery_reuses_context_bindings_snapshot(exit_before_registration: bool) {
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
    let launched = launched_runtime_instance(&runtime, "g1", "p1", 0, 0);
    let mut reserved_launch = None;
    let _runtime_control = if exit_before_registration {
        runtime
            .reserve_instance_launch(
                &launched.pipeline_key,
                Arc::clone(&launched.context_bindings),
                Arc::clone(&launched.startup_ready),
            )
            .expect("launch should reserve its context snapshot");
        reserved_launch = Some(launched);
        None
    } else {
        Some(register_runtime_instance(
            &runtime,
            "g1",
            "p1",
            0,
            0,
            RuntimeInstanceLifecycle::Active,
        ))
    };
    report_ready(&runtime, deployed_key("g1", "p1", 0, 0));

    let latest_bindings = runtime
        .pipeline_factory
        .compile_initial_context(&empty_engine_config().resolve())
        .expect("new context snapshot should compile")
        .bindings;
    assert!(!Arc::ptr_eq(&expected_bindings, &latest_bindings));
    runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .latest_context_bindings = latest_bindings;

    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("boom".to_owned())),
    );
    if let Some(launched) = reserved_launch {
        runtime.register_launched_instance(launched);
    }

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
    // Running is published by the pipeline thread and can precede control-sender registration.
    let workers = std::mem::take(&mut *runtime.recovery_workers.lock().expect("recovery workers"));
    for worker in workers {
        worker.join().expect("recovery should finish promotion");
    }
    runtime
        .request_instance_shutdown(
            &deployed_key("g1", "p1", 0, 1),
            2,
            "context binding recovery test cleanup",
        )
        .expect("recovered runtime should accept shutdown");
    assert!(
        runtime.wait_until_all_instances_exit_for(Duration::from_secs(5)),
        "recovered runtime should finish cleanup"
    );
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

/// Scenario: delete races a reserved launch, then the same instance's failed-exit callback.
/// Guarantees: neither transition lets delete forget the deployment or expose its key for recreation.
#[test]
fn delete_pipeline_rejects_unfinished_launch_and_exit() {
    let config = engine_config_with_pipeline(&format!(
        "        policies:\n          runtime_recovery:\n            enabled: false\n{}",
        simple_pipeline_yaml()
    ));
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let launched = launched_runtime_instance(&runtime, "g1", "p1", 0, 0);
    let key = launched.pipeline_key.clone();
    runtime
        .reserve_instance_launch(
            &key,
            Arc::clone(&launched.context_bindings),
            Arc::clone(&launched.startup_ready),
        )
        .expect("reserve launch");
    let during_launch = runtime.request_delete_pipeline("g1", "p1", 5);
    runtime.register_launched_instance(launched);
    let (tx, rx) = std_mpsc::channel();
    let deleting = Arc::downgrade(&runtime);
    *runtime.after_instance_exit.lock().expect("exit hook") = Some(Box::new(move || {
        tx.send(
            deleting
                .upgrade()
                .expect("live controller")
                .request_delete_pipeline("g1", "p1", 5),
        )
        .expect("report delete result");
    }));
    runtime.note_instance_exit(
        key,
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("producer failed".into())),
    );
    assert!(runtime.wait_for_global_shutdown_completion());
    assert!(
        matches!(during_launch, Err(ControlPlaneError::RolloutConflict)),
        "delete during launch: {during_launch:?}"
    );
    let during_exit = rx.try_recv().expect("exit callback finished");
    assert!(
        matches!(during_exit, Err(ControlPlaneError::RolloutConflict)),
        "delete during failed exit: {during_exit:?}"
    );
    assert_eq!(
        runtime
            .request_delete_pipeline("g1", "p1", 5)
            .expect("delete after bookkeeping")
            .state,
        "succeeded"
    );
}

/// Scenario: deletion begins while the only remaining producer is a recovery worker in backoff.
/// Guarantees: delete cancels and waits for that worker before removing the pipeline and its generation counter.
#[test]
fn delete_pipeline_joins_recovery_without_a_registered_candidate() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let (paused_tx, paused_rx) = std_mpsc::channel();
    let (resume_tx, resume_rx) = std_mpsc::channel();
    *runtime
        .before_recovery_backoff
        .lock()
        .expect("backoff hook") = Some(Box::new(move || {
        paused_tx.send(()).expect("announce backoff");
        resume_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("resume worker");
    }));
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("producer failed".into())),
    );
    paused_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("worker entered backoff");
    let (joined_before_removal, result) = thread::scope(|scope| {
        let delete = scope.spawn(|| runtime.request_delete_pipeline("g1", "p1", 5));
        let pipeline = PipelineKey::new("g1".into(), "p1".into());
        let recovery_key = (pipeline.clone(), 0);
        let (state, _) = runtime
            .state_changed
            .wait_timeout_while(
                runtime.state.lock().expect("state"),
                Duration::from_secs(30),
                |state| {
                    state
                        .runtime_recoveries
                        .get(&recovery_key)
                        .is_some_and(|r| !r.cancel_requested)
                },
            )
            .expect("wait for cancellation");
        let cancelling = state
            .runtime_recoveries
            .get(&recovery_key)
            .is_some_and(|r| r.cancel_requested)
            && state.logical_pipelines.contains_key(&pipeline);
        drop(state);
        resume_tx.send(()).expect("release recovery");
        (cancelling, delete.join().expect("delete worker"))
    });
    for worker in std::mem::take(&mut *runtime.recovery_workers.lock().expect("workers")) {
        worker.join().expect("recovery worker");
    }
    assert!(
        joined_before_removal,
        "delete removed the pipeline before its worker acknowledged cancellation"
    );
    assert_eq!(
        result.expect("delete after cancellation").state,
        "succeeded"
    );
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
            ExtensionScopeRegistry::default(),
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

static RECONCILE_CREATE_TEST_RECEIVER_FACTORIES: &[ReceiverFactory<()>] = &[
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
    assert!(!runtime.can_retry_observability_shutdown());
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
    assert!(runtime.can_retry_observability_shutdown());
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

/// Scenario: global shutdown waits for a producer to finish after its drain deadline.
/// Guarantees: the producer gets its full completion grace before observability can stop.
#[test]
fn global_shutdown_keeps_observability_active_through_producer_completion_grace() {
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    let regular_key = deployed_key("g1", "p1", 0, 0);
    let observability_key = deployed_key(
        SYSTEM_PIPELINE_GROUP_ID,
        SYSTEM_OBSERVABILITY_PIPELINE_ID,
        1,
        0,
    );
    let (regular_sender, regular_notifications) = deadline_notifying_admin_sender();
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

    let (tx, rx) = std_mpsc::channel();
    runtime
        .state
        .lock()
        .expect("state")
        .shutdown_exit_wait_started = Some(tx);
    runtime.request_shutdown_all(60).expect("dispatch shutdown");
    let drain = regular_notifications
        .try_recv()
        .expect("producer shutdown")
        .1;
    let waiting = rx.recv_timeout(Duration::from_secs(30));
    let early = observability_notifications.try_recv();
    runtime.note_instance_exit(regular_key.clone(), RuntimeInstanceExit::Success);
    let shutdown = observability_notifications.recv_timeout(Duration::from_secs(30));
    runtime.note_instance_exit(observability_key, RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());
    assert_eq!(
        waiting,
        Ok((regular_key, pipeline_shutdown_completion_deadline(drain)))
    );
    assert_eq!(early, Err(std_mpsc::TryRecvError::Empty));
    assert_eq!(shutdown.as_deref(), Ok("global shutdown"));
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

/// Scenario: a pipeline thread is reserved before spawning but OS-thread creation fails.
/// Guarantees: launch liveness is visible immediately and repeated rollback releases it only once.
#[test]
fn launch_reservation_counts_liveness_and_rolls_back_once() {
    let runtime = test_runtime(&empty_engine_config());
    let launched = launched_runtime_instance(&runtime, "g1", "p1", 0, 7);
    runtime
        .reserve_instance_launch(
            &launched.pipeline_key,
            Arc::clone(&launched.context_bindings),
            Arc::clone(&launched.startup_ready),
        )
        .expect("launch reservation should succeed");
    assert!(!runtime.all_instances_exited());
    assert!(!runtime.wait_until_all_instances_exit_for(Duration::ZERO));

    runtime.abort_instance_launch(&launched.pipeline_key);
    runtime.abort_instance_launch(&launched.pipeline_key);
    assert!(runtime.all_instances_exited());
    assert!(runtime.wait_until_all_instances_exit_for(Duration::ZERO));
    assert!(
        runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .launching_instances
            .is_empty()
    );
}

/// Scenario: a deployed key is reserved twice, both before and after publishing its control sender.
/// Guarantees: duplicate launches are rejected without double-counting or replacing the live instance.
#[test]
fn launch_reservation_rejects_pending_and_active_duplicates() {
    let runtime = test_runtime(&empty_engine_config());
    let launched = launched_runtime_instance(&runtime, "g1", "p1", 0, 7);
    let key = launched.pipeline_key.clone();
    let bindings = Arc::clone(&launched.context_bindings);
    let startup_ready = Arc::clone(&launched.startup_ready);
    runtime
        .reserve_instance_launch(&key, Arc::clone(&bindings), Arc::clone(&startup_ready))
        .expect("first launch should reserve");
    for registered in [false, true] {
        let error = runtime
            .reserve_instance_launch(&key, Arc::clone(&bindings), Arc::clone(&startup_ready))
            .expect_err("duplicate launch should fail");
        assert!(error.to_string().contains("already launching or active"));
        assert_eq!(
            runtime
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .active_instances,
            1
        );
        if !registered {
            let (sender, _calls) = recording_admin_sender(None);
            runtime.register_launched_instance(LaunchedPipelineThread {
                coordinator_owner: None,
                pipeline_key: key.clone(),
                control_sender: sender,
                context_bindings: Arc::clone(&bindings),
                startup_ready: Arc::clone(&startup_ready),
                _marker: std::marker::PhantomData,
            });
        }
    }
    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
    assert!(runtime.all_instances_exited());
}

/// Scenario: context bindings change after reservation and readiness is published before registration.
/// Guarantees: registration retains the reserved snapshot and the runtime's shared readiness marker.
#[test]
fn launch_registration_retains_context_and_startup_readiness() {
    let config = empty_engine_config();
    let runtime = test_runtime(&config);
    let launched = launched_runtime_instance(&runtime, "g1", "p1", 0, 7);
    let key = launched.pipeline_key.clone();
    let bindings = Arc::clone(&launched.context_bindings);
    let startup_ready = Arc::clone(&launched.startup_ready);
    runtime
        .reserve_instance_launch(&key, Arc::clone(&bindings), Arc::clone(&startup_ready))
        .expect("launch should reserve");
    let latest_bindings = runtime
        .pipeline_factory
        .compile_initial_context(&config.resolve())
        .expect("new snapshot should compile")
        .bindings;
    assert!(!Arc::ptr_eq(&bindings, &latest_bindings));
    runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .latest_context_bindings = latest_bindings;
    startup_ready.store(true, Ordering::Release);
    runtime
        .wait_for_pipeline_ready(&key, Instant::now())
        .expect("readiness published before registration must remain visible");

    runtime.register_launched_instance(launched);
    {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let instance = state
            .runtime_instances
            .get(&key)
            .expect("registered runtime");
        assert!(Arc::ptr_eq(&bindings, &instance.context_bindings));
        assert!(Arc::ptr_eq(&startup_ready, &instance.startup_ready));
        assert!(instance.startup_ready.load(Ordering::Acquire));
        assert_eq!(state.active_instances, 1);
        assert!(state.launching_instances.is_empty());
    }
    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
    assert!(runtime.all_instances_exited());
}

/// Scenario: a stopped or failed runtime key is reused for a reserved launch that activates or aborts.
/// Guarantees: exit queries and exit waits ignore the old result while launching; rollback restores it.
#[test]
fn launch_reservation_hides_previous_exit_until_registration_or_abort() {
    for failed in [false, true] {
        for abort in [false, true] {
            let runtime = test_runtime(&empty_engine_config());
            let launched = launched_runtime_instance(&runtime, "g1", "p1", 0, 7);
            let key = launched.pipeline_key.clone();
            let previous_exit = if failed {
                RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("previous failure".into()))
            } else {
                RuntimeInstanceExit::Success
            };
            let _control = register_runtime_instance(
                &runtime,
                "g1",
                "p1",
                0,
                7,
                RuntimeInstanceLifecycle::Exited(previous_exit),
            );
            runtime
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .runtime_instances
                .get(&key)
                .expect("previous runtime")
                .startup_ready
                .store(true, Ordering::Release);
            runtime
                .reserve_instance_launch(
                    &key,
                    Arc::clone(&launched.context_bindings),
                    Arc::clone(&launched.startup_ready),
                )
                .expect("relaunch should reserve");
            assert!(runtime.instance_exit(&key).is_none());
            let error = runtime
                .wait_for_instance_exit(&key, Instant::now())
                .expect_err("the prior exit must not finish the new launch's wait");
            assert!(error.contains("timed out waiting"));
            let error = runtime
                .wait_for_pipeline_ready(&key, Instant::now())
                .expect_err("the prior readiness must not finish the new launch's wait");
            assert!(error.contains("timed out waiting for admitted+ready"));
            if abort {
                runtime.abort_instance_launch(&key);
                match runtime
                    .instance_exit(&key)
                    .expect("prior exit is preserved")
                {
                    RuntimeInstanceExit::Success => assert!(!failed),
                    RuntimeInstanceExit::Error(error) => {
                        assert!(failed);
                        assert_eq!(error.message, "previous failure");
                    }
                }
            } else {
                runtime.register_launched_instance(launched);
                assert!(runtime.instance_exit(&key).is_none());
                runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
            }
            assert!(runtime.all_instances_exited());
        }
    }
}

/// Scenario: rollback relaunches a stopped instance with the same core and generation.
/// Guarantees: the retained Stopped observation cannot fail the readiness wait for the new launch.
#[test]
fn launch_rollback_readiness_ignores_stopped_predecessor() {
    let runtime = test_runtime(&empty_engine_config());
    let _runner = ObservedStateRunner::start(&runtime);
    let launched = launched_runtime_instance(&runtime, "g1", "p1", 0, 7);
    let key = launched.pipeline_key.clone();
    let ready = Arc::clone(&launched.startup_ready);
    report_stopped(&runtime, key.clone());
    let _ = wait_for_observed_status(&runtime, &PipelineKey::new("g1".into(), "p1".into()), |s| {
        s.instance_status(0, 7)
            .is_some_and(|i| i.phase() == PipelinePhase::Stopped)
    });
    runtime
        .reserve_instance_launch(
            &key,
            Arc::clone(&launched.context_bindings),
            Arc::clone(&ready),
        )
        .expect("reserve rollback launch");
    runtime.register_launched_instance(launched);

    let error = runtime
        .wait_for_pipeline_ready(&key, Instant::now())
        .expect_err("the replacement has not reported ready yet");
    assert!(
        error.contains("timed out waiting for admitted+ready"),
        "{error}"
    );
    ready.store(true, Ordering::Release);
    runtime
        .wait_for_pipeline_ready(&key, Instant::now())
        .expect("the replacement is ready");
    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
}

/// Scenario: a reserved thread reports success or failure, then a duplicate exit, before registration.
/// Guarantees: the first exit releases liveness once and late registration cannot resurrect the thread.
#[test]
fn launch_exit_before_registration_completes_once_without_resurrection() {
    for failed in [false, true] {
        let runtime = test_runtime(&empty_engine_config());
        let launched = launched_runtime_instance(&runtime, "g1", "p1", 0, 7);
        let key = launched.pipeline_key.clone();
        runtime
            .reserve_instance_launch(
                &key,
                Arc::clone(&launched.context_bindings),
                Arc::clone(&launched.startup_ready),
            )
            .expect("launch should reserve");
        let exit = if failed {
            RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("first failure".into()))
        } else {
            RuntimeInstanceExit::Success
        };
        runtime.note_instance_exit(key.clone(), exit);
        runtime.note_instance_exit(
            key.clone(),
            RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("duplicate failure".into())),
        );
        assert!(runtime.all_instances_exited());
        match runtime
            .instance_exit(&key)
            .expect("reserved exit is retained")
        {
            RuntimeInstanceExit::Success => assert!(!failed),
            RuntimeInstanceExit::Error(error) => {
                assert!(failed);
                assert_eq!(error.message, "first failure");
            }
        }
        runtime.register_launched_instance(launched);
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(state.active_instances, 0);
        assert!(state.launching_instances.is_empty());
        assert!(!state.runtime_instances.contains_key(&key));
        assert_eq!(
            state.first_error.as_deref(),
            failed.then_some("first failure")
        );
    }
}

/// Scenario: a failed exit pauses before error bookkeeping while registration or global shutdown proceeds.
/// Guarantees: failure processing fences drain completion and key reuse until the error is published.
#[test]
fn launch_failure_processing_blocks_drain_until_error_is_recorded() {
    for (register_before_exit, shutdown_while_paused) in
        [(false, false), (true, false), (false, true)]
    {
        let runtime = test_runtime(&empty_engine_config());
        let launched = launched_runtime_instance(&runtime, "g1", "p1", 0, 7);
        let key = launched.pipeline_key.clone();
        let bindings = Arc::clone(&launched.context_bindings);
        let startup_ready = Arc::clone(&launched.startup_ready);
        runtime
            .reserve_instance_launch(&key, Arc::clone(&bindings), Arc::clone(&startup_ready))
            .expect("launch should reserve");
        let mut unregistered = Some(launched);
        if register_before_exit {
            runtime.register_launched_instance(unregistered.take().expect("reserved launch"));
        }

        let (paused_tx, paused_rx) = std_mpsc::sync_channel(1);
        let (resume_tx, resume_rx) = std_mpsc::sync_channel(1);
        *runtime
            .after_instance_exit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Box::new(move || {
            paused_tx
                .send(())
                .expect("announce failure callback boundary");
            resume_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("release failure callback");
        }));

        thread::scope(|scope| {
            let exit = scope.spawn(|| {
                runtime.note_instance_exit(
                    key.clone(),
                    RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(
                        "paused bootstrap failure".into(),
                    )),
                );
            });
            paused_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("failure callback should pause before error publication");
            if let Some(launched) = unregistered.take() {
                runtime.register_launched_instance(launched);
            }
            if shutdown_while_paused {
                runtime
                    .request_shutdown_all(30)
                    .expect("shutdown should account for the paused failure callback");
            }
            let all_exited = runtime.all_instances_exited();
            let drain_completed = runtime.wait_until_all_instances_exit_for(Duration::ZERO);
            let error_before_resume = runtime.take_runtime_error();
            let duplicate_launch = runtime.reserve_instance_launch(&key, bindings, startup_ready);
            if duplicate_launch.is_ok() {
                runtime.abort_instance_launch(&key);
            }
            let (active_producers, pending_lifecycle_work, shutdown_coordinators) = {
                let state = runtime
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (
                    state.active_producer_keys().cloned().collect::<Vec<_>>(),
                    state.has_pending_lifecycle_work(),
                    state.global_shutdown_coordinators,
                )
            };
            resume_tx.send(()).expect("resume failure bookkeeping");
            exit.join().expect("exit callback should finish");
            runtime.wait_until_all_producer_instances_exit();
            let shutdown_completed = runtime.wait_for_global_shutdown_completion();

            assert_eq!(shutdown_completed, shutdown_while_paused);
            assert_eq!(shutdown_coordinators, usize::from(shutdown_while_paused));
            assert!(
                !all_exited,
                "unfinished failure processing must retain liveness"
            );
            assert!(!drain_completed, "drain must wait for failure bookkeeping");
            assert!(
                error_before_resume.is_none(),
                "the pause must precede error publication"
            );
            if shutdown_while_paused {
                assert!(matches!(
                    duplicate_launch,
                    Err(Error::PipelineLaunchCancelled)
                ));
            } else {
                assert!(
                    matches!(duplicate_launch, Err(Error::PipelineRuntimeError { source })
                    if source.to_string().contains("already launching or active")),
                    "the unfinished failure must fence key reuse without a shutdown request"
                );
            }
            assert_eq!(active_producers, vec![key.clone()]);
            assert!(pending_lifecycle_work);
            assert!(runtime.all_instances_exited());
            assert!(
                runtime
                    .take_runtime_error()
                    .expect("failure must be recorded before drain completes")
                    .to_string()
                    .contains("paused bootstrap failure")
            );
        });
    }
}

/// Scenario: an already-exited instance reports a duplicate exit while another instance remains active.
/// Guarantees: the original exit is retained and the unrelated instance keeps its liveness count.
#[test]
fn launch_duplicate_exit_does_not_consume_another_instances_liveness() {
    let runtime = test_runtime(&empty_engine_config());
    let old_key = deployed_key("g1", "p1", 0, 7);
    let _old_control = register_runtime_instance(
        &runtime,
        "g1",
        "p1",
        0,
        7,
        RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Error(
            RuntimeInstanceError::runtime("original failure".into()),
        )),
    );
    let _active_control =
        register_runtime_instance(&runtime, "g1", "p1", 0, 8, RuntimeInstanceLifecycle::Active);
    runtime.note_instance_exit(old_key.clone(), RuntimeInstanceExit::Success);
    assert!(!runtime.all_instances_exited());
    match runtime.instance_exit(&old_key).expect("original exit") {
        RuntimeInstanceExit::Error(error) => assert_eq!(error.message, "original failure"),
        RuntimeInstanceExit::Success => panic!("duplicate exit replaced the original error"),
    }
    runtime.note_instance_exit(deployed_key("g1", "p1", 0, 8), RuntimeInstanceExit::Success);
    assert!(runtime.all_instances_exited());
}

/// Scenario: global shutdown starts while a producer is reserved but has no published control sender.
/// Guarantees: shutdown tracks the pending launch and registration inherits shutdown.
#[test]
fn launch_registration_during_global_shutdown_inherits_shutdown() {
    let runtime = test_runtime(&empty_engine_config());
    let mut launched = launched_runtime_instance(&runtime, "g1", "p1", 0, 7);
    let key = launched.pipeline_key.clone();
    let (sender, notifications) = deadline_notifying_admin_sender();
    launched.control_sender = sender;
    runtime
        .reserve_instance_launch(
            &key,
            Arc::clone(&launched.context_bindings),
            Arc::clone(&launched.startup_ready),
        )
        .expect("launch should reserve");
    runtime
        .request_shutdown_all(5)
        .expect("shutdown should start");
    assert_eq!(
        runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .global_shutdown_coordinators,
        1,
        "the pending producer must participate in shutdown coordination"
    );
    runtime.register_launched_instance(launched);
    let (reason, deadline) = notifications
        .recv_timeout(Duration::from_secs(5))
        .expect("late registration should receive shutdown");
    assert!(reason.contains("global shutdown"));
    assert_eq!(
        Some(deadline),
        runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .global_shutdown_deadline
    );
    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());
    assert!(runtime.all_instances_exited());
}

/// Scenario: a launch is attempted during global shutdown and again after its coordinator completes.
/// Guarantees: both attempts are rejected without creating reservations or changing instance liveness.
#[test]
fn launch_reservation_after_global_shutdown_is_rejected_without_changing_liveness() {
    let runtime = test_runtime(&empty_engine_config());
    let mut first = launched_runtime_instance(&runtime, "g1", "p1", 0, 7);
    let first_key = first.pipeline_key.clone();
    let (first_sender, first_notifications) = deadline_notifying_admin_sender();
    first.control_sender = first_sender;
    runtime.register_launched_instance(first);
    runtime
        .request_shutdown_all(5)
        .expect("shutdown should start");
    _ = first_notifications
        .recv_timeout(Duration::from_secs(5))
        .expect("registered producer should receive shutdown");

    let late = launched_runtime_instance(&runtime, "g1", "p1", 1, 7);
    let late_key = late.pipeline_key.clone();
    let reserve_late = || {
        runtime.reserve_instance_launch(
            &late_key,
            Arc::clone(&late.context_bindings),
            Arc::clone(&late.startup_ready),
        )
    };
    assert!(matches!(
        reserve_late(),
        Err(Error::PipelineLaunchCancelled)
    ));
    {
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(state.active_instances, 1);
        assert!(!state.launching_instances.contains_key(&late_key));
    }
    runtime.note_instance_exit(first_key, RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());
    assert!(runtime.all_instances_exited());
    assert!(
        matches!(reserve_late(), Err(Error::PipelineLaunchCancelled)),
        "completing shutdown must not reopen launch admission"
    );
    assert!(runtime.all_instances_exited());
}

/// Scenario: a reserved producer exists alongside the system observability pipeline before registration.
/// Guarantees: the controller cannot retry observability shutdown until that producer exits.
#[test]
fn launch_reservation_participates_in_producer_liveness() {
    let runtime = test_runtime(&empty_engine_config());
    let observability = launched_runtime_instance(
        &runtime,
        SYSTEM_PIPELINE_GROUP_ID,
        SYSTEM_OBSERVABILITY_PIPELINE_ID,
        0,
        0,
    );
    let observability_key = observability.pipeline_key.clone();
    runtime.register_launched_instance(observability);
    assert!(runtime.can_retry_observability_shutdown());
    let launched = launched_runtime_instance(&runtime, "g1", "p1", 0, 7);
    runtime
        .reserve_instance_launch(
            &launched.pipeline_key,
            Arc::clone(&launched.context_bindings),
            Arc::clone(&launched.startup_ready),
        )
        .expect("producer launch should reserve");
    assert!(!runtime.can_retry_observability_shutdown());
    runtime.note_instance_exit(launched.pipeline_key.clone(), RuntimeInstanceExit::Success);
    assert!(runtime.can_retry_observability_shutdown());
    runtime.register_launched_instance(launched);
    runtime.note_instance_exit(observability_key, RuntimeInstanceExit::Success);
    assert!(runtime.all_instances_exited());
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
        status
            .instance_status(0, 1)
            .is_some_and(|instance| instance.phase() == PipelinePhase::Stopped)
    });
    assert_eq!(status.per_instance().len(), 2);
    assert!(status.instance_status(0, 0).is_some());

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
        status
            .instance_status(1, 0)
            .is_some_and(|instance| instance.phase() == PipelinePhase::Stopped)
    });
    assert_eq!(status.total_cores(), 2);
    assert_eq!(status.running_cores(), 1);
    assert!(status.instance_status(0, 0).is_some());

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
/// a fresh recovery worker on release without letting automatic producer drain finish.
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
    let pending_while_deferred = {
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
        state.has_pending_producer_work()
    };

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
    assert!(
        pending_while_deferred,
        "producer drain lost the last failed producer during rollout ownership"
    );
}

fn held_recovery(runtime: &ControllerRuntime<()>) -> (PipelineKey, usize) {
    let key = (PipelineKey::new("g1".into(), "p1".into()), 0);
    let mut state = runtime.state.lock().expect("state");
    let bindings = Arc::clone(&state.latest_context_bindings);
    _ = state.runtime_recoveries.insert(
        key.clone(),
        RuntimeRecoveryState {
            serving_generation: 0,
            context_bindings: bindings,
            restart_count: 0,
            ready_since: None,
            worker_id: Some(0),
            candidate_generation: None,
            cancel_requested: false,
        },
    );
    key
}

fn release_held_recovery(runtime: &ControllerRuntime<()>, key: &(PipelineKey, usize)) {
    let mut state = runtime.state.lock().expect("state");
    state
        .runtime_recoveries
        .get_mut(key)
        .expect("held worker")
        .worker_id = None;
    runtime.state_changed.notify_all();
}

/// Scenario: recovery owns the only remaining lifecycle work, first as a worker and then as a deferred failure.
/// Guarantees: the control plane reports pending work in both states, but not for an idle recovery record.
#[test]
fn global_shutdown_admin_liveness_includes_recovery_ownership() {
    let runtime = test_runtime(&empty_engine_config());
    let control = runtime.control_plane();
    let key = held_recovery(&runtime);
    assert!(control.has_active_instances(), "worker in backoff");
    release_held_recovery(&runtime, &key);
    assert!(!control.has_active_instances(), "idle recovery record");
    {
        let mut state = runtime.state.lock().expect("state");
        let bindings = Arc::clone(&state.latest_context_bindings);
        _ = state.deferred_runtime_recoveries.insert(
            deployed_key("g1", "p1", 0, 0),
            (
                bindings,
                RuntimeInstanceError::runtime("deferred failure".into()),
            ),
        );
    }
    assert!(control.has_active_instances(), "deferred recovery");
}

/// Scenario: explicit shutdown is underway and only a cancelled producer recovery worker remains.
/// Guarantees: the main thread stays parked until recovery releases its worker token.
#[test]
fn global_shutdown_park_waits_for_recovery_release() {
    let runtime = test_runtime(&empty_engine_config());
    let key = held_recovery(&runtime);
    let (tx, rx) = std_mpsc::channel();
    {
        let mut state = runtime.state.lock().expect("state");
        state.global_shutdown_requested = true;
        state
            .runtime_recoveries
            .get_mut(&key)
            .expect("held worker")
            .cancel_requested = true;
        state.producer_drain_wait_started = Some(tx);
    }
    let waited = thread::scope(|scope| {
        let parked = scope.spawn(|| {
            runtime.wait_until_global_shutdown_drains_or_released();
            drop(
                runtime
                    .state
                    .lock()
                    .expect("state")
                    .producer_drain_wait_started
                    .take(),
            );
        });
        let waited = rx.recv_timeout(Duration::from_secs(30));
        release_held_recovery(&runtime, &key);
        parked.join().expect("parked controller");
        waited
    });
    waited.expect("controller returned before the cancelled worker released its token");
}

/// Scenario: global shutdown cancels a worker that still owns its replacement.
/// Guarantees: the worker is awaited through the pipeline completion deadline, not just its drain deadline.
#[test]
fn global_shutdown_grants_cancelled_recovery_completion_grace() {
    let runtime = test_runtime(&empty_engine_config());
    let key = held_recovery(&runtime);
    let (tx, rx) = std_mpsc::channel();
    let drain = Instant::now() + Duration::from_secs(60);
    {
        let mut state = runtime.state.lock().expect("state");
        state.global_shutdown_deadline = Some(drain);
        state.recovery_shutdown_wait_started = Some(tx);
    }
    let observed = thread::scope(|scope| {
        let request = scope.spawn(|| runtime.request_shutdown_all(120));
        let observed = rx.recv_timeout(Duration::from_secs(30));
        release_held_recovery(&runtime, &key);
        request
            .join()
            .expect("shutdown thread")
            .expect("shutdown dispatch");
        observed.expect("worker wait started")
    });
    assert_eq!(observed, pipeline_shutdown_completion_deadline(drain));
    let state = runtime.state.lock().expect("state");
    assert!(!state.instance_wait_released);
    assert!(state.first_error.is_none());
}

/// Scenario: a fenced recovery is still active after the global completion deadline.
/// Guarantees: timeout releases teardown without overwriting the initiating error.
#[test]
fn global_shutdown_recovery_timeout_preserves_first_error() {
    let runtime = test_runtime(&empty_engine_config());
    let _worker = held_recovery(&runtime);
    {
        let mut state = runtime.state.lock().expect("state");
        state.global_shutdown_deadline = Some(Instant::now() - PIPELINE_SHUTDOWN_COMPLETION_GRACE);
        state.first_error = Some("original failure".into());
    }
    runtime.request_shutdown_all(60).expect("shutdown dispatch");
    let state = runtime.state.lock().expect("state");
    assert!(state.instance_wait_released);
    assert_eq!(state.first_error.as_deref(), Some("original failure"));
}

/// Scenario: a recovery candidate is stopped with a long startup budget after global shutdown set a shorter deadline.
/// Guarantees: the shutdown message sent to the candidate uses the earlier global drain deadline.
#[test]
fn global_shutdown_recovery_candidate_inherits_global_deadline() {
    let runtime = test_runtime(&empty_engine_config());
    let _worker = held_recovery(&runtime);
    let drain = Instant::now() + Duration::from_secs(60);
    {
        let mut state = runtime.state.lock().expect("state");
        state.global_shutdown_requested = true;
        state.global_shutdown_deadline = Some(drain);
    }
    let key = deployed_key("g1", "p1", 0, 1);
    let (sender, received) = deadline_notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        key.clone(),
        sender,
        RuntimeInstanceLifecycle::Active,
    );
    let observed = thread::scope(|scope| {
        let shutdown =
            scope.spawn(|| runtime.shutdown_instance(&key, 120, "runtime recovery cancelled"));
        let message = received.recv_timeout(Duration::from_secs(30));
        runtime.note_instance_exit(key.clone(), RuntimeInstanceExit::Success);
        shutdown
            .join()
            .expect("shutdown thread")
            .expect("candidate exited");
        message.expect("candidate received shutdown").1
    });
    assert_eq!(observed, drain);
}

/// Scenario: a per-instance shutdown encounters an active launch which does not yet have a control sender.
/// Guarantees: it cannot report a successful shutdown dispatch before registration.
#[test]
fn per_instance_shutdown_rejects_an_unregistered_launch() {
    let runtime = test_runtime(&empty_engine_config());
    let launch = launched_runtime_instance(&runtime, "g1", "p1", 0, 0);
    let key = &launch.pipeline_key;
    runtime
        .reserve_instance_launch(
            key,
            Arc::clone(&launch.context_bindings),
            Arc::clone(&launch.startup_ready),
        )
        .expect("reserve");
    let result = runtime.request_instance_shutdown(key, 1, "stop");
    runtime.abort_instance_launch(key);
    assert!(
        result.is_err(),
        "unregistered launch reported shutdown already dispatched"
    );
}

/// Scenario: a producer's full control queue gains capacity only after rejecting the first shutdown retry.
/// Guarantees: without another caller or a fatal waiter, the producer receives shutdown with the original deadline.
#[tokio::test]
async fn global_shutdown_retries_until_producer_queue_has_capacity() {
    struct ReportingSender {
        sender: RuntimeCtrlMsgSender<()>,
        attempts: std_mpsc::Sender<()>,
    }
    impl PipelineAdminSender for ReportingSender {
        fn try_send_shutdown(&self, deadline: Instant, reason: String) -> Result<(), EngineError> {
            let result = self.sender.try_send_shutdown(deadline, reason);
            if result.is_err() {
                let _ = self.attempts.send(());
            }
            result
        }
    }
    let runtime = test_runtime(&empty_engine_config());
    let key = deployed_key("g1", "p1", 0, 0);
    let (sender, mut queue) = runtime_ctrl_msg_channel::<()>(1);
    sender
        .try_send(RuntimeControlMsg::CancelTimer { node_id: 0 })
        .expect("fill queue");
    let (attempts, failures) = std_mpsc::channel();
    register_runtime_instance_with_sender(
        &runtime,
        key.clone(),
        Arc::new(ReportingSender { sender, attempts }),
        RuntimeInstanceLifecycle::Active,
    );
    assert!(
        runtime.request_shutdown_all(60).is_err(),
        "initial send encountered the full queue"
    );
    let deadline = runtime
        .state
        .lock()
        .expect("state")
        .global_shutdown_deadline
        .expect("global deadline");
    failures.try_recv().expect("initial shutdown failed");
    let retry = failures.recv_timeout(Duration::from_secs(30));
    assert!(matches!(
        queue.try_recv(),
        Ok(RuntimeControlMsg::CancelTimer { .. })
    ));
    let received = tokio::time::timeout(Duration::from_secs(30), queue.recv()).await;
    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());
    retry.expect("the first retry must encounter the still-full queue");
    let message = received
        .expect("shutdown retry")
        .expect("queue remained open");
    let RuntimeControlMsg::Shutdown {
        deadline: actual, ..
    } = message
    else {
        panic!("expected shutdown, got {message:?}");
    };
    assert_eq!(actual, deadline);
}

/// Scenario: a second core fails while shutdown is cancelling a worker that still owns core 0.
/// Guarantees: cancellation fences further recoveries and the healthy producer receives the
/// deadline established before cancellation, not a fresh timeout after the worker leaves.
#[test]
fn global_shutdown_fences_recovery_before_waiting_for_worker_release() {
    let config = engine_config_with_pipeline(&format!(
        "        policies:\n          runtime_recovery:\n            enabled: true\n            initial_backoff: 60s\n            max_backoff: 60s\n{}",
        simple_pipeline_yaml()
    ));
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let pipeline = PipelineKey::new("g1".into(), "p1".into());
    let worker_key = held_recovery(&runtime);
    let _failing =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    let (healthy, received) = deadline_notifying_admin_sender();
    let healthy_key = deployed_key("g1", "p1", 2, 0);
    register_runtime_instance_with_sender(
        &runtime,
        healthy_key.clone(),
        healthy,
        RuntimeInstanceLifecycle::Active,
    );

    let (admission_closed, deadline, dispatched, new_workers) = thread::scope(|scope| {
        let shutdown = scope.spawn(|| runtime.request_shutdown_all(120));
        let (state, _) = runtime
            .state_changed
            .wait_timeout_while(
                runtime.state.lock().expect("state"),
                Duration::from_secs(30),
                |state| !state.runtime_recoveries[&worker_key].cancel_requested,
            )
            .expect("wait for core 0 cancellation");
        let admission_closed = state.global_shutdown_requested;
        let deadline = state.global_shutdown_deadline;
        drop(state);
        let dispatched = received.recv_timeout(Duration::from_secs(30));
        runtime.note_instance_exit(
            deployed_key("g1", "p1", 1, 0),
            RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("second core failed".into())),
        );
        let workers = std::mem::take(&mut *runtime.recovery_workers.lock().expect("workers"));
        let new_workers = workers.len();
        {
            let mut state = runtime.state.lock().expect("state");
            state
                .runtime_recoveries
                .get_mut(&worker_key)
                .expect("held worker")
                .worker_id = None;
            // Clean up any worker the regression admitted before asserting.
            if let Some(worker) = state.runtime_recoveries.get_mut(&(pipeline, 1)) {
                worker.cancel_requested = true;
            }
            runtime.state_changed.notify_all();
        }
        for worker in workers {
            worker.join().expect("join unexpected recovery");
        }
        shutdown
            .join()
            .expect("shutdown thread")
            .expect("healthy producer accepts shutdown");
        (admission_closed, deadline, dispatched, new_workers)
    });
    runtime.note_instance_exit(healthy_key, RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());
    let (_, dispatched_deadline) =
        dispatched.expect("healthy producer signaled before worker release");
    assert_eq!(
        new_workers, 0,
        "core 1 started a new recovery after core 0 was marked for cancellation"
    );
    assert!(admission_closed);
    assert_eq!(deadline, Some(dispatched_deadline));
}

/// Scenario: a fatal build failure releases automatic shutdown while a peer's full control
/// queue has rejected shutdown and the peer never reports an exit.
/// Guarantees: shutdown retries once the queue has room, bounds the drain, and retains the build error.
#[test]
fn fatal_shutdown_does_not_wait_forever_for_a_stalled_producer() {
    let config = engine_config_with_pipeline(&format!(
        "        policies:\n          runtime_recovery:\n            enabled: false\n{}",
        simple_pipeline_yaml()
    ));
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _failing =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let (sender, mut queue) = runtime_ctrl_msg_channel::<()>(1);
    sender
        .try_send(RuntimeControlMsg::CancelTimer { node_id: 0 })
        .expect("fill control queue");
    let peer = deployed_key("g1", "p1", 1, 0);
    register_runtime_instance_with_sender(
        &runtime,
        peer.clone(),
        Arc::new(sender),
        RuntimeInstanceLifecycle::Active,
    );
    let deadline = Instant::now() - PIPELINE_SHUTDOWN_COMPLETION_GRACE;
    runtime
        .state
        .lock()
        .expect("state")
        .global_shutdown_deadline = Some(deadline);
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("peer build failure".into())),
    );
    assert!(runtime.state.lock().expect("state").instance_wait_released);
    assert!(matches!(
        queue.try_recv(),
        Ok(RuntimeControlMsg::CancelTimer { .. })
    ));

    let (done_tx, done_rx) = std_mpsc::channel();
    let drained = thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            runtime.wait_until_all_producer_instances_exit();
            done_tx.send(()).expect("report drain completion");
        });
        let drained = done_rx.recv_timeout(Duration::from_secs(30));
        // Release the blocked waiter on the broken implementation before reporting the failure.
        runtime.note_instance_exit(peer, RuntimeInstanceExit::Success);
        waiter.join().expect("producer drain waiter");
        drained
    });
    assert!(runtime.wait_for_global_shutdown_completion());
    assert!(
        matches!(queue.try_recv(), Ok(RuntimeControlMsg::Shutdown { deadline: actual, .. }) if actual == deadline),
        "the retained sender must receive the retry with the established deadline"
    );
    assert!(
        runtime
            .take_runtime_error()
            .expect("fatal error")
            .to_string()
            .contains("peer build failure")
    );
    drained.expect("fatal release must bound the wait even when the producer never exits");
}

/// Scenario: global shutdown arrives while a rollout holds the last producer's failed exit.
/// Guarantees: explicit shutdown drains without waiting for the rollout or starting a replacement on release.
#[test]
fn global_shutdown_cancels_rollout_deferred_recovery() {
    let config = engine_config_with_pipeline(simple_pipeline_yaml());
    let runtime = test_runtime(&config);
    register_existing_pipeline(&runtime, &config);
    let _rx =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let reservation = runtime
        .begin_pipeline_operation_reservation(
            PipelineKey::new("g1".into(), "p1".into()),
            PipelineOperationKind::Rollout,
        )
        .expect("reserve rollout");
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("producer failed".into())),
    );
    assert!(
        runtime
            .state
            .lock()
            .expect("state")
            .has_pending_producer_work()
    );

    runtime.request_shutdown_all(1).expect("explicit shutdown");
    assert!(
        !runtime
            .state
            .lock()
            .expect("state")
            .has_pending_producer_work(),
        "explicit shutdown must not depend on releasing the rollout"
    );
    drop(reservation);
    assert!(runtime.recovery_workers.lock().expect("workers").is_empty());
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

/// Scenario: a rollout relaunches the same deployed key after the predecessor's failure was deferred.
/// Guarantees: a successful spawn supersedes only the predecessor's failure; abort preserves it.
#[test]
fn same_key_relaunch_supersedes_deferred_predecessor_failure() {
    for (spawned, early_exit) in [
        (true, None),
        (true, Some(RuntimeInstanceExit::Success)),
        (
            true,
            Some(RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(
                "new failure".into(),
            ))),
        ),
        (false, None),
    ] {
        let config = engine_config_with_pipeline(&format!(
            "        policies:\n          runtime_recovery:\n            enabled: false\n{}",
            simple_pipeline_yaml()
        ));
        let runtime = test_runtime(&config);
        register_existing_pipeline(&runtime, &config);
        let _rx =
            register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
        let guard = runtime
            .begin_pipeline_operation_reservation(
                PipelineKey::new("g1".into(), "p1".into()),
                PipelineOperationKind::Rollout,
            )
            .expect("own rollout");
        let relaunched = launched_runtime_instance(&runtime, "g1", "p1", 0, 0);
        let key = relaunched.pipeline_key.clone();
        runtime.note_instance_exit(
            key.clone(),
            RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("old failure".into())),
        );
        runtime
            .reserve_instance_launch(
                &key,
                Arc::clone(&relaunched.context_bindings),
                Arc::clone(&relaunched.startup_ready),
            )
            .expect("reserve same key");
        let failed_again = matches!(early_exit, Some(RuntimeInstanceExit::Error(_)));
        let remains_active = spawned && early_exit.is_none();
        if spawned {
            if let Some(exit) = early_exit {
                runtime.note_instance_exit(key.clone(), exit);
            }
            runtime.register_launched_instance(relaunched);
        } else {
            runtime.abort_instance_launch(&key);
        }
        drop(guard);
        if remains_active {
            runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
        }
        let error = runtime.take_runtime_error().map(|e| e.to_string());
        if failed_again || !spawned {
            let expected = if failed_again {
                "new failure"
            } else {
                "old failure"
            };
            assert!(
                error.as_deref().is_some_and(|e| e.contains(expected)),
                "{error:?}"
            );
        } else {
            assert!(
                error.is_none(),
                "predecessor recovery fired after relaunch: {error:?}"
            );
        }
    }
}

/// Scenario: a serving core fails while an engine-wide operation owns the
/// controller but does not replace or delete that pipeline.
/// Guarantees: automatic drain counts both the deferred exit and the resumed worker before replacement launch.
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
        assert_eq!(state.active_instances, 0);
        assert!(state.pending_instance_failures.is_empty());
        assert!(
            state.has_pending_producer_work(),
            "the deferred failure alone must prevent drain"
        );
    }

    let (tx, rx) = std_mpsc::channel();
    for hook in [
        &runtime.before_deferred_recovery_claim,
        &runtime.before_recovery_backoff,
    ] {
        let observing = Arc::downgrade(&runtime);
        let tx = tx.clone();
        *hook.lock().expect("handoff hook") = Some(Box::new(move || {
            let runtime = observing.upgrade().expect("live controller");
            let state = runtime.state.lock().expect("state");
            tx.send((
                !state.deferred_runtime_recoveries.is_empty(),
                state
                    .runtime_recoveries
                    .values()
                    .any(|r| r.worker_id.is_some()),
                state.active_instances,
                state.has_pending_producer_work(),
            ))
            .expect("observe recovery ownership");
        }));
    }
    drop(guard);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(30))
            .expect("released operation before worker claim"),
        (true, false, 0, true),
        "selecting deferred work for resumption must not remove its liveness"
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(30))
            .expect("worker claimed failure"),
        (false, true, 0, true),
        "the resumed worker alone must prevent drain before it starts a replacement"
    );
    let workers = std::mem::take(&mut *runtime.recovery_workers.lock().expect("recovery workers"));
    for worker in workers {
        worker.join().expect("recovery promotion");
    }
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
    assert!(runtime.wait_until_all_instances_exit_for(Duration::from_secs(30)));
}

/// Scenario: the last producer fails and recovery pauses in backoff or before fatal error publication.
/// Guarantees: producer drain waits for successful recovery or a recorded failure;
/// explicit shutdown wakes both the recovery worker and drain waiter before backoff expires.
#[test]
fn runtime_recovery_blocks_producer_drain_until_recovery_finishes() {
    struct RecoveryCleanup {
        runtime: Arc<ControllerRuntime<()>>,
        resume: std_mpsc::SyncSender<()>,
    }

    impl Drop for RecoveryCleanup {
        fn drop(&mut self) {
            let _ = self.resume.send(());
            let shutdown = self.runtime.request_shutdown_all(30);
            let workers = std::mem::take(
                &mut *self
                    .runtime
                    .recovery_workers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            for worker in workers {
                let result = worker.join();
                if !thread::panicking() {
                    result.expect("recovery worker should join cleanly");
                }
            }
            let exited = self
                .runtime
                .wait_until_all_instances_exit_for(Duration::from_secs(30));
            let completed = self.runtime.wait_for_global_shutdown_completion();
            if !thread::panicking() {
                shutdown.expect("test cleanup should accept shutdown");
                assert!(exited, "test cleanup should drain runtime instances");
                assert!(
                    completed,
                    "test cleanup should finish shutdown coordination"
                );
            }
        }
    }

    // The std::time backoff is held at a channel handoff, not a timed negative assertion.
    for (cancel_backoff, exhaust_recovery) in [(true, false), (false, true), (false, false)] {
        let config = engine_config_with_pipeline(&format!(
            r#"
        policies:
          runtime_recovery:
            max_restarts: 1
            initial_backoff: {}
            max_backoff: 60s
            startup_timeout: 30s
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
            if cancel_backoff { "60s" } else { "1ms" }
        ));
        let factory = if exhaust_recovery {
            &STARTUP_FAILING_PIPELINE_FACTORY
        } else {
            &RECOVERY_TEST_PIPELINE_FACTORY
        };
        let runtime = test_runtime_with_factory(&config, factory);
        let _runner = ObservedStateRunner::start(&runtime);
        register_existing_pipeline(&runtime, &config);
        let _rx =
            register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
        report_ready(&runtime, deployed_key("g1", "p1", 0, 0));

        let (paused_tx, paused_rx) = std_mpsc::sync_channel(1);
        let (resume_tx, resume_rx) = std_mpsc::sync_channel(1);
        let hook = if exhaust_recovery {
            &runtime.before_recovery_failure
        } else {
            &runtime.before_recovery_backoff
        };
        *hook.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Box::new(move || {
            paused_tx.send(()).expect("announce recovery handoff");
            resume_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("release recovery handoff");
        }));
        let cleanup = RecoveryCleanup {
            runtime: Arc::clone(&runtime),
            resume: resume_tx,
        };
        runtime.note_instance_exit(
            deployed_key("g1", "p1", 0, 0),
            RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(
                "last producer failed".to_owned(),
            )),
        );
        paused_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("recovery should reach the controlled handoff");

        let pending_producer_work = {
            let state = runtime
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let (state, _) = runtime
                .state_changed
                .wait_timeout_while(state, Duration::from_secs(30), |state| {
                    !state.pending_instance_failures.is_empty()
                })
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert!(state.pending_instance_failures.is_empty());
            assert_eq!(state.active_instances, 0);
            assert!(state.active_producer_keys().next().is_none());
            assert!(state.first_error.is_none());
            state.has_pending_producer_work()
        };
        if cancel_backoff {
            let (backoff_tx, backoff_rx) = std_mpsc::channel();
            let (drain_tx, drain_rx) = std_mpsc::channel();
            {
                let mut state = runtime.state.lock().expect("runtime state");
                state.backoff_wait_started = Some(backoff_tx);
                state.producer_drain_wait_started = Some(drain_tx);
            }
            cleanup.resume.send(()).expect("resume recovery");
            let (done_tx, done_rx) = std_mpsc::channel();
            thread::scope(|scope| {
                let waiter = scope.spawn(|| runtime.wait_until_all_producer_instances_exit());
                // Both waits atomically release the mutex that shutdown needs.
                let backoff = backoff_rx.recv_timeout(Duration::from_secs(30));
                let drain = drain_rx.recv_timeout(Duration::from_secs(30));
                // Shutdown itself waits for recovery, so include it in the deadline.
                let deadline = Instant::now() + Duration::from_secs(30);
                let shutdown = scope.spawn(|| {
                    let result = runtime.request_shutdown_all(30);
                    waiter.join().expect("producer drain waiter should finish");
                    let _ = done_tx.send(());
                    result
                });
                let completed =
                    done_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
                if completed.is_err() {
                    // Release stranded waiters for cleanup without masking the timeout.
                    let mut state = runtime.state.lock().expect("runtime state");
                    state.instance_wait_released = true;
                    state.global_shutdown_deadline =
                        Some(Instant::now() - PIPELINE_SHUTDOWN_COMPLETION_GRACE);
                    for worker in state.runtime_recoveries.values_mut() {
                        worker.cancel_requested = true;
                        worker.worker_id = None;
                    }
                    runtime.state_changed.notify_all();
                }
                shutdown
                    .join()
                    .expect("shutdown thread should finish")
                    .expect("explicit shutdown should cancel recovery");
                backoff.expect("recovery must enter the long backoff before cancellation");
                drain.expect("automatic drain must block while the worker is in backoff");
                completed.expect(
                    "shutdown and producer drain must finish without waiting for backoff expiry",
                );
            });
        } else {
            cleanup.resume.send(()).expect("resume recovery");
        }
        let workers = std::mem::take(
            &mut *runtime
                .recovery_workers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        assert_eq!(workers.len(), 1);
        for worker in workers {
            worker.join().expect("recovery worker should finish");
        }

        if !cancel_backoff && !exhaust_recovery {
            let state = runtime
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert!(!state.global_shutdown_requested);
            let recovery =
                &state.runtime_recoveries[&(PipelineKey::new("g1".into(), "p1".into()), 0)];
            assert_eq!(recovery.serving_generation, 1);
            assert!(recovery.worker_id.is_none());
            assert!(state.has_pending_producer_work());
            drop(state);
            runtime
                .request_instance_shutdown(&deployed_key("g1", "p1", 0, 1), 30, "finish producer")
                .expect("recovered producer should accept shutdown");
        }
        assert!(
            runtime.wait_until_all_instances_exit_for(Duration::from_secs(30)),
            "runtime instances should finish"
        );
        assert!(
            !runtime
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .has_pending_producer_work()
        );
        runtime.wait_until_all_producer_instances_exit();
        let error = runtime.take_runtime_error();
        if exhaust_recovery {
            assert!(
                error
                    .expect("fatal error must be published before producer drain completes")
                    .to_string()
                    .contains("after 1 restart attempt(s)")
            );
        } else {
            assert!(error.is_none());
        }
        assert!(
            pending_producer_work,
            "a recovery worker must keep automatic producer drain pending"
        );
    }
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

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let failed = {
            let state = runtime
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.global_shutdown_requested && state.first_error.is_some()
        };
        if failed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "runtime recovery did not exhaust within the test deadline"
        );
        thread::sleep(Duration::from_millis(10));
    }

    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let recovery = state
        .runtime_recoveries
        .get(&(PipelineKey::new("g1".into(), "p1".into()), 0))
        .expect("recovery streak should remain available");
    assert_eq!(recovery.restart_count, 2);
    assert!(recovery.worker_id.is_none());
    assert_eq!(
        state
            .generation_counters
            .get(&PipelineKey::new("g1".into(), "p1".into())),
        Some(&3)
    );
    assert!(
        state
            .first_error
            .as_deref()
            .is_some_and(|error| error.contains("after 2 restart attempt(s)"))
    );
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
/// Scenario: during global shutdown the last registered producer exits while another launch is reserved.
/// Guarantees: observability receives shutdown only after the reserved producer registers, receives shutdown, and exits.
#[test]
fn global_shutdown_keeps_observability_alive_across_unregistered_launch() {
    let runtime = test_runtime(&empty_engine_config());
    let regular_key = deployed_key("g1", "p1", 0, 0);
    let obs_key = deployed_key(
        SYSTEM_PIPELINE_GROUP_ID,
        SYSTEM_OBSERVABILITY_PIPELINE_ID,
        2,
        0,
    );
    let (regular_sender, regular_rx) = notifying_admin_sender();
    let (obs_sender, obs_rx) = notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        regular_key.clone(),
        regular_sender,
        RuntimeInstanceLifecycle::Active,
    );
    register_runtime_instance_with_sender(
        &runtime,
        obs_key.clone(),
        obs_sender,
        RuntimeInstanceLifecycle::Active,
    );

    let mut late = launched_runtime_instance(&runtime, "g1", "p1", 1, 0);
    let late_key = late.pipeline_key.clone();
    let (late_sender, late_rx) = notifying_admin_sender();
    late.control_sender = late_sender;
    runtime
        .reserve_instance_launch(
            &late_key,
            Arc::clone(&late.context_bindings),
            Arc::clone(&late.startup_ready),
        )
        .expect("reserve before shutdown");

    let timeout = Duration::from_secs(30);
    let coordinator_wait_key = || {
        let (tx, rx) = std_mpsc::channel();
        {
            let mut state = runtime.state.lock().expect("controller state");
            state.shutdown_exit_wait_started = Some(tx);
            // If already parked, have the coordinator recheck the same state and acknowledge its wait.
            runtime.state_changed.notify_all();
        }
        rx.recv_timeout(timeout).map(|(key, _)| key)
    };

    runtime.request_shutdown_all(60).expect("start shutdown");
    let regular_shutdown = regular_rx.try_recv();
    runtime.note_instance_exit(regular_key, RuntimeInstanceExit::Success);
    let unregistered_wait = coordinator_wait_key();
    runtime.register_launched_instance(late);
    let late_shutdown = late_rx.try_recv();
    let registered_wait = coordinator_wait_key();
    let early_obs_shutdown = obs_rx.try_recv().ok();
    runtime.note_instance_exit(late_key.clone(), RuntimeInstanceExit::Success);
    let stopped_early = early_obs_shutdown.is_some();
    let obs_shutdown = early_obs_shutdown.or_else(|| obs_rx.recv_timeout(timeout).ok());
    runtime.note_instance_exit(obs_key, RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());

    assert_eq!(regular_shutdown.as_deref(), Ok("global shutdown"));
    assert_eq!(
        unregistered_wait.as_ref(),
        Ok(&late_key),
        "the reservation alone must hold observability open"
    );
    assert_eq!(
        late_shutdown.as_deref(),
        Ok("global shutdown (late registration)")
    );
    assert_eq!(
        registered_wait.as_ref(),
        Ok(&late_key),
        "registration must not count as producer exit"
    );
    assert!(
        !stopped_early,
        "observability received shutdown before the late producer exited"
    );
    assert_eq!(obs_shutdown.as_deref(), Some("global shutdown"));
    assert!(runtime.all_instances_exited());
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

/// Scenario: the first producer drops its control receiver before reporting its exit.
/// Guarantees: dispatch signals the next producer before waiting and reports the terminal outcome, not the channel error.
#[test]
fn global_shutdown_reconciles_exit_after_channel_closes() {
    for exit in [
        RuntimeInstanceExit::Success,
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("producer failed".into())),
    ] {
        let runtime = test_runtime(&empty_engine_config());
        let key = deployed_key("g1", "p1", 0, 0);
        let receiver =
            register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
        drop(receiver);
        let other = deployed_key("g1", "p2", 0, 0);
        let (sender, received) = notifying_admin_sender();
        register_runtime_instance_with_sender(
            &runtime,
            other.clone(),
            sender,
            RuntimeInstanceLifecycle::Active,
        );
        let (started, waiting) = std_mpsc::channel();
        runtime
            .state
            .lock()
            .expect("state")
            .shutdown_exit_wait_started = Some(started);
        let (result, signaled) = thread::scope(|scope| {
            let dispatch = scope.spawn(|| runtime.request_shutdown_all(60));
            let wait = waiting.recv_timeout(Duration::from_secs(30));
            let signaled = received.try_recv();
            runtime.note_instance_exit(key, exit.clone());
            runtime.note_instance_exit(other, RuntimeInstanceExit::Success);
            let result = dispatch.join().expect("shutdown dispatch");
            assert!(runtime.wait_for_global_shutdown_completion());
            let _ = wait.expect("shutdown must wait for the pending exit");
            (result, signaled)
        });
        assert_eq!(signaled.as_deref(), Ok("global shutdown"));
        match exit {
            RuntimeInstanceExit::Success => result.expect("closed channel followed by clean exit"),
            RuntimeInstanceExit::Error(error) => {
                let Err(ControlPlaneError::Internal { message }) = result else {
                    panic!("expected producer failure: {result:?}");
                };
                assert!(message.contains(&error.message), "{message}");
            }
        }
    }
}

/// Scenario: the control channel closes without an exit report by the original completion deadline.
/// Guarantees: dispatch reports a timeout instead of accepting closure or starting a new wait budget.
#[test]
fn global_shutdown_times_out_on_closed_channel_without_exit() {
    let runtime = test_runtime(&empty_engine_config());
    let key = deployed_key("g1", "p1", 0, 0);
    let receiver =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    drop(receiver);
    runtime
        .state
        .lock()
        .expect("state")
        .global_shutdown_deadline = Some(Instant::now() - PIPELINE_SHUTDOWN_COMPLETION_GRACE);

    let result = runtime.request_shutdown_all(60);
    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());
    let Err(ControlPlaneError::Internal { message }) = result else {
        panic!("expected shutdown timeout: {result:?}");
    };
    assert!(
        message.contains("timed out waiting for pipeline g1:p1"),
        "{message}"
    );
}

/// Scenario: a pipeline is deleted after failed-exit bookkeeping but before shutdown observes the closed channel.
/// Guarantees: deleting the runtime record cannot hide the producer's failure from the shutdown caller.
#[test]
fn global_shutdown_preserves_failed_exit_across_deletion() {
    struct DeletingSender(std::sync::Weak<ControllerRuntime<()>>);
    impl PipelineAdminSender for DeletingSender {
        fn try_send_shutdown(&self, _: Instant, _: String) -> Result<(), EngineError> {
            let runtime = self.0.upgrade().expect("controller still running");
            runtime.note_instance_exit(
                deployed_key("g1", "p1", 0, 0),
                RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("producer failed".into())),
            );
            assert_eq!(
                runtime
                    .request_delete_pipeline("g1", "p1", 5)
                    .expect("delete stopped pipeline")
                    .state,
                "succeeded"
            );
            Err(EngineError::ChannelSendError {
                error: "receiver dropped".into(),
                closed: true,
            })
        }
    }
    let runtime = test_runtime(&engine_config_with_pipeline(simple_pipeline_yaml()));
    register_runtime_instance_with_sender(
        &runtime,
        deployed_key("g1", "p1", 0, 0),
        Arc::new(DeletingSender(Arc::downgrade(&runtime))),
        RuntimeInstanceLifecycle::Active,
    );
    let result = runtime.request_shutdown_all(60);
    assert!(runtime.wait_for_global_shutdown_completion());
    let Err(ControlPlaneError::Internal { message }) = result else {
        panic!("expected deleted producer's failure: {result:?}");
    };
    assert!(message.contains("producer failed"), "{message}");
}

/// Scenario: a producer exits during shutdown dispatch without a rollout retaining its record.
/// Guarantees: a clean exit satisfies the request, but a failed exit reaches the caller without skipping other producers.
#[test]
fn global_shutdown_preserves_exit_outcome_during_send() {
    struct ExitingSender {
        runtime: std::sync::Weak<ControllerRuntime<()>>,
        key: DeployedPipelineKey,
        exit: RuntimeInstanceExit,
    }
    impl PipelineAdminSender for ExitingSender {
        fn try_send_shutdown(&self, _: Instant, _: String) -> Result<(), EngineError> {
            self.runtime
                .upgrade()
                .expect("controller still running")
                .note_instance_exit(self.key.clone(), self.exit.clone());
            Err(EngineError::RuntimeMsgError {
                error: "channel closed after exit".into(),
            })
        }
    }
    for exit in [
        RuntimeInstanceExit::Success,
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("producer failed".into())),
    ] {
        let runtime = test_runtime(&empty_engine_config());
        let key = deployed_key("g1", "p1", 0, 0);
        register_runtime_instance_with_sender(
            &runtime,
            key.clone(),
            Arc::new(ExitingSender {
                runtime: Arc::downgrade(&runtime),
                key,
                exit: exit.clone(),
            }),
            RuntimeInstanceLifecycle::Active,
        );
        let other = deployed_key("g1", "p2", 0, 0);
        let (sender, received) = notifying_admin_sender();
        register_runtime_instance_with_sender(
            &runtime,
            other.clone(),
            sender,
            RuntimeInstanceLifecycle::Active,
        );
        let result = runtime.request_shutdown_all(60);
        runtime.note_instance_exit(other, RuntimeInstanceExit::Success);
        assert!(runtime.wait_for_global_shutdown_completion());
        assert_eq!(received.try_recv().as_deref(), Ok("global shutdown"));
        assert!(runtime.all_instances_exited());
        match exit {
            RuntimeInstanceExit::Success => {
                result.expect("a clean exit satisfies the shutdown request");
                assert!(runtime.take_runtime_error().is_none());
            }
            RuntimeInstanceExit::Error(error) => {
                let Err(ControlPlaneError::Internal { message }) = result else {
                    panic!("dispatch must report the failed exit: {result:?}");
                };
                assert!(message.contains(&error.message), "{message}");
            }
        }
    }
}

/// Scenario: system observability registers during shutdown while a producer is still running.
/// Guarantees: it receives one fresh drain budget only after producer exit and final controller reporting.
#[test]
fn global_shutdown_defers_late_observability_until_telemetry_handoff() {
    let runtime = test_runtime(&empty_engine_config());
    let guard = runtime.hold_controller_telemetry();
    let regular_key = deployed_key("g1", "p1", 0, 0);
    let (regular_sender, regular_rx) = deadline_notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        regular_key.clone(),
        regular_sender,
        RuntimeInstanceLifecycle::Active,
    );
    let mut obs = launched_runtime_instance(
        &runtime,
        SYSTEM_PIPELINE_GROUP_ID,
        SYSTEM_OBSERVABILITY_PIPELINE_ID,
        2,
        0,
    );
    let obs_key = obs.pipeline_key.clone();
    let (obs_sender, obs_rx) = deadline_notifying_admin_sender();
    obs.control_sender = obs_sender;
    runtime
        .reserve_instance_launch(
            &obs_key,
            Arc::clone(&obs.context_bindings),
            Arc::clone(&obs.startup_ready),
        )
        .expect("reserve before shutdown");
    runtime.request_shutdown_all(60).expect("start shutdown");
    let (_, producer_deadline) = regular_rx.try_recv().expect("producer shutdown");
    runtime.register_launched_instance(obs);
    runtime.request_shutdown_all(1).expect("repeat shutdown");
    let early = obs_rx.try_recv();
    runtime.note_instance_exit(regular_key, RuntimeInstanceExit::Success);
    runtime.wait_until_global_shutdown_drains_or_released();
    let before_handoff = obs_rx.try_recv();
    let handoff = Instant::now();
    drop(guard);
    let shutdown = obs_rx.recv_timeout(Duration::from_secs(30));
    runtime.note_instance_exit(obs_key, RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());

    assert_eq!(early, Err(std_mpsc::TryRecvError::Empty));
    assert_eq!(before_handoff, Err(std_mpsc::TryRecvError::Empty));
    let (_, deadline) = shutdown.expect("observability shutdown after handoff");
    assert!(deadline >= handoff + Duration::from_secs(60));
    assert!(deadline >= producer_deadline);
    assert!(obs_rx.try_recv().is_err());
    assert!(runtime.take_runtime_error().is_none());
}

/// Scenario: observability is still launching when its drain begins and registers with a full queue.
/// Guarantees: the coordinator waits for registration and retries with the original observability deadline.
#[tokio::test]
async fn global_shutdown_retries_late_observability_with_its_phase_deadline() {
    let runtime = test_runtime(&empty_engine_config());
    let mut obs = launched_runtime_instance(
        &runtime,
        SYSTEM_PIPELINE_GROUP_ID,
        SYSTEM_OBSERVABILITY_PIPELINE_ID,
        0,
        0,
    );
    let key = obs.pipeline_key.clone();
    let (sender, mut queue) = runtime_ctrl_msg_channel::<()>(1);
    sender
        .try_send(RuntimeControlMsg::CancelTimer { node_id: 0 })
        .expect("fill queue");
    obs.control_sender = Arc::new(sender);
    runtime
        .reserve_instance_launch(
            &key,
            Arc::clone(&obs.context_bindings),
            Arc::clone(&obs.startup_ready),
        )
        .expect("reserve observability");
    let (tx, rx) = std_mpsc::channel();
    runtime
        .state
        .lock()
        .expect("state")
        .shutdown_exit_wait_started = Some(tx);
    runtime.request_shutdown_all(60).expect("start shutdown");
    let waiting = rx.recv_timeout(Duration::from_secs(30));
    let deadline = runtime
        .state
        .lock()
        .expect("state")
        .observability_shutdown_deadline;
    runtime.register_launched_instance(obs);
    assert!(matches!(
        queue.try_recv(),
        Ok(RuntimeControlMsg::CancelTimer { .. })
    ));
    let received = tokio::time::timeout(Duration::from_secs(30), queue.recv()).await;
    runtime.note_instance_exit(key.clone(), RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());
    assert_eq!(
        waiting,
        Ok((
            key,
            pipeline_shutdown_completion_deadline(deadline.expect("observability phase"))
        ))
    );
    let RuntimeControlMsg::Shutdown {
        deadline: actual, ..
    } = received.expect("shutdown retry").expect("control message")
    else {
        panic!("expected shutdown");
    };
    assert_eq!(Some(actual), deadline);
    assert!(runtime.take_runtime_error().is_none());
}

/// Scenario: a producer is still active when its global shutdown completion grace expires.
/// Guarantees: both run modes wake with an error and flush observability despite the stalled producer.
#[test]
fn global_shutdown_releases_stalled_producer_waits() {
    for parked in [true, false] {
        let runtime = test_runtime(&empty_engine_config());
        let key = deployed_key("g1", "p1", 0, 0);
        let (sender, _rx) = notifying_admin_sender();
        register_runtime_instance_with_sender(
            &runtime,
            key.clone(),
            sender,
            RuntimeInstanceLifecycle::Active,
        );
        let guard = runtime.hold_controller_telemetry();
        let obs_key = deployed_key(
            SYSTEM_PIPELINE_GROUP_ID,
            SYSTEM_OBSERVABILITY_PIPELINE_ID,
            1,
            0,
        );
        let (obs_sender, obs_rx) = deadline_notifying_admin_sender();
        register_runtime_instance_with_sender(
            &runtime,
            obs_key.clone(),
            obs_sender,
            RuntimeInstanceLifecycle::Active,
        );
        let (started_tx, started_rx) = std_mpsc::channel();
        let (done_tx, done_rx) = std_mpsc::channel();
        {
            let mut state = runtime.state.lock().expect("state");
            state.producer_drain_wait_started = Some(started_tx);
            state.global_shutdown_deadline =
                Some(Instant::now() - PIPELINE_SHUTDOWN_COMPLETION_GRACE);
        }
        let (started, released, retry, handoff, flush, still_active) = thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                if parked {
                    runtime.wait_until_global_shutdown_drains_or_released();
                } else {
                    runtime.wait_until_all_producer_instances_exit();
                }
                let _ = done_tx.send(());
            });
            let started = started_rx.recv_timeout(Duration::from_secs(30));
            runtime.request_shutdown_all(60).expect("dispatch shutdown");
            let released = done_rx.recv_timeout(Duration::from_secs(30));
            let retry = runtime.can_retry_observability_shutdown();
            let handoff = Instant::now();
            drop(guard);
            let flush = obs_rx.recv_timeout(Duration::from_secs(30));
            runtime.note_instance_exit(obs_key, RuntimeInstanceExit::Success);
            let still_active = !runtime.all_instances_exited();
            runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
            waiter.join().expect("controller waiter");
            (started, released, retry, handoff, flush, still_active)
        });
        assert!(runtime.wait_for_global_shutdown_completion());
        started.expect("controller entered the producer wait");
        released.expect("completion timeout must wake the controller");
        assert!(retry, "a stalled producer must not prevent a handoff retry");
        assert!(flush.expect("observability must flush").1 >= handoff + Duration::from_secs(60));
        assert!(still_active);
        assert!(
            runtime
                .take_runtime_error()
                .expect("timeout error")
                .to_string()
                .contains("timed out")
        );
    }
}

/// Scenario: observability's full queue rejects shutdown until after its completion grace.
/// Guarantees: the final wait is released and a retry reuses the expired deadline without replacing the first error.
#[test]
fn global_shutdown_bounds_stalled_observability_and_preserves_first_error() {
    let runtime = test_runtime(&empty_engine_config());
    let key = deployed_key(
        SYSTEM_PIPELINE_GROUP_ID,
        SYSTEM_OBSERVABILITY_PIPELINE_ID,
        0,
        0,
    );
    let (sender, mut queue) = runtime_ctrl_msg_channel::<()>(1);
    sender
        .try_send(RuntimeControlMsg::CancelTimer { node_id: 0 })
        .expect("fill queue");
    register_runtime_instance_with_sender(
        &runtime,
        key.clone(),
        Arc::new(sender),
        RuntimeInstanceLifecycle::Active,
    );
    let deadline = Instant::now() - PIPELINE_SHUTDOWN_COMPLETION_GRACE;
    {
        let mut state = runtime.state.lock().expect("state");
        state.observability_shutdown_deadline = Some(deadline);
        state.first_error = Some("initiating failure".into());
    }
    runtime.request_shutdown_all(60).expect("shutdown");
    assert!(runtime.wait_for_global_shutdown_completion());
    assert!(matches!(
        queue.try_recv(),
        Ok(RuntimeControlMsg::CancelTimer { .. })
    ));
    assert!(runtime.state.lock().expect("state").instance_wait_released);
    runtime.request_shutdown_all(120).expect("repeat shutdown");
    assert!(runtime.wait_for_global_shutdown_completion());
    assert!(matches!(
        queue.try_recv(),
        Ok(RuntimeControlMsg::Shutdown { deadline: actual, .. }) if actual == deadline
    ));
    let state = runtime.state.lock().expect("state");
    assert_eq!(state.observability_shutdown_deadline, Some(deadline));
    assert_eq!(state.first_error.as_deref(), Some("initiating failure"));
    drop(state);
    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
}

/// Scenario: global shutdown snapshots an instance while a rollout is sending its stop.
/// Guarantees: only a rejected rollout hands dispatch to global shutdown, using the global deadline.
#[test]
fn global_shutdown_racing_rollout_dispatch_claims_sender_once() {
    struct OverlappingSender {
        runtime: std::sync::Weak<ControllerRuntime<()>>,
        reject: bool,
        calls: std_mpsc::Sender<(String, Instant)>,
    }
    impl PipelineAdminSender for OverlappingSender {
        fn try_send_shutdown(&self, deadline: Instant, reason: String) -> Result<(), EngineError> {
            self.calls.send((reason.clone(), deadline)).unwrap();
            if reason == "rollout" {
                self.runtime
                    .upgrade()
                    .unwrap()
                    .request_shutdown_all(60)
                    .unwrap();
                if self.reject {
                    return Err(EngineError::RuntimeMsgError {
                        error: "rollout rejected".into(),
                    });
                }
            }
            Ok(())
        }
    }
    for reject in [false, true] {
        let runtime = test_runtime(&empty_engine_config());
        let key = deployed_key("g1", "p1", 0, 0);
        let (calls, received) = std_mpsc::channel();
        register_runtime_instance_with_sender(
            &runtime,
            key.clone(),
            Arc::new(OverlappingSender {
                runtime: Arc::downgrade(&runtime),
                reject,
                calls,
            }),
            RuntimeInstanceLifecycle::Active,
        );
        let result = runtime.request_instance_shutdown(&key, 300, "rollout");
        runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
        assert!(runtime.wait_for_global_shutdown_completion());
        assert_eq!(result.is_err(), reject);
        assert_eq!(received.try_recv().unwrap().0, "rollout");
        if reject {
            let global = runtime
                .state
                .lock()
                .unwrap()
                .global_shutdown_deadline
                .unwrap();
            assert_eq!(
                received.try_recv().unwrap(),
                ("global shutdown".into(), global)
            );
        }
        assert!(received.try_recv().is_err(), "duplicate stop");
    }
}

/// Scenario: a rollout has already sent a longer drain when global shutdown begins.
/// Guarantees: the controller honors the accepted drain without extending the budget of unrelated producers.
#[test]
fn global_shutdown_honors_an_existing_rollout_drain() {
    let runtime = test_runtime(&empty_engine_config());
    let key = deployed_key("g1", "p1", 0, 0);
    let (sender, received) = deadline_notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        key.clone(),
        sender,
        RuntimeInstanceLifecycle::Active,
    );
    let other = deployed_key("g1", "p2", 0, 0);
    let (peer_sender, peer_received) = deadline_notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        other.clone(),
        peer_sender,
        RuntimeInstanceLifecycle::Active,
    );
    runtime
        .request_instance_shutdown(&key, 300, "rollout")
        .unwrap();
    let (_, accepted) = received.try_recv().expect("rollout drain sent");
    let (started, waiting) = std_mpsc::channel();
    runtime.state.lock().unwrap().shutdown_exit_wait_started = Some(started);
    runtime.request_shutdown_all(60).expect("global dispatch");
    let observed = waiting.recv_timeout(Duration::from_secs(30));
    let (_, peer_deadline) = peer_received.try_recv().expect("other producer signaled");
    runtime.note_instance_exit(key.clone(), RuntimeInstanceExit::Success);
    runtime.note_instance_exit(other, RuntimeInstanceExit::Success);
    assert!(runtime.wait_for_global_shutdown_completion());
    assert_eq!(
        observed.expect("coordinator started waiting"),
        (key, pipeline_shutdown_completion_deadline(accepted))
    );
    assert!(received.try_recv().is_err(), "no second drain");
    assert_eq!(
        runtime.state.lock().unwrap().global_shutdown_deadline,
        Some(peer_deadline)
    );
    assert!(peer_deadline < accepted);
    assert!(runtime.take_runtime_error().is_none());
}

/// Scenario: a shutdown coordinator fails before it can retry a backpressured producer.
/// Guarantees: the controller itself retries with the original deadline and waits for the producer's exit.
#[test]
fn global_shutdown_waiter_recovers_an_undelivered_shutdown() {
    let runtime = test_runtime(&empty_engine_config());
    let key = deployed_key("g1", "p1", 0, 0);
    let (sender, received) = deadline_notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        key.clone(),
        sender,
        RuntimeInstanceLifecycle::Active,
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    {
        let mut state = runtime.state.lock().unwrap();
        state.global_shutdown_requested = true;
        state.global_shutdown_deadline = Some(deadline);
        let sender = state.take_shutdown_sender(&key).unwrap();
        _ = state.shutdown_retries.insert(key.clone(), sender);
    }
    let observed = thread::scope(|scope| {
        let waiter = scope.spawn(|| runtime.wait_until_global_shutdown_drains_or_released());
        let observed = received.recv_timeout(Duration::from_secs(30));
        runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
        waiter.join().unwrap();
        observed
    });
    assert_eq!(observed.expect("fallback dispatch").1, deadline);
    assert!(runtime.all_instances_exited());
    assert!(!runtime.state.lock().unwrap().instance_wait_released);
}

/// Scenario: an earlier rollout failed to deliver its long drain before global shutdown.
/// Guarantees: the failed send does not extend shutdown, even if no coordinator is available.
#[test]
fn global_shutdown_does_not_wait_for_a_rejected_rollout_drain() {
    let runtime = test_runtime(&empty_engine_config());
    let key = deployed_key("g1", "p1", 0, 0);
    let (sender, _calls) = retrying_admin_sender(1);
    register_runtime_instance_with_sender(
        &runtime,
        key.clone(),
        sender,
        RuntimeInstanceLifecycle::Active,
    );
    let error = runtime
        .request_instance_shutdown(&key, 300, "rollout")
        .expect_err("rollout send rejected");
    assert!(error.contains("simulated send failure"), "{error}");
    {
        let mut state = runtime.state.lock().unwrap();
        state.global_shutdown_requested = true;
        state.global_shutdown_deadline = Some(Instant::now() - PIPELINE_SHUTDOWN_COMPLETION_GRACE);
        state.first_error = Some("coordinator unavailable".into());
        assert!(state.producer_completion_deadline().unwrap() <= Instant::now());
    }
    runtime.wait_until_global_shutdown_drains_or_released();
    assert!(runtime.state.lock().unwrap().instance_wait_released);
    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
    assert!(
        runtime
            .take_runtime_error()
            .unwrap()
            .to_string()
            .contains("coordinator unavailable")
    );
}

/// Scenario: the asynchronous coordinator panics during observability dispatch.
/// Guarantees: shutdown reports the panic and releases both completion and instance waiters.
#[test]
fn global_shutdown_coordinator_panic_releases_waiters() {
    struct PanickingSender;
    impl PipelineAdminSender for PanickingSender {
        fn try_send_shutdown(&self, _: Instant, _: String) -> Result<(), EngineError> {
            panic!("injected dispatch failure")
        }
    }
    let runtime = test_runtime(&empty_engine_config());
    let key = deployed_key(
        SYSTEM_PIPELINE_GROUP_ID,
        SYSTEM_OBSERVABILITY_PIPELINE_ID,
        0,
        0,
    );
    register_runtime_instance_with_sender(
        &runtime,
        key.clone(),
        Arc::new(PanickingSender),
        RuntimeInstanceLifecycle::Active,
    );
    runtime.request_shutdown_all(60).expect("dispatch");
    assert!(runtime.wait_for_global_shutdown_completion());
    let released = runtime.state.lock().unwrap().instance_wait_released;
    runtime.note_instance_exit(key, RuntimeInstanceExit::Success);
    assert!(released);
    assert!(
        runtime
            .take_runtime_error()
            .unwrap()
            .to_string()
            .contains("coordinator panicked")
    );
}
