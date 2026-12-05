// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Reusable machinery for extensions with background fetching.

mod metrics;
mod provider;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub use metrics::new_test_auth_extension_metrics;
pub use metrics::{
    AuthExtensionAcquisitionMetrics, BackgroundProviderMetrics, BackgroundProviderMetricsTracker,
    register_auth_extension_metrics,
};
pub use provider::{
    BackgroundProviderExtension, BackgroundProviderRefreshPolicy, BackgroundProviderSource,
};
