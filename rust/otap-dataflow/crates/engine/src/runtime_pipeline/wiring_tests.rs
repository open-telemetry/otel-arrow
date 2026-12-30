// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Tests of the ports and channels that the engine registers when it connects the nodes, and of
//! the flows and extensions that it registers.

use super::*;
use crate::config::ReceiverConfig;
use crate::context::{ExtensionContext, PipelineContext};
use crate::control::{
    ExtensionControlMsg, pipeline_completion_msg_channel, runtime_ctrl_msg_channel,
};
use crate::entities::InstanceOwner;
use crate::error::ProcessorErrorKind;
use crate::extension::wrapper::ExtensionVariant;
use crate::extension::{EffectHandler, ExtensionWrapper};
use crate::local::{
    exporter as local_exporter, extension as local_extension, processor as local_processor,
    receiver as local_receiver,
};
use crate::message::{ExporterInbox, Message, Sender};
use crate::processor::ProcessorRuntimeRequirements;
use crate::shared::{exporter as shared_exporter, extension as shared_extension};
use crate::terminal_state::TerminalState;
use crate::testing::capability::no_op_stateless::{
    LocalNoOpStateless, NoOpStateless, SharedNoOpStateless,
};
use crate::wiring_contract::WiringContract;
use crate::{
    BuildState, ExporterFactory, ExtensionFactory, HyperEdgeRuntime, NodeIdPortName,
    PipelineFactory, ProcessorFactory, ReceiverFactory, extension_capabilities, testing,
    wire_hyper_edges,
};
use otel_arrow_dfe_config::observed_state::{ObservedStateSettings, SendPolicy};
use otel_arrow_dfe_config::pipeline::DispatchPolicy;
use otel_arrow_dfe_config::pipeline::telemetry::TelemetryConfig;
use otel_arrow_dfe_config::policy::{
    ChannelCapacityPolicy, FlowBounds, FlowMetric, FlowMetricConfig, TelemetryPolicy,
};
use otel_arrow_dfe_config::{MetricLevel, SignalType};
use otel_arrow_dfe_state::store::ObservedStateStore;
use otel_arrow_dfe_telemetry::attributes::{AttributeSetHandler, AttributeValue};
use otel_arrow_dfe_telemetry::entity::EntityRecord;
use otel_arrow_dfe_telemetry::instrument::Counter;
use otel_arrow_dfe_telemetry::metrics::{MetricSet, MetricSetExport};
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use otel_arrow_dfe_telemetry::{InternalTelemetrySystem, LogContext};
use otel_arrow_dfe_telemetry_macros::metric_set;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const RECEIVER: &str = "urn:test:receiver:wiring";
const PROCESSOR: &str = "urn:test:processor:flow";
const LOCAL_EXPORTER: &str = "urn:test:exporter:wiring_local";
const SHARED_EXPORTER: &str = "urn:test:exporter:wiring_shared";
const EXTENSION: &str = "urn:test:extension:wiring";
const SHARED_EXTENSION: &str = "urn:test:extension:wiring_shared";

/// A message with a signal, without which the channel endpoints do not count it.
#[derive(Clone, Debug)]
struct TestData;

impl Unwindable for TestData {
    fn has_frames(&self) -> bool {
        false
    }
    fn pop_frame(&mut self) -> Option<crate::control::Frame> {
        None
    }
    fn signal(&self) -> Option<SignalType> {
        Some(SignalType::Logs)
    }
    fn drop_payload(&mut self) {}
}

impl ReceivedAtNode for TestData {
    fn received_at_node(&mut self, _node_id: usize, _node_interests: Interests) {}
}

impl FlowMetricHook for TestData {}

struct Idle;

#[async_trait::async_trait(?Send)]
impl local_receiver::Receiver<TestData> for Idle {
    async fn start(
        self: Box<Self>,
        _ctrl: local_receiver::ControlChannel<TestData>,
        _effect_handler: local_receiver::EffectHandler<TestData>,
    ) -> Result<TerminalState, Error> {
        Ok(TerminalState::default())
    }
}

#[async_trait::async_trait(?Send)]
impl local_exporter::Exporter<TestData> for Idle {
    async fn start(
        self: Box<Self>,
        _inbox: ExporterInbox<TestData>,
        _effect_handler: local_exporter::EffectHandler<TestData>,
    ) -> Result<TerminalState, Error> {
        Ok(TerminalState::default())
    }
}

#[async_trait::async_trait]
impl shared_exporter::Exporter<TestData> for Idle {
    async fn start(
        self: Box<Self>,
        _inbox: shared_exporter::ExporterInbox<TestData>,
        _effect_handler: shared_exporter::EffectHandler<TestData>,
    ) -> Result<TerminalState, Error> {
        Ok(TerminalState::default())
    }
}

/// Takes 5 items per message into the flow, drops 2 and lets 3 out. Fails afterwards if told to.
struct FlowNode {
    fails: bool,
}

