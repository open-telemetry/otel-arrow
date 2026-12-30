// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Verifies pipeline entity lifecycle handling across build/run/shutdown.
//!
//! This test constructs a minimal pipeline (traffic generator -> noop exporter),
//! asserts that the entities of the pipeline are registered after build, runs the
//! pipeline until a graceful shutdown, and then confirms that all of them and their
//! metric sets are unregistered to avoid registry leaks.

use otel_arrow_dfe_config::observed_state::{ObservedStateSettings, SendPolicy};
use otel_arrow_dfe_config::pipeline::{
    DispatchPolicy, PipelineConfig, PipelineConfigBuilder, PipelineType,
};
use otel_arrow_dfe_config::policy::{ChannelCapacityPolicy, MetricLevel, TelemetryPolicy};
use otel_arrow_dfe_config::{DeployedPipelineKey, PipelineGroupId, PipelineId};
use otel_arrow_dfe_core_nodes::exporters::noop_exporter::NOOP_EXPORTER_URN;
use otel_arrow_dfe_core_nodes::receivers::otlp_receiver::OTLP_RECEIVER_URN;
use otel_arrow_dfe_dev_nodes::receivers::traffic_generator::TRAFFIC_GENERATOR_RECEIVER_URN;
use otel_arrow_dfe_dev_nodes::receivers::traffic_generator::config::{
    Config as TrafficGeneratorConfig, DataSource, TrafficConfig,
};
use otel_arrow_dfe_engine::context::ControllerContext;
use otel_arrow_dfe_engine::control::{
    RuntimeControlMsg, pipeline_completion_msg_channel, runtime_ctrl_msg_channel,
};
use otel_arrow_dfe_engine::testing::install_test_context_bindings;
use otel_arrow_dfe_otap::OTAP_PIPELINE_FACTORY;
use otel_arrow_dfe_state::store::ObservedStateStore;
use otel_arrow_dfe_telemetry::InternalTelemetrySystem;
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use serde_json::{json, to_value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};
use weaver_common::vdir::VirtualDirectoryPath;

/// Scenario: a minimal pipeline is built, run, and shut down gracefully.
/// Guarantees: after shutdown only the engine, NUMA node and core of the controller remain, and
/// they are unregistered with the last controller context.
#[test]
fn test_telemetry_registries_cleanup() {
    let pipeline_group_id: PipelineGroupId = "test-group".into();
    let pipeline_id: PipelineId = "test-pipeline".into();
    let config = build_test_pipeline_config(pipeline_group_id.clone(), pipeline_id.clone());

    let telemetry_policy = TelemetryPolicy::default();
    let runtime_metrics_enabled = telemetry_policy.runtime_metrics >= MetricLevel::Basic;
    assert!(
        runtime_metrics_enabled,
        "runtime metrics should be enabled for this test"
    );

    let expected_entities = expected_entity_counts(&config);

    let telemetry_system = InternalTelemetrySystem::default();
    let registry = telemetry_system.registry();
    let controller_ctx = ControllerContext::new(registry.clone());
    let mut pipeline_ctx = controller_ctx.pipeline_context_with(
        pipeline_group_id.clone(),
        pipeline_id.clone(),
        0,
        1,
        0,
    );
    install_test_context_bindings(&mut pipeline_ctx, &OTAP_PIPELINE_FACTORY, config.clone())
        .expect("test context bindings should compile");

    let instance = otel_arrow_dfe_engine::testing::register_test_instance(&mut pipeline_ctx);
    let channel_capacity_policy = ChannelCapacityPolicy::default();
    let runtime_pipeline = OTAP_PIPELINE_FACTORY
        .build(
            pipeline_ctx.clone(),
            config.clone(),
            channel_capacity_policy.clone(),
            telemetry_policy,
            Default::default(), // codec configuration
            BTreeMap::new(),    // rate_limiter_policies
            None,               // rate_limiter_scope
            None,               // internal_telemetry
        )
        .expect("failed to build runtime pipeline");

    assert_eq!(entity_counts(&registry), expected_entities);

    let (runtime_ctrl_tx, runtime_ctrl_rx) =
        runtime_ctrl_msg_channel(channel_capacity_policy.control.pipeline);
    let (pipeline_completion_tx, pipeline_completion_rx) =
        pipeline_completion_msg_channel(channel_capacity_policy.control.completion);
    let runtime_ctrl_tx_for_shutdown = runtime_ctrl_tx.clone();
    let observed_state_store =
        ObservedStateStore::new(&ObservedStateSettings::default(), registry.clone());

    let pipeline_key = DeployedPipelineKey {
        pipeline_group_id,
        pipeline_id,
        core_id: 0,
        deployment_generation: 0,
    };
    let metrics_reporter = telemetry_system.reporter();
    let event_reporter = observed_state_store.reporter(SendPolicy::default());

    let shutdown_handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        let deadline = Instant::now() + Duration::from_millis(200);
        runtime_ctrl_tx_for_shutdown
            .try_send(RuntimeControlMsg::Shutdown {
                deadline,
                reason: "test shutdown".to_owned(),
            })
            .expect("failed to send shutdown request");
    });

    let run_result = {
        let _instance = instance.enter();
        let (_memory_pressure_tx, memory_pressure_rx) = tokio::sync::watch::channel(
            otel_arrow_dfe_engine::memory_limiter::MemoryPressureChanged::initial(),
        );
        runtime_pipeline.run_forever(
            pipeline_key,
            pipeline_ctx,
            event_reporter,
            metrics_reporter,
            Duration::from_secs(1),
            memory_pressure_rx,
            runtime_ctrl_tx,
            runtime_ctrl_rx,
            pipeline_completion_tx,
            pipeline_completion_rx,
        )
    };
    let _ = shutdown_handle.join();
    assert!(
        run_result.is_ok(),
        "pipeline failed to shut down cleanly: {run_result:?}"
    );

    assert_eq!(registry.metric_set_count(), 0);
    assert_eq!(entity_counts(&registry), controller_entity_counts());
    drop(controller_ctx);
    assert_eq!(registry.entity_count(), 0);
}

