// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Thread-safe catalog of shared capabilities exported by enclosing
//! (engine- and pipeline-group-scoped) extensions.
//!
//! Scoped extensions are instantiated once per scope unit on the controller's
//! dedicated extension runtime. Pipelines running on per-core threads receive a
//! [`ScopedSharedCapabilities`] handle covering their visible enclosing scopes
//! (engine plus their own pipeline group) and seed their build-time
//! [`CapabilityRegistry`] from it.

use super::{CapabilityRegistry, Error, SharedCapabilityEntry};
use otel_arrow_dfe_config::{ExtensionId, PipelineGroupId};
use std::any::TypeId;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};

/// Entries owned by one enclosing scope unit (either the engine or one group).
///
/// Wrapped behind a `Mutex` because `SharedProduce` requires `Send` (not `Sync`)
/// so existing `E: Send + Clone` extension builder bounds remain unchanged. The
/// lock is taken only during pipeline build time when cloning produce closures,
/// never on the data path.
struct ScopedCapabilityLayer {
    extension_ids: HashSet<ExtensionId>,
    entries: Vec<(TypeId, SharedCapabilityEntry)>,
}

/// Handle to shared capabilities visible to a pipeline from enclosing scopes
/// (engine-scoped extensions plus the pipeline's own group-scoped extensions).
#[derive(Clone, Default)]
pub struct ScopedSharedCapabilities {
    layers: Vec<Arc<Mutex<ScopedCapabilityLayer>>>,
}

impl fmt::Debug for ScopedSharedCapabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScopedSharedCapabilities")
            .field("layers", &self.layers.len())
            .finish()
    }
}

impl ScopedSharedCapabilities {
    /// Returns `true` when no enclosing scopes are attached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    /// Seeds all shared capability entries from the attached enclosing scopes into
    /// `registry` and inserts their extension IDs into `known_extensions`.
    ///
    /// # Errors
    ///
    /// Returns an error if two attached scopes declare the same extension ID or
    /// attempt a duplicate `(capability, extension)` registration.
    pub(crate) fn seed_into(
        &self,
        registry: &mut CapabilityRegistry,
        known_extensions: &mut HashSet<ExtensionId>,
    ) -> Result<(), Error> {
        for layer in &self.layers {
            let guard = layer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for ext_id in &guard.extension_ids {
                if !known_extensions.insert(ext_id.clone()) {
                    return Err(Error::ConfigError(Box::new(
                        otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                            error: format!(
                                "extension '{}' conflicts with an enclosing visible extension; extensions cannot shadow one another",
                                ext_id.as_ref()
                            ),
                        },
                    )));
                }
            }
            for (cap_id, entry) in &guard.entries {
                let cloned = SharedCapabilityEntry {
                    extension_id: entry.extension_id.clone(),
                    produce: entry.produce.clone_box(),
                    adapt_as_local: entry.adapt_as_local,
                };
                registry.register_shared(*cap_id, cloned)?;
            }
        }
        Ok(())
    }
}

/// Immutable catalog mapping each pipeline group to its visible enclosing
/// shared extension capabilities (engine-scoped plus that group's own).
#[derive(Clone, Default)]
pub struct ScopedExtensionCatalog {
    engine: Option<Arc<Mutex<ScopedCapabilityLayer>>>,
    groups: Arc<HashMap<PipelineGroupId, Arc<Mutex<ScopedCapabilityLayer>>>>,
}

impl fmt::Debug for ScopedExtensionCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScopedExtensionCatalog")
            .field("has_engine_scope", &self.engine.is_some())
            .field("group_scopes", &self.groups.len())
            .finish()
    }
}

impl ScopedExtensionCatalog {
    /// Constructs a catalog from built engine and per-group capability registries.
    #[must_use]
    pub(crate) fn new(
        engine: Option<(HashSet<ExtensionId>, CapabilityRegistry)>,
        groups: HashMap<PipelineGroupId, (HashSet<ExtensionId>, CapabilityRegistry)>,
    ) -> Self {
        let engine = engine.map(|(extension_ids, registry)| {
            Arc::new(Mutex::new(ScopedCapabilityLayer {
                extension_ids,
                entries: registry.into_shared_entries(),
            }))
        });
        let groups = groups
            .into_iter()
            .map(|(group_id, (extension_ids, registry))| {
                (
                    group_id,
                    Arc::new(Mutex::new(ScopedCapabilityLayer {
                        extension_ids,
                        entries: registry.into_shared_entries(),
                    })),
                )
            })
            .collect();
        Self {
            engine,
            groups: Arc::new(groups),
        }
    }

    /// Returns the shared capabilities visible to regular pipelines in `group_id`,
    /// or `None` when neither the engine nor `group_id` declares scoped extensions.
    #[must_use]
    pub fn for_group(&self, group_id: &PipelineGroupId) -> Option<ScopedSharedCapabilities> {
        let mut layers = Vec::with_capacity(2);
        if let Some(engine) = &self.engine {
            layers.push(Arc::clone(engine));
        }
        if let Some(group) = self.groups.get(group_id) {
            layers.push(Arc::clone(group));
        }
        if layers.is_empty() {
            None
        } else {
            Some(ScopedSharedCapabilities { layers })
        }
    }
}
