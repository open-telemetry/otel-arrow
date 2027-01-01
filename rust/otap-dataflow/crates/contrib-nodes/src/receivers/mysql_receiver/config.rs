// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Side-effect-free configuration contracts for the MySQL preparation layers.

use super::MySqlConfigError;
use otel_arrow_dfe_scraper::database::{
    CatchUpConfig, CheckpointConfig, Cursor, MAX_QUERY_BYTES, PollingConfig, ScalarValue,
    SourceContext, WatermarkConfig,
};
use rustls_pki_types::ServerName;
use serde::{Deserialize, Deserializer, de::Error as _};
use std::{fmt, path::Path, time::Duration};

/// Configuration with validated shapes and budgets, not executable or safety-checked SQL.
#[derive(Clone)]
pub struct MySqlReceiverConfig {
    source_id: String,
    pub(super) source_context: Option<SourceContext>,
    connection: MySqlConnectionConfig,
    statement: String,
    pub(super) event_time_column: Option<String>,
    polling: PollingConfig,
    watermark: WatermarkConfig,
    checkpoint: CheckpointConfig,
}

impl<'de> Deserialize<'de> for MySqlReceiverConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let StrictInput::Value(raw) = StrictInput::<RawConfig>::deserialize(deserializer).map_err(|_| {
            D::Error::custom(
                "invalid MySQL configuration: check required fields, names, types, and enum values",
            )
        })?;
        Self::prepare(raw).map_err(D::Error::custom)
    }
}

impl fmt::Debug for MySqlReceiverConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MySqlReceiverConfig(<redacted>)")
    }
}

impl MySqlReceiverConfig {
    /// Returns the configured output and checkpoint source name.
    #[must_use]
    pub fn source_id(&self) -> &str {
        &self.source_id
    }

    /// Returns the endpoint and mandatory verified-TLS settings, without credentials.
    #[must_use]
    pub const fn connection(&self) -> &MySqlConnectionConfig {
        &self.connection
    }

    /// Returns unmodified operator SQL for later query preparation, never for diagnostics.
    #[must_use]
    pub fn statement(&self) -> &str {
        &self.statement
    }

    /// Returns the shared polling and catch-up budgets.
    #[must_use]
    pub const fn polling(&self) -> &PollingConfig {
        &self.polling
    }

    /// Returns the shared cursor configuration, not a validated live result contract.
    #[must_use]
    pub const fn watermark(&self) -> &WatermarkConfig {
        &self.watermark
    }

    /// Returns the shared checkpoint policy without opening files or acquiring a lease.
    #[must_use]
    pub const fn checkpoint(&self) -> &CheckpointConfig {
        &self.checkpoint
    }

    fn prepare(raw: RawConfig) -> Result<Self, MySqlConfigError> {
        if raw.source_id.is_empty()
            || raw.source_id.len() > 256
            || !raw
                .source_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return Err(MySqlConfigError::new(
                "source_id must contain 1..256 ASCII letters, digits, underscores, hyphens, or dots",
            ));
        }
        let connection = MySqlConnectionConfig::try_from(raw.connection)?;
        if raw.query.statement.trim().is_empty() || raw.query.statement.len() > MAX_QUERY_BYTES {
            return Err(MySqlConfigError::new(
                "query.statement must be nonempty and within the shared SQL byte limit",
            ));
        }
        let polling = raw.query.polling();
        polling.validate()?;
        validate_timeout(
            polling.timeout,
            "query.timeout must be between 1ms and 5min",
        )?;
        raw.watermark.validate()?;
        if let Some(name) = raw.query.event_time_column.as_deref() {
            _ = raw.watermark.event_time_column(Some(name))?;
            if name.chars().count() > 256 || name.chars().any(char::is_control) {
                return Err(MySqlConfigError::new(
                    "query.event_time_column must contain at most 256 characters without controls",
                ));
            }
        }
        match &raw.watermark {
            WatermarkConfig::Snapshot {} => {}
            WatermarkConfig::Scalar { initial, .. } => match initial {
                ScalarValue::Int64(_) => {}
                ScalarValue::Timestamp(text) if text.len() <= 40 => {
                    Cursor::Scalar(initial.clone())
                        .validate()
                        .map_err(|_| MySqlConfigError::new("invalid MySQL scalar timestamp"))?;
                }
                _ => {
                    return Err(MySqlConfigError::new(
                        "MySQL scalar cursors require a signed int64 or valid timestamp",
                    ));
                }
            },
            WatermarkConfig::Composite {
                timestamp,
                tie_breaker,
            } => {
                Cursor::composite(timestamp.initial.clone(), tie_breaker.initial)
                    .validate()
                    .map_err(|_| {
                        MySqlConfigError::new(
                            "watermark.timestamp.initial must be a supported UTC timestamp",
                        )
                    })?;
            }
        }
        raw.checkpoint.validate()?;
        Ok(Self {
            source_id: raw.source_id,
            source_context: raw.source_context,
            connection,
            statement: raw.query.statement,
            event_time_column: raw.query.event_time_column,
            polling,
            watermark: raw.watermark,
            checkpoint: raw.checkpoint,
        })
    }
}

/// Explicit TCP endpoint and TLS trust settings; verification cannot be disabled.
#[derive(Clone)]
pub struct MySqlConnectionConfig {
    host: String,
    port: u16,
    database: String,
    connect_timeout: Duration,
    tls: TlsConfig,
}

impl<'de> Deserialize<'de> for MySqlConnectionConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let StrictInput::Value(raw) = StrictInput::<RawConnectionConfig>::deserialize(deserializer)
            .map_err(|_| {
                D::Error::custom(
                    "invalid MySQL connection: check required fields, names, and types",
                )
            })?;
        Self::try_from(raw).map_err(D::Error::custom)
    }
}

