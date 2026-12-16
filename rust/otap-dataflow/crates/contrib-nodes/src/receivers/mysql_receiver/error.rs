// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Configuration failures that never retain operator-provided values.

use otel_arrow_dfe_scraper::database::{ConfigError, SourceQueryError};

/// Invalid MySQL configuration, without SQL, endpoints, credentials, or cursor values.
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct MySqlConfigError(String);

impl MySqlConfigError {
    pub(super) fn new(message: &'static str) -> Self {
        Self(message.to_owned())
    }
}

impl From<ConfigError> for MySqlConfigError {
    fn from(error: ConfigError) -> Self {
        // Shared configuration errors describe fields and bounds, never their values.
        Self(error.to_string())
    }
}

impl From<SourceQueryError> for MySqlConfigError {
    fn from(error: SourceQueryError) -> Self {
        Self(error.to_string())
    }
}
