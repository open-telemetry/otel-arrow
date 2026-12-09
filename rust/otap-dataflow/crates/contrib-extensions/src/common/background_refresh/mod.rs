// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Reusable machinery for extensions with background fetching.

mod metrics;
mod provider;

#[cfg(test)]
mod tests;

pub use metrics::{
    AuthExtensionMetrics, BackgroundProviderMetrics, BackgroundProviderMetricsTracker,
    register_auth_extension_metrics,
};
#[cfg(test)]
pub use metrics::{
    assert_factory_registers_extension_auth_metrics, new_test_auth_extension_metrics,
};
pub use provider::{
    BackgroundProviderExtension, BackgroundProviderRefreshPolicy, BackgroundProviderSource,
};