#[async_trait::async_trait(?Send)]
impl local_processor::Processor<TestData> for FlowNode {
    async fn process(
        &mut self,
        msg: Message<TestData>,
        effect_handler: &mut local_processor::EffectHandler<TestData>,
    ) -> Result<(), Error> {
        if !matches!(msg, Message::PData(_)) {
            return Ok(());
        }
        effect_handler.record_flow_input_items(SignalType::Logs, 5);
        effect_handler.record_flow_dropped_items(SignalType::Logs, 2);
        effect_handler.record_flow_output_items(SignalType::Logs, 3);
        if self.fails {
            return Err(Error::ProcessorError {
                processor: effect_handler.processor_id(),
                kind: ProcessorErrorKind::Other,
                error: "test failure".to_owned(),
                source_detail: String::new(),
            });
        }
        Ok(())
    }

    fn runtime_requirements(&self) -> ProcessorRuntimeRequirements {
        ProcessorRuntimeRequirements::none().with_drop_decisions()
    }
}

#[metric_set(name = "test.extension")]
#[derive(Debug, Default, Clone)]
struct TestExtensionMetrics {
    /// Number of runs.
    #[metric(unit = "{run}")]
    runs: Counter<u64>,
}

/// Reports its only count in its terminal state.
#[derive(Clone)]
struct SharedExtension {
    metrics: Arc<Mutex<MetricSet<TestExtensionMetrics>>>,
}

/// The local variant, which has to be another type.
#[derive(Clone)]
struct LocalExtension(SharedExtension);

impl SharedExtension {
    fn new(ext_ctx: &ExtensionContext, variant: ExtensionVariant) -> Self {
        let metrics = ext_ctx.telemetry(variant).register_metric_set();
        Self {
            metrics: Arc::new(Mutex::new(metrics)),
        }
    }

    fn finish(&self) -> TerminalState {
        let mut metrics = self.metrics.lock().expect("not poisoned");
        metrics.runs.add(1);
        TerminalState::new(
            Instant::now() + Duration::from_secs(5),
            [metrics.snapshot()],
        )
    }
}

#[async_trait::async_trait]
impl shared_extension::Extension for SharedExtension {
    async fn start(
        self: Box<Self>,
        mut ctrl: shared_extension::ControlChannel,
        _effect_handler: EffectHandler,
    ) -> Result<TerminalState, Error> {
        while !matches!(
            ctrl.recv().await,
            Ok(ExtensionControlMsg::Shutdown { .. }) | Err(_)
        ) {}
        Ok(self.finish())
    }
}

#[async_trait::async_trait(?Send)]
impl local_extension::Extension for LocalExtension {
    async fn start(
        self: Rc<Self>,
        mut ctrl: local_extension::ControlChannel,
        _effect_handler: EffectHandler,
    ) -> Result<TerminalState, Error> {
        while !matches!(
            ctrl.recv().await,
            Ok(ExtensionControlMsg::Shutdown { .. }) | Err(_)
        ) {}
        Ok(self.0.finish())
    }
}

#[async_trait::async_trait]
impl SharedNoOpStateless for SharedExtension {
    fn name(&self) -> &str {
        "shared"
    }
    fn echo(&self, value: u64) -> u64 {
        value
    }
    async fn ping(&self) -> u64 {
        0
    }
    async fn echo_async(&self, value: String) -> String {
        value
    }
}

#[async_trait::async_trait(?Send)]
impl LocalNoOpStateless for LocalExtension {
    fn name(&self) -> &str {
        "local"
    }
    fn echo(&self, value: u64) -> u64 {
        value
    }
    async fn ping(&self) -> u64 {
        0
    }
    async fn echo_async(&self, value: String) -> String {
        value
    }
}

const EXTENSIONS: &[ExtensionFactory] = &[
    ExtensionFactory {
        name: EXTENSION,
        description: "has a local and a shared variant, and fails if told to",
        documentation_url: "",
        capabilities: Some(extension_capabilities!(
            (shared: SharedExtension, local: LocalExtension) => [NoOpStateless]
        )),
        create: |ext_ctx, name, user_config, config| {
            let shared = SharedExtension::new(ext_ctx, ExtensionVariant::Shared);
            let local = LocalExtension(SharedExtension::new(ext_ctx, ExtensionVariant::Local));
            if user_config.config["fails"] == true {
                return Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: "test failure".to_owned(),
                });
            }
            Ok(ExtensionWrapper::builder(name, user_config, config)
                .active()
                .shared(shared)
                .local(Rc::new(local))
                .build()
                .expect("the bundle is valid"))
        },
        validate_config: |_| Ok(()),
    },
    ExtensionFactory {
        name: SHARED_EXTENSION,
        description: "registers metrics for a local variant that it does not have",
        documentation_url: "",
        capabilities: Some(extension_capabilities!(
            shared: SharedExtension => [NoOpStateless]
        )),
        create: |ext_ctx, name, user_config, config| {
            let _unbuilt = SharedExtension::new(ext_ctx, ExtensionVariant::Local);
            let shared = SharedExtension::new(ext_ctx, ExtensionVariant::Shared);
            Ok(ExtensionWrapper::builder(name, user_config, config)
                .active()
                .shared(shared)
                .build()
                .expect("the bundle is valid"))
        },
        validate_config: otel_arrow_dfe_config::validation::no_config,
    },
];

const RECEIVERS: &[ReceiverFactory<TestData>] = &[ReceiverFactory {
    name: RECEIVER,
    create: |_, node, node_config, config: &ReceiverConfig, capabilities| {
        match node_config.config["claims"].as_str() {
            Some("local") => drop(capabilities.require_local::<NoOpStateless>()),
            Some("shared") => drop(capabilities.require_shared::<NoOpStateless>()),
            Some("fail") => {
                return Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: "receiver failure".to_owned(),
                });
            }
            _ => {}
        }
        Ok(ReceiverWrapper::local(Idle, node, node_config, config))
    },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: |_| Ok(()),
}];

