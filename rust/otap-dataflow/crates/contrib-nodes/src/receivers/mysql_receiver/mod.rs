// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! MySQL database receiver.
//!
//! Side-effect-free configuration, query preparation and value conversion behind
//! the opt-in `mysql` feature.

mod config;
mod error;
mod query;
pub mod value;

pub use config::{MySqlConnectionConfig, MySqlReceiverConfig};
pub use error::MySqlConfigError;
pub use query::{MySqlParameter, MySqlQueryPlan};

#[cfg(test)]
mod tests;