/// Scenario: two receivers feed one exporter through a shared pipeline channel.
/// Guarantees: the pipeline factory builds fan-in topology and registers its entities.
#[test]
fn test_pipeline_fan_in_builds() {
    let pipeline_group_id: PipelineGroupId = "test-group".into();
    let pipeline_id: PipelineId = "fan-in-pipeline".into();
    let config = build_fan_in_pipeline_config(pipeline_group_id.clone(), pipeline_id.clone());

    let telemetry_policy = TelemetryPolicy::default();
    let runtime_metrics_enabled = telemetry_policy.runtime_metrics >= MetricLevel::Basic;
    assert!(
        runtime_metrics_enabled,
        "runtime metrics should be enabled for this test"
    );

    let expected_entities = expected_entity_counts(&config);

    let telemetry_system = InternalTelemetrySystem::default();
    let registry = telemetry_system.registry();
    let controller_ctx = ControllerContext::new(registry.clone());
    let mut pipeline_ctx =
        controller_ctx.pipeline_context_with(pipeline_group_id, pipeline_id, 0, 1, 0);
    install_test_context_bindings(&mut pipeline_ctx, &OTAP_PIPELINE_FACTORY, config.clone())
        .expect("test context bindings should compile");

    let _instance = otel_arrow_dfe_engine::testing::register_test_instance(&mut pipeline_ctx);
    let _runtime_pipeline = OTAP_PIPELINE_FACTORY
        .build(
            pipeline_ctx,
            config,
            ChannelCapacityPolicy::default(),
            telemetry_policy,
            Default::default(), // codec configuration
            BTreeMap::new(),    // rate_limiter_policies
            None,               // rate_limiter_scope
            None,               // internal_telemetry
        )
        .expect("failed to build fan-in pipeline");

    assert_eq!(entity_counts(&registry), expected_entities);
}

