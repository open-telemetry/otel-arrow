// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Tests of the ports and channels that the engine registers when it connects the nodes.

use super::*;
use crate::config::ReceiverConfig;
use crate::context::PipelineContext;
use crate::entities::InstanceOwner;
use crate::local::{exporter as local_exporter, receiver as local_receiver};
use crate::message::{ExporterInbox, Sender};
use crate::shared::exporter as shared_exporter;
use crate::terminal_state::TerminalState;
use crate::wiring_contract::WiringContract;
use crate::{
    BuildState, ExporterFactory, HyperEdgeRuntime, NodeIdPortName, PipelineFactory,
    ReceiverFactory, testing, wire_hyper_edges,
};
use otel_arrow_dfe_config::pipeline::DispatchPolicy;
use otel_arrow_dfe_config::policy::{ChannelCapacityPolicy, TelemetryPolicy};
use otel_arrow_dfe_config::{MetricLevel, SignalType};
use otel_arrow_dfe_telemetry::attributes::AttributeValue;
use otel_arrow_dfe_telemetry::entity::EntityRecord;
use otel_arrow_dfe_telemetry::metrics::MetricValue;
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

const RECEIVER: &str = "urn:test:receiver:wiring";
const LOCAL_EXPORTER: &str = "urn:test:exporter:wiring_local";
const SHARED_EXPORTER: &str = "urn:test:exporter:wiring_shared";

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

const RECEIVERS: &[ReceiverFactory<TestData>] = &[ReceiverFactory {
    name: RECEIVER,
    create: |_, node, node_config, config: &ReceiverConfig, _| {
        Ok(ReceiverWrapper::local(Idle, node, node_config, config))
    },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: otel_arrow_dfe_config::validation::no_config,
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

static FACTORY: PipelineFactory<TestData> = PipelineFactory::new(RECEIVERS, &[], EXPORTERS, &[]);

struct Fixture {
    context: PipelineContext,
    registry: TelemetryRegistryHandle,
    _instance: InstanceOwner,
}

impl Fixture {
    fn new() -> Self {
        let (mut context, registry) = testing::test_pipeline_ctx();
        let instance = testing::register_test_instance(&mut context);
        Self {
            context,
            registry,
            _instance: instance,
        }
    }

    /// Builds receivers `r1` and `r2`, and exporters `e1` and `e2`.
    fn build(
        &self,
        exporter: &str,
        connections: &str,
        runtime_metrics: MetricLevel,
    ) -> RuntimePipeline<TestData> {
        FACTORY
            .build(
                self.context.clone(),
                config(exporter, connections),
                ChannelCapacityPolicy::default(),
                TelemetryPolicy {
                    runtime_metrics,
                    ..Default::default()
                },
                Default::default(),
                BTreeMap::new(),
                None,
                None,
            )
            .expect("pipeline builds")
    }

    /// Returns the registered ports and pdata channels of a type.
    fn wired(&self, pipeline: &RuntimePipeline<TestData>, r#type: &str) -> Vec<Arc<EntityRecord>> {
        let wiring = pipeline.wiring.as_ref().expect("the pipeline is wired");
        wiring
            .entities
            .iter()
            .map(|key| self.registry.typed_entity(*key).expect("registered"))
            .filter(|entity| entity.entity_type() == r#type)
            .collect()
    }

    /// Returns `node:port` for a port.
    fn port_name(&self, port: &EntityRecord) -> String {
        let node = self
            .registry
            .typed_entity(port.relationships()[0].target)
            .expect("the node outlives its ports");
        format!("{}:{}", text(&node, "id"), text(port, "id"))
    }

    /// Returns the names of the input ports that a channel delivers to.
    fn destinations(&self, channel: &EntityRecord) -> BTreeSet<String> {
        channel.relationships()[1..]
            .iter()
            .map(|to| {
                let port = self.registry.typed_entity(to.target).expect("registered");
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
    let entities = fixture.registry.entity_count();
    let connections = format!(
        "  - {{ from: [r1, r2], to: [{}] }}",
        destinations.join(", ")
    );
    let mut pipeline = fixture.build(exporter, &connections, MetricLevel::Basic);

    let channels = fixture.wired(&pipeline, "channel");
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

    let ports = fixture.wired(&pipeline, "port");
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
    let wiring = pipeline.wiring.as_ref().expect("wired");
    assert_eq!(wiring.metric_sets.len(), 4 + destinations.len() + 1);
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
    let wired = pipeline.wiring.as_ref().expect("wired").metric_sets.clone();
    let depth = |pipeline: &RuntimePipeline<TestData>| {
        let queue = queue_snapshots(pipeline)
            .into_iter()
            .find(|snapshot| wired.contains(&snapshot.key()))
            .expect("the queue is reported");
        queue.get_metrics()[0].clone()
    };
    assert_eq!(depth(&pipeline), MetricValue::U64(2));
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
    assert_eq!(depth(&pipeline), MetricValue::U64(0));

    drop(pipeline);
    assert_eq!(fixture.registry.entity_count(), entities);
    assert_eq!(fixture.registry.metric_set_count(), 0);
}

/// Scenario: two receivers send to one or two exporters, which are local or shared.
/// Guarantees: every queue is one channel entity with one queue metric set, connected ports
/// are registered once and refer to the channel, each endpoint counts its own messages under
/// its own `node.id` and `port.id`, and dropping the pipeline releases all.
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

    assert_eq!(fixture.wired(&pipeline, "channel").len(), 1);
    assert_eq!(fixture.wired(&pipeline, "port").len(), 4);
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

    let channels = fixture.wired(&pipeline, "channel");
    assert_eq!(channels.len(), 2);
    assert_eq!(fixture.destinations(&channels[0]), names(["e1:input"]));
    assert_eq!(
        fixture.destinations(&channels[1]),
        names(["e1:input", "e2:input"])
    );
    let inputs: Vec<_> = fixture
        .wired(&pipeline, "port")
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

    let channels = fixture.wired(&pipeline, "channel");
    assert_eq!(channels.len(), 2);
    assert_eq!(fixture.destinations(&channels[1]), names(["e2:input"]));
    let outputs: Vec<_> = fixture
        .wired(&pipeline, "port")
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
/// Guarantees: the error is returned, and no port, channel or metric set is left behind.
#[test]
fn a_failure_halfway_through_wiring_leaves_nothing_registered() {
    for fails_when_applied in [false, true] {
        let fixture = Fixture::new();
        let connections = "  - { from: r1, to: e1 }\n  - { from: r1, to: e2 }";
        let mut pipeline = fixture.build(LOCAL_EXPORTER, connections, MetricLevel::Basic);
        drop(pipeline.wiring.take());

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
        let entities = fixture.registry.entity_count();
        let metric_sets = fixture.registry.metric_set_count();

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
        assert_eq!(fixture.registry.entity_count(), entities);
        assert_eq!(fixture.registry.metric_set_count(), metric_sets);
    }
}