const EXPORTERS: &[ExporterFactory<TestData>] = &[
    ExporterFactory {
        name: LOCAL_EXPORTER,
        create: |_, node, node_config, config, _| {
            Ok(ExporterWrapper::local(Idle, node, node_config, config))
        },
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: otel_arrow_dfe_config::validation::no_config,
    },
    ExporterFactory {
        name: SHARED_EXPORTER,
        create: |_, node, node_config, config, _| {
            Ok(ExporterWrapper::shared(Idle, node, node_config, config))
        },
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: otel_arrow_dfe_config::validation::no_config,
    },
];

const PROCESSORS: &[ProcessorFactory<TestData>] = &[ProcessorFactory {
    name: PROCESSOR,
    create: |_, node, node_config, config, _| {
        let fails = node_config.config["fails"] == true;
        Ok(ProcessorWrapper::local(
            FlowNode { fails },
            node,
            node_config,
            config,
        ))
    },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: |_| Ok(()),
}];

static FACTORY: PipelineFactory<TestData> =
    PipelineFactory::new(RECEIVERS, PROCESSORS, EXPORTERS, EXTENSIONS);

struct Fixture {
    context: PipelineContext,
    registry: TelemetryRegistryHandle,
    instance: InstanceOwner,
}

impl Fixture {
    fn new() -> Self {
        let (mut context, registry) = testing::test_pipeline_ctx();
        let instance = testing::register_test_instance(&mut context);
        Self {
            context,
            registry,
            instance,
        }
    }

    /// Drops the instance, and checks that only the entities of the engine are left.
    fn assert_released_with_the_instance(self) {
        drop(self.instance);
        for entity in self.registry.entities() {
            assert!(
                ["engine", "numa_node", "core"].contains(&entity.entity_type()),
                "{} is left",
                entity.entity_type()
            );
        }
        assert_eq!(self.registry.metric_set_count(), 0);
    }

    /// Builds receivers `r1` and `r2`, and exporters `e1` and `e2`.
    fn build(
        &self,
        exporter: &str,
        connections: &str,
        runtime_metrics: MetricLevel,
    ) -> RuntimePipeline<TestData> {
        let telemetry = TelemetryPolicy {
            runtime_metrics,
            ..Default::default()
        };
        self.build_config(config(exporter, connections), telemetry)
    }

    fn build_config(
        &self,
        config: PipelineConfig,
        telemetry: TelemetryPolicy,
    ) -> RuntimePipeline<TestData> {
        self.try_build(config, telemetry).expect("pipeline builds")
    }

    fn try_build(
        &self,
        config: PipelineConfig,
        telemetry: TelemetryPolicy,
    ) -> Result<RuntimePipeline<TestData>, Error> {
        FACTORY.build(
            self.context.clone(),
            config,
            ChannelCapacityPolicy::default(),
            telemetry,
            Default::default(),
            BTreeMap::new(),
            None,
            None,
        )
    }

    /// Returns the registered entities of a type. Of the channels, only those for pdata.
    fn wired(&self, r#type: &str) -> Vec<Arc<EntityRecord>> {
        self.registry
            .entities()
            .into_iter()
            .filter(|entity| entity.entity_type() == r#type)
            .filter(|entity| r#type != "channel" || text(entity, "kind") == "pdata")
            .collect()
    }

    /// Returns `node:port` for a port.
    fn port_name(&self, port: &EntityRecord) -> String {
        let node = self
            .registry
            .entity(port.relationships()[0].target)
            .expect("the node outlives its ports");
        format!("{}:{}", text(&node, "id"), text(port, "id"))
    }

    /// Returns the names of the input ports that a channel delivers to.
    fn destinations(&self, channel: &EntityRecord) -> BTreeSet<String> {
        channel.relationships()[1..]
            .iter()
            .map(|to| {
                let port = self.registry.entity(to.target).expect("registered");
                self.port_name(&port)
            })
            .collect()
    }
}

fn config(exporter: &str, connections: &str) -> PipelineConfig {
    let yaml = format!(
        "nodes:
  r1: {{ type: '{RECEIVER}', config: null }}
  r2: {{ type: '{RECEIVER}', config: null }}
  e1: {{ type: '{exporter}', config: null }}
  e2: {{ type: '{exporter}', config: null }}
connections:
{connections}"
    );
    PipelineConfig::from_yaml("group".into(), "pipeline".into(), &yaml).expect("valid config")
}

fn text(entity: &EntityRecord, key: &str) -> String {
    match entity.attributes().find(|(name, _)| *name == key) {
        Some((_, AttributeValue::String(value))) => value.clone(),
        Some((_, value)) => value.to_string_value(),
        None => panic!("{} has no attribute {key}", entity.entity_type()),
    }
}

fn names<const N: usize>(names: [&str; N]) -> BTreeSet<String> {
    names.map(str::to_owned).into()
}

fn sender<'a>(pipeline: &'a RuntimePipeline<TestData>, node: &str) -> &'a Sender<TestData> {
    pipeline
        .receivers
        .iter()
        .find_map(|receiver| match receiver {
            ReceiverWrapper::Local {
                node_id,
                pdata_senders,
                ..
            } if node_id.name.as_ref() == node => pdata_senders.get("default"),
            _ => None,
        })
        .expect("the receiver is connected")
}

