// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Shared metadata data types.
//!
//! The lookup key, the record a provider returns, and the snapshot handle
//! that records borrow from. Used by
//! [`MetadataLookup`](super::metadata_lookup::MetadataLookup) and
//! [`ConnectionLookup`](super::metadata_lookup::ConnectionLookup). This module
//! is private; each type is re-exported from [`super`], so consumers reach them
//! at `capability::metadata::<Type>`.

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

/// A lookup key: an AND of `(attribute_name, value)` pairs, in the order of
/// the key shape that produced it.
///
/// Borrowed so the hot path never copies: names come from the consumer's
/// config, values from the Arrow batch.
pub type LookupKey<'a> = &'a [(&'a str, KeyScalar<'a>)];

/// One borrowed attribute value in a [`LookupKey`].
///
/// Values keep their attribute type: `Int(42)` and `Str("42")` are different
/// keys, and providers must not convert one into the other. A key whose value
/// type differs from the type the provider indexes simply misses.
///
/// There is no floating-point variant. Float equality is not reliable enough
/// to identify a record, and leaving it out keeps the type `Eq + Hash`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyScalar<'a> {
    /// UTF-8 string value.
    Str(&'a str),
    /// Signed 64-bit integer value.
    Int(i64),
    /// Boolean value.
    Bool(bool),
    /// Raw bytes value.
    Bytes(&'a [u8]),
}

/// One scalar attribute value, matching the scalar OTAP attribute value
/// types.
#[derive(Clone, Debug, PartialEq)]
pub enum Scalar {
    /// UTF-8 string value.
    Str(String),
    /// Signed 64-bit integer value.
    Int(i64),
    /// 64-bit floating point value.
    Double(f64),
    /// Boolean value.
    Bool(bool),
    /// Raw bytes value.
    Bytes(Vec<u8>),
}

/// One value in an [`EnrichmentRecord`]: a scalar or a flat list of scalars.
/// The provider picks the variant.
#[derive(Clone, Debug, PartialEq)]
pub enum EnrichmentValue {
    /// A single scalar value.
    Scalar(Scalar),
    /// A flat list of scalars (for example a multi-valued attribute).
    Array(Vec<Scalar>),
}

/// A flat map from catalog attribute names (for example `k8s.pod.uid` or
/// `k8s.pod.label.app`) to values.
pub type EnrichmentRecord = HashMap<String, EnrichmentValue>;

/// An opaque, immutable view of a provider's lookup tables.
///
/// A consumer takes one snapshot per batch and passes it to every lookup for
/// that batch, so the whole batch sees one consistent view. Returned records
/// borrow from the snapshot. Only the provider knows the concrete type inside
/// and downcasts it; the type is erased because `#[capability]` traits cannot
/// have associated types.
pub struct MetadataSnapshot(Arc<dyn Any + Send + Sync>);

impl MetadataSnapshot {
    /// Wraps a provider's tables. Called by providers only.
    #[must_use]
    pub fn new<T: Any + Send + Sync>(tables: Arc<T>) -> Self {
        Self(tables)
    }

    /// Returns the provider's tables if they are of type `T`. Called by
    /// providers only.
    #[must_use]
    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.0.downcast_ref::<T>()
    }
}

impl fmt::Debug for MetadataSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetadataSnapshot").finish_non_exhaustive()
    }
}