impl fmt::Debug for MySqlConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MySqlConnectionConfig(<redacted>)")
    }
}

impl MySqlConnectionConfig {
    /// Returns the TCP address and default verified TLS identity.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Returns the explicit TCP port, defaulting to 3306.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Returns the explicitly selected database.
    #[must_use]
    pub fn database(&self) -> &str {
        &self.database
    }

    /// Returns the total budget for a future credential/DNS/TCP/TLS/login attempt.
    #[must_use]
    pub const fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    /// Returns an optional PEM CA path; preparation never reads the file.
    #[must_use]
    pub fn ca_file(&self) -> Option<&Path> {
        self.tls.ca_file.as_deref().map(Path::new)
    }

    /// Returns the verified TLS identity override, or None to use the connection host.
    #[must_use]
    pub fn server_name_override(&self) -> Option<&str> {
        self.tls.server_name_override.as_deref()
    }
}

impl TryFrom<RawConnectionConfig> for MySqlConnectionConfig {
    type Error = MySqlConfigError;

    fn try_from(mut raw: RawConnectionConfig) -> Result<Self, Self::Error> {
        validate_host(
            &mut raw.host,
            "connection.host must be a DNS name or IP address",
        )?;
        if raw.port == 0 {
            return Err(MySqlConfigError::new(
                "connection.port must be between 1 and 65535",
            ));
        }
        if raw.database.trim().is_empty()
            || raw.database.chars().count() > 64
            || raw.database.ends_with(' ')
            || raw
                .database
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\' | '.'))
        {
            return Err(MySqlConfigError::new(
                "connection.database must be a nonempty MySQL database name of at most 64 characters",
            ));
        }
        validate_timeout(
            raw.connect_timeout,
            "connection.connect_timeout must be between 1ms and 5min",
        )?;
        if raw
            .tls
            .ca_file
            .as_ref()
            .is_some_and(|path| path.trim().is_empty() || path.chars().any(char::is_control))
        {
            return Err(MySqlConfigError::new(
                "connection.tls.ca_file must be a nonempty path",
            ));
        }
        if let Some(name) = &mut raw.tls.server_name_override {
            validate_host(
                name,
                "connection.tls.server_name_override must be a DNS name or IP address",
            )?;
        }
        Ok(Self {
            host: raw.host,
            port: raw.port,
            database: raw.database,
            connect_timeout: raw.connect_timeout,
            tls: raw.tls,
        })
    }
}

fn validate_host(value: &mut str, message: &'static str) -> Result<(), MySqlConfigError> {
    _ = ServerName::try_from(&*value).map_err(|_| MySqlConfigError::new(message))?;
    value.make_ascii_lowercase();
    Ok(())
}

fn validate_timeout(value: Duration, message: &'static str) -> Result<(), MySqlConfigError> {
    if !(Duration::from_millis(1)..=Duration::from_secs(300)).contains(&value) {
        return Err(MySqlConfigError::new(message));
    }
    Ok(())
}

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TlsConfig {
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    ca_file: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    server_name_override: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    source_id: String,
    #[serde(default)]
    source_context: Option<SourceContext>,
    connection: RawConnectionConfig,
    query: QueryConfig,
    watermark: WatermarkConfig,
    checkpoint: CheckpointConfig,
}

// Buffer scalar types before String deserialization can coerce YAML values.
// Serde's untagged buffer also retains repeated map entries, unlike a Value
// map, so the raw structs still reject duplicate fields at every nesting level.
#[derive(Deserialize)]
#[serde(untagged)]
enum StrictInput<T> {
    Value(T),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConnectionConfig {
    host: String,
    #[serde(default = "default_port")]
    port: u16,
    database: String,
    #[serde(default = "default_connect_timeout", with = "humantime_serde")]
    connect_timeout: Duration,
    #[serde(default)]
    tls: TlsConfig,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryConfig {
    statement: String,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    event_time_column: Option<String>,
    #[serde(default = "default_interval", with = "humantime_serde")]
    interval: Duration,
    #[serde(default = "default_query_timeout", with = "humantime_serde")]
    timeout: Duration,
    #[serde(default, deserialize_with = "deserialize_optional_fetch_size")]
    fetch_size_rows: Option<usize>,
    max_rows_per_poll: usize,
    #[serde(deserialize_with = "deserialize_bytes")]
    max_batch_bytes: u64,
    #[serde(default)]
    catch_up: CatchUpConfig,
}

impl QueryConfig {
    fn polling(&self) -> PollingConfig {
        PollingConfig {
            interval: self.interval,
            timeout: self.timeout,
            fetch_size_rows: self
                .fetch_size_rows
                .unwrap_or(300.min(self.max_rows_per_poll)),
            max_rows_per_poll: self.max_rows_per_poll,
            max_batch_bytes: self.max_batch_bytes,
            catch_up: self.catch_up,
        }
    }
}

const fn default_port() -> u16 {
    3306
}
const fn default_connect_timeout() -> Duration {
    Duration::from_secs(10)
}
const fn default_interval() -> Duration {
    Duration::from_secs(60)
}
const fn default_query_timeout() -> Duration {
    Duration::from_secs(30)
}

fn deserialize_bytes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    otel_arrow_dfe_config::byte_units::deserialize_u64(deserializer)?
        .ok_or_else(|| D::Error::custom("query.max_batch_bytes must not be null"))
}

fn deserialize_optional_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

fn deserialize_optional_fetch_size<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<usize>, D::Error> {
    usize::deserialize(deserializer).map(Some)
}
