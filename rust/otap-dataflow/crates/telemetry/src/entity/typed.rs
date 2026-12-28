// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Typed entities: their declaration, relationships, and projection onto scopes.

use super::{EntityAttributeSet, EntityEntry, EntityKind, EntityRegistry};
use crate::attributes::AttributeValue;
use crate::descriptor::{AttributeField, AttributesDescriptor};
use crate::otel_error;
use crate::registry::EntityKey;
use serde::{Serialize, Serializer};
use std::collections::HashMap;
use std::fmt::{self, Debug, Display};
use std::sync::Arc;
use uuid::Uuid;

/// The unique id of an entity: a UUID v7, assigned when the entity is registered.
///
/// It embeds a millisecond timestamp, so uids sort approximately by creation time.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uid(Uuid);

impl Uid {
    /// Used where there is no typed entity.
    pub(crate) const NIL: Self = Self(Uuid::nil());

    /// `Uuid::now_v7` takes a process-wide lock inside the `uuid` crate, so call this
    /// only when an entity is registered.
    fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// Returns the UUID.
    #[must_use]
    pub const fn as_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl Display for Uid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl Debug for Uid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Uid({})", self.0)
    }
}

impl Serialize for Uid {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// The kinds of relationship from one entity (the source) to another (the target).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RelationshipType {
    /// The source is contained by the target.
    PartOf,
    /// The source is placed on the target resource.
    RunsOn,
    /// The source is a member of the target group.
    MemberOf,
    /// Data flows from the source to the target.
    ConnectedTo,
}

impl RelationshipType {
    /// Returns the name of the relationship, e.g. `part_of`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PartOf => "part_of",
            Self::RunsOn => "runs_on",
            Self::MemberOf => "member_of",
            Self::ConnectedTo => "connected_to",
        }
    }

    /// Returns true if the scope of the source includes the attributes of the target.
    #[must_use]
    pub const fn is_projected(self) -> bool {
        match self {
            Self::PartOf | Self::RunsOn | Self::MemberOf => true,
            Self::ConnectedTo => false,
        }
    }
}

impl Display for RelationshipType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A relationship to an entity that is already registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Relationship {
    /// The kind of relationship.
    pub r#type: RelationshipType,
    /// The related entity.
    pub target: EntityKey,
    /// The entity types that the declaration allows as a target.
    pub target_types: &'static [&'static str],
}

/// An attribute declared by an entity type.
#[derive(Debug)]
pub struct EntityAttribute {
    /// The key within the entity, e.g. `id`.
    pub key: &'static str,
    /// The attribute as it appears on scopes, where the key has the entity type as a
    /// prefix, e.g. `node.id`.
    pub scope_field: AttributeField,
}

/// Static description of an entity type.
#[derive(Debug)]
pub struct EntityDescriptor {
    /// The entity type, e.g. `pipeline_instance`.
    pub r#type: &'static str,
    /// The attributes, in declaration order.
    pub attributes: &'static [EntityAttribute],
    /// Set when scopes include the uid of the entity.
    pub scope_uid: Option<AttributeField>,
    /// True when the signal resource describes the entity. Such an entity is not
    /// projected onto scopes.
    pub resource: bool,
}

/// A type of entity. Implemented with the
/// [`entity`](otel_arrow_dfe_telemetry_macros::entity) attribute macro.
pub trait Entity {
    /// Description of the entity type.
    const DESCRIPTOR: &'static EntityDescriptor;

    /// The entity type, e.g. `pipeline_instance`.
    const TYPE: &'static str = Self::DESCRIPTOR.r#type;

    /// Returns the attribute values, in descriptor order.
    fn attribute_values(&self) -> Vec<AttributeValue>;

    /// Returns the relationships of the entity, in declaration order.
    fn relationships(&self) -> Vec<Relationship>;
}

