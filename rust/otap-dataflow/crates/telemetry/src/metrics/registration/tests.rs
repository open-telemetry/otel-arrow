// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::attributes::CapturedAttributes;
use crate::instrument::Counter;
use crate::metrics::{
    MeasurementMetricSetHandler, MetricSet, MetricSetHandler, MetricSetKey, MetricValue,
};
use crate::registry::TelemetryRegistryHandle;
use crate::testing::capture_errors;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set, entity, metric_set};
use std::fmt::Debug;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

#[entity(type = "core")]
struct Core {
    id: u32,
}

#[entity(type = "node")]
struct Node {
    id: String,
    #[runs_on(Core)]
    core: EntityKey,
}

#[attribute_set(scope, name = "old.node")]
#[derive(Debug, Clone, Hash)]
struct OldNode {
    #[attribute_key = "node.id"]
    id: String,
}

#[attribute_set(item, registration)]
#[derive(Debug)]
struct Port {
    #[attribute_key = "port.id"]
    id: String,
}

#[attribute_set(item, registration)]
#[derive(Debug)]
struct Topic {
    topic: String,
}

/// Repeats an attribute that a node takes from its core.
#[attribute_set(item, registration)]
#[derive(Debug)]
struct CoreId {
    #[attribute_key = "core.id"]
    id: String,
}

/// Repeats the key of [`Measured`].
#[attribute_set(item, registration)]
#[derive(Debug)]
struct FixedOutcome {
    outcome: String,
}

#[derive(Debug, Clone, Copy, AttributeEnum)]
#[allow(dead_code)]
enum Outcome {
    Success,
    Failure,
}

#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
struct Measured {
    outcome: Outcome,
}

#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
struct MeasuredNode {
    #[attribute_key = "node.id"]
    node: Outcome,
}

#[metric_set(name = "node.input")]
#[derive(Debug, Default)]
struct Input {
    /// Items.
    #[metric(unit = "{item}")]
    items: Counter<u64>,
    /// Bytes.
    #[metric(unit = "By")]
    bytes: Counter<u64>,
}

/// Shares its name and one metric with [`Input`].
#[metric_set(name = "node.input")]
#[derive(Debug, Default)]
struct InputBytes {
    /// Bytes.
    #[metric(unit = "By")]
    bytes: Counter<u64>,
}

/// Shares only its name with [`Input`].
#[metric_set(name = "node.input")]
#[derive(Debug, Default)]
struct InputErrors {
    /// Errors.
    #[metric(unit = "{error}")]
    errors: Counter<u64>,
}

/// Has the full metric name `node.input.bytes` like [`Input`].
#[metric_set(name = "node")]
#[derive(Debug, Default)]
struct NodeMetrics {
    /// Bytes.
    #[metric(name = "input.bytes", unit = "By")]
    input_bytes: Counter<u64>,
}

#[metric_set(name = "measured", measurement_attributes = Measured)]
#[derive(Debug, Default)]
struct MeasuredMetrics {
    /// Items.
    #[metric(unit = "{item}")]
    items: Counter<u64>,
}

#[metric_set(name = "measured.node", measurement_attributes = MeasuredNode)]
#[derive(Debug, Default)]
struct MeasuredNodeMetrics {
    /// Items.
    #[metric(unit = "{item}")]
    items: Counter<u64>,
}

struct Fixture {
    registry: TelemetryRegistryHandle,
    node: EntityKey,
}

impl Fixture {
    fn new() -> Self {
        Self::with_registry(TelemetryRegistryHandle::new())
    }

    fn with_registry(registry: TelemetryRegistryHandle) -> Self {
        let core = registry.register_typed_entity(Core { id: 3 }, &[]);
        let node = registry.register_typed_entity(
            Node {
                id: "n".into(),
                core,
            },
            &[],
        );
        assert!(registry.unregister_entity(core));
        Self { registry, node }
    }