/// Takes every buffered message and returns how many the exporter received.
fn received(pipeline: &mut RuntimePipeline<TestData>, node: &str) -> usize {
    pipeline
        .exporters
        .iter_mut()
        .find_map(|exporter| match exporter {
            ExporterWrapper::Local {
                node_id,
                pdata_receiver: Some(receiver),
                ..
            } if node_id.name.as_ref() == node => {
                Some(std::iter::from_fn(|| receiver.try_recv().ok()).count())
            }
            ExporterWrapper::Shared {
                node_id,
                pdata_receiver: Some(receiver),
                ..
            } if node_id.name.as_ref() == node => {
                Some(std::iter::from_fn(|| receiver.try_recv().ok()).count())
            }
            _ => None,
        })
        .expect("the exporter is connected")
}

/// Returns the snapshots of the queue metrics. The other handles are left alone, because taking
/// a snapshot resets their counters.
fn queue_snapshots(pipeline: &RuntimePipeline<TestData>) -> Vec<MetricSetSnapshot> {
    pipeline
        .channel_metrics
        .iter()
        .filter(|handle| {
            matches!(
                handle,
                ChannelMetricsHandle::LocalQueue(_) | ChannelMetricsHandle::SharedQueue(_)
            )
        })
        .flat_map(ChannelMetricsHandle::terminal_snapshots)
        .collect()
}

/// Returns the message counters of the channel endpoints that counted any, as
/// `<metric set> <node.id>:<port.id>`.
fn message_counts(fixture: &Fixture, pipeline: &RuntimePipeline<TestData>) -> Vec<(String, u64)> {
    for snapshot in pipeline
        .channel_metrics
        .iter()
        .flat_map(ChannelMetricsHandle::terminal_snapshots)
    {
        fixture.registry.accumulate_metric_set_snapshot(
            snapshot.key(),
            snapshot.bucket(),
            snapshot.get_metrics(),
        );
    }
    let mut counts = Vec::new();
    fixture.registry.visit_current_metrics_with_item_attrs(
        |descriptor, _, attributes, metrics| {
            let of = |key: &str| {
                attributes
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map_or("", |(_, value)| *value)
            };
            for (field, value) in metrics {
                if field.name == "messages" && value.to_u64_lossy() > 0 {
                    let endpoint =
                        format!("{} {}:{}", descriptor.name, of("node.id"), of("port.id"));
                    counts.push((endpoint, value.to_u64_lossy()));
                }
            }
        },
        false,
    );
    counts.sort();
    counts
}

/// Checks a channel with two sources and `destinations`, for both kinds of endpoints.
fn check_channel(exporter: &str, destinations: &[&str], expected: [&str; 3]) {
    let fixture = Fixture::new();
    let connections = format!(
        "  - {{ from: [r1, r2], to: [{}] }}",
        destinations.join(", ")
    );
    let mut pipeline = fixture.build(exporter, &connections, MetricLevel::Basic);

    let channels = fixture.wired("channel");
    assert_eq!(channels.len(), 1);
    let channel = &channels[0];
    assert_eq!(
        ["mode", "type", "impl"].map(|key| text(channel, key)),
        expected
    );
    assert_eq!(text(channel, "kind"), "pdata");
    let inputs: BTreeSet<_> = destinations
        .iter()
        .map(|id| format!("{id}:input"))
        .collect();
    assert_eq!(fixture.destinations(channel), inputs);

    let ports = fixture.wired("port");
    assert_eq!(ports.len(), 2 + destinations.len());
    let outputs: BTreeSet<_> = ports
        .iter()
        .filter(|port| {
            port.relationships()
                .iter()
                .any(|related| related.target == channel.key())
        })
        .map(|port| fixture.port_name(port))
        .collect();
    assert_eq!(outputs, names(["r1:default", "r2:default"]));

    // Two sets per source, one per destination, and one for the queue. Every node has
    // a control channel, with a queue of its own.
    let mut metric_sets = BTreeSet::new();
    fixture.registry.visit_current_metrics_with_item_attrs(
        |descriptor, scope, attributes, _| {
            let is_pdata = scope
                .iter_attributes()
                .any(|(key, value)| key == "channel.kind" && value.to_string_value() == "pdata");
            if is_pdata {
                let endpoint: Vec<_> = attributes
                    .iter()
                    .filter(|(key, _)| ["node.id", "port.id"].contains(key))
                    .map(|(_, value)| (*value).to_owned())
                    .collect();
                // The counters of messages and failures are two sets with one name.
                let _ = metric_sets.insert((descriptor.name, descriptor.metrics[0].name, endpoint));
            }
        },
        true,
    );
    assert_eq!(metric_sets.len(), 4 + destinations.len() + 1);
    assert_eq!(queue_snapshots(&pipeline).len(), ports.len() + 1);

    // Every port gets a different number of messages, so that swapped labels are noticed.
    let last = destinations[destinations.len() - 1];
    let send = |pipeline: &RuntimePipeline<TestData>, node| {
        sender(pipeline, node)
            .try_send(TestData)
            .expect("the queue has space");
    };
    send(&pipeline, "r1");
    assert_eq!(received(&mut pipeline, destinations[0]), 1);
    send(&pipeline, "r2");
    send(&pipeline, "r2");
    // The queue is still reported after its receivers are gone.
    // The control channels are empty.
    let depth = |pipeline: &RuntimePipeline<TestData>| -> u64 {
        queue_snapshots(pipeline)
            .iter()
            .map(|snapshot| snapshot.get_metrics()[0].to_u64_lossy())
            .sum()
    };
    assert_eq!(depth(&pipeline), 2);
    assert_eq!(received(&mut pipeline, last), 2);
    let count = |endpoint: &str, count| (endpoint.to_owned(), count);
    let mut counts = if destinations.len() == 1 {
        vec![count("channel.receiver e1:input", 3)]
    } else {
        vec![
            count("channel.receiver e1:input", 1),
            count("channel.receiver e2:input", 2),
        ]
    };
    counts.push(count("channel.sender r1:default", 1));
    counts.push(count("channel.sender r2:default", 2));
    assert_eq!(message_counts(&fixture, &pipeline), counts);
    pipeline.exporters.clear();
    assert_eq!(depth(&pipeline), 0);

    drop(pipeline);
    fixture.assert_released_with_the_instance();
}

