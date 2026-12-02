// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! MySQL database receiver.
//!
//! Configuration, query preparation, value conversion, and native transport
//! preparation behind the opt-in `mysql` feature.

mod config;
mod error;
mod query;
mod session;
pub mod value;
mod worker;

pub use config::{MySqlConnectionConfig, MySqlReceiverConfig};
pub use error::MySqlConfigError;
pub use query::{MySqlParameter, MySqlQueryPlan};
pub use session::{
    MySqlSession, MySqlSessionError, acquire_mysql_credential, prepare_mysql_connection_options,
    validate_mysql_process_configuration,
};
pub use worker::{MySqlOperation, MySqlWorker, MySqlWorkerError};

#[cfg(test)]
mod tests;