    /// Registers a valid metric set.
    fn register<M: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
        attributes: CapturedAttributes,
    ) -> MetricSet<M> {
        let (set, errors) = capture_errors("registry.metric_set.invalid", || {
            self.registry
                .register_metric_set_with::<M>(self.node, attributes, false)
        });
        assert_eq!(errors, [] as [&str; 0]);
        set
    }

    /// Checks that `register` panics with the error if strict, leaving nothing behind,
    /// and otherwise logs it and registers the set.
    fn assert_rejected(
        &self,
        metric_set: &str,
        error: &str,
        register: impl Fn(&TelemetryRegistryHandle, EntityKey, bool) -> MetricSetKey,
    ) {
        let Self { registry, node } = self;
        let sets = registry.metric_set_count();

        let panic = catch_unwind(AssertUnwindSafe(|| register(registry, *node, true)))
            .expect_err("the registration should panic");
        assert_eq!(
            *panic.downcast::<String>().expect("a formatted message"),
            format!("invalid registration of the metric set `{metric_set}`: {error}")
        );
        assert_eq!(registry.metric_set_count(), sets);

        let (key, errors) = capture_errors("registry.metric_set.invalid", || {
            register(registry, *node, false)
        });
        assert_eq!(errors, [error]);
        assert_eq!(registry.metric_set_count(), sets + 1);

        // The panic must not have leaked a reference on the entity.
        assert!(registry.unregister_metric_set(key));
        if sets == 0 {
            assert!(registry.unregister_entity(*node));
            assert_eq!(registry.entity_count(), 0);
        }
    }
}

fn plain<M: MetricSetHandler + Default + Debug + Send + Sync>(
    attributes: CapturedAttributes,
) -> impl Fn(&TelemetryRegistryHandle, EntityKey, bool) -> MetricSetKey {
    move |registry, node, strict| {
        registry
            .register_metric_set_with::<M>(node, attributes.clone(), strict)
            .metric_set_key()
    }
}

fn measured<M: MeasurementMetricSetHandler + Debug + Send + Sync>(
    attributes: CapturedAttributes,
) -> impl Fn(&TelemetryRegistryHandle, EntityKey, bool) -> MetricSetKey {
    move |registry, node, strict| {
        registry
            .register_measurement_metric_set_with::<M>(node, attributes.clone(), strict)
            .metric_set_key()
    }
}

fn none() -> CapturedAttributes {
    CapturedAttributes::new()
}

fn port(id: &'static str) -> CapturedAttributes {
    none().with(&Port { id: id.into() })
}

/// Scenario: a registration attribute repeats a scope attribute that the node takes from
/// the core it runs on.
/// Guarantees: the registration is rejected and leaks no reference.
#[test]
fn registration_key_repeats_a_projected_scope_key() {
    Fixture::new().assert_rejected(
        "node.input",
        "the data point attribute `core.id` repeats a scope attribute of the entity",
        plain::<Input>(none().with(&CoreId { id: "3".into() })),
    );
}

/// Scenario: a measurement attribute repeats an attribute of the node itself.
/// Guarantees: the registration is rejected and leaks no reference.
#[test]
fn measurement_key_repeats_a_scope_key() {
    Fixture::new().assert_rejected(
        "measured.node",
        "the data point attribute `node.id` repeats a scope attribute of the entity",
        measured::<MeasuredNodeMetrics>(none()),
    );
}

/// Scenario: two attribute sets with the same key are combined.
/// Guarantees: the registration is rejected and leaks no reference.
#[test]
fn registration_key_repeats_another_one() {
    Fixture::new().assert_rejected(
        "node.input",
        "the data point attribute `port.id` has more than one source",
        plain::<Input>(port("a").with(&Port { id: "b".into() })),
    );
}

/// Scenario: an added registration attribute has the key of a measurement attribute.
/// Guarantees: the registration is rejected and leaks no reference.
#[test]
fn registration_key_repeats_a_measurement_key() {
    Fixture::new().assert_rejected(
        "measured",
        "the data point attribute `outcome` has more than one source",
        measured::<MeasuredMetrics>(none().with(&FixedOutcome {
            outcome: "x".into(),
        })),
    );
}

