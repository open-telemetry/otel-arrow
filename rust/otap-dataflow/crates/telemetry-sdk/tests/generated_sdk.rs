// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Contract tests for the Weaver-generated SDK surface.

use otel_arrow_dfe_telemetry::attributes::{
    AttributeKeySchema, AttributeSetHandler, AttributeSetKeySchema, AttributeValue,
};
use otel_arrow_dfe_telemetry::metrics::MetricSetHandler;
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use otel_arrow_dfe_telemetry_sdk::entities::{
    NodeAttributeSet, NodeAttributeSetIdentity, NodeWithTopicAttributeSet, ParentOf,
    PipelineAttributeSet, ScopeVariantOf, SemanticEntity,
};
use otel_arrow_dfe_telemetry_sdk::metrics::exporter_parquet_rows::{
    AssociatedEntity, ParquetExporterRowMetrics,
};

fn node_identity(node_id: &str) -> NodeAttributeSet {
    NodeAttributeSet::new(NodeAttributeSetIdentity {
        core_id: 3,
        deployment_generation: 7,
        node_id: node_id.to_owned(),
        node_type: "exporter".to_owned(),
        node_urn: "urn:otel:exporter:parquet".to_owned(),
        numa_node_id: 0,
        pipeline_group_id: "default".to_owned(),
        pipeline_id: "ingest".to_owned(),
    })
}

/// Scenario: two generated entities are iterated after both identities have been constructed.
/// Guarantees: each entity owns stable values and iteration does not alias thread-local scratch storage.
#[test]
fn generated_entities_own_their_attribute_values() {
    let first = node_identity("first");
    let second = node_identity("second");

    let first_values = first.attribute_values();
    let second_values = second.attribute_values();
    assert_ne!(first_values, second_values);
    assert_eq!(first_values.len(), first.descriptor().fields.len());
    assert_eq!(second_values.len(), second.descriptor().fields.len());
}

/// Scenario: Node type and URN move to description without losing the non-resource scope fields.
/// Guarantees: Scope values, descriptors, and key schema retain the ordered scope fields without resource attributes.
#[test]
fn node_scope_preserves_order_and_exposes_identity_separately() {
    let node = node_identity("out");
    let expected = [
        ("core.id", AttributeValue::Int(3)),
        ("deployment.generation", AttributeValue::Int(7)),
        ("node.id", AttributeValue::String("out".into())),
        ("node.type", AttributeValue::String("exporter".into())),
        (
            "node.urn",
            AttributeValue::String("urn:otel:exporter:parquet".into()),
        ),
        ("numa.node.id", AttributeValue::Int(0)),
        (
            "pipeline.group.id",
            AttributeValue::String("default".into()),
        ),
        ("pipeline.id", AttributeValue::String("ingest".into())),
    ];
    assert!(
        node.iter_attributes()
            .map(|(key, value)| (key, value.into_owned()))
            .eq(expected.iter().cloned())
    );
    assert!(
        NodeAttributeSet::KEY_SCHEMA
            .iter()
            .zip(&expected)
            .all(|(item, (key, _))| matches!(item, AttributeKeySchema::Key(k) if k == key))
    );
    assert_eq!(NodeAttributeSet::KEY_SCHEMA.len(), expected.len());
    assert_eq!(
        NodeAttributeSet::IDENTITY_KEYS,
        &[
            "core.id",
            "deployment.generation",
            "node.id",
            "numa.node.id",
            "pipeline.group.id",
            "pipeline.id",
        ]
    );
}

/// Scenario: a node entity is checked against the parent relationship declared by the registry.
/// Guarantees: the generated type system recognizes a pipeline as a direct parent of a node.
#[test]
fn generated_entity_relationships_are_typed() {
    fn assert_parent<Parent, Child>()
    where
        Parent: ParentOf<Child>,
        Child: SemanticEntity,
    {
    }

    fn assert_variant<Variant: ScopeVariantOf<Base>, Base: SemanticEntity>() {}
    assert_parent::<PipelineAttributeSet, NodeAttributeSet>();
    assert_variant::<NodeWithTopicAttributeSet, NodeAttributeSet>();
    assert_eq!(
        NodeWithTopicAttributeSet::SCOPE_VARIANT_OF,
        Some("otap.node")
    );
    assert!(NodeWithTopicAttributeSet::PARENT_ENTITY_TYPES.is_empty());
}

