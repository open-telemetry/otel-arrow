// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::attributes::CapturedAttributes;
use crate::descriptor::{
    AttributeValueType, Instrument, MetricValueType, MetricsDescriptor, MetricsField, Temporality,
};
use crate::metrics::{MetricSet, MetricSetHandler, MetricValue};
use crate::registry::TelemetryRegistryHandle;
use crate::testing::capture_errors;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, AttributeSetHandler, attribute_set, entity};
use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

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
        let engine = registry.register_typed_entity(
            Engine {
                version: "1.0".into(),
            },
            &[],
        );
        let pipeline = registry.register_typed_entity(
            Pipeline {
                id: "main".into(),
                engine,
            },
            &[],
        );
        let numa_node = registry.register_typed_entity(NumaNode { id: 0 }, &[]);
        let core = registry.register_typed_entity(Core { id: 3, numa_node }, &[]);
        let instance = registry.register_typed_entity(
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

    fn keys(&self) -> [EntityKey; 5] {
        [
            self.engine,
            self.pipeline,
            self.numa_node,
            self.core,
            self.instance,
        ]
    }

    /// Registers a second NUMA node with a core on it.
    fn other_core(&self) -> (EntityKey, EntityKey) {
        let numa_node = self.registry.register_typed_entity(NumaNode { id: 1 }, &[]);
        let core = self
            .registry
            .register_typed_entity(Core { id: 9, numa_node }, &[]);
        (numa_node, core)
    }

    fn unregister_all(&self) {
        for key in self.keys() {
            assert!(self.registry.unregister_entity(key));
        }
    }
}

fn is_registered(registry: &TelemetryRegistryHandle, key: EntityKey) -> bool {
    registry.visit_entity(key, |_| ()).is_some()
}

/// The number of references held on an entity.
fn refs(registry: &TelemetryRegistryHandle, key: EntityKey) -> usize {
    registry
        .registry
        .lock()
        .entities
        .entry(key)
        .expect("the entity should be registered")
        .refs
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
        .typed_entity(key)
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
        registry.register_typed_entity_with(entity, extra_scope, true)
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
        registry.register_typed_entity_with(entity, extra_scope, false)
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
    let process = registry.register_typed_entity(Process { core }, &[]);
    let task = registry.register_typed_entity(Task { id: 1, process }, &[]);

    assert_eq!(scope(registry, task), ["task.id=1"]);
}

