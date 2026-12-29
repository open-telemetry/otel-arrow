// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Test-only [`MetadataLookup`] provider.
//!
//! An in-memory provider for tests of the `metadata_lookup` capability and of
//! the components that consume it. Tests insert records directly; there is no
//! discovery loop.
//!
//! It follows the capability contract:
//!
//! - every handle it hands out shares one set of tables and one registrant
//!   map, like a provider declared once for many consumer nodes;
//! - each handle counts towards the registrant it registered under, and a
//!   registrant's spec is removed when its last handle drops;
//! - [`validate_index_spec`](SharedMetadataLookup::validate_index_spec)
//!   checks names against a catalog of exact names and open-namespace
//!   prefixes (for example `k8s.pod.label.`).
//!
//! It allocates an owned key on every lookup. A real provider should avoid
//! that (see the "How the borrowed lookup stays allocation-free" section of
//! `crates/contrib-nodes/src/processors/resource_enricher_processor/design.md`).

use crate::capability::SharedInstanceFactory;
use crate::capability::metadata::metadata_lookup::{
    ConnectionLookup, IndexSpec, IndexSpecError, KeyShape, MetadataLookup, RegistrantId,
};
use crate::capability::metadata::{EnrichmentRecord, KeyScalar, LookupKey, MetadataSnapshot};
use crate::capability::registry::{Capabilities, CapabilityRegistry};
use crate::shared::capability::metadata::metadata_lookup::MetadataLookup as SharedMetadataLookup;
use crate::testing::capability::resolve_bindings_for_test;
use otel_arrow_dfe_config::{CapabilityId, ExtensionId};
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

/// Extension ID that [`TestMetadataProvider::capabilities`] binds
/// `metadata_lookup` to.
pub const TEST_METADATA_PROVIDER_ID: &str = "test_metadata_provider";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum OwnedKeyScalar {
    Str(String),
    Int(i64),
    Bool(bool),
    Bytes(Vec<u8>),
}

impl From<KeyScalar<'_>> for OwnedKeyScalar {
    fn from(value: KeyScalar<'_>) -> Self {
        match value {
            KeyScalar::Str(s) => Self::Str(s.to_owned()),
            KeyScalar::Int(i) => Self::Int(i),
            KeyScalar::Bool(b) => Self::Bool(b),
            KeyScalar::Bytes(b) => Self::Bytes(b.to_vec()),
        }
    }
}

type OwnedLookupKey = Vec<(String, OwnedKeyScalar)>;

fn to_owned_key(key: LookupKey<'_>) -> OwnedLookupKey {
    key.iter()
        .map(|(name, value)| ((*name).to_owned(), OwnedKeyScalar::from(*value)))
        .collect()
}

#[derive(Clone, Default)]
struct Tables {
    by_key: HashMap<OwnedLookupKey, Arc<EnrichmentRecord>>,
    by_ip: HashMap<IpAddr, Arc<EnrichmentRecord>>,
}

struct Registration {
    spec: IndexSpec,
    handles: usize,
}

struct Inner {
    exact_names: HashSet<String>,
    open_prefixes: Vec<String>,
    supports_connection: bool,
    tables: Mutex<Arc<Tables>>,
    registrations: Mutex<HashMap<RegistrantId, Registration>>,
}

impl Inner {
    fn in_catalog(&self, name: &str) -> bool {
        self.exact_names.contains(name)
            || self
                .open_prefixes
                .iter()
                .any(|prefix| name.len() > prefix.len() && name.starts_with(prefix.as_str()))
    }

    fn acquire(&self, registrant: RegistrantId, spec: &IndexSpec) {
        let mut registrations = self.registrations.lock().expect("registrations lock");
        let entry = registrations.entry(registrant).or_insert(Registration {
            spec: IndexSpec::default(),
            handles: 0,
        });
        entry.handles += 1;
        entry.spec = spec.clone();
    }

    fn replace(&self, registrant: &RegistrantId, spec: &IndexSpec) {
        let mut registrations = self.registrations.lock().expect("registrations lock");
        if let Some(entry) = registrations.get_mut(registrant) {
            entry.spec = spec.clone();
        }
    }

    fn release(&self, registrant: &RegistrantId) {
        let mut registrations = self.registrations.lock().expect("registrations lock");
        if let Some(entry) = registrations.get_mut(registrant) {
            entry.handles -= 1;
            if entry.handles == 0 {
                let _ = registrations.remove(registrant);
            }
        }
    }

    fn update_tables(&self, update: impl FnOnce(&mut Tables)) {
        let mut current = self.tables.lock().expect("tables lock");
        let mut next = Tables::clone(&current);
        update(&mut next);
        *current = Arc::new(next);
    }
}

/// In-memory [`MetadataLookup`] provider for tests.
///
/// Clones share all state except the registrant the clone registered under:
/// a clone starts unregistered, like a newly minted capability handle.
pub struct TestMetadataProvider {
    inner: Arc<Inner>,
    registered: Mutex<Option<RegistrantId>>,
}

impl TestMetadataProvider {
    /// Creates a provider whose catalog holds `exact_names` plus any name
    /// that starts with one of `open_prefixes` and has a non-empty rest.
    #[must_use]
    pub fn new(exact_names: &[&str], open_prefixes: &[&str]) -> Self {
        Self {
            inner: Arc::new(Inner {
                exact_names: exact_names.iter().map(|s| (*s).to_owned()).collect(),
                open_prefixes: open_prefixes.iter().map(|s| (*s).to_owned()).collect(),
                supports_connection: false,
                tables: Mutex::new(Arc::new(Tables::default())),
                registrations: Mutex::new(HashMap::new()),
            }),
            registered: Mutex::new(None),
        }
    }