/// Scenario: heterogeneous receivers share a downstream channel and exporter.
/// Guarantees: the pipeline factory builds mixed-receiver fan-in topology and registers its
/// entities.
#[test]
fn test_pipeline_mixed_receivers_shared_channel_builds() {
    let pipeline_group_id: PipelineGroupId = "test-group".into();
    let pipeline_id: PipelineId = "mixed-receiver-pipeline".into();
    let config =
        build_mixed_receiver_pipeline_config(pipeline_group_id.clone(), pipeline_id.clone());

    let telemetry_policy = TelemetryPolicy::default();
    let runtime_metrics_enabled = telemetry_policy.runtime_metrics >= MetricLevel::Basic;
    assert!(
        runtime_metrics_enabled,
        "runtime metrics should be enabled for this test"
    );

    let expected_entities = expected_entity_counts(&config);

    let telemetry_system = InternalTelemetrySystem::default();
    let registry = telemetry_system.registry();
    let controller_ctx = ControllerContext::new(registry.clone());
    let mut pipeline_ctx =
        controller_ctx.pipeline_context_with(pipeline_group_id, pipeline_id, 0, 1, 0);
    install_test_context_bindings(&mut pipeline_ctx, &OTAP_PIPELINE_FACTORY, config.clone())
        .expect("test context bindings should compile");

    let _instance = otel_arrow_dfe_engine::testing::register_test_instance(&mut pipeline_ctx);
    let _runtime_pipeline = OTAP_PIPELINE_FACTORY
        .build(
            pipeline_ctx,
            config,
            ChannelCapacityPolicy::default(),
            telemetry_policy,
            Default::default(), // codec configuration
            BTreeMap::new(),    // rate_limiter_policies
            None,               // rate_limiter_scope
            None,               // internal_telemetry
        )
        .expect("failed to build mixed receiver pipeline");

    assert_eq!(entity_counts(&registry), expected_entities);
}

fn build_test_pipeline_config(
    pipeline_group_id: PipelineGroupId,
    pipeline_id: PipelineId,
) -> PipelineConfig {
    let receiver_config_value = fake_receiver_config_value();

    PipelineConfigBuilder::new()
        .add_receiver(
            "receiver",
            TRAFFIC_GENERATOR_RECEIVER_URN,
            Some(receiver_config_value),
        )
        .add_exporter("exporter", "urn:otel:exporter:noop", None)
        .one_of("receiver", ["exporter"])
        .build(PipelineType::Otap, pipeline_group_id, pipeline_id)
        .expect("failed to build pipeline config")
}

fn build_fan_in_pipeline_config(
    pipeline_group_id: PipelineGroupId,
    pipeline_id: PipelineId,
) -> PipelineConfig {
    let receiver_config_value = fake_receiver_config_value();

    PipelineConfigBuilder::new()
        .add_receiver(
            "receiver_a",
            TRAFFIC_GENERATOR_RECEIVER_URN,
            Some(receiver_config_value.clone()),
        )
        .add_receiver(
            "receiver_b",
            TRAFFIC_GENERATOR_RECEIVER_URN,
            Some(receiver_config_value),
        )
        .add_exporter("exporter", "urn:otel:exporter:noop", None)
        .one_of("receiver_a", ["exporter"])
        .one_of("receiver_b", ["exporter"])
        .build(PipelineType::Otap, pipeline_group_id, pipeline_id)
        .expect("failed to build pipeline config")
}

fn build_mixed_receiver_pipeline_config(
    pipeline_group_id: PipelineGroupId,
    pipeline_id: PipelineId,
) -> PipelineConfig {
    let local_receiver_config_value = fake_receiver_config_value();
    let shared_receiver_config_value = otlp_receiver_config_value();

    PipelineConfigBuilder::new()
        .add_receiver(
            "local_receiver",
            TRAFFIC_GENERATOR_RECEIVER_URN,
            Some(local_receiver_config_value),
        )
        .one_of("local_receiver", ["exporter"])
        .add_receiver(
            "shared_receiver",
            OTLP_RECEIVER_URN,
            Some(shared_receiver_config_value),
        )
        .add_exporter("exporter", NOOP_EXPORTER_URN, None)
        .one_of("shared_receiver", ["exporter"])
        .build(PipelineType::Otap, pipeline_group_id, pipeline_id)
        .expect("failed to build pipeline config")
}

fn fake_receiver_config_value() -> serde_json::Value {
    let traffic_config = TrafficConfig::new(Some(1), Some(1), 1, 1, 1, 1);
    let receiver_config = TrafficGeneratorConfig::new(traffic_config, vendored_registry_path())
        .with_data_source(DataSource::Synthetic);
    to_value(receiver_config).expect("failed to serialize receiver config")
}

