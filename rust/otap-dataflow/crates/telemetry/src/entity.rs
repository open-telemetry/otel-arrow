// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! The registry of entities.
//!
//! Entity types are declared with `#[entity(...)]`. Every registration creates a new
//! entity with its own uid and its relationships, see [`Entity`]. An entity is
//! referenced by an [`EntityKey`], through which metric sets and logs use its scope
//! attributes.

mod typed;

pub use typed::{
    Entity, EntityAttribute, EntityDescriptor, EntityRecord, Relationship, RelationshipType,
    ScopeAttribute, Uid,
};
pub(crate) use typed::{NewEntity, report_rejections};

use crate::attributes::{AttributeSetHandler, AttributeValue};
use crate::descriptor::AttributesDescriptor;
use crate::registry::{EntityKey, EntitySlot};
use slotmap::SlotMap;
use std::fmt::Debug;
use std::sync::Arc;

/// The scope attributes of an entity.
#[derive(Debug, Clone)]
pub struct EntityAttributeSet {
    descriptor: &'static AttributesDescriptor,
    values: Arc<[AttributeValue]>,
}

/// A registry of entities.
#[derive(Default)]
pub struct EntityRegistry {
    entities: SlotMap<EntitySlot, EntityEntry>,
    /// Descriptors of the scopes of the entities.
    scope_descriptors: typed::ScopeDescriptors,
}

struct EntityEntry {
    /// Shared scope attributes of this entity.
    attrs: Arc<EntityAttributeSet>,
    /// Number of references held on this entity by its owner, by metric sets, and by
    /// the entities related to it. The entity is removed with the last one, which is
    /// needed for live reconfiguration without registry leaks.
    refs: usize,
    record: Arc<EntityRecord>,
    /// Every entity on the scope of this one, each after the entities it is related to,
    /// so this one is last. Entities related to this one add these to their own scope.
    projected: Vec<Arc<EntityRecord>>,
    owner_released: bool,
}

impl AttributeSetHandler for EntityAttributeSet {
    fn descriptor(&self) -> &'static AttributesDescriptor {
        self.descriptor
    }

    fn attribute_values(&self) -> std::borrow::Cow<'_, [AttributeValue]> {
        std::borrow::Cow::Borrowed(&self.values)
    }
}

impl EntityAttributeSet {
    pub(crate) fn new(
        descriptor: &'static AttributesDescriptor,
        values: Arc<[AttributeValue]>,
    ) -> Self {
        assert_eq!(
            descriptor.fields.len(),
            values.len(),
            "descriptor.fields and attribute values length must match"
        );

        Self { descriptor, values }
    }
}

impl Debug for EntityRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EntityRegistry")
            .field("entities_len", &self.entities.len())
            .finish()
    }
}

impl EntityRegistry {
    fn entry(&self, key: EntityKey) -> Option<&EntityEntry> {
        self.entities
            .get(key.slot())
            .filter(|entry| entry.record.key() == key)
    }

    fn entry_mut(&mut self, key: EntityKey) -> Option<&mut EntityEntry> {
        self.entities
            .get_mut(key.slot())
            .filter(|entry| entry.record.key() == key)
    }

    /// Adds a reference to a registered entity. Returns false if the key was not
    /// found. Each reference must be returned with [`Self::release`].
    #[must_use]
    pub fn retain(&mut self, entity_key: EntityKey) -> bool {
        if let Some(entry) = self.entry_mut(entity_key) {
            entry.refs = entry.refs.saturating_add(1);
            true
        } else {
            false
        }
    }

    /// Releases a reference taken with [`Self::retain`]. Returns true if the key was
    /// found.
    ///
    /// Removing an entity releases its references on its relationship targets, which
    /// may remove them in turn. This is a loop, so a long chain cannot overflow the
    /// stack.
    #[must_use]
    pub fn release(&mut self, entity_key: EntityKey) -> bool {
        let found = self.entry(entity_key).is_some();
        let mut pending = vec![entity_key];
        while let Some(key) = pending.pop() {
            let Some(entry) = self.entry_mut(key) else {
                continue;
            };
            if entry.refs > 1 {
                entry.refs -= 1;
                continue;
            }
            let entry = self.entities.remove(key.slot()).expect("entry exists");
            pending.extend(
                entry
                    .record
                    .relationships()
                    .iter()
                    .map(|relationship| relationship.target),
            );
        }
        found
    }

    /// Releases the owner reference. Returns true if this call released it.
    ///
    /// An entity has one owner, so only the first call for its key releases anything:
    /// [`EntityKey`] is `Copy`, and a second release would take the reference of
    /// another holder.
    #[must_use]
    pub fn unregister(&mut self, entity_key: EntityKey) -> bool {
        let Some(entry) = self.entry_mut(entity_key) else {
            return false;
        };
        if std::mem::replace(&mut entry.owner_released, true) {
            return false;
        }
        self.release(entity_key)
    }

    /// Returns the total number of registered entities.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entities.len()
    }

    /// Returns true if there are no registered entities.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns a reference to the attribute set for the given key, if it exists.
    #[must_use]
    pub fn get(&self, key: EntityKey) -> Option<&EntityAttributeSet> {
        self.entry(key).map(|entry| entry.attrs.as_ref())
    }

    /// Returns a shared attribute set handle for the given key, if it exists.
    #[must_use]
    pub fn get_shared(&self, key: EntityKey) -> Option<Arc<EntityAttributeSet>> {
        self.entry(key).map(|entry| entry.attrs.clone())
    }
}
