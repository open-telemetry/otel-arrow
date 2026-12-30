// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::attributes::CapturedAttributes;
use crate::descriptor::{
    AttributeValueType, Instrument, MetricValueType, MetricsDescriptor, MetricsField, Temporality,
};
use crate::metrics::{MetricSetHandler, MetricValue};
use crate::registry::TelemetryRegistryHandle;
use crate::testing::capture_errors;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, entity};
use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};

#[entity(type = "engine", resource)]
struct Engine {
    version: String,
}

#[entity(type = "numa_node")]
struct NumaNode {
    id: u32,
}

#[entity(type = "core")]
struct Core {
    id: u32,
    #[part_of(NumaNode)]
    numa_node: EntityKey,
}

#[entity(type = "pipeline", scope_uid)]
struct Pipeline {
    /// Name of the pipeline.
    id: String,
    #[part_of(Engine)]
    engine: EntityKey,
}

#[entity(type = "instance")]
struct Instance {
    generation: u64,
    #[part_of(Pipeline)]
    pipeline: EntityKey,
    #[runs_on(Core)]
    core: EntityKey,
}

/// Can reach one entity through two relationships.
#[entity(type = "worker")]
struct Worker {
    id: String,
    #[part_of(Instance)]
    instance: EntityKey,
    #[runs_on(Core)]
    core: EntityKey,
}

#[entity(type = "member")]
struct Member {
    id: String,
    #[member_of(Pipeline)]
    pipeline: EntityKey,
}

#[entity(type = "link")]
struct Link {
    id: u64,
    #[connected_to(Link)]
    next: Option<EntityKey>,
}

#[entity(type = "hub")]
struct Hub {
    #[connected_to(Link, Core)]
    targets: Vec<EntityKey>,
    #[connected_to(Pipeline)]
    pipeline: EntityKey,
}

/// A small topology in which every entity has a different type.
struct Topology {
    registry: TelemetryRegistryHandle,
    engine: EntityKey,
    pipeline: EntityKey,
    numa_node: EntityKey,
    core: EntityKey,
    instance: EntityKey,
}

impl Topology {
    fn new() -> Self {
        Self::with_registry(TelemetryRegistryHandle::new())
    }

    fn with_registry(registry: TelemetryRegistryHandle) -> Self {
        let engine = registry.register_entity(
            Engine {
                version: "1.0".into(),
            },
            &[],
        );
        let pipeline = registry.register_entity(
            Pipeline {
                id: "main".into(),
                engine,
            },
            &[],
        );
        let numa_node = registry.register_entity(NumaNode { id: 0 }, &[]);
        let core = registry.register_entity(Core { id: 3, numa_node }, &[]);
        let instance = registry.register_entity(
            Instance {
                generation: 2,
                pipeline,
                core,
            },
            &[],
        );
        Self {
            registry,
            engine,
            pipeline,
            numa_node,
            core,
            instance,
        }
    }

    /// Registers a second NUMA node with a core on it.
    fn other_core(&self) -> (EntityKey, EntityKey) {
        let numa_node = self.registry.register_entity(NumaNode { id: 1 }, &[]);
        let core = self
            .registry
            .register_entity(Core { id: 9, numa_node }, &[]);
        (numa_node, core)
    }

    fn unregister_all(&self) {
        self.registry.unregister_tree(self.engine);
        self.registry.unregister_tree(self.numa_node);
    }
}

fn is_registered(registry: &TelemetryRegistryHandle, key: EntityKey) -> bool {
    registry.visit_entity(key, |_| ()).is_some()
}

/// The scope attributes of an entity as `key=value`, in order.
fn scope(registry: &TelemetryRegistryHandle, key: EntityKey) -> Vec<String> {
    registry
        .visit_entity(key, |attrs| {
            attrs
                .iter_attributes()
                .map(|(key, value)| format!("{key}={}", value.to_string_value()))
                .collect()
        })
        .expect("the entity should be registered")
}