/// Vendored copy of the semantic conventions registry (`vendor/semconv/model`)
/// so tests don't need network access to load the registry.
fn vendored_registry_path() -> VirtualDirectoryPath {
    VirtualDirectoryPath::LocalFolder {
        path: concat!(env!("CARGO_MANIFEST_DIR"), "/../../vendor/semconv/model").to_owned(),
    }
}

fn otlp_receiver_config_value() -> serde_json::Value {
    json!({
        "protocols": {
            "grpc": {
                "listening_addr": "127.0.0.1:0"
            }
        }
    })
}

/// The number of registered entities of each type.
fn entity_counts(registry: &TelemetryRegistryHandle) -> BTreeMap<&'static str, usize> {
    let mut counts = BTreeMap::new();
    for entity in registry.typed_entities() {
        *counts.entry(entity.entity_type()).or_default() += 1;
    }
    counts
}

/// The entities that the controller context owns when it places pipelines on one core.
fn controller_entity_counts() -> BTreeMap<&'static str, usize> {
    BTreeMap::from([("core", 1), ("engine", 1), ("numa_node", 1)])
}

/// The entities of the controller and of one instance of the pipeline.
fn expected_entity_counts(config: &PipelineConfig) -> BTreeMap<&'static str, usize> {
    let node_count = config.node_iter().count();
    let wiring = expected_wiring(config);

    let mut counts = controller_entity_counts();
    counts.extend([
        ("pipeline_group", 1),
        ("pipeline", 1),
        ("pipeline_instance", 1),
        ("runtime", 1),
        ("node", node_count),
        ("port", wiring.input_ports + wiring.output_ports),
        // One control channel per node.
        ("channel", node_count + wiring.pdata_channels),
    ]);
    counts
}

struct ExpectedWiring {
    pdata_channels: usize,
    /// One per node that receives pdata, however many channels deliver to it.
    input_ports: usize,
    /// One per connected output of a node.
    output_ports: usize,
}

fn expected_wiring(config: &PipelineConfig) -> ExpectedWiring {
    #[derive(Hash, PartialEq, Eq, Clone)]
    struct EdgeKey {
        dispatch: std::mem::Discriminant<DispatchPolicy>,
        destinations: Vec<String>,
    }

    #[derive(Clone)]
    struct Edge {
        sources: Vec<(String, String)>,
        destinations: Vec<String>,
    }

    let mut edges: Vec<Edge> = Vec::new();
    let mut edge_index: HashMap<EdgeKey, Vec<usize>> = HashMap::new();

    for connection in config.connection_iter() {
        let mut destinations = connection
            .to_nodes()
            .into_iter()
            .map(|node_id| node_id.to_string())
            .collect::<Vec<_>>();
        if destinations.is_empty() {
            continue;
        }
        destinations.sort();
        destinations.dedup();

        let mut sources = connection
            .from_sources()
            .into_iter()
            .map(|source| {
                (
                    source.node_id().to_string(),
                    source.resolved_output_port().to_string(),
                )
            })
            .collect::<Vec<_>>();
        if sources.is_empty() {
            continue;
        }
        sources.sort();
        sources.dedup();

        let key = EdgeKey {
            dispatch: std::mem::discriminant(&connection.effective_dispatch_policy()),
            destinations: destinations.clone(),
        };

        let mut match_index = None;
        if let Some(indexes) = edge_index.get(&key) {
            'candidate: for &index in indexes {
                let edge = &edges[index];
                for source in &sources {
                    if edge
                        .sources
                        .iter()
                        .any(|existing| existing.0 == source.0 && existing.1 != source.1)
                    {
                        continue 'candidate;
                    }
                }
                match_index = Some(index);
                break;
            }
        }

        if let Some(index) = match_index {
            edges[index].sources.extend(sources);
            edges[index].sources.sort();
            edges[index].sources.dedup();
        } else {
            edges.push(Edge {
                sources,
                destinations: destinations.clone(),
            });
            edge_index.entry(key).or_default().push(edges.len() - 1);
        }
    }

    let input_ports: HashSet<_> = edges.iter().flat_map(|edge| &edge.destinations).collect();
    let output_ports: HashSet<_> = edges.iter().flat_map(|edge| &edge.sources).collect();
    ExpectedWiring {
        pdata_channels: edges.len(),
        input_ports: input_ports.len(),
        output_ports: output_ports.len(),
    }
}