/// Scenario: two receivers send to one or two exporters, which are local or shared.
/// Guarantees: every queue is one channel entity with one queue metric set, connected ports
/// are registered once and refer to the channel, each endpoint counts its own messages under
/// its own `node.id` and `port.id`, and dropping the instance releases all.
#[test]
fn each_queue_is_one_channel_between_its_ports() {
    check_channel(LOCAL_EXPORTER, &["e1"], ["local", "mpsc", "internal"]);
    check_channel(LOCAL_EXPORTER, &["e1", "e2"], ["local", "mpmc", "internal"]);
    check_channel(SHARED_EXPORTER, &["e1"], ["shared", "mpsc", "tokio"]);
    check_channel(SHARED_EXPORTER, &["e1", "e2"], ["shared", "mpmc", "flume"]);
}

/// Scenario: a pipeline is built with channel metrics disabled.
/// Guarantees: its ports and channels are registered, without any metric set.
#[test]
fn ports_and_channels_do_not_depend_on_channel_metrics() {
    let fixture = Fixture::new();
    let connections = "  - { from: [r1, r2], to: [e1, e2] }";
    let mut pipeline = fixture.build(LOCAL_EXPORTER, connections, MetricLevel::None);

    assert_eq!(fixture.wired("channel").len(), 1);
    assert_eq!(fixture.wired("port").len(), 4);
    assert!(pipeline.channel_metrics.is_empty());
    assert_eq!(fixture.registry.metric_set_count(), 0);
    sender(&pipeline, "r1")
        .try_send(TestData)
        .expect("the queue has space");
    assert_eq!(received(&mut pipeline, "e2"), 1);
}

/// Scenario: two connections with different destinations share the destination `e1`, so two
/// channels deliver to it (#4830).
/// Guarantees: the node has one input port, which both channels refer to, and its runtime
/// receiver is still that of the last connection.
#[test]
fn two_channels_into_one_node_share_its_input_port() {
    let fixture = Fixture::new();
    let connections = "  - { from: r1, to: e1 }\n  - { from: r2, to: [e1, e2] }";
    let mut pipeline = fixture.build(LOCAL_EXPORTER, connections, MetricLevel::Basic);

    let channels = fixture.wired("channel");
    assert_eq!(channels.len(), 2);
    assert_eq!(fixture.destinations(&channels[0]), names(["e1:input"]));
    assert_eq!(
        fixture.destinations(&channels[1]),
        names(["e1:input", "e2:input"])
    );
    let inputs: Vec<_> = fixture
        .wired("port")
        .iter()
        .map(|port| fixture.port_name(port))
        .filter(|name| name == "e1:input")
        .collect();
    assert_eq!(inputs.len(), 1);

    assert!(sender(&pipeline, "r1").try_send(TestData).is_err());
    sender(&pipeline, "r2")
        .try_send(TestData)
        .expect("the queue has space");
    assert_eq!(received(&mut pipeline, "e1"), 1);
}

/// Scenario: the output port of `r1` is used by two connections with different destinations.
/// Guarantees: the port is registered once and refers to the channel that receives its
/// messages, which is that of the last connection.
#[test]
fn an_output_port_refers_to_the_channel_of_its_last_connection() {
    let fixture = Fixture::new();
    let connections = "  - { from: r1, to: e1 }\n  - { from: r1, to: e2 }";
    let mut pipeline = fixture.build(LOCAL_EXPORTER, connections, MetricLevel::Basic);

    let channels = fixture.wired("channel");
    assert_eq!(channels.len(), 2);
    assert_eq!(fixture.destinations(&channels[1]), names(["e2:input"]));
    let outputs: Vec<_> = fixture
        .wired("port")
        .into_iter()
        .filter(|port| fixture.port_name(port) == "r1:default")
        .collect();
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].relationships()[1].target, channels[1].key());

    sender(&pipeline, "r1")
        .try_send(TestData)
        .expect("the queue has space");
    assert_eq!(received(&mut pipeline, "e1"), 0);
    assert_eq!(received(&mut pipeline, "e2"), 1);
}

