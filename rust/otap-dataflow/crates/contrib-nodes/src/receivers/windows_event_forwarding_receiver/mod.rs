// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Windows Event Forwarding receiver over mutual TLS.
//!
//! This receiver accepts rendered events from Windows Event Collector sources
//! and converts them into OTAP log batches using the shared
//! [`crate::common::windows_event`] layer. Modules are introduced
//! incrementally; configuration, stable subscription identifiers, and source
//! identity authorization with bounded mutual TLS handshakes are available,
//! along with WS-Man routing, request validation, and bounded subscription
//! advertisement encoding, bounded event extraction, and atomic shared event
//! mapping. Bounded local delivery integrates whole-batch downstream feedback
//! with memory-only bookmark commit. A bounded local HTTP/1.1 server integrates
//! mutual TLS, delivery feedback, ingress drain, and shutdown. Enumeration
//! advertises source-scoped committed bookmarks; validated SubscriptionEnd notices
//! preserve progress. Local operational metrics use bounded action/outcome labels.
//! No receiver factory is registered or activated yet.

/// Bounded memory-only bookmark progress and admission state.
pub mod bookmark;

/// Configuration and stable subscription identifiers.
pub mod config;

/// Local delivery admission, downstream feedback, and bookmark commit ordering.
pub mod delivery;

/// Atomic rendered event conversion and synthetic marker filtering.
pub mod event;

/// Identity and authorization of mutually authenticated sources.
pub mod identity;

mod metrics;

/// Bounded local HTTP/1.1 serving and engine control lifecycle.
pub mod server;

/// Mandatory mutual TLS and source authorization for accepted connections.
pub mod tls;

/// Bounded WS-Man text decoding, endpoint routing, and SOAP envelope parsing.
pub mod wsman;