    /// Makes the provider implement [`ConnectionLookup`]. Call before
    /// cloning or handing out handles.
    #[must_use]
    pub fn with_connection_lookup(mut self) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("with_connection_lookup must be called before the provider is shared")
            .supports_connection = true;
        self
    }

    /// Publishes `record` under `key`. Snapshots taken earlier do not see it.
    pub fn insert(&self, key: LookupKey<'_>, record: EnrichmentRecord) {
        let key = to_owned_key(key);
        self.inner.update_tables(|tables| {
            let _ = tables.by_key.insert(key, Arc::new(record));
        });
    }

    /// Publishes `record` under connection peer `ip`. Snapshots taken
    /// earlier do not see it.
    pub fn insert_connection(&self, ip: IpAddr, record: EnrichmentRecord) {
        self.inner.update_tables(|tables| {
            let _ = tables.by_ip.insert(ip, Arc::new(record));
        });
    }

    /// Returns the spec currently registered for `registrant`.
    #[must_use]
    pub fn spec(&self, registrant: &RegistrantId) -> Option<IndexSpec> {
        self.inner
            .registrations
            .lock()
            .expect("registrations lock")
            .get(registrant)
            .map(|r| r.spec.clone())
    }

    /// Returns how many registrants currently have a spec.
    #[must_use]
    pub fn registrant_count(&self) -> usize {
        self.inner
            .registrations
            .lock()
            .expect("registrations lock")
            .len()
    }

    /// Returns the capabilities of one consumer node whose `metadata_lookup`
    /// binding points at this provider. Each call stands for a separate node
    /// (or a separate core of the same node) and yields a new handle.
    #[must_use]
    pub fn capabilities(&self) -> Capabilities {
        let prototype = self.clone();
        let extension_capabilities =
            crate::extension_capabilities!(shared: TestMetadataProvider => [MetadataLookup]);
        let mut registry = CapabilityRegistry::new();
        (extension_capabilities.register_shared)(
            TEST_METADATA_PROVIDER_ID.into(),
            SharedInstanceFactory::new(move || Box::new(prototype.clone()) as Box<dyn Any + Send>),
            &mut registry,
        )
        .expect("register test metadata provider");

        let bindings: HashMap<CapabilityId, ExtensionId> = HashMap::from([(
            <MetadataLookup as crate::capability::ExtensionCapability>::NAME.into(),
            TEST_METADATA_PROVIDER_ID.into(),
        )]);
        let known: HashSet<ExtensionId> = HashSet::from([TEST_METADATA_PROVIDER_ID.into()]);
        resolve_bindings_for_test(&bindings, &registry, &known)
            .expect("resolve test metadata provider binding")
    }
}

impl Clone for TestMetadataProvider {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            registered: Mutex::new(None),
        }
    }
}

impl Drop for TestMetadataProvider {
    fn drop(&mut self) {
        let registered = self
            .registered
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(registrant) = registered {
            self.inner.release(&registrant);
        }
    }
}

impl SharedMetadataLookup for TestMetadataProvider {
    fn snapshot(&self) -> MetadataSnapshot {
        MetadataSnapshot::new(Arc::clone(&self.inner.tables.lock().expect("tables lock")))
    }

    fn lookup<'a>(
        &self,
        snapshot: &'a MetadataSnapshot,
        key: LookupKey<'_>,
    ) -> Option<&'a EnrichmentRecord> {
        let tables = snapshot.downcast_ref::<Tables>()?;
        let key = to_owned_key(key);
        tables.by_key.get(&key).map(Arc::as_ref)
    }

    fn validate_index_spec(&self, spec: &IndexSpec) -> Result<(), IndexSpecError> {
        for shape in &spec.key_shapes {
            match shape {
                KeyShape::Composite(names) => {
                    if let Some(unknown) = names.iter().find(|n| !self.inner.in_catalog(n)) {
                        return Err(IndexSpecError::UnknownKeyAttribute {
                            attribute: unknown.clone(),
                        });
                    }
                }
                KeyShape::Connection if !self.inner.supports_connection => {
                    return Err(IndexSpecError::ConnectionSourceUnsupported);
                }
                KeyShape::Connection => {}
            }
        }
        if let Some(unknown) = spec
            .record_fields
            .iter()
            .find(|f| !self.inner.in_catalog(f))
        {
            return Err(IndexSpecError::UnknownRecordField {
                field: unknown.clone(),
            });
        }
        Ok(())
    }

    fn set_index_spec(&self, registrant: RegistrantId, spec: &IndexSpec) {
        let mut registered = self.registered.lock().expect("registered lock");
        match registered.as_ref() {
            Some(current) if *current == registrant => self.inner.replace(&registrant, spec),
            Some(current) => {
                // The contract allows one registrant per handle; move the
                // handle rather than leak a count on the old registrant.
                self.inner.release(current);
                self.inner.acquire(registrant.clone(), spec);
                *registered = Some(registrant);
            }
            None => {
                self.inner.acquire(registrant.clone(), spec);
                *registered = Some(registrant);
            }
        }
    }

    fn as_connection_lookup(&self) -> Option<&dyn ConnectionLookup> {
        self.inner
            .supports_connection
            .then_some(self as &dyn ConnectionLookup)
    }
}

impl ConnectionLookup for TestMetadataProvider {
    fn lookup_by_connection<'a>(
        &self,
        snapshot: &'a MetadataSnapshot,
        peer: IpAddr,
    ) -> Option<&'a EnrichmentRecord> {
        let tables = snapshot.downcast_ref::<Tables>()?;
        tables.by_ip.get(&peer).map(Arc::as_ref)
    }
}