fn relationships(
    registry: &TelemetryRegistryHandle,
    key: EntityKey,
) -> Vec<(RelationshipType, EntityKey)> {
    registry
        .entity(key)
        .expect("the entity should be registered")
        .relationships()
        .iter()
        .map(|relationship| (relationship.r#type, relationship.target))
        .collect()
}

fn extra(key: &'static str, value: &str) -> ScopeAttribute {
    ScopeAttribute {
        key,
        brief: "An extra attribute",
        value: AttributeValue::String(value.into()),
    }
}

/// Registers with the behavior of a build with debug assertions and returns the
/// message of the panic.
fn strict_panic<E: Entity>(
    registry: &TelemetryRegistryHandle,
    entity: E,
    extra_scope: &[ScopeAttribute],
) -> String {
    let panic = catch_unwind(AssertUnwindSafe(|| {
        registry.register_entity_with(entity, extra_scope, true)
    }))
    .expect_err("the registration should panic");
    *panic
        .downcast::<String>()
        .expect("the panic should have a formatted message")
}

/// Registers with the behavior of a release build and returns the logged errors.
fn lenient<E: Entity>(
    registry: &TelemetryRegistryHandle,
    entity: E,
    extra_scope: &[ScopeAttribute],
) -> (EntityKey, Vec<String>) {
    capture_errors("registry.entity.invalid", || {
        registry.register_entity_with(entity, extra_scope, false)
    })
}

/// Scenario: an instance is `part_of` a pipeline and `runs_on` a core that is
/// `part_of` a NUMA node, and the pipeline is `part_of` a resource entity.
/// Guarantees: the scope has the attributes of every entity on both chains with their
/// type as a prefix, the uid only for the type that declares `scope_uid`, and nothing
/// from the resource entity.
#[test]
fn projects_part_of_and_runs_on_chains() {
    let topology = Topology::new();

    assert_eq!(
        scope(&topology.registry, topology.instance),
        [
            format!("pipeline.uid={}", topology.pipeline.uid()),
            "pipeline.id=main".into(),
            "numa_node.id=0".into(),
            "core.id=3".into(),
            "instance.generation=2".into(),
        ]
    );
    assert_eq!(
        scope(&topology.registry, topology.engine),
        Vec::<String>::new()
    );
}

/// Scenario: an entity is `part_of` a resource entity that itself `runs_on` a core.
/// Guarantees: projection stops at the resource entity, so the core and NUMA node
/// behind it are not on the scope either.
#[test]
fn does_not_project_what_is_behind_a_resource_entity() {
    #[entity(type = "process", resource)]
    struct Process {
        #[runs_on(Core)]
        core: EntityKey,
    }

    #[entity(type = "task")]
    struct Task {
        id: u32,
        #[part_of(Process)]
        process: EntityKey,
    }

    let topology = Topology::new();
    let registry = &topology.registry;
    let core = topology.core;
    let process = registry.register_entity(Process { core }, &[]);
    let task = registry.register_entity(Task { id: 1, process }, &[]);

    assert_eq!(scope(registry, task), ["task.id=1"]);
}

/// Scenario: an entity is `member_of` a pipeline.
/// Guarantees: `member_of` projects the target like `part_of` does.
#[test]
fn projects_member_of() {
    let topology = Topology::new();
    let member = topology.registry.register_entity(
        Member {
            id: "m".into(),
            pipeline: topology.pipeline,
        },
        &[],
    );

    assert_eq!(
        scope(&topology.registry, member),
        [
            format!("pipeline.uid={}", topology.pipeline.uid()),
            "pipeline.id=main".into(),
            "member.id=m".into(),
        ]
    );
    assert_eq!(
        relationships(&topology.registry, member),
        [(RelationshipType::MemberOf, topology.pipeline)]
    );
}

/// Scenario: an entity is `connected_to` several entities, two of the same type.
/// Guarantees: none of them is projected or rejected, and all relationships are
/// recorded in declaration order.
#[test]
fn does_not_project_connected_to() {
    let topology = Topology::new();
    let registry = &topology.registry;
    let first = registry.register_entity(Link { id: 1, next: None }, &[]);
    let second = registry.register_entity(Link { id: 2, next: None }, &[]);
    let hub = registry.register_entity(
        Hub {
            targets: vec![first, second, topology.core],
            pipeline: topology.pipeline,
        },
        &[],
    );

    assert_eq!(scope(registry, hub), Vec::<String>::new());
    assert_eq!(
        relationships(registry, hub),
        [first, second, topology.core, topology.pipeline]
            .map(|target| (RelationshipType::ConnectedTo, target))
    );
}

/// Scenario: a worker runs on a core that its instance also runs on.
/// Guarantees: the core and its NUMA node are on the scope once, and reaching them
/// twice is not an error.
#[test]
fn projects_target_reached_by_two_paths_once() {
    let topology = Topology::new();
    let (worker, errors) = lenient(
        &topology.registry,
        Worker {
            id: "w".into(),
            instance: topology.instance,
            core: topology.core,
        },
        &[],
    );

    assert_eq!(errors, Vec::<String>::new());
    assert_eq!(
        scope(&topology.registry, worker),
        [
            format!("pipeline.uid={}", topology.pipeline.uid()),
            "pipeline.id=main".into(),
            "numa_node.id=0".into(),
            "core.id=3".into(),
            "instance.generation=2".into(),
            "worker.id=w".into(),
        ]
    );
}

/// Scenario: an instance has extra scope attributes, one of them a map, and another
/// entity is `part_of` it.
/// Guarantees: the keys are used unchanged on the scope of the instance only.
#[test]
fn extra_scope_applies_to_one_entity() {
    let topology = Topology::new();
    let custom = AttributeValue::Map([("team".into(), AttributeValue::Int(7))].into());
    let instance = topology.registry.register_entity(
        Instance {
            generation: 1,
            pipeline: topology.pipeline,
            core: topology.core,
        },
        &[
            ScopeAttribute {
                key: "custom",
                brief: "User-configured attributes",
                value: custom,
            },
            extra("any.key", "x"),
        ],
    );
    let worker = topology.registry.register_entity(
        Worker {
            id: "w".into(),
            instance,
            core: topology.core,
        },
        &[],
    );

    let instance_scope = scope(&topology.registry, instance);
    assert_eq!(
        instance_scope[instance_scope.len() - 2..],
        ["custom={team=7}", "any.key=x"]
    );
    let worker_scope = scope(&topology.registry, worker).join(" ");
    assert!(!worker_scope.contains("custom"));
    assert!(!worker_scope.contains("any.key"));
}

/// Scenario: an entity type declares every kind of attribute field, including a raw
/// identifier and an underscore in a name.
/// Guarantees: values keep their type, keys keep the field name, and the descriptor
/// has the documentation of each field.
#[test]
fn macro_supports_all_attribute_types() {
    #[derive(Debug, Clone, Copy, AttributeEnum)]
    enum Mode {
        VeryFast,
    }

    #[entity(type = "sample")]
    struct Sample {
        /// Documented.
        r#type: String,
        some_count: i64,
        ratio: f64,
        active: bool,
        mode: Mode,
        name: std::borrow::Cow<'static, str>,
    }

    let registry = TelemetryRegistryHandle::new();
    let key = registry.register_entity(
        Sample {
            r#type: "t".into(),
            some_count: -1,
            ratio: 0.5,
            active: true,
            mode: Mode::VeryFast,
            name: "n".into(),
        },
        &[],
    );

    let record = registry.entity(key).expect("registered");
    assert_eq!(record.entity_type(), "sample");
    assert_eq!(
        record.attributes().collect::<Vec<_>>(),
        [
            ("type", &AttributeValue::String("t".into())),
            ("some_count", &AttributeValue::Int(-1)),
            ("ratio", &AttributeValue::Double(0.5)),
            ("active", &AttributeValue::Boolean(true)),
            ("mode", &AttributeValue::String("very_fast".into())),
            ("name", &AttributeValue::String("n".into())),
        ]
    );
    let field = Sample::DESCRIPTOR.attributes[0].scope_field;
    assert_eq!(field.key, "sample.type");
    assert_eq!(field.brief, "Documented.");
    assert_eq!(field.r#type, AttributeValueType::String);
}

/// Scenario: two entities of one type are registered with equal attributes and
/// relationships.
/// Guarantees: they are separate entities with their own UUID v7, and removing one
/// does not affect the other. They share one scope descriptor, so registering
/// entities repeatedly does not keep allocating static memory.
#[test]
fn equal_entities_stay_separate() {
    let topology = Topology::new();
    let registry = &topology.registry;
    let register = || {
        registry.register_entity(
            Core {
                id: 3,
                numa_node: topology.numa_node,
            },
            &[],
        )
    };
    let (first, second) = (register(), register());

    assert_ne!(first, second);
    assert_ne!(first.uid(), second.uid());
    assert_eq!(first.uid().as_uuid().get_version_num(), 7);
    assert_eq!(scope(registry, first), scope(registry, second));
    let descriptor = |key| {
        registry
            .visit_entity(key, |attrs| std::ptr::from_ref(attrs.descriptor()))
            .expect("registered")
    };
    assert_eq!(descriptor(first), descriptor(second));

    registry.unregister_tree(first);
    assert!(!is_registered(registry, first));
    assert!(is_registered(registry, second));
}

/// Scenario: a handwritten entity type returns fewer or more values than its descriptor
/// has attributes.
/// Guarantees: registration panics immediately, including in release builds.
#[test]
fn registration_rejects_a_wrong_number_of_values() {
    struct Handwritten(Vec<AttributeValue>);

    impl Entity for Handwritten {
        const DESCRIPTOR: &'static EntityDescriptor = NumaNode::DESCRIPTOR;

        fn attribute_values(&self) -> Vec<AttributeValue> {
            self.0.clone()
        }

        fn relationships(&self) -> Vec<Relationship> {
            Vec::new()
        }
    }

    let registry = TelemetryRegistryHandle::new();
    for count in [0, 2] {
        let entity = Handwritten(vec![AttributeValue::Int(0); count]);
        let result = catch_unwind(AssertUnwindSafe(|| registry.register_entity(entity, &[])));
        assert!(result.is_err(), "{count} values");
    }
    assert_eq!(registry.entity_count(), 0);
}

/// Scenario: an entity is removed and its place in the registry is reused.
/// Guarantees: the old handle does not resolve to the new entity and cannot remove it.
#[test]
fn stale_key_does_not_resolve_to_a_new_entity() {
    let registry = TelemetryRegistryHandle::new();
    let old = registry.register_entity(NumaNode { id: 0 }, &[]);
    registry.unregister_tree(old);
    let new = registry.register_entity(NumaNode { id: 0 }, &[]);

    assert!(!is_registered(&registry, old));
    assert!(registry.entity(old).is_none());
    registry.unregister_tree(old);
    assert!(is_registered(&registry, new));
    assert!(!is_registered(&registry, EntityKey::default()));
}

/// Scenario: the handle of an entity is used with another registry, in which an entity has
/// the same place.
/// Guarantees: the handle does not resolve to that entity, cannot remove it, and cannot be
/// the target of a relationship.
#[test]
fn key_of_another_registry_does_not_resolve() {
    let registry = TelemetryRegistryHandle::new();
    let own = registry.register_entity(NumaNode { id: 0 }, &[]);
    let foreign = TelemetryRegistryHandle::new().register_entity(NumaNode { id: 0 }, &[]);
    assert_eq!(own.slot(), foreign.slot());

    assert!(!is_registered(&registry, foreign));
    assert!(registry.entity(foreign).is_none());
    registry.unregister_tree(foreign);
    let core = Core {
        id: 3,
        numa_node: foreign,
    };
    let (core, errors) = lenient(&registry, core, &[]);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(core, EntityKey::default());
    assert!(is_registered(&registry, own));
}

/// Scenario: a `runs_on` relationship refers to an entity that was removed.
/// Guarantees: it panics with debug assertions and leaves nothing registered.
/// Otherwise the error is logged, the relationship is dropped, the others are kept,
/// and the entity can be removed.
#[test]
fn unregistered_target() {
    let topology = Topology::new();
    let registry = &topology.registry;
    let (numa_node, removed) = topology.other_core();
    registry.unregister_tree(numa_node);
    let instance = || Instance {
        generation: 5,
        pipeline: topology.pipeline,
        core: removed,
    };
    let count = registry.entity_count();
    let pipeline_children = children(registry, topology.pipeline);
    let error = format!(
        "the `runs_on` target {} is not a registered entity",
        removed.uid()
    );

    assert_eq!(
        strict_panic(registry, instance(), &[]),
        format!("invalid registration of a `instance` entity: {error}")
    );
    assert_eq!(registry.entity_count(), count);
    assert_eq!(children(registry, topology.pipeline), pipeline_children);

    let (key, errors) = lenient(registry, instance(), &[]);
    assert_eq!(errors, [error]);
    assert_eq!(
        relationships(registry, key),
        [(RelationshipType::PartOf, topology.pipeline)]
    );
    assert_eq!(
        scope(registry, key),
        [
            format!("pipeline.uid={}", topology.pipeline.uid()),
            "pipeline.id=main".into(),
            "instance.generation=5".into(),
        ]
    );

    registry.unregister_tree(key);
    assert_eq!(children(registry, topology.pipeline), pipeline_children);
    topology.unregister_all();
    assert_eq!(registry.entity_count(), 0);
}

/// Scenario: an instance is `part_of` a pipeline that was removed, a worker is `part_of`
/// that instance, and each of them registers a metric set.
/// Guarantees: it panics with debug assertions. Otherwise each error is logged, nothing is
/// registered, and the callers get null handles that can be used and removed.
#[test]
fn missing_parent_refuses_the_entity_and_everything_below_it() {
    let topology = Topology::new();
    let registry = &topology.registry;
    registry.unregister_tree(topology.pipeline);
    let instance = || Instance {
        generation: 5,
        pipeline: topology.pipeline,
        core: topology.core,
    };
    let count = registry.entity_count();
    let error = format!(
        "the `part_of` target {} is not a registered entity",
        topology.pipeline.uid()
    );

    assert_eq!(
        strict_panic(registry, instance(), &[]),
        format!("invalid registration of a `instance` entity: {error}")
    );
    let (refused, errors) = lenient(registry, instance(), &[]);
    assert_eq!(errors, [error]);
    assert_eq!(refused, EntityKey::default());

    let worker = Worker {
        id: "w".into(),
        instance: refused,
        core: topology.core,
    };
    let (below, errors) = lenient(registry, worker, &[]);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(below, EntityKey::default());
    for key in [refused, below] {
        let (metrics, errors) = capture_errors("registry.metric_set.invalid", || {
            registry.register_metric_set_with::<TestMetrics>(key, CapturedAttributes::new(), false)
        });
        assert_eq!(errors.len(), 1, "{errors:?}");
        registry.accumulate_metric_set_snapshot(
            metrics.metric_set_key(),
            0,
            &[MetricValue::U64(1)],
        );
        registry.unregister_tree(key);
    }

    assert_eq!(registry.entity_count(), count);
    assert_eq!(registry.metric_set_count(), 0);
    assert!(registry.drain_metric_export_batch().is_empty());
}

/// Scenario: a worker is `part_of` an instance on one core and `runs_on` another core,
/// on another NUMA node.
/// Guarantees: it panics with debug assertions and leaves nothing registered.
/// Otherwise the error is logged, only the first core is projected, without the NUMA
/// node of the second one, and both relationships are kept.
#[test]
fn two_targets_of_one_type() {
    let topology = Topology::new();
    let registry = &topology.registry;
    let (numa_node, other) = topology.other_core();
    let worker = || Worker {
        id: "w".into(),
        instance: topology.instance,
        core: other,
    };
    let count = registry.entity_count();
    let error = format!(
        "the scope would describe two `core` entities, {} and {}",
        topology.core.uid(),
        other.uid()
    );

    assert_eq!(
        strict_panic(registry, worker(), &[]),
        format!("invalid registration of a `worker` entity: {error}")
    );
    assert_eq!(registry.entity_count(), count);

    let (key, errors) = lenient(registry, worker(), &[]);
    assert_eq!(errors, [error]);
    assert_eq!(
        scope(registry, key),
        [
            format!("pipeline.uid={}", topology.pipeline.uid()),
            "pipeline.id=main".into(),
            "numa_node.id=0".into(),
            "core.id=3".into(),
            "instance.generation=2".into(),
            "worker.id=w".into(),
        ]
    );
    assert_eq!(
        relationships(registry, key),
        [
            (RelationshipType::PartOf, topology.instance),
            (RelationshipType::RunsOn, other),
        ]
    );

    topology.unregister_all();
    assert!(is_registered(registry, other));
    registry.unregister_tree(numa_node);
    assert_eq!(registry.entity_count(), 0);
}

/// Scenario: the second target is valid, but an entity behind it conflicts with one
/// that is already projected, and has a target of its own.
/// Guarantees: what is reached only through the conflicting entity is not projected,
/// while the valid target is.
#[test]
fn conflict_behind_a_target_skips_what_is_behind_it() {
    /// Has no NUMA node, so only the conflicting core could add one.
    #[entity(type = "core")]
    struct BareCore {
        id: u32,
    }

    #[entity(type = "seat")]
    struct Seat {
        id: u32,
        #[runs_on(Core)]
        core: EntityKey,
    }

    #[entity(type = "guest")]
    struct Guest {
        #[runs_on(Core)]
        core: EntityKey,
        #[part_of(Seat)]
        seat: EntityKey,
    }

    #[entity(type = "visitor")]
    struct Visitor {
        #[runs_on(Guest)]
        guest: EntityKey,
        #[part_of(Seat)]
        seat: EntityKey,
    }

    let topology = Topology::new();
    let registry = &topology.registry;
    let bare_core = registry.register_entity(BareCore { id: 1 }, &[]);
    let bare_seat = registry.register_entity(
        Seat {
            id: 1,
            core: bare_core,
        },
        &[],
    );
    let guest = registry.register_entity(
        Guest {
            core: bare_core,
            seat: bare_seat,
        },
        &[],
    );
    assert_eq!(scope(registry, guest), ["core.id=1", "seat.id=1"]);

    let seat = registry.register_entity(
        Seat {
            id: 2,
            core: topology.core,
        },
        &[],
    );
    let (key, errors) = lenient(
        registry,
        Guest {
            core: bare_core,
            seat,
        },
        &[],
    );
    assert_eq!(errors.len(), 1);
    assert_eq!(scope(registry, key), ["core.id=1", "seat.id=2"]);

    // The core behind a conflicting seat is not reached, so only the seat is reported.
    let (key, errors) = lenient(registry, Visitor { guest, seat }, &[]);
    assert_eq!(errors.len(), 1);
    assert_eq!(scope(registry, key), ["core.id=1", "seat.id=1"]);
}

/// Scenario: extra scope attributes repeat a projected key, a key of the entity
/// itself, and each other.
/// Guarantees: it panics with debug assertions and leaves nothing registered.
/// Otherwise an error is logged for each repeated key, which keeps its first value,
/// and the remaining keys are reported.
#[test]
fn repeated_extra_scope_key() {
    let topology = Topology::new();
    let registry = &topology.registry;
    let core = || Core {
        id: 4,
        numa_node: topology.numa_node,
    };
    let attributes = [
        extra("numa_node.id", "projected"),
        extra("core.id", "own"),
        extra("custom", "first"),
        extra("custom", "second"),
    ];
    let count = registry.entity_count();

    assert_eq!(
        strict_panic(registry, core(), &attributes),
        "invalid registration of a `core` entity: the extra scope attribute `numa_node.id` repeats \
         another scope attribute"
    );
    assert_eq!(registry.entity_count(), count);

    let (key, errors) = lenient(registry, core(), &attributes);
    assert_eq!(
        errors,
        ["numa_node.id", "core.id", "custom"].map(|key| format!(
            "the extra scope attribute `{key}` repeats another scope attribute"
        ))
    );
    assert_eq!(
        scope(registry, key),
        ["numa_node.id=0", "core.id=4", "custom=first"]
    );

    registry.unregister_tree(key);
    topology.unregister_all();
    assert_eq!(registry.entity_count(), 0);
}

/// Scenario: a relationship refers to an entity of a type that its declaration does
/// not list.
/// Guarantees: it panics with debug assertions and leaves nothing registered.
/// Otherwise the error is logged and the target is kept and projected, because it
/// exists.
#[test]
fn undeclared_target_type() {
    let topology = Topology::new();
    let registry = &topology.registry;
    let core = || Core {
        id: 4,
        numa_node: topology.pipeline,
    };
    let count = registry.entity_count();
    let error = format!(
        "the `part_of` target {} has type `pipeline`, but the declaration allows [\"numa_node\"]",
        topology.pipeline.uid()
    );

    assert_eq!(
        strict_panic(registry, core(), &[]),
        format!("invalid registration of a `core` entity: {error}")
    );
    assert_eq!(registry.entity_count(), count);

    let (key, errors) = lenient(registry, core(), &[]);
    assert_eq!(errors, [error]);
    assert_eq!(
        relationships(registry, key),
        [(RelationshipType::PartOf, topology.pipeline)]
    );
    assert!(scope(registry, key).contains(&format!("pipeline.uid={}", topology.pipeline.uid())));

    registry.unregister_tree(key);
    topology.unregister_all();
    assert_eq!(registry.entity_count(), 0);
}

/// Scenario: an invalid entity is registered through the public method.
/// Guarantees: it panics exactly when debug assertions are enabled.
#[test]
fn public_registration_panics_with_debug_assertions() {
    let registry = TelemetryRegistryHandle::new();
    let result = catch_unwind(AssertUnwindSafe(|| {
        registry.register_entity(NumaNode { id: 0 }, &[extra("numa_node.id", "x")])
    }));
    assert_eq!(result.is_err(), cfg!(debug_assertions));
}

static METRICS: MetricsDescriptor = MetricsDescriptor {
    name: "test",
    metrics: &[MetricsField {
        name: "count",
        unit: "1",
        brief: "A counter",
        instrument: Instrument::Counter,
        temporality: Some(Temporality::Delta),
        value_type: MetricValueType::U64,
    }],
};

#[derive(Debug, Default)]
struct TestMetrics;

impl MetricSetHandler for TestMetrics {
    fn descriptor(&self) -> &'static MetricsDescriptor {
        &METRICS
    }

    fn snapshot_values(&self) -> Vec<MetricValue> {
        vec![MetricValue::U64(0)]
    }

    fn clear_values(&mut self) {}

    fn needs_flush(&self) -> bool {
        false
    }
}

/// Scenario: handles are formatted for a console log and measured.
/// Guarantees: the text of a handle does not change with the uid it carries, and the
/// handle stays small enough to be copied into every log record.
#[test]
fn entity_key_is_small_and_prints_its_slot() {
    let registry = TelemetryRegistryHandle::new();
    let key = registry.register_entity(NumaNode { id: 0 }, &[]);

    assert_eq!(format!("{key:?}"), "EntityKey(1v1)");
    assert_eq!(format!("{:?}", EntityKey::default()), "EntityKey(null)");
    assert_eq!(size_of::<EntityKey>(), 24);
}

/// The entities listed as children of an entity.
fn children(registry: &TelemetryRegistryHandle, key: EntityKey) -> Vec<EntityKey> {
    registry
        .registry
        .lock()
        .entities
        .entry(key)
        .expect("the entity should be registered")
        .children
        .clone()
}

/// Scenario: an instance with two levels of parts and metric sets on both levels is
/// removed, one metric set with a value that was never exported.
/// Guarantees: the instance goes with everything that is part of it, in one call. Its
/// pipeline, the core it runs on, another instance and its metric set stay, and the
/// pipeline no longer lists it as a child.
#[test]
fn unregister_tree_removes_all_parts_and_metric_sets() {
    let topology = Topology::new();
    let registry = &topology.registry;
    let register_instance = |generation| {
        registry.register_entity(
            Instance {
                generation,
                pipeline: topology.pipeline,
                core: topology.core,
            },
            &[],
        )
    };
    let register_worker = |instance| {
        registry.register_entity(
            Worker {
                id: "w".into(),
                instance,
                core: topology.core,
            },
            &[],
        )
    };
    let other = register_instance(3);
    let other_worker = register_worker(other);
    let worker = register_worker(topology.instance);
    let removed = registry.register_metric_set_for_entity::<TestMetrics>(topology.instance);
    let _ = registry.register_metric_set_for_entity::<TestMetrics>(worker);
    let _ = registry.register_metric_set_for_entity::<TestMetrics>(other_worker);
    registry.accumulate_metric_set_snapshot(removed.metric_set_key(), 0, &[MetricValue::U64(1)]);

    registry.unregister_tree(topology.instance);

    let listed: HashSet<_> = registry.entities().iter().map(|e| e.key()).collect();
    let kept = [
        topology.engine,
        topology.pipeline,
        topology.numa_node,
        topology.core,
        other,
        other_worker,
    ];
    assert_eq!(listed, HashSet::from(kept));
    assert_eq!(registry.metric_set_count(), 1);
    assert_eq!(children(registry, topology.pipeline), [other]);
}

/// Scenario: an entity is removed twice, and a late snapshot arrives for its metric set.
/// Guarantees: a missing root and an unknown metric set are ignored.
#[test]
fn unregister_tree_ignores_a_missing_root() {
    let topology = Topology::new();
    let registry = &topology.registry;
    let metrics = registry.register_metric_set_for_entity::<TestMetrics>(topology.instance);

    registry.unregister_tree(topology.instance);
    registry.unregister_tree(topology.instance);
    registry.accumulate_metric_set_snapshot(metrics.metric_set_key(), 0, &[MetricValue::U64(1)]);

    assert_eq!(registry.entity_count(), 4);
    assert_eq!(registry.metric_set_count(), 0);
}

/// Scenario: an instance is removed while an export holds its values, and the export
/// then fails.
/// Guarantees: restoring the values of removed metric sets does nothing.
#[test]
fn unregister_tree_during_an_export() {
    let topology = Topology::new();
    let registry = &topology.registry;
    let metrics = registry.register_metric_set_for_entity::<TestMetrics>(topology.instance);
    registry.accumulate_metric_set_snapshot(metrics.metric_set_key(), 0, &[MetricValue::U64(1)]);

    let export = registry.begin_metric_export_batch();
    registry.unregister_tree(topology.instance);
    assert_eq!(export.batch().metric_sets.len(), 1);
    drop(export);

    assert_eq!(registry.metric_set_count(), 0);
}

#[entity(type = "part")]
struct Part {
    id: u64,
    #[part_of(Part)]
    parent: EntityKey,
}

/// Scenario: an entity with a `part_of` chain of 100,000 entities below it is removed.
/// Guarantees: the descendants are removed without recursion, so that a deep tree cannot
/// overflow the stack.
#[test]
fn unregister_tree_does_not_recurse() {
    let registry = TelemetryRegistryHandle::new();
    let root = registry.register_entity(NumaNode { id: 0 }, &[]);
    let (mut parent, _) = lenient(
        &registry,
        Part {
            id: 0,
            parent: root,
        },
        &[],
    );
    for id in 1..100_000 {
        // The scope would describe two parts, which is irrelevant here.
        parent = registry
            .registry
            .lock()
            .entities
            .register(NewEntity::new(&Part { id, parent }, &[]))
            .key;
    }

    registry.unregister_tree(root);

    assert_eq!(registry.entity_count(), 0);
}

/// Scenario: a core is removed while the thread is panicking and an instance still runs on
/// it.
/// Guarantees: the check does not panic a second time, which would abort the process.
#[test]
fn unregister_tree_does_not_panic_during_a_panic() {
    struct RemoveOnDrop<'a>(&'a Topology);
    impl Drop for RemoveOnDrop<'_> {
        fn drop(&mut self) {
            self.0.registry.unregister_tree(self.0.core);
        }
    }
    let topology = Topology::new();

    let panic = catch_unwind(AssertUnwindSafe(|| {
        let _remove = RemoveOnDrop(&topology);
        panic!("first");
    }));

    assert!(panic.is_err());
    assert!(!is_registered(&topology.registry, topology.core));
}

/// Scenario: a core is removed while an instance still runs on it.
/// Guarantees: builds with debug assertions report the remaining reference, and nothing
/// is removed.
#[test]
#[cfg(debug_assertions)]
fn unregister_tree_panics_for_a_remaining_reference() {
    let topology = Topology::new();
    let registry = &topology.registry;

    let panic = catch_unwind(AssertUnwindSafe(|| registry.unregister_tree(topology.core)))
        .expect_err("the removal should panic");
    let message = panic.downcast::<String>().expect("a formatted message");

    assert!(
        message.starts_with("the `instance` entity ") && message.contains("`runs_on`"),
        "{message}"
    );
    assert_eq!(registry.entity_count(), 5);
}