/// Scenario: the generated Parquet exporter metric set is registered with an associated node entity and records counters.
/// Guarantees: generated association markers compile, descriptors preserve registry metadata, and snapshots follow field order.
#[test]
fn generated_metric_set_registers_and_snapshots() {
    fn assert_associated<T: AssociatedEntity>() {}
    assert_associated::<NodeAttributeSet>();

    let registry = TelemetryRegistryHandle::new();
    let mut metrics = ParquetExporterRowMetrics::register(&registry, node_identity("otlp"));
    metrics.written += 512;

    let snapshot = metrics.snapshot();
    assert_eq!(metrics.descriptor().name, "exporter.parquet.rows");
    assert_eq!(
        snapshot.get_metrics().len(),
        metrics.descriptor().metrics.len()
    );
    assert!(metrics.needs_flush());
}

/// Scenario: one wire duration is exported at three configured resolutions.
/// Guarantees: each declaration preserves its histogram tier, descriptor, and brief override.
#[test]
fn receiver_duration_uses_the_declared_histogram_tier() {
    use otel_arrow_dfe_telemetry::descriptor::Instrument;
    use otel_arrow_dfe_telemetry::instrument::DistributionValue;
    use otel_arrow_dfe_telemetry::metrics::MetricValue::Distribution;
    use otel_arrow_dfe_telemetry_sdk::metrics::receiver_processing::*;

    let basic = ReceiverProcessingBasicMetrics::default();
    let mut normal = ReceiverProcessingNormalMetrics::default();
    let detailed = ReceiverProcessingDetailedMetrics::default();
    assert!(matches!(
        basic.snapshot_values().as_slice(),
        [Distribution(DistributionValue::Basic(_))]
    ));
    assert!(matches!(
        normal.snapshot_values().as_slice(),
        [Distribution(DistributionValue::Normal(_))]
    ));
    assert!(matches!(
        detailed.snapshot_values().as_slice(),
        [Distribution(DistributionValue::Detailed(_))]
    ));
    assert_eq!(basic.descriptor().metrics[0].instrument, Instrument::Mmsc);
    for descriptor in [normal.descriptor(), detailed.descriptor()] {
        assert_eq!(
            descriptor.metrics[0].instrument,
            Instrument::ExponentialHistogram
        );
        assert_eq!(
            descriptor.metrics[0].name,
            basic.descriptor().metrics[0].name
        );
    }
    assert!(normal.descriptor().metrics[0].brief.contains("Ack/Nack"));
    assert_eq!(
        detailed.descriptor().metrics[0].brief,
        basic.descriptor().metrics[0].brief
    );
    normal.duration.record(0.25);
    assert!(normal.needs_flush());
    normal.clear_values();
    assert!(!normal.needs_flush());
}

/// Scenario: an engine-wide scope is used to emit telemetry from an identified resource.
/// Guarantees: resource identity metadata is retained without duplicating the key on the scope.
#[test]
fn engine_resource_identity_does_not_leak_into_scope() {
    use otel_arrow_dfe_telemetry_sdk::entities::{
        EngineEntityAttributeSet as Engine, EngineEntityAttributeSetIdentity,
    };
    let scope = Engine::new(EngineEntityAttributeSetIdentity {});
    assert_eq!(Engine::IDENTITY_KEYS, &["service.instance.id"]);
    assert!(scope.attribute_values().is_empty());
    assert!(scope.descriptor().fields.is_empty());
    assert!(Engine::KEY_SCHEMA.is_empty());
}

/// Scenario: a traffic generator records an initial send and a retry using the same outcome.
/// Guarantees: the enum writes the original string key and each attempt reaches a distinct bucket.
#[test]
fn attempt_kind_selects_typed_measurement_bucket() {
    use otel_arrow_dfe_telemetry::attributes::{AttributeEnum, MeasurementAttributeSet};
    use otel_arrow_dfe_telemetry::common_attributes::Outcome;
    use otel_arrow_dfe_telemetry_sdk::metrics::receiver_traffic_generator_smooth_payload_sends::{
        Attempt, SmoothSendAttributes, TrafficGeneratorSmoothSendMetrics,
    };
    let registry = TelemetryRegistryHandle::new();
    let mut metrics = TrafficGeneratorSmoothSendMetrics::register(&registry, node_identity("gen"));
    assert_eq!(SmoothSendAttributes::DESCRIPTORS[0].key, "attempt");
    assert_eq!(Attempt::VARIANTS, &["initial", "retry"]);
    let initial = SmoothSendAttributes {
        attempt: Attempt::Initial,
        outcome: Outcome::Success,
    };
    let retry = SmoothSendAttributes {
        attempt: Attempt::Retry,
        ..initial
    };
    metrics.with(initial).attempts.add(2);
    metrics.with(retry).attempts.add(1);
    assert_eq!(metrics.get(initial).attempts.get(), 2);
    assert_eq!(metrics.get(retry).attempts.get(), 1);
}
