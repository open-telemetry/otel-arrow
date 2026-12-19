// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! The `MetadataLookup` capability.
//!
//! A provider-neutral capability that maps a set of attribute name/value pairs
//! to a metadata record. It does not know whether the pairs came from
//! resource, scope, or record attributes. The provider (an extension) owns
//! discovery and caching; the consumer (a processor) only builds keys and
//! reads records.
//!
//! All methods are synchronous and must return immediately:
//!
//! - [`snapshot`](MetadataLookup::snapshot) and
//!   [`lookup`](MetadataLookup::lookup) run on the hot path, once per batch and
//!   once per lookup respectively.
//! - [`validate_index_spec`](MetadataLookup::validate_index_spec) and
//!   [`set_index_spec`](MetadataLookup::set_index_spec) run at config time
//!   (node build and reload). `set_index_spec` only schedules work.
//!
//! # Index spec lifetime
//!
//! There is no "clear" call. Each capability handle registers under one
//! [`RegistrantId`]. A provider counts, per registrant, the live handles that
//! registered under it, and removes the registrant's spec when the last of
//! those handles drops. So per-core copies of one processor share one spec,
//! and one core shutting down never removes a spec its siblings still use.
//!
//! The `#[capability]` proc macro expands the trait into:
//!
//! - A `pub(crate) mod local` containing the `!Send` `MetadataLookup` trait variant
//! - A `pub(crate) mod shared` containing the `Send + Sync` `MetadataLookup` trait variant
//! - A `SharedAsLocalMetadataLookup` adapter
//! - A zero-sized `pub struct MetadataLookup` registration handle
//! - `local_entry::<E>` / `shared_entry::<E>` factory bridges
//! - A `KNOWN_CAPABILITIES` distributed-slice entry

use super::{EnrichmentRecord, LookupKey, MetadataSnapshot};
use crate::context::PipelineContext;
use otel_arrow_dfe_config::{NodeId, PipelineGroupId, PipelineId};
use otel_arrow_dfe_engine_macros::capability;
use std::net::IpAddr;

/// The attribute names a lookup key is built from (names only, no values).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum KeyShape {
    /// AND of attribute names, in key order. Looked up with
    /// [`MetadataLookup::lookup`].
    Composite(Vec<String>),
    /// The batch's connection peer IP. Looked up with
    /// [`ConnectionLookup::lookup_by_connection`].
    Connection,
}

/// What a consumer asks the provider to index and store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexSpec {
    /// What to index by, one entry per association rule.
    pub key_shapes: Vec<KeyShape>,
    /// Catalog attribute names to store in each [`EnrichmentRecord`]. Exact
    /// names, no wildcards.
    pub record_fields: Vec<String>,
}

/// Why a provider rejected an [`IndexSpec`].
///
/// Returned by [`MetadataLookup::validate_index_spec`] and surfaced as a
/// config error, so a bad name fails at build or reload time instead of
/// causing silent lookup misses.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum IndexSpecError {
    /// A [`KeyShape::Composite`] attribute name is not in the provider's
    /// catalog.
    #[error("key attribute `{attribute}` is not in the metadata provider's catalog")]
    UnknownKeyAttribute {
        /// The rejected attribute name.
        attribute: String,
    },
    /// A record field name is not in the provider's catalog.
    #[error("record field `{field}` is not in the metadata provider's catalog")]
    UnknownRecordField {
        /// The rejected field name.
        field: String,
    },
    /// The spec has a [`KeyShape::Connection`] entry but the provider does
    /// not implement [`ConnectionLookup`].
    #[error("the metadata provider does not support connection lookups")]
    ConnectionSourceUnsupported,
}

/// Identifies who registered an [`IndexSpec`].
///
/// Derived from the consumer's [`PipelineContext`]. It has no core ID, so the
/// per-core copies of one node share one registrant. The deployment
/// generation keeps the spec of a draining generation separate from the spec
/// of the generation that replaces it during a rolling reload.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RegistrantId {
    /// Pipeline group of the consumer node.
    pub pipeline_group: PipelineGroupId,
    /// Pipeline of the consumer node.
    pub pipeline: PipelineId,
    /// Consumer node ID.
    pub node: NodeId,
    /// Deployment generation of the consumer's pipeline.
    pub deployment_generation: u64,
}

impl RegistrantId {
    /// Builds the registrant for the node described by `ctx`.
    #[must_use]
    pub fn from_context(ctx: &PipelineContext) -> Self {
        Self {
            pipeline_group: ctx.pipeline_group_id(),
            pipeline: ctx.pipeline_id(),
            node: ctx.node_id(),
            deployment_generation: ctx.deployment_generation(),
        }
    }
}

/// Looks up metadata records by composite attribute keys.
#[capability(
    name = "metadata_lookup",
    description = "Looks up metadata records by attribute name/value keys"
)]
pub trait MetadataLookup {
    /// Returns the current tables. Take one snapshot per batch and use it
    /// for every lookup in that batch. Cheap (one atomic load or similar).
    fn snapshot(&self) -> MetadataSnapshot;

    /// Looks up the record that matches `key`, or `None`.
    ///
    /// The key is borrowed, so the caller does not allocate. The record
    /// borrows from `snapshot`, so there is no per-lookup reference-count
    /// change. Never blocks.
    fn lookup<'a>(
        &self,
        snapshot: &'a MetadataSnapshot,
        key: LookupKey<'_>,
    ) -> Option<&'a EnrichmentRecord>;

    /// Checks `spec` against the provider's catalog. Call before every
    /// [`set_index_spec`](Self::set_index_spec). Config time only.
    fn validate_index_spec(&self, spec: &IndexSpec) -> Result<(), IndexSpecError>;

    /// Declares what to index and store for `registrant`, replacing that
    /// registrant's previous spec. Config time only; never call from the hot
    /// path. Returns immediately and fills the index in the background.
    ///
    /// `spec` must already have passed
    /// [`validate_index_spec`](Self::validate_index_spec). A handle registers
    /// under one registrant. The registrant's spec is removed when the last
    /// handle that registered under it drops.
    fn set_index_spec(&self, registrant: RegistrantId, spec: &IndexSpec);

    /// Returns `Some` if this provider also implements [`ConnectionLookup`].
    ///
    /// The returned reference borrows from this handle. Do not store it next
    /// to the handle; call this method again when needed (it is cheap).
    fn as_connection_lookup(&self) -> Option<&dyn ConnectionLookup> {
        None
    }
}

/// Optional companion to [`MetadataLookup`] for providers whose records can
/// be found by IP address. Reached through
/// [`MetadataLookup::as_connection_lookup`].
pub trait ConnectionLookup {
    /// Looks up the record for the batch's connection peer IP, or `None`.
    ///
    /// The record borrows from `snapshot`, like [`MetadataLookup::lookup`].
    /// Never blocks.
    fn lookup_by_connection<'a>(
        &self,
        snapshot: &'a MetadataSnapshot,
        peer: IpAddr,
    ) -> Option<&'a EnrichmentRecord>;
}
