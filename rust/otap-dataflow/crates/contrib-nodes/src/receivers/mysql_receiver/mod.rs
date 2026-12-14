// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! MySQL database receiver.
//!
//! Side-effect-free configuration preparation behind the opt-in `mysql` feature.

mod config;
mod error;

pub use config::{MySqlConnectionConfig, MySqlReceiverConfig};
pub use error::MySqlConfigError;

#[cfg(test)]
mod tests;
