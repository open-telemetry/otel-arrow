// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Metadata capabilities and their shared vocabulary.
//!
//! Groups the capabilities that look up metadata records from an external
//! source (Kubernetes, a cloud tag service, a database, ...) so a processor can
//! enrich telemetry with them. The capability trait lives in
//! [`metadata_lookup`]; the data types it exchanges live in a private `models`
//! module and are re-exported here.
//!
//! See `crates/contrib-nodes/src/processors/resource_enricher_processor/design.md`
//! for the design.

mod models;

pub mod metadata_lookup;

pub use models::{
    EnrichmentRecord, EnrichmentValue, KeyScalar, LookupKey, MetadataSnapshot, Scalar,
};

#[cfg(test)]
mod tests;
