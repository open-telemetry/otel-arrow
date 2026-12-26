// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! MySQL binding roles over the shared source-query contract.

use super::{MySqlConfigError, MySqlReceiverConfig};
use otel_arrow_dfe_scraper::database::{
    ColumnMetadata, CompiledQuery, DatabaseEndpoint, DatabaseSystem, LogicalSourceId, OutputConfig,
    ScalarValue, SourceQuery, WatermarkConfig,
};
use secrecy::zeroize::Zeroizing;
use serde_json::json;
use std::fmt;

/// Source of one positional parameter; repeated roles occupy separate slots.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MySqlParameter {
    /// The committed signed scalar cursor.
    ScalarInt64,
    /// The committed scalar or composite timestamp at validated live precision.
    Timestamp,
    /// The committed signed composite tie-breaker.
    TieBreaker,
    /// The incremental extra-row probe bound.
    PageLimit,
}

/// Shared query preparation plus MySQL's typed positional binding contract.
#[derive(Clone)]
pub struct MySqlQueryPlan {
    query: CompiledQuery,
    source: SourceQuery,
    parameters: Vec<MySqlParameter>,
    fingerprint: String,
    pub(super) logical_source_id: LogicalSourceId,
}

impl fmt::Debug for MySqlQueryPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MySqlQueryPlan(<redacted>)")
    }
}

impl MySqlQueryPlan {
    /// Prepares the shared read-only query contract without database or filesystem I/O.
    pub fn prepare(config: &MySqlReceiverConfig) -> Result<Self, MySqlConfigError> {
        let output = OutputConfig {
            timestamp_column: config.event_time_column.clone(),
            validation_columns: match config.watermark() {
                WatermarkConfig::Snapshot {} => vec![],
                WatermarkConfig::Scalar { column, .. } => vec![column.clone()],
                WatermarkConfig::Composite { tie_breaker, .. } => vec![tie_breaker.column.clone()],
            },
        };
        let sql = SourceQuery::trim_statement(config.statement(), DatabaseSystem::MySql)
            .map_err(MySqlConfigError::from)?;
        let query = CompiledQuery::compile_receiver(
            sql,
            config.polling().clone(),
            config.watermark(),
            config.checkpoint(),
            output,
        )
        .map_err(|_| {
            MySqlConfigError::new("query does not satisfy the shared query-plan contract")
        })?;
        let source =
            SourceQuery::compile(&query, DatabaseSystem::MySql).map_err(MySqlConfigError::from)?;
        // mysql_async::Conn::prep always runs mysql_common's named-parameter scanner.
        // Fail closed if that scanner would error or rewrite any bytes of execution SQL.
        let execution_bytes = source.execution_sql().as_bytes();
        let parsed = mysql_common::named_params::ParsedNamedParams::parse(execution_bytes)
            .map_err(|_| {
                MySqlConfigError::new("MySQL driver parameter scanner rejected the prepared query")
            })?;
        if !parsed.params().is_empty() || parsed.query() != execution_bytes {
            return Err(MySqlConfigError::new(
                "MySQL driver parameter scanner would rewrite the prepared query",
            ));
        }
        let mut parameters = source
            .parameter_order()
            .iter()
            .map(|&role| match config.watermark() {
                WatermarkConfig::Scalar {
                    initial: ScalarValue::Timestamp(_),
                    ..
                } => MySqlParameter::Timestamp,
                WatermarkConfig::Scalar { .. } => MySqlParameter::ScalarInt64,
                WatermarkConfig::Composite { .. } if role == 0 => MySqlParameter::Timestamp,
                WatermarkConfig::Composite { .. } => MySqlParameter::TieBreaker,
                WatermarkConfig::Snapshot {} => unreachable!("snapshots have no cursor binds"),
            })
            .collect::<Vec<_>>();
        if !matches!(config.watermark(), WatermarkConfig::Snapshot {}) {
            parameters.push(MySqlParameter::PageLimit);
        }
        let mut fingerprint = fingerprint(config, &query, source.fingerprint_sql())?;
        if let Some(context) = &config.source_context {
            fingerprint = context.checkpoint_fingerprint(&fingerprint);
        }
        let connection = config.connection();
        let logical_source_id = LogicalSourceId::new(
            DatabaseSystem::MySql,
            DatabaseEndpoint::Network {
                host: connection.host(),
                port: connection.port(),
                database: connection.database(),
            },
            source.fingerprint_sql(),
            query.watermark(),
            config.source_context.as_ref(),
        );
        Ok(Self {
            query,
            source,
            parameters,
            fingerprint,
            logical_source_id,
        })
    }

    /// Returns shared budgets, watermark and output mapping.
    #[must_use]
    pub const fn query(&self) -> &CompiledQuery {
        &self.query
    }

    /// Returns native SQL for preparation; validate actual result columns before execution.
    #[must_use]
    pub fn driver_sql(&self) -> &str {
        self.source.execution_sql()
    }

    /// Applies the shared result-column contract to the native prepared metadata.
    pub fn validate_columns(&self, columns: &[ColumnMetadata]) -> Result<(), MySqlConfigError> {
        self.source
            .paged_sql(&self.query, columns)
            .map(|_| ())
            .map_err(MySqlConfigError::from)
    }

    /// Returns roles in native placeholder order, including repeated cursor binds.
    #[must_use]
    pub fn parameters(&self) -> &[MySqlParameter] {
        &self.parameters
    }

    /// Returns checkpoint identity, excluding tuning and event-time overrides.
    #[must_use]
    pub fn config_fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Returns max_rows + 1 for incremental probing and snapshot overflow detection.
    ///
    /// Only incremental SQL binds this value. Snapshots must observe EOF within
    /// their row, byte and operation budgets or fail without emitting a prefix.
    #[must_use]
    pub fn page_limit(&self) -> usize {
        self.query.max_rows() + 1
    }
}

fn fingerprint(
    config: &MySqlReceiverConfig,
    query: &CompiledQuery,
    sql: &str,
) -> Result<String, MySqlConfigError> {
    let cursor = match config.watermark() {
        WatermarkConfig::Snapshot {} => json!(["snapshot"]),
        WatermarkConfig::Scalar {
            column,
            bind,
            initial,
        } => json!(["scalar", column, bind, initial]),
        WatermarkConfig::Composite {
            timestamp,
            tie_breaker,
        } => json!([
            "composite",
            timestamp.column,
            timestamp.bind,
            timestamp.initial,
            "UTC",
            tie_breaker.column,
            tie_breaker.bind,
            tie_breaker.initial
        ]),
    };
    let bytes = Zeroizing::new(
        serde_json::to_vec(&(
            "mysql_query_v2",
            config.source_id(),
            (
                config.connection().host(),
                config.connection().port(),
                config.connection().database(),
            ),
            sql,
            cursor,
            (
                "all_columns_v1",
                // Preserve the original mapping in existing checkpoint fingerprints.
                query
                    .watermark()
                    .as_composite()
                    .map(|spec| &spec.timestamp_column),
                &query.output().validation_columns,
            ),
        ))
        .map_err(|_| MySqlConfigError::new("failed to fingerprint MySQL query semantics"))?,
    );
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

#[cfg(test)]
#[path = "query_tests.rs"]
mod tests;