/// An additional scope attribute for one entity, such as the user-configured
/// attributes of a node.
///
/// The key is static because it is part of the telemetry schema. Report names that
/// are only known at runtime inside an [`AttributeValue::Map`].
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeAttribute {
    /// The complete scope attribute key. No prefix is added.
    pub key: &'static str,
    /// Short description of the attribute.
    pub brief: &'static str,
    /// The attribute value.
    pub value: AttributeValue,
}

/// The immutable description of a registered entity.
#[derive(Debug)]
pub struct EntityRecord {
    key: EntityKey,
    descriptor: &'static EntityDescriptor,
    values: Vec<AttributeValue>,
    relationships: Vec<Relationship>,
}

impl EntityRecord {
    /// Returns the handle of the entity, which carries its uid.
    #[must_use]
    pub const fn key(&self) -> EntityKey {
        self.key
    }

    /// Returns the entity type.
    #[must_use]
    pub const fn entity_type(&self) -> &'static str {
        self.descriptor.r#type
    }

    /// Returns the entity's own attributes, with keys that have no type prefix.
    pub fn attributes(&self) -> impl Iterator<Item = (&'static str, &AttributeValue)> {
        self.descriptor
            .attributes
            .iter()
            .map(|attribute| attribute.key)
            .zip(&self.values)
    }

    /// Returns the relationships. Their targets are registered for at least as long as
    /// this entity is.
    #[must_use]
    pub fn relationships(&self) -> &[Relationship] {
        &self.relationships
    }

    /// Returns what this entity adds to its own scope and to every scope it is
    /// projected onto.
    fn scope_attributes(&self) -> impl Iterator<Item = (AttributeField, AttributeValue)> {
        let uid = self
            .descriptor
            .scope_uid
            .map(|field| (field, AttributeValue::String(self.key.uid().to_string())));
        let attributes = self
            .descriptor
            .attributes
            .iter()
            .map(|attribute| attribute.scope_field)
            .zip(self.values.iter().cloned());
        uid.into_iter().chain(attributes)
    }
}

/// The part of a registry entry that only typed entities have.
pub(super) struct TypedEntity {
    record: Arc<EntityRecord>,
    /// Every entity on the scope of this one, each after the entities it is related to,
    /// so this one is last. Entities related to this one add these to their own scope.
    projected: Vec<Arc<EntityRecord>>,
    owner_released: bool,
}

impl TypedEntity {
    pub(super) fn record(&self) -> &EntityRecord {
        &self.record
    }

    /// Returns true the first time it is called.
    pub(super) const fn take_owner_reference(&mut self) -> bool {
        !std::mem::replace(&mut self.owner_released, true)
    }
}

/// Descriptors of the scopes of typed entities, by entity type and fields.
///
/// The fields of a scope depend on the relationships of the entity, so they are only
/// known at registration. [`AttributesDescriptor`] is `'static`, so each distinct one
/// is leaked once per registry and then shared. Their number is bounded: types, attribute keys and
/// extra scope keys are all static.
#[derive(Default)]
pub(super) struct ScopeDescriptors(
    HashMap<&'static str, HashMap<&'static [AttributeField], &'static AttributesDescriptor>>,
);

impl ScopeDescriptors {
    fn get_or_create(
        &mut self,
        entity_type: &'static str,
        fields: Vec<AttributeField>,
    ) -> &'static AttributesDescriptor {
        let descriptors = self.0.entry(entity_type).or_default();
        if let Some(descriptor) = descriptors.get(fields.as_slice()) {
            return descriptor;
        }
        let fields: &'static [AttributeField] = fields.leak();
        let descriptor: &'static AttributesDescriptor = Box::leak(Box::new(AttributesDescriptor {
            name: entity_type,
            fields,
        }));
        let _ = descriptors.insert(fields, descriptor);
        descriptor
    }
}