/// Scenario: a metric set with a colliding measurement key is registered without a panic,
/// and both of its buckets are recorded.
/// Guarantees: the export has every data point, with both sources of the key.
#[test]
fn colliding_keys_are_exported_unchanged() {
    let Fixture { registry, node } = Fixture::new();
    let attributes = none().with(&FixedOutcome {
        outcome: "x".into(),
    });
    let (key, errors) = capture_errors("registry.metric_set.invalid", || {
        measured::<MeasuredMetrics>(attributes)(&registry, node, false)
    });
    assert_eq!(errors.len(), 1);
    for bucket in 0..2 {
        registry.accumulate_metric_set_snapshot(key, bucket, &[MetricValue::U64(1)]);
    }

    let batch = registry.begin_metric_export_batch().commit();
    let attributes: Vec<_> = batch
        .metric_sets
        .iter()
        .map(|set| {
            set.item_attributes
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(attributes.len(), 2);
    for expected in ["outcome=success", "outcome=failure"] {
        assert!(
            attributes
                .iter()
                .any(|set| set.contains(&"outcome=x".into()) && set.contains(&expected.into())),
            "{expected} is missing: {attributes:?}"
        );
    }
}

/// Scenario: metrics are registered again on an entity by the same type, by another type
/// with the same set name, and by a set whose name splits the full name differently.
/// Guarantees: each is rejected, and the error names only the repeated metrics.
#[test]
fn repeated_full_metric_name_is_a_duplicate() {
    let fixture = Fixture::new();
    let _input = fixture.register::<Input>(none());
    let error = |metrics: &str| {
        format!(
            "the entity already has the metrics [{metrics}] with the same registration attributes"
        )
    };

    fixture.assert_rejected(
        "node.input",
        &error(r#""node.input.items", "node.input.bytes""#),
        plain::<Input>(none()),
    );
    let bytes = error(r#""node.input.bytes""#);
    fixture.assert_rejected("node.input", &bytes, plain::<InputBytes>(none()));
    fixture.assert_rejected("node", &bytes, plain::<NodeMetrics>(none()));
}

/// Scenario: a metric set is registered twice with equal registration attributes that were
/// added in a different order.
/// Guarantees: the second one is a duplicate.
#[test]
fn attribute_order_does_not_distinguish_sets() {
    let fixture = Fixture::new();
    let topic = Topic { topic: "t".into() };
    let _input = fixture.register::<InputBytes>(port("a").with(&topic));
    fixture.assert_rejected(
        "node.input",
        "the entity already has the metrics [\"node.input.bytes\"] with the same registration \
         attributes",
        plain::<InputBytes>(none().with(&topic).with(&Port { id: "a".into() })),
    );
}

/// Scenario: one entity gets the same metric set with different registration attributes and
/// another set that shares only the set name, and a second entity with equal attributes
/// gets the same set.
/// Guarantees: none of them is a duplicate.
#[test]
fn distinguishable_sets_are_not_duplicates() {
    let fixture = Fixture::new();
    let _none = fixture.register::<Input>(none());
    let _a = fixture.register::<Input>(port("a"));
    let _b = fixture.register::<Input>(port("b"));
    let _errors = fixture.register::<InputErrors>(none());

    let other = Fixture::with_registry(fixture.registry.clone());
    let _other = other.register::<Input>(none());
    assert_eq!(fixture.registry.metric_set_count(), 5);
}

/// Scenario: a metric set is unregistered and registered again, when it is removed at
/// once, when it waits for an export, and when it is in its grace period.
/// Guarantees: the old set does not make the new one a duplicate, but the new one still
/// makes a third one a duplicate.
#[test]
fn unregistered_set_is_not_a_duplicate() {
    for (grace, exporting, retained) in [
        (Duration::ZERO, false, 0),
        (Duration::ZERO, true, 1),
        (Duration::from_secs(3600), false, 1),
    ] {
        let fixture = Fixture::with_registry(TelemetryRegistryHandle::with_unregister_grace(grace));
        let registry = &fixture.registry;
        let old = fixture.register::<InputBytes>(none()).metric_set_key();
        registry.accumulate_metric_set_snapshot(old, 0, &[MetricValue::U64(1)]);
        let export = exporting.then(|| registry.begin_metric_export_batch());
        assert!(registry.unregister_metric_set(old));
        assert_eq!(registry.metric_set_count(), retained);

        let _new = fixture.register::<InputBytes>(none());
        drop(export.map(|export| export.commit()));
        fixture.assert_rejected(
            "node.input",
            "the entity already has the metrics [\"node.input.bytes\"] with the same \
             registration attributes",
            plain::<InputBytes>(none()),
        );
    }
}

/// Scenario: duplicate metric sets and a colliding key are registered on an entity from a
/// de-duplicated attribute set.
/// Guarantees: they are accepted, as before typed entities existed.
#[test]
fn deduplicated_entities_have_no_rules() {
    let registry = TelemetryRegistryHandle::new();
    let node = registry.register_entity(OldNode { id: "n".into() });
    for _ in 0..2 {
        let _ = plain::<Input>(none())(&registry, node, true);
        let _ = measured::<MeasuredNodeMetrics>(none())(&registry, node, true);
    }
    assert_eq!(registry.metric_set_count(), 4);
}

/// Scenario: a duplicate is registered through the public method.
/// Guarantees: it panics exactly when debug assertions are enabled.
#[test]
fn public_registration_panics_with_debug_assertions() {
    let Fixture { registry, node } = Fixture::new();
    let _first = registry.register_metric_set_for_entity::<Input>(node);
    let result = catch_unwind(AssertUnwindSafe(|| {
        registry.register_metric_set_for_entity::<Input>(node)
    }));
    assert_eq!(result.is_err(), cfg!(debug_assertions));
}
