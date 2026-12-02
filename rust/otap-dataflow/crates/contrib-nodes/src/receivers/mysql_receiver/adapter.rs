// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Pipeline-local adapter; only bounded owned inputs/results cross the session worker.

use super::{
    MySqlConfigError, MySqlOperation, MySqlQueryPlan, MySqlReceiverConfig, MySqlSession,
    MySqlSessionError, MySqlWorkerError,
    execution::{self, MySqlExecutionError},
    result::MySqlResultError,
};
use async_trait::async_trait;
use otel_arrow_dfe_engine::{
    error::ReceiverErrorKind, local::capability::auth::basic_auth_provider::BasicAuthProvider,
};
use otel_arrow_dfe_scraper::database::{
    ColumnMetadata, CompiledQuery, CompiledWatermark, Cursor, DatabaseSystem, DriverAdapter,
    DriverCancellation, QueryPage, ScalarValue,
};
use std::{sync::Arc, time::Duration};

const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
type Result<T> = std::result::Result<T, MySqlAdapterError>;

/// Redacted adapter failures, with cleanup evidence distinct from availability.
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum MySqlAdapterError {
    /// Side-effect-free query preparation failed.
    #[error(transparent)]
    Configuration(#[from] MySqlConfigError),
    /// A caller substituted SQL, cursor configuration, mapping, or operational budgets.
    #[error("mysql: query does not match the prepared adapter")]
    QueryMismatch,
    /// The caller did not begin an operation or validate this connection first.
    #[error("mysql: operation or connection has not been validated")]
    NotValidated,
    /// Explicit shutdown permanently closed this adapter.
    #[error("mysql: adapter stopped")]
    Stopped,
    /// A native session failure is not itself evidence of completed cleanup.
    #[error(transparent)]
    Session(#[from] MySqlSessionError),
    /// Exact metadata, value, cursor, ordering, or page admission failed.
    #[error(transparent)]
    Result(#[from] MySqlResultError),
    /// Keep the session owner and source binding; replacement is forbidden.
    #[error("mysql: local resource completion unconfirmed: {0}")]
    Cleanup(#[source] MySqlWorkerError),
    /// Availability failed AND the session subsequently confirmed local disposal.
    #[error("mysql: temporarily unavailable; local session disposal confirmed")]
    UnavailableAfterCleanup,
}

impl From<MySqlWorkerError> for MySqlAdapterError {
    fn from(error: MySqlWorkerError) -> Self {
        Self::Session(error.into())
    }
}

impl From<MySqlExecutionError> for MySqlAdapterError {
    fn from(error: MySqlExecutionError) -> Self {
        match error {
            MySqlExecutionError::Session(error) => Self::Session(error),
            MySqlExecutionError::Result(error) => Self::Result(error),
        }
    }
}

/// Cancellation for exactly one operation, including disconnected acquisition.
#[derive(Clone)]
pub struct MySqlCancellation(MySqlOperation);

#[async_trait(?Send)]
impl DriverCancellation for MySqlCancellation {
    type Error = MySqlAdapterError;

    async fn cancel(&self) -> Result<()> {
        self.0.cancel();
        Ok(())
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum State {
    Disconnected,
    Connected,
    Validated,
    Retired,
    Stopped,
}

/// Shared-controller adapter without a factory, scheduler, pool, or checkpoint lease.
pub struct MySqlAdapter {
    config: MySqlReceiverConfig,
    // Immutable, bounded query data crosses the existing owned-worker boundary.
    // Arc avoids copying SQL per poll; it introduces no shared mutable session.
    plan: Arc<MySqlQueryPlan>,
    credentials: Box<dyn BasicAuthProvider>,
    session: Option<MySqlSession>,
    operation: Option<MySqlOperation>,
    state: State,
}

impl Drop for MySqlAdapter {
    fn drop(&mut self) {
        if let Some(mut session) = self.session.take() {
            session.retire();
            // The controller also quarantines its SourceBinding. Never discard
            // the native owner when an externally dropped receiver lost its join.
            std::mem::forget(session);
            otel_arrow_dfe_telemetry::otel_error!(
                "mysql.adapter.owner_quarantined",
                message = "MySQL session cleanup unconfirmed; owner retained until process restart"
            );
        }
    }
}

impl MySqlAdapter {
    /// Prepares exactly this configuration once, without credentials, workers, or I/O.
    pub fn new(
        config: MySqlReceiverConfig,
        credentials: Box<dyn BasicAuthProvider>,
    ) -> Result<Self> {
        let plan = Arc::new(MySqlQueryPlan::prepare(&config)?);
        Ok(Self {
            config,
            plan,
            credentials,
            session: None,
            operation: None,
            state: State::Disconnected,
        })
    }

    /// Returns the same configuration used to prepare the immutable plan.
    #[must_use]
    pub const fn config(&self) -> &MySqlReceiverConfig {
        &self.config
    }

    /// Exposes the shared query, native SQL, bind roles and checkpoint fingerprint.
    ///
    /// These getters contain operator data and must not be logged as diagnostics.
    #[must_use]
    pub fn plan(&self) -> &MySqlQueryPlan {
        &self.plan
    }

    fn start(&mut self, query: &CompiledQuery, require_validated: bool) -> Result<MySqlOperation> {
        let previous = self.state;
        if previous == State::Stopped {
            return Err(MySqlAdapterError::Stopped);
        }
        // Remains retired if this future is abandoned at any later await.
        self.state = State::Retired;
        if previous == State::Retired {
            return Err(MySqlAdapterError::Cleanup(MySqlWorkerError::Retired));
        }
        if !same_query(self.plan.query(), query) {
            return Err(MySqlAdapterError::QueryMismatch);
        }
        if require_validated && previous != State::Validated {
            return Err(MySqlAdapterError::NotValidated);
        }
        let operation = self
            .operation
            .take()
            .ok_or(MySqlAdapterError::NotValidated)?;
        _ = operation.remaining()?;
        Ok(operation)
    }

    async fn connect(&mut self, operation: &MySqlOperation) -> Result<()> {
        self.session = Some(MySqlSession::new(self.plan.query().timeout())?);
        self.session
            .as_mut()
            .ok_or(MySqlAdapterError::NotValidated)?
            .connect(
                operation,
                self.config.connection(),
                self.credentials.as_ref(),
            )
            .await?;
        Ok(())
    }

    async fn dispose(&mut self) -> Result<()> {
        if let Some(session) = self.session.as_mut() {
            // A fresh cleanup budget, not the expired execution/cancellation scope.
            // A dropped/timed-out borrowed shutdown retains the actual owner.
            tokio::time::timeout(CLEANUP_TIMEOUT, session.shutdown())
                .await
                .map_err(|_| MySqlAdapterError::Cleanup(MySqlWorkerError::Deadline))?
                .map_err(MySqlAdapterError::Cleanup)?;
        }
        self.session = None;
        Ok(())
    }

    async fn failed<T>(&mut self, error: MySqlAdapterError) -> Result<T> {
        if matches!(error, MySqlAdapterError::Cleanup(_)) {
            return Err(error);
        }
        self.dispose().await?;
        if self.state != State::Stopped {
            self.state = State::Disconnected;
        }
        Err(match error {
            MySqlAdapterError::Session(MySqlSessionError::Unavailable) => {
                MySqlAdapterError::UnavailableAfterCleanup
            }
            error => error,
        })
    }
}

#[async_trait(?Send)]
impl DriverAdapter for MySqlAdapter {
    type Error = MySqlAdapterError;
    type Cancellation = MySqlCancellation;

    fn system(&self) -> DatabaseSystem {
        DatabaseSystem::MySql
    }

    fn begin_operation(&mut self) -> Result<Self::Cancellation> {
        match self.state {
            State::Stopped => return Err(MySqlAdapterError::Stopped),
            State::Retired => return Err(MySqlAdapterError::Cleanup(MySqlWorkerError::Retired)),
            State::Disconnected | State::Connected | State::Validated => {}
        }
        let timeout = if self.state == State::Disconnected {
            self.config.connection().connect_timeout()
        } else {
            self.plan.query().timeout()
        };
        let operation = MySqlOperation::new(timeout)?;
        self.operation = Some(operation.clone());
        Ok(MySqlCancellation(operation))
    }

    fn is_retryable(error: &Self::Error) -> bool {
        matches!(error, MySqlAdapterError::UnavailableAfterCleanup)
    }

    fn should_pause_source(error: &Self::Error) -> bool {
        matches!(
            error,
            MySqlAdapterError::Configuration(_)
                | MySqlAdapterError::QueryMismatch
                | MySqlAdapterError::NotValidated
                | MySqlAdapterError::Result(_)
                | MySqlAdapterError::Session(
                    MySqlSessionError::Credential
                        | MySqlSessionError::TlsProvider
                        | MySqlSessionError::TlsRoots
                        | MySqlSessionError::Tls
                        | MySqlSessionError::Identity
                        | MySqlSessionError::Authentication
                        | MySqlSessionError::Configuration
                        | MySqlSessionError::ProcessConfiguration
                        | MySqlSessionError::Statement
                        | MySqlSessionError::StatementDeadline
                        | MySqlSessionError::Limit
                        | MySqlSessionError::Protocol
                        | MySqlSessionError::Worker(MySqlWorkerError::Deadline)
                )
        )
    }

    async fn reconnect(&mut self, query: &CompiledQuery) -> Result<()> {
        let result = async {
            let operation = self.start(query, false)?;
            self.dispose().await?;
            self.connect(&operation).await
        }
        .await;
        match result {
            Ok(()) => {
                // The controller must validate fresh metadata before execution.
                self.state = State::Connected;
                Ok(())
            }
            Err(error) => self.failed(error).await,
        }
    }

    async fn validate_query(&mut self, query: &CompiledQuery) -> Result<Vec<ColumnMetadata>> {
        let result = async {
            let operation = self.start(query, false)?;
            if self.session.is_none() {
                self.connect(&operation).await?;
            }
            let plan = Arc::clone(&self.plan);
            let scope = operation.clone();
            // max_execution_time does not cover COM_STMT_PREPARE/metadata waits.
            // Keep the original operation deadline and cancellation inside run.
            let deadline = tokio::time::Instant::now() + query.timeout();
            let work = self
                .session
                .as_mut()
                .ok_or(MySqlAdapterError::NotValidated)?
                .run::<_, MySqlAdapterError>(&operation, move |conn| {
                    Box::pin(async move {
                        execution::prepare(conn, &plan, &scope)
                            .await
                            .map_err(Into::into)
                    })
                });
            let columns = tokio::time::timeout_at(deadline, work)
                .await
                .map_err(|_| MySqlWorkerError::Deadline)??;
            // Timeout polls its inner future first; do not publish a late ready result.
            if tokio::time::Instant::now() >= deadline {
                return Err(MySqlWorkerError::Deadline.into());
            }
            Ok(columns)
        }
        .await;
        match result {
            Ok(columns) => {
                self.state = State::Validated;
                Ok(columns)
            }
            Err(error) => self.failed(error).await,
        }
    }

    async fn execute(
        &mut self,
        query: &CompiledQuery,
        cursor: &Cursor,
        on_failure: &dyn Fn(),
    ) -> Result<QueryPage> {
        let result = async {
            let operation = self.start(query, true)?;
            check_cursor(query, cursor)?;
            let cursor = cursor.clone();
            let plan = Arc::clone(&self.plan);
            let scope = operation.clone();
            self.session
                .as_mut()
                .ok_or(MySqlAdapterError::NotValidated)?
                .run(&operation, move |conn| {
                    Box::pin(async move {
                        execution::execute(conn, &plan, &cursor, &scope)
                            .await
                            .map_err(Into::into)
                    })
                })
                .await
        }
        .await;
        match result {
            Ok(page) => {
                self.state = State::Validated;
                Ok(page)
            }
            Err(error) => {
                on_failure();
                self.failed(error).await
            }
        }
    }

    async fn shutdown(&mut self) -> Result<()> {
        self.state = State::Stopped;
        if let Some(operation) = self.operation.take() {
            operation.cancel();
        }
        self.dispose().await
    }

    fn classify_error(error: &Self::Error) -> ReceiverErrorKind {
        match error {
            MySqlAdapterError::Cleanup(_) | MySqlAdapterError::Stopped => {
                ReceiverErrorKind::Shutdown
            }
            MySqlAdapterError::UnavailableAfterCleanup
            | MySqlAdapterError::Session(MySqlSessionError::Unavailable) => {
                ReceiverErrorKind::Connect
            }
            error if Self::should_pause_source(error) => ReceiverErrorKind::Configuration,
            _ => ReceiverErrorKind::Transport,
        }
    }
}

fn check_cursor(query: &CompiledQuery, cursor: &Cursor) -> Result<()> {
    match cursor {
        Cursor::Snapshot | Cursor::Scalar(ScalarValue::Int64(_)) => {}
        Cursor::Scalar(
            ScalarValue::UInt64(_) | ScalarValue::String(_) | ScalarValue::Timestamp(_),
        ) => {
            return Err(MySqlResultError::Cursor.into());
        }
        Cursor::Composite(value) => {
            // Match the value seam's input bound BEFORE copying across the worker.
            if value.timestamp.len() > 40 {
                return Err(MySqlResultError::Cursor.into());
            }
        }
    }
    query
        .watermark()
        .validate_cursor(cursor)
        .map_err(|_| MySqlResultError::Cursor.into())
}

fn same_query(left: &CompiledQuery, right: &CompiledQuery) -> bool {
    let watermark = match left.watermark() {
        CompiledWatermark::Snapshot => matches!(right.watermark(), CompiledWatermark::Snapshot),
        CompiledWatermark::Scalar(left) => {
            matches!(right.watermark(), CompiledWatermark::Scalar(right)
            if left.column == right.column && left.bind == right.bind && left.initial == right.initial)
        }
        CompiledWatermark::Composite(left) => {
            matches!(right.watermark(), CompiledWatermark::Composite(right)
            if left.timestamp_column == right.timestamp_column && left.timestamp_bind == right.timestamp_bind
                && left.tie_breaker_column == right.tie_breaker_column && left.tie_breaker_bind == right.tie_breaker_bind
                && left.initial == right.initial)
        }
    };
    watermark
        && left.sql() == right.sql()
        && left.interval() == right.interval()
        && left.timeout() == right.timeout()
        && left.fetch_size_rows() == right.fetch_size_rows()
        && left.max_rows() == right.max_rows()
        && left.max_batch_bytes() == right.max_batch_bytes()
        && left.catch_up().max_pages == right.catch_up().max_pages
        && left.catch_up().max_duration == right.catch_up().max_duration
        && left.on_permanent_nack() == right.on_permanent_nack()
        && left.output().timestamp_column == right.output().timestamp_column
        && left.output().validation_columns == right.output().validation_columns
}

#[cfg(test)]
#[path = "adapter_tests.rs"]
mod tests;