/// An invalid part of a registration. It is left out, except for a target with an
/// undeclared type.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum EntityRejection {
    /// The relationship is dropped.
    #[error("the `{relationship}` target {target} is not a registered typed entity")]
    UnregisteredTarget {
        relationship: RelationshipType,
        target: Uid,
    },
    /// The relationship is kept, because the target exists.
    #[error(
        "the `{relationship}` target {target} has type `{actual}`, but the declaration allows \
         {expected:?}"
    )]
    UndeclaredTargetType {
        relationship: RelationshipType,
        target: Uid,
        actual: &'static str,
        expected: &'static [&'static str],
    },
    /// The second entity is not projected, nor is anything reached only through it. All
    /// relationships are kept.
    #[error("the scope would describe two `{entity_type}` entities, {first} and {second}")]
    ConflictingType {
        entity_type: &'static str,
        first: Uid,
        second: Uid,
    },
    /// The extra scope attribute is left out.
    #[error("the extra scope attribute `{key}` repeats another scope attribute")]
    RepeatedScopeKey { key: &'static str },
}

/// Reports the invalid parts of a registration: panics if `strict`, and logs an error
/// for each of them otherwise.
///
/// Must be called without the registry lock, because logging may look up entities.
pub(crate) fn report_rejections(
    entity_type: &'static str,
    key: EntityKey,
    rejections: &[EntityRejection],
    strict: bool,
) {
    for rejection in rejections {
        assert!(
            !strict,
            "invalid registration of a `{entity_type}` entity: {rejection}"
        );
        otel_error!(
            "registry.entity.invalid",
            entity_type,
            uid = %key.uid(),
            error = %rejection
        );
    }
}

/// Everything about a new entity that can be computed without the registry.
pub(crate) struct NewEntity {
    uid: Uid,
    descriptor: &'static EntityDescriptor,
    values: Vec<AttributeValue>,
    relationships: Vec<Relationship>,
    extra_scope: Vec<ScopeAttribute>,
}

impl NewEntity {
    pub(crate) fn new<E: Entity>(entity: &E, extra_scope: &[ScopeAttribute]) -> Self {
        let values = entity.attribute_values();
        assert_eq!(
            E::DESCRIPTOR.attributes.len(),
            values.len(),
            "entity descriptor and attribute values length must match"
        );
        Self {
            uid: Uid::new(),
            descriptor: E::DESCRIPTOR,
            values,
            relationships: entity.relationships(),
            extra_scope: extra_scope.to_vec(),
        }
    }
}

/// The result of registering a typed entity.
pub(crate) struct RegisteredEntity {
    pub(crate) key: EntityKey,
    pub(crate) scope: Arc<EntityAttributeSet>,
    pub(crate) rejections: Vec<EntityRejection>,
}

impl EntityRegistry {
    fn typed(&self, key: EntityKey) -> Option<&TypedEntity> {
        self.entry(key).and_then(EntityEntry::typed)
    }

    pub(crate) fn typed_record(&self, key: EntityKey) -> Option<Arc<EntityRecord>> {
        self.typed(key).map(|typed| Arc::clone(&typed.record))
    }

    pub(crate) fn typed_records(&self) -> Vec<Arc<EntityRecord>> {
        let mut records = Vec::with_capacity(self.len());
        records.extend(
            self.entities
                .values()
                .filter_map(EntityEntry::typed)
                .map(|typed| Arc::clone(&typed.record)),
        );
        records
    }

