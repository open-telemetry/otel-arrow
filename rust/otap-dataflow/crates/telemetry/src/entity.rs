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
use std::collections::HashSet;
use std::fmt::Debug;
use std::sync::Arc;

/// The scope attributes of an entity. The schema name is the entity type.
#[derive(Debug, Clone)]
pub struct EntityAttributeSet {
    uid: Uid,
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

pub(crate) struct EntityEntry {
    /// Shared scope attributes of this entity.
    attrs: Arc<EntityAttributeSet>,
    record: Arc<EntityRecord>,
    /// Every entity on the scope of this one, each after the entities it is related to,
    /// so this one is last. Entities related to this one add these to their own scope.
    projected: Vec<Arc<EntityRecord>>,
    /// The entities that are `part_of` this one.
    children: Vec<EntityKey>,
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
        uid: Uid,
        descriptor: &'static AttributesDescriptor,
        values: Arc<[AttributeValue]>,
    ) -> Self {
        assert_eq!(
            descriptor.fields.len(),
            values.len(),
            "descriptor.fields and attribute values length must match"
        );

        Self {
            uid,
            descriptor,
            values,
        }
    }

    /// Returns the uid of the entity.
    #[must_use]
    pub const fn uid(&self) -> Uid {
        self.uid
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

    /// Returns `root` and its `part_of` descendants, each after its parent. Empty if the
    /// root is not registered.
    pub(crate) fn tree(&self, root: EntityKey) -> Vec<EntityKey> {
        let mut tree = Vec::new();
        let mut pending = vec![root];
        while let Some(key) = pending.pop() {
            if let Some(entry) = self.entry(key) {
                tree.push(key);
                pending.extend(&entry.children);
            }
        }
        tree
    }

    /// Returns an entity outside `tree` that refers to an entity in it, with the
    /// relationship. This looks at every entity.
    pub(crate) fn reference_into(
        &self,
        tree: &[EntityKey],
    ) -> Option<(Arc<EntityRecord>, Relationship)> {
        let tree: HashSet<EntityKey> = tree.iter().copied().collect();
        self.entities
            .values()
            .filter(|entry| !tree.contains(&entry.record.key()))
            .find_map(|entry| {
                entry
                    .record
                    .relationships()
                    .iter()
                    .find(|relationship| tree.contains(&relationship.target))
                    .map(|relationship| (Arc::clone(&entry.record), *relationship))
            })
    }

    /// Removes the entities of a [`Self::tree`] and returns them, so that the caller can
    /// free them without the registry lock.
    pub(crate) fn remove_tree(&mut self, tree: &[EntityKey]) -> Vec<EntityEntry> {
        if let Some(root) = tree.first() {
            self.unlink(*root);
        }
        tree.iter()
            .filter_map(|key| self.entities.remove(key.slot()))
            .collect()
    }

    /// Removes an entity from the children of its parent.
    fn unlink(&mut self, key: EntityKey) {
        let Some(record) = self.get_record(key) else {
            return;
        };
        for parent in record.parents() {
            if let Some(parent) = self.entry_mut(parent) {
                parent.children.retain(|child| *child != key);
            }
        }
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
