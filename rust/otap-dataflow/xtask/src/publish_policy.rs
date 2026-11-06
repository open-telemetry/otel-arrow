// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Shared crates.io publication policy.

pub(crate) const INDEPENDENT_VERSION_PACKAGES: &[&str] = &["otel-arrow-dfe-pdata-views"];

pub(crate) const PUBLISH_PACKAGES: &[&str] = &[
    "otel-arrow-dfe-admin",
    "otel-arrow-dfe-admin-api",
    "otel-arrow-dfe-admin-types",
    "otel-arrow-dfe-channel",
    "otel-arrow-dfe-component-inventory-syntax",
    "otel-arrow-dfe-config",
    "otel-arrow-dfe-contrib-extensions",
    "otel-arrow-dfe-contrib-nodes",
    "otel-arrow-dfe-controller",
    "otel-arrow-dfe-core-nodes",
    "otel-arrow-dfe-engine",
    "otel-arrow-dfe-engine-macros",
    "otel-arrow-dfe-expohisto",
    "otel-arrow-dfe-filelog-checkpoint",
    "otel-arrow-dfe-pdata",
    "otel-arrow-dfe-pdata-codec",
    "otel-arrow-dfe-pdata-otlp-macros",
    "otel-arrow-dfe-pdata-otlp-model",
    "otel-arrow-dfe-pdata-views",
    "otel-arrow-dfe-otap",
    "otel-arrow-dfe-query-engine",
    "otel-arrow-dfe-query-engine-languages",
    "otel-arrow-dfe-quiver",
    "otel-arrow-dfe-scraper",
    "otel-arrow-dfe-state",
    "otel-arrow-dfe-telemetry",
    "otel-arrow-dfe-telemetry-macros",
    "otel-arrow-dfe-work-coordinator-state",
];