    /// Registers a new typed entity, leaving out the parts that are invalid.
    ///
    /// The caller decides how to report the rejections, see [`report_rejections`].
    pub(crate) fn register_typed(&mut self, entity: NewEntity) -> RegisteredEntity {
        let NewEntity {
            uid,
            descriptor,
            values,
            mut relationships,
            extra_scope,
        } = entity;
        let mut rejections = Vec::new();

        relationships.retain(|relationship| {
            let Some(target) = self.typed(relationship.target) else {
                rejections.push(EntityRejection::UnregisteredTarget {
                    relationship: relationship.r#type,
                    target: relationship.target.uid(),
                });
                return false;
            };
            let actual = target.record.entity_type();
            if !relationship.target_types.contains(&actual) {
                rejections.push(EntityRejection::UndeclaredTargetType {
                    relationship: relationship.r#type,
                    target: relationship.target.uid(),
                    actual,
                    expected: relationship.target_types,
                });
            }
            true
        });
        for relationship in &relationships {
            let retained = self.retain(relationship.target);
            debug_assert!(retained, "unregistered targets were dropped above");
        }

        let mut projected = self.project(descriptor, uid, &relationships, &mut rejections);
        let (mut fields, mut scope_values): (Vec<_>, Vec<_>) = projected
            .iter()
            .flat_map(|record| record.scope_attributes())
            .unzip();

        let Self {
            entities,
            scope_descriptors,
            ..
        } = self;
        let mut scope = None;
        let slot = entities.insert_with_key(|slot| {
            let record = Arc::new(EntityRecord {
                key: EntityKey::new(slot, uid),
                descriptor,
                values,
                relationships,
            });
            if !descriptor.resource {
                for (field, value) in record.scope_attributes() {
                    fields.push(field);
                    scope_values.push(value);
                }
                projected.push(Arc::clone(&record));
            }
            for ScopeAttribute { key, brief, value } in extra_scope {
                if fields.iter().any(|field| field.key == key) {
                    rejections.push(EntityRejection::RepeatedScopeKey { key });
                    continue;
                }
                fields.push(AttributeField {
                    key,
                    brief,
                    r#type: value.value_type(),
                });
                scope_values.push(value);
            }
            let attrs = Arc::new(EntityAttributeSet::from_parts(
                scope_descriptors.get_or_create(descriptor.r#type, fields),
                scope_values.into(),
            ));
            scope = Some(Arc::clone(&attrs));
            EntityEntry {
                attrs,
                // The reference of the owner.
                refs: 1,
                kind: EntityKind::Typed(Box::new(TypedEntity {
                    record,
                    projected,
                    owner_released: false,
                })),
            }
        });

        RegisteredEntity {
            key: EntityKey::new(slot, uid),
            scope: scope.expect("set when the entry is inserted"),
            rejections,
        }
    }

    /// Collects the entities whose attributes a new entity takes from its
    /// relationships.
    ///
    /// The entities on the scope of each target were collected when that target was
    /// registered, so this does not walk the chain.
    fn project(
        &self,
        descriptor: &'static EntityDescriptor,
        uid: Uid,
        relationships: &[Relationship],
        rejections: &mut Vec<EntityRejection>,
    ) -> Vec<Arc<EntityRecord>> {
        let mut projected: Vec<Arc<EntityRecord>> = Vec::new();
        let targets = relationships
            .iter()
            .filter(|relationship| relationship.r#type.is_projected())
            .filter_map(|relationship| self.typed(relationship.target))
            .filter(|target| !target.record.descriptor.resource);

        for target in targets {
            // Nearest first, following only the relationships of entities that were
            // accepted. What is reachable only through a rejected entity is skipped with
            // it: the scope must not show the NUMA node of a core that is not on it.
            let start = projected.len();
            let mut reached = vec![target.record.key];
            for candidate in target.projected.iter().rev() {
                if !reached.contains(&candidate.key) {
                    continue;
                }
                let entity_type = candidate.entity_type();
                // The attributes of the new entity itself win over those of a target.
                let first = if entity_type == descriptor.r#type {
                    Some(uid)
                } else {
                    projected
                        .iter()
                        .find(|record| record.entity_type() == entity_type)
                        .map(|record| record.key.uid())
                };
                match first {
                    None => {
                        projected.push(Arc::clone(candidate));
                        reached.extend(
                            candidate
                                .relationships
                                .iter()
                                .filter(|relationship| relationship.r#type.is_projected())
                                .map(|relationship| relationship.target),
                        );
                    }
                    // The same entity, reached through another path, along with
                    // everything behind it.
                    Some(first) if first == candidate.key.uid() => {}
                    Some(first) => rejections.push(EntityRejection::ConflictingType {
                        entity_type,
                        first,
                        second: candidate.key.uid(),
                    }),
                }
            }
            projected[start..].reverse();
        }
        projected
    }
}

#[cfg(test)]
mod tests;