/// Scenario: the first of two edges can be wired. The second one fails, either before its
/// channel is created or when its sender is handed to a node that cannot send.
/// Guarantees: the error is returned, and no port, channel or metric set is left behind once
/// the instance is dropped.
#[test]
fn a_failure_halfway_through_wiring_leaves_nothing_registered() {
    for fails_when_applied in [false, true] {
        let fixture = Fixture::new();
        let connections = "  - { from: r1, to: e1 }\n  - { from: r1, to: e2 }";
        let mut pipeline = fixture.build(LOCAL_EXPORTER, connections, MetricLevel::Basic);

        let mut build_state = BuildState::new();
        let node = |index: usize, name: &str| NodeId {
            index,
            name: name.to_owned().into(),
        };
        let index = |name: &str| {
            let (id, _) = pipeline
                .nodes
                .iter()
                .find(|(id, _)| id.name.as_ref() == name)
                .expect("the node exists");
            id.index
        };
        let (r1, e1, e2) = (index("r1"), index("e1"), index("e2"));
        let broken = if fails_when_applied { e2 } else { usize::MAX };
        for (id, node_type) in [
            (node(r1, "r1"), NodeType::Receiver),
            (node(broken, "r2"), NodeType::Receiver),
            (node(e1, "e1"), NodeType::Exporter),
        ] {
            let entity = fixture.context.register_node_entity();
            let telemetry = NodeTelemetryHandle::new(fixture.registry.clone(), entity);
            build_state
                .register_node(node_type, id, telemetry)
                .expect("the name is unique");
        }

        let edges = [node(r1, "r1"), node(broken, "r2")]
            .map(|node_id| HyperEdgeRuntime {
                sources: vec![NodeIdPortName {
                    node_id,
                    port: "default".into(),
                }],
                dispatch_policy: DispatchPolicy::OneOf,
                destinations: vec!["e1".into()],
            })
            .into();
        let result = wire_hyper_edges(
            edges,
            &mut pipeline,
            &mut build_state,
            &fixture.context,
            NonZeroUsize::MIN,
            true,
        );

        assert!(matches!(result, Err(Error::UnknownNode { .. })));
        // The channel of the first edge was registered and has metrics.
        assert!(!build_state.channel_metrics.into_handles().is_empty());
        fixture.assert_released_with_the_instance();
    }
}

/// Builds a pipeline and runs it until its input ends or a node fails. Returns whether the run
/// succeeded, and the metric sets that are exported after it.
fn run(build: impl FnOnce(&Fixture) -> RuntimePipeline<TestData>) -> (bool, Vec<MetricSetExport>) {
    let fixture = Fixture::new();
    let registry = &fixture.registry;
    let settings = TelemetryConfig::default();
    let telemetry = InternalTelemetrySystem::new(
        &settings,
        settings.reporting_interval,
        registry.clone(),
        None,
        SendPolicy::default(),
        LogContext::new,
        None,
    )
    .expect("telemetry initializes");
    let reporter = telemetry.reporter();
    let stop = CancellationToken::new();
    let _stop_on_panic = stop.clone().drop_guard();
    // The collector counts as running from here on, before its thread polls it.
    let collection = telemetry.collector().run(stop.clone());
    let collector = thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime builds")
            .block_on(collection)
    });
    let events = ObservedStateStore::new(&ObservedStateSettings::default(), registry.clone());

    let pipeline = build(&fixture);
    let (runtime_tx, runtime_rx) = runtime_ctrl_msg_channel(8);
    let (completion_tx, completion_rx) = pipeline_completion_msg_channel(8);
    let (_pressure_tx, pressure_rx) = watch::channel(MemoryPressureChanged::initial());
    let result = pipeline.run_forever(
        DeployedPipelineKey {
            pipeline_group_id: "group".into(),
            pipeline_id: "pipeline".into(),
            core_id: 0,
            deployment_generation: 0,
        },
        fixture.context.clone(),
        events.reporter(SendPolicy::default()),
        reporter,
        Duration::from_secs(1),
        pressure_rx,
        runtime_tx,
        runtime_rx,
        completion_tx,
        completion_rx,
    );
    stop.cancel();
    collector
        .join()
        .expect("the collector does not panic")
        .expect("the collector stops");

    let exported = registry.drain_metric_export_batch().metric_sets;
    fixture.assert_released_with_the_instance();
    (result.is_ok(), exported)
}

/// Calls a function on its own thread, and panics if it does not return in time.
fn with_timeout<T: Send + 'static>(call: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, outcome) = mpsc::channel();
    let call = thread::spawn(move || done.send(call()));
    let outcome = outcome.recv_timeout(Duration::from_secs(10));
    assert!(
        !matches!(outcome, Err(mpsc::RecvTimeoutError::Timeout)),
        "the pipeline stops"
    );
    let sent = call.join().expect("the run does not panic");
    assert!(sent.is_ok(), "the outcome is awaited");
    outcome.expect("the outcome was sent")
}