/// Scenario: an entity is `member_of` a pipeline.
/// Guarantees: `member_of` projects the target like `part_of` does.
#[test]
fn projects_member_of() {
    let topology = Topology::new();
    let member = topology.registry.register_typed_entity(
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
    let first = registry.register_typed_entity(Link { id: 1, next: None }, &[]);
    let second = registry.register_typed_entity(Link { id: 2, next: None }, &[]);
    let hub = registry.register_typed_entity(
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
    let instance = topology.registry.register_typed_entity(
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
    let worker = topology.registry.register_typed_entity(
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
    let key = registry.register_typed_entity(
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

    let record = registry.typed_entity(key).expect("registered");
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
        registry.register_typed_entity(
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

    assert!(registry.unregister_entity(first));
    assert!(!is_registered(registry, first));
    assert!(is_registered(registry, second));
}

/// Scenario: an attribute set and a typed entity with equal scope attributes are
/// registered in one registry.
/// Guarantees: the attribute set is still de-duplicated and released once per
/// registration, it has no uid, and the typed entity never shares its entry.
#[test]
fn deduplicated_attribute_sets_are_unaffected() {
    #[derive(Debug, AttributeSetHandler)]
    #[attributes(name = "numa_node")]
    struct NumaNodeAttributes {
        #[attribute_key = "numa_node.id"]
        id: u32,
    }

    let registry = TelemetryRegistryHandle::new();
    let typed = registry.register_typed_entity(NumaNode { id: 0 }, &[]);
    let first = registry.register_entity(NumaNodeAttributes { id: 0 });
    let second = registry.register_entity(NumaNodeAttributes { id: 0 });

    assert_eq!(first, second);
    assert_ne!(first, typed);
    assert_eq!(scope(&registry, first), scope(&registry, typed));
    assert!(first.uid().as_uuid().is_nil());
    assert!(registry.typed_entity(first).is_none());
    assert_eq!(registry.entity_count(), 2);

    assert!(registry.unregister_entity(first));
    assert!(is_registered(&registry, first));
    assert!(registry.unregister_entity(first));
    assert!(!is_registered(&registry, first));
    assert!(!registry.unregister_entity(first));
    assert!(is_registered(&registry, typed));
}

/// Scenario: the owner of a core releases it three times while an instance and a
/// second holder still refer to it.
/// Guarantees: only the first call releases a reference, so the core stays registered
/// until the other holders are done.
#[test]
fn unregister_releases_the_owner_reference_once() {
    let topology = Topology::new();
    let registry = &topology.registry;
    assert!(registry.registry.lock().entities.retain(topology.core));
    assert_eq!(refs(registry, topology.core), 3);

    assert!(registry.unregister_entity(topology.core));
    assert!(!registry.unregister_entity(topology.core));
    assert!(!registry.unregister_entity(topology.core));
    assert_eq!(refs(registry, topology.core), 2);

    assert!(registry.unregister_entity(topology.instance));
    assert_eq!(refs(registry, topology.core), 1);
    assert!(registry.registry.lock().entities.release(topology.core));
    assert!(!is_registered(registry, topology.core));
}

/// Scenario: the owners of a chain of entities release them in every possible order.
/// Guarantees: an entity stays registered until its owner and every entity related to
/// it are gone, and nothing is left at the end.
#[test]
fn removal_does_not_depend_on_the_order() {
    fn permutations(items: &[usize]) -> Vec<Vec<usize>> {
        if items.is_empty() {
            return vec![Vec::new()];
        }
        let mut out = Vec::new();
        for (index, &item) in items.iter().enumerate() {
            let mut rest = items.to_vec();
            let _ = rest.remove(index);
            for mut tail in permutations(&rest) {
                tail.insert(0, item);
                out.push(tail);
            }
        }
        out
    }

    // Indices into `Topology::keys`, with the entities that directly refer to each one.
    const REFERRERS: [&[usize]; 5] = [&[1], &[4], &[3], &[4], &[]];

    fn expected(index: usize, released: &HashSet<usize>) -> bool {
        !released.contains(&index)
            || REFERRERS[index]
                .iter()
                .any(|&referrer| expected(referrer, released))
    }

    for order in permutations(&[0, 1, 2, 3, 4]) {
        let topology = Topology::new();
        let keys = topology.keys();
        let mut released = HashSet::new();
        for &index in &order {
            assert!(topology.registry.unregister_entity(keys[index]));
            let _ = released.insert(index);
            for (index, &key) in keys.iter().enumerate() {
                assert_eq!(
                    is_registered(&topology.registry, key),
                    expected(index, &released),
                    "entity {index} after releasing {released:?} in order {order:?}"
                );
            }
        }
        assert_eq!(topology.registry.entity_count(), 0, "order {order:?}");
    }
}

/// Scenario: a `connected_to` chain of 100,000 entities is only held by its last one,
/// which is then released.
/// Guarantees: the whole chain is removed without overflowing the stack.
#[test]
fn removes_long_chains_without_recursion() {
    let registry = TelemetryRegistryHandle::new();
    let mut last = None;
    for id in 0..100_000 {
        let key = registry.register_typed_entity(Link { id, next: last }, &[]);
        if let Some(previous) = last.replace(key) {
            assert!(registry.unregister_entity(previous));
        }
    }
    assert_eq!(registry.entity_count(), 100_000);

    assert!(registry.unregister_entity(last.expect("the chain is not empty")));
    assert_eq!(registry.entity_count(), 0);
}

/// Scenario: one entity refers to the same target through two relationships.
/// Guarantees: it holds one reference per relationship and releases both.
#[test]
fn repeated_target_is_released_as_often_as_it_is_held() {
    let topology = Topology::new();
    let registry = &topology.registry;
    let before = refs(registry, topology.core);
    let hub = registry.register_typed_entity(
        Hub {
            targets: vec![topology.core, topology.core],
            pipeline: topology.pipeline,
        },
        &[],
    );
    assert_eq!(refs(registry, topology.core), before + 2);

    assert!(registry.unregister_entity(hub));
    assert_eq!(refs(registry, topology.core), before);
}

/// Scenario: an entity is removed and its place in the registry is reused.
/// Guarantees: the old handle does not resolve to the new entity and cannot release it.
#[test]
fn stale_key_does_not_resolve_to_a_new_entity() {
    let registry = TelemetryRegistryHandle::new();
    let old = registry.register_typed_entity(NumaNode { id: 0 }, &[]);
    assert!(registry.unregister_entity(old));
    let new = registry.register_typed_entity(NumaNode { id: 0 }, &[]);

    assert!(!is_registered(&registry, old));
    assert!(registry.typed_entity(old).is_none());
    assert!(!registry.unregister_entity(old));
    assert!(is_registered(&registry, new));
    assert!(!is_registered(&registry, EntityKey::default()));
}

/// Scenario: the handle of an entity is used with another registry, in which an entity has
/// the same place.
/// Guarantees: the handle does not resolve to that entity, cannot release it, and cannot be
/// the target of a relationship.
#[test]
fn key_of_another_registry_does_not_resolve() {
    let registry = TelemetryRegistryHandle::new();
    let own = registry.register_typed_entity(NumaNode { id: 0 }, &[]);
    let foreign = TelemetryRegistryHandle::new().register_typed_entity(NumaNode { id: 0 }, &[]);
    assert_eq!(own.slot(), foreign.slot());

    assert!(!is_registered(&registry, foreign));
    assert!(registry.typed_entity(foreign).is_none());
    assert!(!registry.unregister_entity(foreign));
    let core = Core {
        id: 3,
        numa_node: foreign,
    };
    let (core, errors) = lenient(&registry, core, &[]);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(relationships(&registry, core).is_empty());
    assert_eq!(refs(&registry, own), 1);
}

/// Scenario: a relationship refers to an entity that was removed.
/// Guarantees: it panics with debug assertions and leaves nothing registered.
/// Otherwise the error is logged, the relationship is dropped, the others are kept,
/// and every reference is returned in the end.
#[test]
fn unregistered_target() {
    let topology = Topology::new();
    let registry = &topology.registry;
    let (numa_node, removed) = topology.other_core();
    assert!(registry.unregister_entity(removed));
    assert!(registry.unregister_entity(numa_node));
    let instance = || Instance {
        generation: 5,
        pipeline: topology.pipeline,
        core: removed,
    };
    let count = registry.entity_count();
    let pipeline_refs = refs(registry, topology.pipeline);
    let error = format!(
        "the `runs_on` target {} is not a registered typed entity",
        removed.uid()
    );

    assert_eq!(
        strict_panic(registry, instance(), &[]),
        format!("invalid registration of a `instance` entity: {error}")
    );
    assert_eq!(registry.entity_count(), count);
    assert_eq!(refs(registry, topology.pipeline), pipeline_refs);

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

    assert!(registry.unregister_entity(key));
    assert_eq!(refs(registry, topology.pipeline), pipeline_refs);
    topology.unregister_all();
    assert_eq!(registry.entity_count(), 0);
}

/// Scenario: a worker is `part_of` an instance on one core and `runs_on` another core,
/// on another NUMA node.
/// Guarantees: it panics with debug assertions and leaves nothing registered.
/// Otherwise the error is logged, only the first core is projected, without the NUMA
/// node of the second one, and both relationships hold a reference.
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
    assert_eq!(refs(registry, other), 1);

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
    assert_eq!(refs(registry, other), 2);

    assert!(registry.unregister_entity(other));
    assert!(registry.unregister_entity(numa_node));
    topology.unregister_all();
    assert!(is_registered(registry, other));
    assert!(registry.unregister_entity(key));
    assert_eq!(registry.entity_count(), 0);
}

/// Scenario: the second target is valid, but an entity behind it conflicts with one
/// that is already projected, and has a target of its own.
/// Guarantees: what is reached only through the conflicting entity is not projected,
/// while the valid target is.
#[test]
fn conflict_behind_a_target_skips_what_is_behind_it() {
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
    // This core has no NUMA node, so only the conflicting core could add one.
    let removed = registry.register_typed_entity(NumaNode { id: 7 }, &[]);
    assert!(registry.unregister_entity(removed));
    let (bare_core, _) = lenient(
        registry,
        Core {
            id: 1,
            numa_node: removed,
        },
        &[],
    );
    let bare_seat = registry.register_typed_entity(
        Seat {
            id: 1,
            core: bare_core,
        },
        &[],
    );
    let guest = registry.register_typed_entity(
        Guest {
            core: bare_core,
            seat: bare_seat,
        },
        &[],
    );
    assert_eq!(scope(registry, guest), ["core.id=1", "seat.id=1"]);

    let seat = registry.register_typed_entity(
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

    assert!(registry.unregister_entity(key));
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

    assert!(registry.unregister_entity(key));
    topology.unregister_all();
    assert_eq!(registry.entity_count(), 0);
}

/// Scenario: an invalid entity is registered through the public method.
/// Guarantees: it panics exactly when debug assertions are enabled.
#[test]
fn public_registration_panics_with_debug_assertions() {
    let registry = TelemetryRegistryHandle::new();
    let result = catch_unwind(AssertUnwindSafe(|| {
        registry.register_typed_entity(NumaNode { id: 0 }, &[extra("numa_node.id", "x")])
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

#[attribute_set(item, registration)]
#[derive(Debug)]
struct Port {
    port: String,
}

/// Registers two metric sets on the instance, records a value in the second one, and
/// releases all owners.
fn metric_sets_on_released_instance(topology: &Topology) -> [MetricSet<TestMetrics>; 2] {
    let sets = ["a", "b"].map(|port| {
        topology
            .registry
            .register_metric_set_with_captured_attributes::<TestMetrics>(
                topology.instance,
                CapturedAttributes::new().with(&Port { port: port.into() }),
            )
    });
    topology.registry.accumulate_metric_set_snapshot(
        sets[1].metric_set_key(),
        0,
        &[MetricValue::U64(1)],
    );
    topology.unregister_all();
    assert_eq!(topology.registry.entity_count(), 5);
    sets
}

/// Scenario: all owners release their entities while two metric sets are registered on
/// one of them, and the metric sets are then unregistered.
/// Guarantees: the entity and everything it is related to stay until the last metric
/// set is removed, and are all removed with it.
#[test]
fn metric_sets_keep_their_entity() {
    let topology = Topology::new();
    let [first, second] = metric_sets_on_released_instance(&topology);

    assert!(
        topology
            .registry
            .unregister_metric_set(first.metric_set_key())
    );
    assert_eq!(topology.registry.entity_count(), 5);
    assert!(
        topology
            .registry
            .unregister_metric_set(second.metric_set_key())
    );
    assert_eq!(topology.registry.entity_count(), 0);
}

/// Scenario: all owners release their entities while two metric sets are registered on one
/// of them, next to a de-duplicated attribute set, and the metric sets are then unregistered.
/// Guarantees: every typed entity stays listed, along with the targets of its relationships,
/// until the last metric set is removed. The attribute set is never listed.
#[test]
fn entities_are_listed_until_the_last_reference_goes() {
    let topology = Topology::new();
    let registry = &topology.registry;
    let [first, second] = metric_sets_on_released_instance(&topology);
    let _ = registry.register_entity(Port { port: "a".into() });
    let listed = || -> HashSet<_> {
        let entities = registry.typed_entities();
        let keys: HashSet<_> = entities.iter().map(|entity| entity.key()).collect();
        assert_eq!(keys.len(), entities.len());
        for relationship in entities.iter().flat_map(|entity| entity.relationships()) {
            assert!(keys.contains(&relationship.target));
        }
        keys
    };

    assert_eq!(listed(), HashSet::from(topology.keys()));
    assert!(registry.unregister_metric_set(first.metric_set_key()));
    assert_eq!(listed(), HashSet::from(topology.keys()));
    assert!(registry.unregister_metric_set(second.metric_set_key()));
    assert_eq!(listed(), HashSet::new());
    assert_eq!(registry.entity_count(), 1);
}

/// Scenario: a metric set is unregistered while an export with its last values is in
/// flight, and the export is then committed.
/// Guarantees: the entity stays until the export is committed, and is removed then.
#[test]
fn metric_set_waiting_for_an_export_keeps_its_entity() {
    let topology = Topology::new();
    let [first, second] = metric_sets_on_released_instance(&topology);
    assert!(
        topology
            .registry
            .unregister_metric_set(first.metric_set_key())
    );

    let export = topology.registry.begin_metric_export_batch();
    assert!(
        topology
            .registry
            .unregister_metric_set(second.metric_set_key())
    );
    assert_eq!(topology.registry.entity_count(), 5);

    let _ = export.commit();
    assert_eq!(topology.registry.metric_set_count(), 0);
    assert_eq!(topology.registry.entity_count(), 0);
}

/// Scenario: a metric set with unexported values is unregistered while an exporter is
/// configured, and is then read by the visitor that resets values.
/// Guarantees: the entity stays until those values are visited, and is removed then.
#[test]
fn metric_set_with_pending_values_keeps_its_entity() {
    let topology = Topology::new();
    topology
        .registry
        .registry
        .lock()
        .metrics
        .set_has_metric_exporter();
    let [first, second] = metric_sets_on_released_instance(&topology);
    assert!(
        topology
            .registry
            .unregister_metric_set(first.metric_set_key())
    );
    assert!(
        topology
            .registry
            .unregister_metric_set(second.metric_set_key())
    );
    assert_eq!(topology.registry.entity_count(), 5);

    let mut visited = 0;
    topology
        .registry
        .visit_metrics_and_reset(|_, _, _| visited += 1);
    assert_eq!(visited, 1);
    assert_eq!(topology.registry.entity_count(), 0);
}

/// Scenario: metric sets are unregistered in a registry with a grace period.
/// Guarantees: the entity stays until the grace period of the last one ends.
#[test]
fn metric_set_in_its_grace_period_keeps_its_entity() {
    let grace = Duration::from_secs(30);
    let topology = Topology::with_registry(TelemetryRegistryHandle::with_unregister_grace(grace));
    let [first, second] = metric_sets_on_released_instance(&topology);
    let start = Instant::now();
    let later = start + Duration::from_secs(10);
    let registry = &topology.registry;
    assert!(registry.unregister_metric_set_at(first.metric_set_key(), start));
    assert!(registry.unregister_metric_set_at(second.metric_set_key(), later));

    let _ = registry.reap_expired_metric_unregisters(start + grace);
    assert_eq!(registry.metric_set_count(), 1);
    assert_eq!(registry.entity_count(), 5);
    let _ = registry.reap_expired_metric_unregisters(later + grace);
    assert_eq!(registry.entity_count(), 0);
}

/// Scenario: handles are formatted for a console log and measured.
/// Guarantees: the text of a handle does not change with the uid it carries, and the
/// handle stays small enough to be copied into every log record.
#[test]
fn entity_key_is_small_and_prints_its_slot() {
    let registry = TelemetryRegistryHandle::new();
    let key = registry.register_typed_entity(NumaNode { id: 0 }, &[]);

    assert_eq!(format!("{key:?}"), "EntityKey(1v1)");
    assert_eq!(format!("{:?}", EntityKey::default()), "EntityKey(null)");
    assert_eq!(size_of::<EntityKey>(), 24);
}
