// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use otel_arrow_dfe_telemetry::common_attributes::ErrorType;

/// Definition of errors that could happen when exporting OTAP batches to Clickhouse
#[derive(thiserror::Error, Debug)]
pub enum ClickhouseExporterError {
    // Generic Arrow errors
    #[error("Arrow error: {0}")]
    Arrow(#[from] arrow::error::ArrowError),

    // Pdata / Otap Record related errors
    #[error("Pdata error: {0}")]
    Child(#[from] otel_arrow_dfe_pdata::error::Error),

    // TLS configuration errors
    #[error("TLS configuration error: {0}")]
    TlsConfig(#[source] std::io::Error),

    // Clickhouse client related errors
    #[error("Table creation error: {error}")]
    TableCreationError { error: String },

    #[error("Clickhouse data insertion request error: {error}")]
    InsertRequestError {
        error: String,
        /// Shared classification of the underlying client error.
        error_type: ErrorType,
    },

    #[error("Clickhouse data insertion response error: {error}")]
    InsertResponseError {
        error: String,
        /// Shared classification of the underlying client error.
        error_type: ErrorType,
    },

    // Data processing errors
    #[error("Missing column: {name}")]
    MissingColumn { name: String },

    #[error("Coercion Error: {error}")]
    CoercionError { error: String },

    #[error("Unsupported Payload Type: {error}")]
    UnsupportedPayload { error: String },

    #[error("Invalid type for column: {name}, expected: {expected}, found: {found}")]
    InvalidColumnType {
        name: String,
        expected: String,
        found: String,
    },
}

impl ClickhouseExporterError {
    /// Classifies a failed insert with the shared `error.type` taxonomy.
    pub fn error_type(&self) -> ErrorType {
        match self {
            Self::InsertRequestError { error_type, .. }
            | Self::InsertResponseError { error_type, .. } => *error_type,
            _ => ErrorType::Other,
        }
    }
}