/// Runs a pipeline with one flow until its only message is processed. Returns whether the run
/// succeeded, and the flow counts that are exported after it.
fn run_flow(fails: bool) -> (bool, BTreeMap<String, u64>) {
    let (succeeded, exported) = run(|fixture| {
        let yaml = format!(
            "nodes:
  r1: {{ type: '{RECEIVER}', config: null }}
  p1: {{ type: '{PROCESSOR}', config: {{ fails: {fails} }} }}
  e1: {{ type: '{LOCAL_EXPORTER}', config: null }}
connections:
  - {{ from: r1, to: p1 }}
  - {{ from: p1, to: e1 }}"
        );
        let config = PipelineConfig::from_yaml("group".into(), "pipeline".into(), &yaml)
            .expect("valid config");
        let flow = FlowMetricConfig {
            id: "flow".into(),
            bounds: FlowBounds {
                start_node: "p1".into(),
                end_node: "p1".into(),
            },
            metrics: Some(vec![
                FlowMetric::InputItems,
                FlowMetric::DroppedItems,
                FlowMetric::OutputItems,
            ]),
            duration_distribution: Default::default(),
            purpose: None,
        };
        let policy = TelemetryPolicy {
            flow_metrics: vec![flow],
            ..Default::default()
        };
        let pipeline = fixture.build_config(config, policy);
        sender(&pipeline, "r1")
            .try_send(TestData)
            .expect("the queue has space");
        pipeline
    });
    let mut counts = BTreeMap::new();
    for set in exported {
        if set.descriptor.name.starts_with("flow.") {
            let count = set.values[0].to_u64_lossy();
            *counts.entry(set.descriptor.name.to_owned()).or_default() += count;
        }
    }
    (succeeded, counts)
}

/// Scenario: a pipeline with one flow runs until its input ends, or until its processor fails.
/// The counts of the flow are first reported when the processor stops.
/// Guarantees: the flow outlives these final reports, so its counts are still exported, and
/// then every entity and metric set of the run is released.
#[test]
fn a_flow_is_released_after_its_final_counts_are_reported() {
    for fails in [false, true] {
        let outcome = with_timeout(move || run_flow(fails));
        let counts = [("flow.dropped", 2), ("flow.input", 5), ("flow.output", 3)]
            .map(|(set, count)| (set.to_owned(), count));
        assert_eq!(outcome, (!fails, counts.into()));
    }
}

/// Returns a pipeline whose extension has the name of its receiver `r1`. Each receiver claims
/// the given variant of it, if any.
fn extension_yaml(claims: [&str; 2]) -> String {
    let [r1, r2] = claims;
    format!(
        "extensions:
  r1: {{ type: '{EXTENSION}', config: null }}
nodes:
  r1:
    type: '{RECEIVER}'
    capabilities: {{ no_op_stateless: r1 }}
    config: {{ claims: '{r1}' }}
  r2:
    type: '{RECEIVER}'
    capabilities: {{ no_op_stateless: r1 }}
    config: {{ claims: '{r2}' }}
  e1: {{ type: '{LOCAL_EXPORTER}', config: null }}
connections:
  - {{ from: [r1, r2], to: e1 }}
"
    )
}

fn extension_config(claims: [&str; 2]) -> PipelineConfig {
    let yaml = extension_yaml(claims);
    PipelineConfig::from_yaml("group".into(), "pipeline".into(), &yaml).expect("valid config")
}

/// Returns the variants that own a `test.extension` metric set.
fn extension_metric_owners(registry: &TelemetryRegistryHandle) -> Vec<String> {
    let mut owners = Vec::new();
    registry.visit_current_metrics_with_zeroes(
        |descriptor, attributes, _| {
            if descriptor.name == "test.extension" {
                let scope: BTreeMap<_, _> = attributes
                    .iter_attributes()
                    .map(|(key, value)| (key.to_owned(), value.to_string_value()))
                    .collect();
                assert_eq!(scope["pipeline_extension.id"], "r1");
                assert!(!scope.contains_key("node.id"));
                owners.push(scope["pipeline_extension.variant"].clone());
            }
        },
        true,
    );
    owners.sort();
    owners
}

/// Scenario: an extension with two variants has the name of a node. The nodes use none, one or
/// both of its variants.
/// Guarantees: only the used variants are kept, each as one extension entity that is distinct
/// from the node and has a metric set and a control channel. The entities and metric sets that
/// the factory registered for the others are gone once the pipeline is built.
#[test]
fn only_used_extension_variants_stay_registered() {
    let mut without_extensions = None;
    for (claims, used) in [
        (["", ""], &[][..]),
        (["local", ""], &["local"][..]),
        (["", "shared"], &["shared"][..]),
        (["local", "shared"], &["local", "shared"][..]),
    ] {
        let fixture = Fixture::new();
        let pipeline = fixture.build_config(extension_config(claims), TelemetryPolicy::default());

        let mut variants = Vec::new();
        for (_, key) in &pipeline.extensions {
            let extension = fixture.registry.entity(*key).expect("registered");
            assert_eq!(extension.entity_type(), "pipeline_extension");
            assert_eq!(text(&extension, "id"), "r1");
            variants.push(text(&extension, "variant"));
        }
        assert_eq!(variants, used);
        assert_eq!(extension_metric_owners(&fixture.registry), used);
        assert_eq!(fixture.wired("pipeline_extension").len(), used.len());

        // Each used variant adds its entity and its control channel.
        let entities = fixture.registry.entity_count();
        let base = *without_extensions.get_or_insert(entities);
        assert_eq!(entities, base + 2 * used.len());

        drop(pipeline);
        fixture.assert_released_with_the_instance();
    }
}

/// Scenario: a pipeline defines an extension with two variants, but no node binds to it.
/// Guarantees: neither its entities nor its metric sets are left once the pipeline is built.
#[test]
fn an_unbound_extension_does_not_stay_registered() {
    let fixture = Fixture::new();
    let yaml = extension_yaml(["", ""]).replace("    capabilities: { no_op_stateless: r1 }\n", "");
    assert!(!yaml.contains("capabilities"));
    let config =
        PipelineConfig::from_yaml("group".into(), "pipeline".into(), &yaml).expect("valid config");
    let pipeline = fixture.build_config(config, TelemetryPolicy::default());

    assert!(pipeline.extensions.is_empty());
    assert!(fixture.wired("pipeline_extension").is_empty());
    assert!(extension_metric_owners(&fixture.registry).is_empty());

    drop(pipeline);
    fixture.assert_released_with_the_instance();
}

/// Scenario: a factory registers metrics for two variants, but builds only the shared one.
/// Guarantees: the build fails with an error that names the extension and the local variant, and
/// no entity or metric set of the extension is left.
#[test]
fn telemetry_of_a_variant_that_is_not_built_is_rejected() {
    let fixture = Fixture::new();
    let yaml = extension_yaml(["shared", ""]).replace(EXTENSION, SHARED_EXTENSION);
    let config =
        PipelineConfig::from_yaml("group".into(), "pipeline".into(), &yaml).expect("valid config");
    let Err(Error::InternalError { message }) =
        fixture.try_build(config, TelemetryPolicy::default())
    else {
        panic!("the unbuilt variant is rejected");
    };

    assert!(
        message.contains("extension 'r1': local telemetry"),
        "{message}"
    );
    fixture.assert_released_with_the_instance();
}

/// Scenario: the factory of an extension fails after it registered metrics for both variants.
/// Guarantees: the build fails, and no entity or metric set of the extension is left.
#[test]
fn a_failed_create_releases_the_extension() {
    let fixture = Fixture::new();
    let yaml =
        extension_yaml(["local", "shared"]).replacen("config: null", "config: { fails: true }", 1);
    let config =
        PipelineConfig::from_yaml("group".into(), "pipeline".into(), &yaml).expect("valid config");
    let Err(error) = fixture.try_build(config, TelemetryPolicy::default()) else {
        panic!("the factory fails");
    };

    assert!(error.to_string().contains("test failure"), "{error}");
    fixture.assert_released_with_the_instance();
}

/// Scenario: the factory of a node fails after the extensions were created.
/// Guarantees: the entities and metric sets that the factory registered are released.
#[test]
fn a_failed_node_releases_the_extensions() {
    let fixture = Fixture::new();
    let config = extension_config(["local", "fail"]);
    let Err(error) = fixture.try_build(config, TelemetryPolicy::default()) else {
        panic!("the receiver fails");
    };

    assert!(error.to_string().contains("receiver failure"), "{error}");
    fixture.assert_released_with_the_instance();
}

/// Scenario: a build fails after the extensions were registered and the unused variants, if
/// any, were removed.
/// Guarantees: their entities, control channels and metric sets are released.
#[test]
fn a_failed_build_releases_its_extensions() {
    for claims in [["local", "shared"], ["local", ""], ["", ""]] {
        let fixture = Fixture::new();
        // An exporter cannot send. Without validation, this is noticed when the nodes are
        // connected.
        let yaml = extension_yaml(claims) + "  - { from: e1, to: e1 }\n";
        let config = serde_yaml::from_str(&yaml).expect("valid YAML");
        let result = fixture.try_build(config, TelemetryPolicy::default());

        assert!(matches!(result, Err(Error::UnknownNode { .. })));
        fixture.assert_released_with_the_instance();
    }
}

/// Scenario: a pipeline runs both variants of an extension until its input ends. Their last
/// values are reported when they stop.
/// Guarantees: the final `extension.lifecycle` and own values of each variant are exported on
/// the same entity, and then every entity and metric set of the run is released.
#[test]
fn an_extension_is_released_after_its_final_values_are_reported() {
    let (succeeded, exported) = with_timeout(|| {
        run(|fixture| {
            fixture.build_config(
                extension_config(["local", "shared"]),
                TelemetryPolicy::default(),
            )
        })
    });
    assert!(succeeded);

    let mut finals = BTreeMap::new();
    let mut entities = HashMap::new();
    for set in exported {
        let metric = match set.descriptor.name {
            "extension.lifecycle" => "completed.ok",
            "test.extension" => "runs",
            _ => continue,
        };
        let index = set
            .descriptor
            .metrics
            .iter()
            .position(|field| field.name == metric)
            .expect("the metric is declared");
        let variant = set
            .attributes
            .iter_attributes()
            .find(|(key, _)| *key == "pipeline_extension.variant")
            .map(|(_, value)| value.to_string_value())
            .expect("the set belongs to an extension");
        let entity = *entities.entry(variant.clone()).or_insert(set.entity_key);
        assert_eq!(
            set.entity_key, entity,
            "the sets of a variant share its entity"
        );
        *finals.entry((set.descriptor.name, variant)).or_default() +=
            set.values[index].to_u64_lossy();
    }
    let expected = ["extension.lifecycle", "test.extension"]
        .into_iter()
        .flat_map(|set| ["local", "shared"].map(|variant| ((set, variant.to_owned()), 1)))
        .collect();
    assert_eq!(finals, expected);
}
