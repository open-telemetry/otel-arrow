// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Oracle implementation of the database adapter contract.

use super::worker::{NativeWorker, receive};
use async_trait::async_trait;
use chrono::{Datelike, NaiveDate, Timelike};
use oracle::sql_type::{IntervalDS, IntervalYM, OracleType, Timestamp};
use oracle::{Connection, Row as OracleRow};
use otel_arrow_dfe_engine::capability::auth::BasicAuthCredential;
use otel_arrow_dfe_engine::capability::auth::basic_auth_provider::BASIC_AUTH_CREDENTIAL_USABLE_MARGIN;
use otel_arrow_dfe_engine::error::ReceiverErrorKind;
use otel_arrow_dfe_engine::local::capability::auth::basic_auth_provider::BasicAuthProvider;
use otel_arrow_dfe_scraper::database::{
    CellValue, ColumnMetadata, CompiledQuery, CompiledWatermark, CompositeCursor, Cursor,
    CursorRow, DatabaseSystem, DriverAdapter, DriverCancellation, QueryCompletion, QueryPage, Row,
    RowAdmissionError, ScalarValue,
};
use std::mem::size_of;
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock, Weak};

// Oracle client initialization is process-global. The mutex only serializes
// the one-time directory choice when multiple pipeline instances start.
static ORACLE_CLIENT_DIRECTORY: OnceLock<Mutex<Option<String>>> = OnceLock::new();
const MAX_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const QUERY_CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const MAX_TIMESTAMP_COMPONENT_DIGITS: usize = 9;

#[derive(Clone)]
pub(crate) struct OracleAdapterConfig {
    pub(crate) connect_string: String,
    pub(crate) instant_client_dir: String,
}

/// Oracle adapter that reuses one connection across non-overlapping polls.
///
/// Dedicated OS workers own query/session work and native cancellation. Neither
/// worker belongs to Tokio's blocking pool, so stuck native work cannot hold up
/// that runtime's destruction. Shutdown confirms both workers' resource cleanup;
/// the shared controller retains source ownership when its deadline expires.
pub struct OracleAdapter {
    config: OracleAdapterConfig,
    credentials: Box<dyn BasicAuthProvider>,
    worker: Option<NativeWorker<Option<OracleSession>>>,
    cancellation: OracleCancellation,
    stopping_cancellation: Option<NativeWorker<()>>,
    #[cfg(test)]
    discard_gate: Option<tokio::sync::oneshot::Receiver<Result<(), OracleAdapterError>>>,
}

/// One exclusively owned Oracle connection and the query artifacts prepared on it.
struct OracleSession {
    connection: Arc<Connection>,
    prepared: Option<OraclePreparedQuery>,
}

/// Cached statement and immutable decode plan derived from its first result metadata.
struct OraclePreparedQuery {
    statement: oracle::Statement,
    columns: Vec<ColumnMetadata>,
    types: Vec<OracleType>,
    cursor_columns: CursorColumns,
    timestamp_bind_type: Option<OracleType>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScalarKind {
    Int64,
    UInt64,
    String,
    Timestamp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CursorColumns {
    Snapshot,
    Composite {
        timestamp: usize,
        tie_breaker: usize,
    },
    Scalar {
        index: usize,
        kind: ScalarKind,
    },
}

impl OracleAdapter {
    /// Creates an adapter whose connection is opened lazily on first use.
    pub(crate) fn new(
        config: OracleAdapterConfig,
        credentials: Box<dyn BasicAuthProvider>,
    ) -> Self {
        Self {
            config,
            credentials,
            worker: None,
            cancellation: OracleCancellation::default(),
            stopping_cancellation: None,
            #[cfg(test)]
            discard_gate: None,
        }
    }

    /// Acquires a snapshot on the local runtime without delaying cancellation or native work.
    async fn credential(
        &self,
        timeout: std::time::Duration,
    ) -> Result<BasicAuthCredential, OracleAdapterError> {
        let cancelled = self.cancellation.requested.notified();
        self.cancellation.ensure_not_requested()?;
        let credential = tokio::select! {
            biased;
            _ = cancelled => return Err(OracleAdapterError::Cancelled),
            result = tokio::time::timeout(timeout, self.credentials.get_credential()) => {
                result
                    .map_err(|_| OracleAdapterError::CredentialTimeout)?
                    .map_err(|_| OracleAdapterError::CredentialUnavailable)?
            }
        };
        self.cancellation.ensure_not_requested()?;
        if credential.expires_on().is_some_and(|expiry| {
            expiry.saturating_duration_since(std::time::Instant::now())
                <= BASIC_AUTH_CREDENTIAL_USABLE_MARGIN
        }) {
            return Err(OracleAdapterError::CredentialUnavailable);
        }
        Ok(credential)
    }

    /// Runs one synchronous Oracle operation without blocking the local engine core.
    async fn run_blocking<T, F>(
        &mut self,
        query: &CompiledQuery,
        cursor: &Cursor,
        on_failure: &dyn Fn(),
        operation: F,
    ) -> Result<T, OracleAdapterError>
    where
        T: Send + 'static,
        F: FnOnce(
                Option<OracleSession>,
                &OracleAdapterConfig,
                &BasicAuthCredential,
                &CompiledQuery,
                &Cursor,
                &OracleCancellation,
                &dyn Fn(),
            ) -> Result<(OracleSession, T), OracleAdapterError>
            + Send
            + 'static,
    {
        // One budget includes provider waits, queued work, connection startup,
        // every native call, normalization, and transaction completion.
        let deadline = tokio::time::Instant::now() + query.timeout();
        let cancellation = self.cancellation.clone();
        let cleanup_deadline;
        let joined = {
            let work = self.run_blocking_inner(query, cursor, on_failure, operation);
            tokio::pin!(work);
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {}
                result = &mut work => return result,
            }
            cleanup_deadline = tokio::time::Instant::now() + QUERY_CLEANUP_TIMEOUT;
            tokio::time::timeout_at(cleanup_deadline, async {
                // Poll both: cancellation itself may block in OCI, while work
                // may already be unwinding. Neither may outlive a safe retry.
                let (cancelled, completed) = tokio::join!(cancellation.cancel(), work);
                // A native break error still confirms that cancellation
                // returned and dropped its temporary connection reference.
                // Worker/state failures do not confirm native completion.
                match (cancelled, completed) {
                    (
                        Ok(()) | Err(OracleAdapterError::Cancellation(_)),
                        Err(
                            error @ (OracleAdapterError::Worker(_)
                            | OracleAdapterError::CancellationWorker(_)
                            | OracleAdapterError::CancellationState),
                        ),
                    ) => Err(error),
                    (Ok(()) | Err(OracleAdapterError::Cancellation(_)), completed) => {
                        Ok(completed.err().filter(Self::is_deterministic_query_error))
                    }
                    (Err(error), _) => Err(error),
                }
            })
            .await
        };
        let cleaned = matches!(joined, Ok(Ok(_)))
            && cancellation.cleanup_ready()
            && tokio::time::Instant::now() < cleanup_deadline
            && matches!(
                tokio::time::timeout_at(cleanup_deadline, self.discard_session()).await,
                Ok(Ok(()))
            );
        if let Ok(Ok(terminal_error)) = joined
            && cleaned
            && cancellation.cleanup_ready()
            && tokio::time::Instant::now() < cleanup_deadline
        {
            Err(terminal_error.unwrap_or(OracleAdapterError::QueryTimeout))
        } else {
            // Fail closed until shutdown confirms both workers' cleanup. Never
            // let a caller start another generation on unconfirmed native work.
            if let Ok(mut state) = self.cancellation.state.lock() {
                state.stopped = true;
            }
            Err(OracleAdapterError::QueryTimeoutCleanup)
        }
    }

    /// Local contract failures cannot be caused by interrupting an OCI call.
    fn is_deterministic_query_error(error: &OracleAdapterError) -> bool {
        matches!(
            error,
            OracleAdapterError::SourceQuery(_)
                | OracleAdapterError::SnapshotRowLimit { .. }
                | OracleAdapterError::SnapshotNormalizedByteLimit { .. }
                | OracleAdapterError::NormalizedByteLimit { .. }
                | OracleAdapterError::UnsupportedScalarType
                | OracleAdapterError::UnsupportedScalarCharset
                | OracleAdapterError::InvalidScalarCursor
                | OracleAdapterError::ClientAlreadyInitialized
                | OracleAdapterError::ClientDirectoryConflict
                | OracleAdapterError::ConnectDescriptorUnsupported
                | OracleAdapterError::ConnectTimeoutOverride
                | OracleAdapterError::ConnectRetryUnsupported
                | OracleAdapterError::MultipleAddressUnsupported
                | OracleAdapterError::NonFiniteFloat
                | OracleAdapterError::UnsupportedType
                | OracleAdapterError::ResultMetadataChanged
                | OracleAdapterError::MissingCursorColumn
                | OracleAdapterError::DuplicateColumns
                | OracleAdapterError::NullableCursorColumn
                | OracleAdapterError::UnsupportedCursorTimestamp
                | OracleAdapterError::UnsupportedCursorTieBreaker
                | OracleAdapterError::NullCursorValue
                | OracleAdapterError::InvalidCursorValue
                | OracleAdapterError::InvalidCursorTimestamp
                | OracleAdapterError::CursorTimestampPrecisionLoss { .. }
        )
    }

    /// Discards even a session cached just as the operation deadline expired.
    async fn discard_session(&mut self) -> Result<(), OracleAdapterError> {
        #[cfg(test)]
        if let Some(gate) = self.discard_gate.take() {
            receive(gate)
                .await
                .map_err(|error| OracleAdapterError::Worker(error.into()))??;
        }
        if let Some(worker) = &self.worker {
            let dropped = worker
                .run(|session| drop(session.take()))
                .map_err(|error| OracleAdapterError::Worker(error.into()))?;
            receive(dropped)
                .await
                .map_err(|error| OracleAdapterError::Worker(error.into()))?;
        }
        Ok(())
    }

    async fn run_blocking_inner<T, F>(
        &mut self,
        query: &CompiledQuery,
        cursor: &Cursor,
        on_failure: &dyn Fn(),
        operation: F,
    ) -> Result<T, OracleAdapterError>
    where
        T: Send + 'static,
        F: FnOnce(
                Option<OracleSession>,
                &OracleAdapterConfig,
                &BasicAuthCredential,
                &CompiledQuery,
                &Cursor,
                &OracleCancellation,
                &dyn Fn(),
            ) -> Result<(OracleSession, T), OracleAdapterError>
            + Send
            + 'static,
    {
        self.cancellation.ensure_not_requested()?;
        let credential = self.credential(query.timeout()).await?;
        if self.worker.is_none() {
            self.worker = Some(
                NativeWorker::new("oracle-query")
                    .map_err(|error| OracleAdapterError::Worker(error.into()))?,
            );
        }
        let worker = self.worker.as_ref().expect("worker initialized");
        // Clone inputs so queued work owns its data and can outlive this future.
        let config = self.config.clone();
        let query = query.clone();
        let cursor = cursor.clone();
        let cancellation = self.cancellation.clone();
        // Only a failure notification crosses threads; accounting stays on the local core.
        let (failure, mut failed) = tokio::sync::oneshot::channel();
        let result = worker
            .run(move |session| {
                let failure = std::cell::Cell::new(Some(failure));
                let on_failure = || {
                    if let Some(failure) = failure.take() {
                        let _ = failure.send(());
                    }
                };
                let (next, value) = operation(
                    session.take(),
                    &config,
                    &credential,
                    &query,
                    &cursor,
                    &cancellation,
                    &on_failure,
                )?;
                *session = Some(next);
                Ok(value)
            })
            .map_err(|error| OracleAdapterError::Worker(error.into()))?;
        let result = receive(result);
        tokio::pin!(result);
        let result = tokio::select! {
            biased;
            Ok(()) = &mut failed => {
                on_failure();
                result.await
            }
            result = &mut result => result,
        }
        .map_err(|error| OracleAdapterError::Worker(error.into()))?;
        // A known contract failure can finish unwinding after cancellation.
        // Preserve it for the outer cleanup gate; native/cancellation errors
        // still follow cancellation precedence.
        if result
            .as_ref()
            .is_err_and(Self::is_deterministic_query_error)
        {
            return result;
        }
        self.cancellation.ensure_not_requested()?;
        result
    }
}

/// Cancellation shared only between one Oracle blocking worker and its local receiver.
#[derive(Clone, Default)]
pub struct OracleCancellation {
    state: Arc<Mutex<CancellationState>>,
    // Wake local credential waits before a native connection exists to cancel.
    requested: Arc<tokio::sync::Notify>,
    generation: u64,
}

#[derive(Default)]
struct CancellationState {
    requested: bool,
    stopped: bool,
    cancelling: bool,
    // Only native workers may acquire/drop strong connection references.
    connection: Option<Weak<Connection>>,
    worker: Option<NativeWorker<()>>,
    generation: u64,
    #[cfg(test)]
    native_break_error: Option<(OracleErrorCodes, tokio::sync::oneshot::Sender<()>)>,
}

struct ActiveConnection {
    cancellation: OracleCancellation,
}

impl ActiveConnection {
    /// Publishes the active connection so cancellation can interrupt only this operation.
    fn register(
        cancellation: &OracleCancellation,
        connection: &Arc<Connection>,
    ) -> Result<Self, OracleAdapterError> {
        let mut state = cancellation
            .state
            .lock()
            .map_err(|_| OracleAdapterError::CancellationState)?;
        if state.requested || state.stopped || state.generation != cancellation.generation {
            return Err(OracleAdapterError::Cancelled);
        }
        state.connection = Some(Arc::downgrade(connection));
        Ok(Self {
            cancellation: cancellation.clone(),
        })
    }
}

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        // The guard scopes cancellation to the operation that registered this connection.
        if let Ok(mut state) = self.cancellation.state.lock()
            && state.generation == self.cancellation.generation
        {
            state.connection = None;
        }
    }
}

impl OracleCancellation {
    /// Confirms no cancellation still holds native resources for this generation.
    fn cleanup_ready(&self) -> bool {
        self.state.lock().is_ok_and(|state| {
            state.requested
                && !state.stopped
                && !state.cancelling
                && state.generation == self.generation
        })
    }

    /// Checks cancellation before and after one synchronous operation on a native worker.
    fn native_call<T>(
        &self,
        operation: impl FnOnce() -> Result<T, OracleAdapterError>,
    ) -> Result<T, OracleAdapterError> {
        self.ensure_not_requested()?;
        let value = operation()?;
        self.ensure_not_requested()?;
        Ok(value)
    }

    /// Prevents a cancelled operation from opening a connection after cancellation won.
    fn ensure_not_requested(&self) -> Result<(), OracleAdapterError> {
        let state = self
            .state
            .lock()
            .map_err(|_| OracleAdapterError::CancellationState)?;
        if state.requested || state.stopped || state.generation != self.generation {
            Err(OracleAdapterError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn take_worker(&self) -> Result<Option<NativeWorker<()>>, OracleAdapterError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| OracleAdapterError::CancellationState)?;
        state.requested = true;
        state.stopped = true;
        self.requested.notify_waiters();
        Ok(state.worker.take())
    }
}

#[async_trait(?Send)]
impl DriverCancellation for OracleCancellation {
    type Error = OracleAdapterError;

    /// Flags the whole operation and interrupts its native call on a dedicated worker.
    async fn cancel(&self) -> Result<(), Self::Error> {
        let result = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| OracleAdapterError::CancellationState)?;
            if state.stopped {
                return Err(OracleAdapterError::Cancelled);
            }
            if state.generation != self.generation {
                return Ok(());
            }
            state.requested = true;
            self.requested.notify_waiters();
            if state.cancelling {
                return Ok(());
            }
            let Some(connection) = state.connection.clone() else {
                return Ok(());
            };
            if state.worker.is_none() {
                state.worker = Some(
                    NativeWorker::new("oracle-cancel")
                        .map_err(|error| OracleAdapterError::CancellationWorker(error.into()))?,
                );
            }
            state.cancelling = true;
            let cancellation_state = Arc::clone(&self.state);
            #[cfg(test)]
            let native_break_error = state.native_break_error.take();
            let queued = state
                .worker
                .as_ref()
                .expect("cancellation worker initialized")
                .run(move |_| {
                    // Upgrade on this worker so even the last native reference
                    // is dropped off-core when the query completes concurrently.
                    let result = match connection.upgrade() {
                        Some(connection) => connection
                            .break_execution()
                            .map_err(|error| OracleAdapterError::Cancellation(error.into())),
                        None => Ok(()),
                    };
                    // Exercise native failure after dropping the temporary
                    // connection reference, without loading OCI in unit tests.
                    #[cfg(test)]
                    let result = native_break_error.as_ref().map_or(result, |(error, _)| {
                        Err(OracleAdapterError::Cancellation(*error))
                    });
                    cancellation_state
                        .lock()
                        .map_err(|_| OracleAdapterError::CancellationState)?
                        .cancelling = false;
                    #[cfg(test)]
                    if let Some((_, completed)) = native_break_error {
                        _ = completed.send(());
                    }
                    result
                });
            match queued {
                Ok(result) => result,
                Err(error) => {
                    state.cancelling = false;
                    return Err(OracleAdapterError::CancellationWorker(error.into()));
                }
            }
        };
        receive(result)
            .await
            .map_err(|error| OracleAdapterError::CancellationWorker(error.into()))?
    }
}

#[async_trait(?Send)]
impl DriverAdapter for OracleAdapter {
    type Error = OracleAdapterError;
    type Cancellation = OracleCancellation;

    /// Identifies rows from this adapter as Oracle data.
    fn system(&self) -> DatabaseSystem {
        DatabaseSystem::Oracle
    }

    /// Resets operation-local cancellation state before starting native work.
    fn begin_operation(&mut self) -> Result<Self::Cancellation, Self::Error> {
        let mut state = self
            .cancellation
            .state
            .lock()
            .map_err(|_| OracleAdapterError::CancellationState)?;
        if state.stopped {
            return Err(OracleAdapterError::Cancelled);
        }
        if state.cancelling {
            return Err(OracleAdapterError::CancellationState);
        }
        state.generation = state
            .generation
            .checked_add(1)
            .ok_or(OracleAdapterError::CancellationState)?;
        self.cancellation.generation = state.generation;
        state.requested = false;
        state.connection = None;
        drop(state);
        Ok(self.cancellation.clone())
    }

    fn is_retryable(error: &Self::Error) -> bool {
        match error {
            OracleAdapterError::QueryTimeout => true,
            OracleAdapterError::Connect(error)
            | OracleAdapterError::Configure(error)
            | OracleAdapterError::Prepare(error)
            | OracleAdapterError::Query(error)
            | OracleAdapterError::Fetch(error) => {
                transient_native_error(error.oci_code(), error.dpi_code())
            }
            _ => false,
        }
    }

    fn should_pause_source(error: &Self::Error) -> bool {
        matches!(
            error,
            OracleAdapterError::SnapshotRowLimit { .. }
                | OracleAdapterError::SnapshotNormalizedByteLimit { .. }
        )
    }

    async fn reconnect(&mut self, query: &CompiledQuery) -> Result<(), Self::Error> {
        let initial = query.watermark().initial();
        self.run_blocking(query, &initial, &|| {}, reconnect_blocking)
            .await
    }

    /// Prepares the query and validates its live result metadata without fetching rows.
    async fn validate_query(
        &mut self,
        query: &CompiledQuery,
    ) -> Result<Vec<ColumnMetadata>, Self::Error> {
        // Native preparation and metadata inspection stay on the query worker.
        let initial = query.watermark().initial();
        self.run_blocking(query, &initial, &|| {}, validate_blocking)
            .await
    }

    /// Fetches and normalizes one bounded page after the supplied cursor.
    async fn execute(
        &mut self,
        query: &CompiledQuery,
        cursor: &Cursor,
        on_failure: &dyn Fn(),
    ) -> Result<QueryPage, Self::Error> {
        self.run_blocking(query, cursor, on_failure, execute_blocking)
            .await
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        if let Some(worker) = self.cancellation.take_worker()? {
            self.stopping_cancellation = Some(worker);
        }
        // Poll both stops so both channels close before either cleanup can wait.
        // The caller owns the shared deadline and quarantines unconfirmed work.
        let (query, cancellation) = tokio::join!(
            async {
                match self.worker.as_mut() {
                    Some(worker) => worker.stop().await,
                    None => Ok(()),
                }
            },
            async {
                match self.stopping_cancellation.as_mut() {
                    Some(worker) => worker.stop().await,
                    None => Ok(()),
                }
            },
        );
        query.map_err(|error| OracleAdapterError::Worker(error.into()))?;
        cancellation.map_err(|error| OracleAdapterError::CancellationWorker(error.into()))?;
        self.worker = None;
        self.stopping_cancellation = None;
        Ok(())
    }

    /// Maps adapter failures into stable receiver error categories.
    fn classify_error(error: &Self::Error) -> ReceiverErrorKind {
        match error {
            OracleAdapterError::Connect(_) => ReceiverErrorKind::Connect,
            OracleAdapterError::CredentialUnavailable
            | OracleAdapterError::CredentialTimeout
            | OracleAdapterError::Initialize(_)
            | OracleAdapterError::ClientAlreadyInitialized
            | OracleAdapterError::ClientDirectoryConflict
            | OracleAdapterError::ClientInitializationLock
            | OracleAdapterError::ConnectDescriptorUnsupported
            | OracleAdapterError::ConnectTimeoutOverride
            | OracleAdapterError::ConnectRetryUnsupported
            | OracleAdapterError::MultipleAddressUnsupported
            | OracleAdapterError::MissingCursorColumn
            | OracleAdapterError::DuplicateColumns
            | OracleAdapterError::NullableCursorColumn
            | OracleAdapterError::UnsupportedCursorTimestamp
            | OracleAdapterError::UnsupportedCursorTieBreaker
            | OracleAdapterError::InvalidCursorTimestamp
            | OracleAdapterError::CursorTimestampPrecisionLoss { .. }
            | OracleAdapterError::SnapshotRowLimit { .. }
            | OracleAdapterError::SnapshotNormalizedByteLimit { .. }
            | OracleAdapterError::NormalizedByteLimit { .. }
            | OracleAdapterError::ResultMetadataChanged
            | OracleAdapterError::UnsupportedType
            | OracleAdapterError::UnsupportedScalarType
            | OracleAdapterError::InvalidEventTimeColumn
            | OracleAdapterError::UnsupportedScalarCharset
            | OracleAdapterError::InvalidScalarCursor => ReceiverErrorKind::Configuration,
            OracleAdapterError::SourceQuery(_) => ReceiverErrorKind::Configuration,
            OracleAdapterError::Configure(_)
            | OracleAdapterError::QueryTimeout
            | OracleAdapterError::Prepare(_)
            | OracleAdapterError::Query(_)
            | OracleAdapterError::Fetch(_)
            | OracleAdapterError::Convert(_)
            | OracleAdapterError::NullCursorValue
            | OracleAdapterError::InvalidCursorValue => ReceiverErrorKind::Transport,
            OracleAdapterError::CancellationState
            | OracleAdapterError::QueryTimeoutCleanup
            | OracleAdapterError::CancellationWorker(_)
            | OracleAdapterError::Cancellation(_)
            | OracleAdapterError::Cancelled => ReceiverErrorKind::Shutdown,
            OracleAdapterError::NonFiniteFloat | OracleAdapterError::Worker(_) => {
                ReceiverErrorKind::Other
            }
        }
    }
}

/// Allow only explicit availability failures; authentication, SQL and cleanup errors stay terminal.
fn transient_native_error(oci: Option<i32>, dpi: Option<i32>) -> bool {
    matches!(
        oci,
        Some(
            28 | 1012
                | 1033
                | 1034
                | 1089
                | 1090
                | 3113
                | 3114
                | 3135
                | 12170
                | 12514
                | 12516
                | 12519
                | 12520
                | 12528
                | 12537
                | 12541
                | 12543
                | 12547
                | 12571
        )
    ) || matches!(dpi, Some(1010 | 1067 | 1080))
}

/// Replace the failed session on its owning worker before shared code revalidates the query.
fn reconnect_blocking(
    session: Option<OracleSession>,
    config: &OracleAdapterConfig,
    credential: &BasicAuthCredential,
    query: &CompiledQuery,
    _cursor: &Cursor,
    cancellation: &OracleCancellation,
    on_failure: &dyn Fn(),
) -> Result<(OracleSession, ()), OracleAdapterError> {
    cancellation.ensure_not_requested()?;
    drop(session);
    let (session, _active) =
        prepare_session(None, config, credential, query, cancellation, on_failure)?;
    cancellation.native_call(|| finish_session(&session.connection))?;
    Ok((session, ()))
}

/// Performs startup preparation and returns the validated public column metadata.
fn validate_blocking(
    session: Option<OracleSession>,
    config: &OracleAdapterConfig,
    credential: &BasicAuthCredential,
    query: &CompiledQuery,
    cursor: &Cursor,
    cancellation: &OracleCancellation,
    on_failure: &dyn Fn(),
) -> Result<(OracleSession, Vec<ColumnMetadata>), OracleAdapterError> {
    // Executing the prepared SELECT is required because Oracle exposes result
    // metadata on the result set. No row is fetched during startup validation.
    let (mut session, _active) =
        prepare_session(session, config, credential, query, cancellation, on_failure)?;
    ensure_prepared(&mut session, query, cursor, cancellation, on_failure)
        .inspect_err(|_| on_failure())?;
    let columns = session
        .prepared
        .as_ref()
        .expect("query was prepared")
        .columns
        .clone();
    cancellation.native_call(|| finish_session(&session.connection))?;
    Ok((session, columns))
}

/// Executes one prepared page fetch and enforces row and normalized-byte bounds.
fn execute_blocking(
    session: Option<OracleSession>,
    config: &OracleAdapterConfig,
    credential: &BasicAuthCredential,
    query: &CompiledQuery,
    cursor: &Cursor,
    cancellation: &OracleCancellation,
    on_failure: &dyn Fn(),
) -> Result<(OracleSession, QueryPage), OracleAdapterError> {
    let (mut session, _active) =
        prepare_session(session, config, credential, query, cancellation, on_failure)?;
    ensure_prepared(&mut session, query, cursor, cancellation, on_failure)
        .inspect_err(|_| on_failure())?;
    let prepared = session.prepared.as_mut().expect("query was prepared");
    let mut result_set = bind_cursor(
        &mut prepared.statement,
        query,
        cursor,
        prepared.timestamp_bind_type.as_ref(),
        cancellation,
        on_failure,
    )
    .inspect_err(|_| on_failure())?;
    let page = (|| {
        if !metadata_matches(result_set.column_info(), &prepared.columns, &prepared.types) {
            return Err(OracleAdapterError::ResultMetadataChanged);
        }
        let columns = prepared.columns.clone();
        let event_time_index = query
            .output()
            .timestamp_column
            .as_deref()
            .map(|name| {
                columns
                    .iter()
                    .position(|column| column.name.eq_ignore_ascii_case(name))
                    .ok_or(OracleAdapterError::InvalidEventTimeColumn)
            })
            .transpose()?;

        let mut rows = Vec::new();
        let mut payload_bytes = 0;
        let mut completion = QueryCompletion::Incomplete;
        let snapshot = matches!(query.watermark(), CompiledWatermark::Snapshot);
        let committed = cursor.clone();
        for _ in 0..=query.max_rows() {
            cancellation.ensure_not_requested()?;
            let Some(row) = result_set.next() else {
                completion = QueryCompletion::Complete;
                break;
            };
            let row = row.map_err(|error| OracleAdapterError::Fetch(error.into()))?;
            cancellation.ensure_not_requested()?;
            if snapshot && rows.len() == query.max_rows() {
                return Err(OracleAdapterError::SnapshotRowLimit {
                    limit: query.max_rows(),
                });
            }
            let normalized = normalize_row(&row, &prepared.types, event_time_index, cancellation)?;
            cancellation.ensure_not_requested()?;
            let cursor = extract_normalized_watermark(&normalized, prepared.cursor_columns)?;
            if rows.is_empty()
                && !snapshot
                && cursor
                    .compare(&committed)
                    .map_err(|_| OracleAdapterError::InvalidCursorValue)?
                    != std::cmp::Ordering::Greater
            {
                return Err(OracleAdapterError::InvalidCursorValue);
            }
            let pushed = match push_bounded_row(
                &mut rows,
                &mut payload_bytes,
                CursorRow {
                    row: normalized,
                    cursor,
                },
                query.max_rows(),
                query.max_normalized_bytes(),
            ) {
                Ok(pushed) => pushed,
                Err(OracleAdapterError::NormalizedByteLimit { limit, .. }) if snapshot => {
                    return Err(OracleAdapterError::SnapshotNormalizedByteLimit {
                        rows: rows.len(),
                        limit,
                    });
                }
                Err(error) => return Err(error),
            };
            if !pushed {
                if snapshot {
                    return Err(OracleAdapterError::SnapshotNormalizedByteLimit {
                        rows: rows.len(),
                        limit: query.max_normalized_bytes(),
                    });
                }
                break;
            }
        }
        Ok(QueryPage {
            completion,
            columns,
            rows,
        })
    })()
    .inspect_err(|_| on_failure())?;
    drop(result_set);
    cancellation
        .native_call(|| finish_session(&session.connection))
        .inspect_err(|_| on_failure())?;

    Ok((session, page))
}

/// Preserves Oracle's vector-header charge and native error classification.
fn push_bounded_row(
    rows: &mut Vec<CursorRow>,
    payload_bytes: &mut u64,
    row: CursorRow,
    max_rows: usize,
    limit: u64,
) -> Result<bool, OracleAdapterError> {
    let header = size_of::<Vec<CursorRow>>() as u64;
    otel_arrow_dfe_scraper::database::push_bounded_row(
        rows,
        payload_bytes,
        row,
        max_rows,
        limit.saturating_sub(header),
    )
    .map_err(|error| match error {
        RowAdmissionError::InvalidCursor => OracleAdapterError::InvalidCursorValue,
        RowAdmissionError::Limit { normalized_bytes } => OracleAdapterError::NormalizedByteLimit {
            normalized_bytes: normalized_bytes.saturating_add(header),
            limit,
        },
    })
}

#[cfg(test)]
mod source_boundary_tests {
    use super::*;

    fn row(id: i64) -> CursorRow {
        CursorRow {
            row: Row {
                values: vec![CellValue::Int64(id)],
            },
            cursor: ScalarValue::Int64(id).into(),
        }
    }

    /// Scenario: A duplicated key is the successor of a full row-limited Oracle page.
    /// Guarantees: Validation happens before deferral, and a valid successor is not appended.
    #[test]
    fn row_limit_requires_a_strict_successor() {
        let mut rows = Vec::new();
        let mut bytes = 0;
        assert!(push_bounded_row(&mut rows, &mut bytes, row(1), 1, 4096).unwrap());
        let retained = bytes;
        assert!(matches!(
            push_bounded_row(&mut rows, &mut bytes, row(1), 1, 4096),
            Err(OracleAdapterError::InvalidCursorValue)
        ));
        assert!(!push_bounded_row(&mut rows, &mut bytes, row(2), 1, 4096).unwrap());
        assert_eq!(rows.len(), 1);
        assert_eq!(bytes, retained);
    }

    /// Scenario: Exactly one normalized row fits but a second row shares its cursor.
    /// Guarantees: Duplicate detection precedes the byte cut and leaves the prefix unchanged.
    #[test]
    fn byte_limit_requires_a_strict_successor() {
        let limit = size_of::<Vec<CursorRow>>() as u64 + row(1).row.normalized_size()
            - size_of::<Row>() as u64
            + size_of::<CursorRow>() as u64;
        let mut rows = Vec::new();
        let mut bytes = 0;
        assert!(push_bounded_row(&mut rows, &mut bytes, row(1), 2, limit).unwrap());
        let retained = bytes;
        assert!(matches!(
            push_bounded_row(&mut rows, &mut bytes, row(1), 2, limit),
            Err(OracleAdapterError::InvalidCursorValue)
        ));
        assert!(!push_bounded_row(&mut rows, &mut bytes, row(2), 2, limit).unwrap());
        assert_eq!(rows.len(), 1);
        assert_eq!(bytes, retained);
    }

    /// Scenario: Oracle's vector header overflows the first row's fixed accounted overhead.
    /// Guarantees: Admission rejects the row without allocating or changing the payload counter.
    #[test]
    fn header_accounting_overflow_rejects_the_first_row() {
        let mut rows = Vec::new();
        let mut bytes = u64::MAX - size_of::<Vec<CursorRow>>() as u64 + 1;
        let before = bytes;
        assert!(matches!(
            push_bounded_row(&mut rows, &mut bytes, row(1), 2, u64::MAX),
            Err(OracleAdapterError::NormalizedByteLimit { .. })
        ));
        assert!(rows.is_empty());
        assert_eq!(rows.capacity(), 0);
        assert_eq!(bytes, before);
    }

    /// Scenario: A valid Oracle prefix has fixed overhead leaving no room for a successor.
    /// Guarantees: Overflow defers the row while preserving both the prefix and header-free counter.
    #[test]
    fn overflowing_successor_preserves_oracle_payload() {
        let header = size_of::<Vec<CursorRow>>() as u64;
        let mut bytes = u64::MAX
            - header
            - size_of::<CursorRow>() as u64
            - otel_arrow_dfe_scraper::database::row_heap_bytes(&row(1));
        let mut rows = Vec::new();
        assert!(push_bounded_row(&mut rows, &mut bytes, row(1), 1, u64::MAX).unwrap());
        let before = bytes;
        let capacity = rows.capacity();
        assert!(!push_bounded_row(&mut rows, &mut bytes, row(2), 2, u64::MAX).unwrap());
        assert_eq!(rows, vec![row(1)]);
        assert_eq!(rows.capacity(), capacity);
        assert_eq!(bytes, before);
    }
}

/// Binds the committed cursor through Oracle named parameters.
///
/// The cursor is never interpolated into SQL text. Normal polling binds the
/// exact cursor-column type discovered from Oracle metadata, preserving both
/// timezone semantics and index-compatible comparisons.
fn bind_cursor<'a>(
    statement: &'a mut oracle::Statement,
    query: &CompiledQuery,
    cursor: &Cursor,
    timestamp_type: Option<&OracleType>,
    cancellation: &OracleCancellation,
    on_failure: &dyn Fn(),
) -> Result<oracle::ResultSet<'a, OracleRow>, OracleAdapterError> {
    cancellation.ensure_not_requested()?;
    query
        .watermark()
        .validate_cursor(cursor)
        .map_err(|_| OracleAdapterError::InvalidScalarCursor)?;
    let result = match (query.watermark(), cursor) {
        (CompiledWatermark::Snapshot, Cursor::Snapshot) => statement.query_named(&[]),
        (CompiledWatermark::Composite(watermark), Cursor::Composite(cursor)) => {
            let timestamp_type =
                timestamp_type.ok_or(OracleAdapterError::UnsupportedCursorTimestamp)?;
            let timestamp =
                cursor_bind_timestamp(parse_cursor_timestamp(&cursor.timestamp)?, timestamp_type)?;
            let timestamp_bind = (&timestamp, timestamp_type);
            statement.query_named(&[
                (watermark.timestamp_bind.as_str(), &timestamp_bind),
                (watermark.tie_breaker_bind.as_str(), &cursor.tie_breaker),
            ])
        }
        (CompiledWatermark::Scalar(watermark), Cursor::Scalar(value)) => {
            validate_scalar_value(value)?;
            let bind = watermark.bind.as_str();
            match value {
                ScalarValue::Int64(value) => statement.query_named(&[(bind, value)]),
                ScalarValue::UInt64(value) => statement.query_named(&[(bind, value)]),
                ScalarValue::String(value) => statement.query_named(&[(bind, value)]),
                ScalarValue::Timestamp(value) => {
                    let timestamp_type =
                        timestamp_type.ok_or(OracleAdapterError::UnsupportedCursorTimestamp)?;
                    let timestamp =
                        cursor_bind_timestamp(parse_cursor_timestamp(value)?, timestamp_type)?;
                    statement.query_named(&[(bind, &(&timestamp, timestamp_type))])
                }
            }
        }
        _ => return Err(OracleAdapterError::InvalidScalarCursor),
    }
    .map_err(|error| OracleAdapterError::Query(error.into()))?;
    cancellation
        .ensure_not_requested()
        .inspect_err(|_| on_failure())?;
    Ok(result)
}

/// Parses cursor text without overflow or lossy numeric narrowing in the driver.
pub(super) fn parse_cursor_timestamp(text: &str) -> Result<Timestamp, OracleAdapterError> {
    // oracle 0.6.3 uses unchecked numeric accumulation and narrowing casts.
    // Nine digits fit every intermediate type and avoid fractional truncation.
    let mut digits = 0;
    for byte in text.bytes() {
        if byte.is_ascii_digit() {
            digits += 1;
            if digits > MAX_TIMESTAMP_COMPONENT_DIGITS {
                return Err(OracleAdapterError::InvalidCursorTimestamp);
            }
        } else {
            digits = 0;
        }
    }
    Timestamp::from_str(text).map_err(|_| OracleAdapterError::InvalidCursorTimestamp)
}

/// Canonicalizes configuration cursors so equivalent offsets share identity.
pub(super) fn normalize_cursor_timestamp(text: &str) -> Result<String, OracleAdapterError> {
    cursor_bind_timestamp(parse_cursor_timestamp(text)?, &OracleType::TimestampTZ(9))
        .map(|timestamp| timestamp.to_string())
}

/// Reuses Oracle's exact cursor-column type and precision for normal polling.
fn cursor_bind_type(source_type: &OracleType) -> Result<OracleType, OracleAdapterError> {
    match source_type {
        OracleType::Date => Ok(source_type.clone()),
        OracleType::Timestamp(precision)
        | OracleType::TimestampTZ(precision)
        | OracleType::TimestampLTZ(precision)
            if *precision <= 9 =>
        {
            Ok(source_type.clone())
        }
        _ => Err(OracleAdapterError::UnsupportedCursorTimestamp),
    }
}

/// Normalizes cursors to UTC, rejecting lossy conversion to the source precision.
fn cursor_bind_timestamp(
    timestamp: Timestamp,
    target_type: &OracleType,
) -> Result<Timestamp, OracleAdapterError> {
    let (precision, zoned) = match target_type {
        OracleType::Date => (0, false),
        OracleType::Timestamp(precision) if *precision <= 9 => (*precision, false),
        OracleType::TimestampTZ(precision) | OracleType::TimestampLTZ(precision)
            if *precision <= 9 =>
        {
            (*precision, true)
        }
        _ => return Err(OracleAdapterError::UnsupportedCursorTimestamp),
    };
    let (year, month, day, hour, minute, second, nanosecond) = if timestamp.with_tz() {
        let local = NaiveDate::from_ymd_opt(timestamp.year(), timestamp.month(), timestamp.day())
            .and_then(|date| {
                date.and_hms_nano_opt(
                    timestamp.hour(),
                    timestamp.minute(),
                    timestamp.second(),
                    timestamp.nanosecond(),
                )
            })
            .ok_or(OracleAdapterError::InvalidCursorTimestamp)?;
        let utc = local
            .checked_sub_signed(chrono::TimeDelta::seconds(i64::from(timestamp.tz_offset())))
            .ok_or(OracleAdapterError::InvalidCursorTimestamp)?;
        (
            utc.year(),
            utc.month(),
            utc.day(),
            utc.hour(),
            utc.minute(),
            utc.second(),
            utc.nanosecond(),
        )
    } else {
        (
            timestamp.year(),
            timestamp.month(),
            timestamp.day(),
            timestamp.hour(),
            timestamp.minute(),
            timestamp.second(),
            timestamp.nanosecond(),
        )
    };
    let scale = 10_u32.pow(u32::from(9 - precision));
    if nanosecond % scale != 0 {
        return Err(OracleAdapterError::CursorTimestampPrecisionLoss { precision });
    }
    let timestamp = Timestamp::new(year, month, day, hour, minute, second, nanosecond)
        .and_then(|timestamp| timestamp.and_prec(precision))
        .map_err(|_| OracleAdapterError::InvalidCursorTimestamp)?;
    if zoned {
        timestamp
            .and_tz_offset(0)
            .map_err(|_| OracleAdapterError::InvalidCursorTimestamp)
    } else {
        Ok(timestamp)
    }
}

/// Builds and caches the statement and decode plan once per connection.
fn ensure_prepared(
    session: &mut OracleSession,
    query: &CompiledQuery,
    cursor: &Cursor,
    cancellation: &OracleCancellation,
    on_failure: &dyn Fn(),
) -> Result<(), OracleAdapterError> {
    cancellation.ensure_not_requested()?;
    // Oracle caches metadata on reused statements. Describe the source anew on
    // every page so views and wildcard projections cannot silently change shape.
    let source =
        otel_arrow_dfe_scraper::database::SourceQuery::compile(query, DatabaseSystem::Oracle)?;
    let mut discovery = session
        .connection
        .statement(source.sql())
        .fetch_array_size(1)
        .prefetch_rows(0)
        .build()
        .map_err(|error| OracleAdapterError::Prepare(error.into()))?;
    let discovery_type = OracleType::TimestampTZ(9);
    let result_set = bind_cursor(
        &mut discovery,
        query,
        cursor,
        Some(&discovery_type),
        cancellation,
        on_failure,
    )
    .inspect_err(|_| on_failure())?;
    let metadata = (|| {
        let (columns, types) = result_metadata(result_set.column_info())?;
        let cursor_columns = validate_cursor_columns(result_set.column_info(), query)?;
        let timestamp_bind_type = timestamp_type_for_cursor(cursor_columns, &types)?;
        Ok::<_, OracleAdapterError>((columns, types, cursor_columns, timestamp_bind_type))
    })()
    .inspect_err(|_| on_failure())?;
    drop(result_set);
    drop(discovery);
    let (columns, types, cursor_columns, timestamp_bind_type) = metadata;
    (|| {
        if let Some(prepared) = &session.prepared {
            if prepared.columns != columns || prepared.types != types {
                return Err(OracleAdapterError::ResultMetadataChanged);
            }
            return Ok(());
        }

        cancellation.ensure_not_requested()?;
        let fetch_rows = bounded_fetch_array_size(&types, query);
        let sql = source.paged_sql(query, &columns)?;
        let statement = session
            .connection
            .statement(&sql)
            .fetch_array_size(fetch_rows)
            // Prefetch owns a second native row buffer outside the calculated byte budget.
            .prefetch_rows(0)
            .build()
            .map_err(|error| OracleAdapterError::Prepare(error.into()))?;
        cancellation
            .ensure_not_requested()
            .inspect_err(|_| on_failure())?;
        session.prepared = Some(OraclePreparedQuery {
            statement,
            columns,
            types,
            cursor_columns,
            timestamp_bind_type,
        });
        Ok(())
    })()
    .inspect_err(|_| on_failure())
}

/// Caps native fetch rows by configured row, fetch, and normalized-memory limits.
fn bounded_fetch_array_size(types: &[OracleType], query: &CompiledQuery) -> u32 {
    let row_bytes = types.iter().fold(
        (size_of::<Row>() + types.len() * size_of::<CellValue>()) as u64,
        |total, data_type| total.saturating_add(max_normalized_value_bytes(data_type)),
    );
    let byte_limited = query.max_normalized_bytes() / row_bytes.max(1);
    let rows = (query.max_rows() as u64)
        .min(query.fetch_size_rows() as u64)
        .min(byte_limited)
        .max(1);
    rows as u32
}

/// Returns a conservative maximum normalized payload for one supported Oracle value.
fn max_normalized_value_bytes(data_type: &OracleType) -> u64 {
    match data_type {
        OracleType::Varchar2(bytes) | OracleType::Char(bytes) | OracleType::Raw(bytes) => {
            u64::from(*bytes)
        }
        OracleType::NVarchar2(characters) | OracleType::NChar(characters) => {
            u64::from(*characters).saturating_mul(4)
        }
        OracleType::Rowid => 128,
        OracleType::Number(_, _)
        | OracleType::Float(_)
        | OracleType::Date
        | OracleType::Timestamp(_)
        | OracleType::TimestampTZ(_)
        | OracleType::TimestampLTZ(_)
        | OracleType::IntervalDS(_, _)
        | OracleType::IntervalYM(_) => 128,
        OracleType::BinaryFloat
        | OracleType::BinaryDouble
        | OracleType::Int64
        | OracleType::UInt64 => 8,
        OracleType::Boolean => 1,
        // Unsupported types are rejected before this estimate is used.
        _ => 0,
    }
}

/// Validates that both cursor columns exist with deterministic supported types.
fn validate_cursor_columns(
    columns: &[oracle::ColumnInfo],
    query: &CompiledQuery,
) -> Result<CursorColumns, OracleAdapterError> {
    let described = columns
        .iter()
        .map(|column| (column.name().to_owned(), column.oracle_type().clone()))
        .collect::<Vec<_>>();
    let plan = validate_described_watermark(&described, query.watermark())?;
    validate_event_time_metadata(&described, query.output().timestamp_column.as_deref())?;
    Ok(plan)
}

fn validate_event_time_metadata(
    columns: &[(String, OracleType)],
    event_time_column: Option<&str>,
) -> Result<(), OracleAdapterError> {
    if let Some(name) = event_time_column
        && !columns.iter().any(|(column, kind)| {
            column.eq_ignore_ascii_case(name)
                && matches!(
                    kind,
                    OracleType::Date
                        | OracleType::Timestamp(_)
                        | OracleType::TimestampTZ(_)
                        | OracleType::TimestampLTZ(_)
                )
        })
    {
        return Err(OracleAdapterError::InvalidEventTimeColumn);
    }
    Ok(())
}

fn validate_described_watermark(
    columns: &[(String, OracleType)],
    watermark: &CompiledWatermark,
) -> Result<CursorColumns, OracleAdapterError> {
    match watermark {
        CompiledWatermark::Snapshot => Ok(CursorColumns::Snapshot),
        CompiledWatermark::Composite(spec) => {
            let (timestamp, tie_breaker) = validate_described_cursor_columns(columns, spec)?;
            Ok(CursorColumns::Composite {
                timestamp,
                tie_breaker,
            })
        }
        CompiledWatermark::Scalar(spec) => {
            let index = cursor_column_index(columns, &spec.column)?;
            let kind = match (&spec.initial, &columns[index].1) {
                (ScalarValue::Int64(_), OracleType::Int64 | OracleType::Number(1..=19, 0)) => {
                    ScalarKind::Int64
                }
                (ScalarValue::UInt64(_), OracleType::UInt64 | OracleType::Number(1..=20, 0)) => {
                    ScalarKind::UInt64
                }
                (ScalarValue::String(_), OracleType::Varchar2(_)) => ScalarKind::String,
                (
                    ScalarValue::Timestamp(_),
                    OracleType::Date
                    | OracleType::Timestamp(_)
                    | OracleType::TimestampTZ(_)
                    | OracleType::TimestampLTZ(_),
                ) => ScalarKind::Timestamp,
                _ => return Err(OracleAdapterError::UnsupportedScalarType),
            };
            Ok(CursorColumns::Scalar { index, kind })
        }
    }
}

/// Bounds scalar values and excludes Oracle's empty-string-as-NULL behavior.
pub(super) fn validate_scalar_value(value: &ScalarValue) -> Result<(), OracleAdapterError> {
    value
        .validate()
        .map_err(|_| OracleAdapterError::InvalidScalarCursor)?;
    match value {
        ScalarValue::String(text) if text.is_empty() || text.contains('\0') => {
            Err(OracleAdapterError::InvalidScalarCursor)
        }
        ScalarValue::Timestamp(text) => parse_cursor_timestamp(text).map(|_| ()),
        _ => Ok(()),
    }
}

/// Reuses the already-normalized values, avoiding a second Oracle row decode.
fn extract_normalized_watermark(
    row: &Row,
    columns: CursorColumns,
) -> Result<Cursor, OracleAdapterError> {
    let (index, kind) = match columns {
        CursorColumns::Snapshot => return Ok(Cursor::Snapshot),
        CursorColumns::Composite {
            timestamp,
            tie_breaker,
        } => {
            return extract_normalized_cursor(row, timestamp, tie_breaker).map(Cursor::Composite);
        }
        CursorColumns::Scalar { index, kind } => (index, kind),
    };
    let value = match (kind, row.values.get(index)) {
        (_, Some(CellValue::Null)) => return Err(OracleAdapterError::NullCursorValue),
        (ScalarKind::Int64, Some(CellValue::Int64(value))) => ScalarValue::Int64(*value),
        (ScalarKind::UInt64, Some(CellValue::UInt64(value))) => ScalarValue::UInt64(*value),
        (ScalarKind::Int64, Some(CellValue::Decimal(value))) => ScalarValue::Int64(
            value
                .parse()
                .map_err(|_| OracleAdapterError::InvalidCursorValue)?,
        ),
        (ScalarKind::UInt64, Some(CellValue::Decimal(value))) => ScalarValue::UInt64(
            value
                .parse()
                .map_err(|_| OracleAdapterError::InvalidCursorValue)?,
        ),
        (ScalarKind::String, Some(CellValue::String(value))) => ScalarValue::String(value.clone()),
        (
            ScalarKind::Timestamp,
            Some(
                CellValue::Timestamp(value)
                | CellValue::TimestampTz(value)
                | CellValue::NativeTimestampBeforeEpoch(value),
            ),
        ) => ScalarValue::Timestamp(value.clone()),
        _ => return Err(OracleAdapterError::InvalidCursorValue),
    };
    validate_scalar_value(&value)?;
    Ok(Cursor::Scalar(value))
}

/// Only temporal cursors need a metadata-derived timestamp bind type.
fn timestamp_type_for_cursor(
    columns: CursorColumns,
    types: &[OracleType],
) -> Result<Option<OracleType>, OracleAdapterError> {
    let index = match columns {
        CursorColumns::Composite { timestamp, .. } => timestamp,
        CursorColumns::Scalar {
            index,
            kind: ScalarKind::Timestamp,
        } => index,
        CursorColumns::Scalar { .. } | CursorColumns::Snapshot => return Ok(None),
    };
    let source_type = types
        .get(index)
        .ok_or(OracleAdapterError::MissingCursorColumn)?;
    cursor_bind_type(source_type).map(Some)
}

/// Pure cursor-metadata validation over adapter-independent column descriptions.
fn validate_described_cursor_columns(
    columns: &[(String, OracleType)],
    watermark: &otel_arrow_dfe_scraper::database::CompositeWatermark,
) -> Result<(usize, usize), OracleAdapterError> {
    let timestamp_index = cursor_column_index(columns, &watermark.timestamp_column)?;
    let tie_breaker_index = cursor_column_index(columns, &watermark.tie_breaker_column)?;
    let timestamp_type = &columns[timestamp_index].1;
    if !matches!(
        timestamp_type,
        OracleType::Date
            | OracleType::Timestamp(_)
            | OracleType::TimestampTZ(_)
            | OracleType::TimestampLTZ(_)
    ) {
        return Err(OracleAdapterError::UnsupportedCursorTimestamp);
    }
    let tie_breaker_type = &columns[tie_breaker_index].1;
    if !matches!(
        tie_breaker_type,
        OracleType::Int64 | OracleType::Number(1..=18, 0)
    ) {
        return Err(OracleAdapterError::UnsupportedCursorTieBreaker);
    }
    Ok((timestamp_index, tie_breaker_index))
}

/// Resolves a configured cursor column using Oracle's case-insensitive identifier rules.
fn cursor_column_index(
    columns: &[(String, OracleType)],
    name: &str,
) -> Result<usize, OracleAdapterError> {
    columns
        .iter()
        .position(|(column, _)| column.eq_ignore_ascii_case(name))
        .ok_or(OracleAdapterError::MissingCursorColumn)
}

/// Extracts the composite cursor from values already decoded for output.
fn extract_normalized_cursor(
    row: &Row,
    timestamp_index: usize,
    tie_breaker_index: usize,
) -> Result<CompositeCursor, OracleAdapterError> {
    let timestamp = match row.values.get(timestamp_index) {
        Some(
            CellValue::Timestamp(value)
            | CellValue::TimestampTz(value)
            | CellValue::NativeTimestampBeforeEpoch(value),
        ) => value.clone(),
        Some(CellValue::Null) => return Err(OracleAdapterError::NullCursorValue),
        _ => return Err(OracleAdapterError::InvalidCursorValue),
    };
    let tie_breaker = match row.values.get(tie_breaker_index) {
        Some(CellValue::Int64(value)) => *value,
        Some(CellValue::Decimal(value)) => value
            .parse::<i64>()
            .map_err(|_| OracleAdapterError::InvalidCursorValue)?,
        Some(CellValue::Null) => return Err(OracleAdapterError::NullCursorValue),
        _ => return Err(OracleAdapterError::InvalidCursorValue),
    };
    Ok(CompositeCursor::new(timestamp, tie_breaker))
}

/// Opens or reuses the single session, publishes it for cancellation, and starts read-only work.
fn prepare_session(
    session: Option<OracleSession>,
    config: &OracleAdapterConfig,
    credential: &BasicAuthCredential,
    query: &CompiledQuery,
    cancellation: &OracleCancellation,
    on_failure: &dyn Fn(),
) -> Result<(OracleSession, ActiveConnection), OracleAdapterError> {
    cancellation
        .ensure_not_requested()
        .inspect_err(|_| on_failure())?;
    let new_connection = session.is_none();
    let session = match session {
        Some(session) => session,
        None => OracleSession {
            connection: Arc::new(connect(config, credential, query.timeout(), cancellation)?),
            prepared: None,
        },
    };
    let active = (|| {
    let active = ActiveConnection::register(cancellation, &session.connection)?;
    cancellation.ensure_not_requested()?;
    session
        .connection
        .set_call_timeout(Some(query.timeout()))
        .map_err(|error| OracleAdapterError::Configure(error.into()))?;
    cancellation.ensure_not_requested()?;
    if new_connection {
        session
            .connection
            .ping()
            .map_err(|error| OracleAdapterError::Connect(error.into()))?;
        cancellation.ensure_not_requested()?;
        _ = session
            .connection
            .execute("ALTER SESSION SET TIME_ZONE = 'UTC'", &[])
            .map_err(|error| OracleAdapterError::Configure(error.into()))?;
        cancellation.ensure_not_requested()?;
    }
    if new_connection
        && matches!(query.watermark(), CompiledWatermark::Scalar(spec) if matches!(spec.initial, ScalarValue::String(_)))
    {
        let charset = cancellation.native_call(|| {
            session.connection.query_row_as::<String>(
            "SELECT VALUE FROM NLS_DATABASE_PARAMETERS WHERE PARAMETER = 'NLS_CHARACTERSET'", &[],
        ).map_err(|error| OracleAdapterError::Configure(error.into()))
        })?;
        validate_scalar_charset(&charset)?;
    }
    begin_read_only(&session.connection)?;
    cancellation.ensure_not_requested()?;
        Ok::<_, OracleAdapterError>(active)
    })().inspect_err(|_| on_failure())?;
    Ok((session, active))
}

/// Explicit BINARY collation agrees with Rust UTF-8 order only with AL32UTF8 VARCHAR2 keys.
fn validate_scalar_charset(charset: &str) -> Result<(), OracleAdapterError> {
    if charset.eq_ignore_ascii_case("AL32UTF8") {
        Ok(())
    } else {
        Err(OracleAdapterError::UnsupportedScalarCharset)
    }
}

/// Compiles stable public metadata and the per-column Oracle decode types.
fn result_metadata(
    columns: &[oracle::ColumnInfo],
) -> Result<(Vec<ColumnMetadata>, Vec<OracleType>), OracleAdapterError> {
    validate_column_names(columns.iter().map(oracle::ColumnInfo::name))?;
    let types = columns
        .iter()
        .map(|column| column.oracle_type().clone())
        .collect::<Vec<_>>();
    validate_types(&types)?;
    let metadata = columns.iter().map(column_metadata).collect();
    Ok((metadata, types))
}

fn validate_column_names<'a>(
    names: impl Iterator<Item = &'a str>,
) -> Result<(), OracleAdapterError> {
    let mut seen = std::collections::HashSet::new();
    for name in names {
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(OracleAdapterError::DuplicateColumns);
        }
    }
    Ok(())
}

/// Checks driver-reported result metadata against the cached decode plan.
///
/// oracle driver caches column metadata on reused statements, so this check
/// cannot reliably detect live schema changes. Such changes are unsupported;
/// restart the receiver instance to rebuild and validate the prepared query.
fn metadata_matches(
    columns: &[oracle::ColumnInfo],
    metadata: &[ColumnMetadata],
    types: &[OracleType],
) -> bool {
    columns.len() == metadata.len()
        && columns
            .iter()
            .zip(metadata.iter().zip(types))
            .all(|(column, (metadata, data_type))| {
                column.name() == metadata.name && column.oracle_type() == data_type
            })
}

/// Ends the read-only transaction without retaining database-side state between polls.
fn finish_session(connection: &Connection) -> Result<(), OracleAdapterError> {
    connection
        .rollback()
        .map_err(|error| OracleAdapterError::Configure(error.into()))
}

/// Converts Oracle metadata into the vendor-neutral scraper representation.
fn column_metadata(column: &oracle::ColumnInfo) -> ColumnMetadata {
    ColumnMetadata {
        name: column.name().to_owned(),
        source_type: column.oracle_type().to_string(),
        nullable: column.nullable(),
    }
}

/// Initializes the client and opens a connection using the provider's credential snapshot.
fn connect(
    config: &OracleAdapterConfig,
    credential: &BasicAuthCredential,
    timeout: std::time::Duration,
    cancellation: &OracleCancellation,
) -> Result<Connection, OracleAdapterError> {
    cancellation.native_call(|| initialize_client(&config.instant_client_dir))?;
    let connect_string = bounded_connect_string(&config.connect_string, timeout)?;
    cancellation.native_call(|| {
        Connection::connect(
            credential.expose_username(),
            credential.expose_password(),
            connect_string,
        )
        .map_err(|error| OracleAdapterError::Connect(error.into()))
    })
}

/// Makes the database enforce the receiver's read-only query contract.
fn begin_read_only(connection: &Connection) -> Result<(), OracleAdapterError> {
    // Static SQL inspection is intentionally conservative but cannot classify
    // every Oracle function; the database enforces the final read-only boundary.
    _ = connection
        .execute("SET TRANSACTION READ ONLY", &[])
        .map_err(|error| OracleAdapterError::Configure(error.into()))?;
    Ok(())
}

/// Injects fixed startup timeouts while rejecting options that could multiply attempts.
fn bounded_connect_string(
    connect_string: &str,
    timeout: std::time::Duration,
) -> Result<String, OracleAdapterError> {
    let normalized = connect_string.to_ascii_lowercase();
    if connect_string.trim_start().starts_with('(') {
        return Err(OracleAdapterError::ConnectDescriptorUnsupported);
    }
    if normalized.contains("connect_timeout=") || normalized.contains("transport_connect_timeout=")
    {
        return Err(OracleAdapterError::ConnectTimeoutOverride);
    }
    if normalized.contains("retry_count=") || normalized.contains("retry_delay=") {
        return Err(OracleAdapterError::ConnectRetryUnsupported);
    }
    if connect_string
        .split('?')
        .next()
        .is_some_and(|address| address.contains(','))
    {
        return Err(OracleAdapterError::MultipleAddressUnsupported);
    }
    let separator = if connect_string.contains('?') {
        '&'
    } else {
        '?'
    };
    let seconds = timeout.min(MAX_CONNECT_TIMEOUT).as_secs().max(1);
    Ok(format!(
        "{connect_string}{separator}connect_timeout={seconds}&transport_connect_timeout={seconds}"
    ))
}

/// Applies the process-global Instant Client directory exactly once.
fn initialize_client(directory: &str) -> Result<(), OracleAdapterError> {
    let selected = ORACLE_CLIENT_DIRECTORY.get_or_init(|| Mutex::new(None));
    let mut selected = selected
        .lock()
        .map_err(|_| OracleAdapterError::ClientInitializationLock)?;
    if let Some(existing) = selected.as_deref() {
        return if existing == directory {
            Ok(())
        } else {
            Err(OracleAdapterError::ClientDirectoryConflict)
        };
    }
    if oracle::InitParams::is_initialized() {
        return Err(OracleAdapterError::ClientAlreadyInitialized);
    }
    let mut params = oracle::InitParams::new();
    _ = params
        .oracle_client_lib_dir(directory)
        .and_then(|params| params.init())
        .map_err(|error| OracleAdapterError::Initialize(error.into()))?;
    *selected = Some(directory.to_owned());
    Ok(())
}

/// Rejects result types that lack a precision-preserving normalization path.
fn validate_types(types: &[OracleType]) -> Result<(), OracleAdapterError> {
    // There is no catch-all string fallback. Every admitted vendor type has an
    // explicit, precision-preserving CellValue conversion below.
    for source_type in types {
        match source_type {
            OracleType::Varchar2(_)
            | OracleType::NVarchar2(_)
            | OracleType::Char(_)
            | OracleType::NChar(_)
            | OracleType::Rowid
            | OracleType::Raw(_)
            | OracleType::BinaryFloat
            | OracleType::BinaryDouble
            | OracleType::Number(_, _)
            | OracleType::Float(_)
            | OracleType::Date
            | OracleType::Timestamp(_)
            | OracleType::TimestampTZ(_)
            | OracleType::TimestampLTZ(_)
            | OracleType::IntervalDS(_, _)
            | OracleType::IntervalYM(_)
            | OracleType::Int64
            | OracleType::UInt64
            | OracleType::Boolean => {}
            _ => {
                return Err(OracleAdapterError::UnsupportedType);
            }
        }
    }
    Ok(())
}

/// Applies the cached type plan to every cell in one Oracle row.
fn normalize_row(
    row: &OracleRow,
    types: &[OracleType],
    event_time_index: Option<usize>,
    cancellation: &OracleCancellation,
) -> Result<Row, OracleAdapterError> {
    let values = types
        .iter()
        .enumerate()
        .map(|(index, source_type)| {
            cancellation.native_call(|| {
                normalize_cell(row, index, source_type, event_time_index == Some(index))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Row { values })
}

/// Converts one nullable Oracle scalar into the closed neutral value model.
fn normalize_cell(
    row: &OracleRow,
    index: usize,
    source_type: &OracleType,
    mapped_event_time: bool,
) -> Result<CellValue, OracleAdapterError> {
    // Driver conversion errors are propagated. Character-to-String decoding
    // can replace invalid UTF-8; this adapter does not independently reject it.
    macro_rules! optional {
        ($rust_type:ty, $variant:expr) => {
            row.get::<_, Option<$rust_type>>(index)
                .map(|value| value.map_or(CellValue::Null, $variant))
                .map_err(|error| OracleAdapterError::Convert(error.into()))
        };
    }

    match source_type {
        OracleType::Varchar2(_)
        | OracleType::NVarchar2(_)
        | OracleType::Char(_)
        | OracleType::NChar(_)
        | OracleType::Rowid => optional!(String, CellValue::String),
        OracleType::Raw(_) => optional!(Vec<u8>, CellValue::Bytes),
        OracleType::BinaryFloat => {
            optional!(f32, |value| CellValue::Float64(f64::from(value))).and_then(finite_float)
        }
        OracleType::BinaryDouble => optional!(f64, CellValue::Float64).and_then(finite_float),
        OracleType::Number(_, _) | OracleType::Float(_) => {
            optional!(String, CellValue::Decimal)
        }
        OracleType::Date | OracleType::Timestamp(_) => {
            optional!(Timestamp, |value| normalize_native_timestamp(
                value,
                false,
                mapped_event_time
            ))
        }
        OracleType::TimestampTZ(_) | OracleType::TimestampLTZ(_) => {
            optional!(Timestamp, |value| normalize_native_timestamp(
                value,
                true,
                mapped_event_time
            ))
        }
        OracleType::IntervalDS(_, _) => {
            optional!(IntervalDS, |value: IntervalDS| CellValue::Interval(
                value.to_string()
            ))
        }
        OracleType::IntervalYM(_) => {
            optional!(IntervalYM, |value: IntervalYM| CellValue::Interval(
                value.to_string()
            ))
        }
        OracleType::Int64 => optional!(i64, CellValue::Int64),
        OracleType::UInt64 => optional!(u64, CellValue::UInt64),
        OracleType::Boolean => optional!(bool, CellValue::Bool),
        _ => Err(OracleAdapterError::UnsupportedType),
    }
}

/// Marks mapped native historical event times without reinterpreting their calendar or cursor text.
fn normalize_native_timestamp(
    value: Timestamp,
    with_timezone: bool,
    mapped_event_time: bool,
) -> CellValue {
    let text = format_oracle_timestamp(&value, with_timezone);
    let year = value.year();
    // Historical Oracle field reports include century leap days outside Chrono's
    // Gregorian calendar. These native fields are safely before the Unix epoch.
    let historical_ad_leap_day = (1..1582).contains(&year)
        && year % 100 == 0
        && year % 400 != 0
        && value.month() == 2
        && value.day() == 29;
    if mapped_event_time && (year < 0 || historical_ad_leap_day) {
        CellValue::NativeTimestampBeforeEpoch(text)
    } else if with_timezone {
        CellValue::TimestampTz(text)
    } else {
        CellValue::Timestamp(text)
    }
}

/// Formats full timestamp precision and includes an offset only for zoned source types.
fn format_oracle_timestamp(value: &Timestamp, with_timezone: bool) -> String {
    let base = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}",
        value.year(),
        value.month(),
        value.day(),
        value.hour(),
        value.minute(),
        value.second(),
        value.nanosecond()
    );
    if !with_timezone {
        return base;
    }
    let sign = if value.tz_offset() < 0 { '-' } else { '+' };
    format!(
        "{base}{sign}{:02}:{:02}",
        value.tz_hour_offset().unsigned_abs(),
        value.tz_minute_offset().unsigned_abs()
    )
}

/// Rejects NaN and infinity because OTLP cannot preserve them portably.
fn finite_float(value: CellValue) -> Result<CellValue, OracleAdapterError> {
    match value {
        CellValue::Float64(value) if !value.is_finite() => Err(OracleAdapterError::NonFiniteFloat),
        value => Ok(value),
    }
}

/// Numeric Oracle diagnostics without retained native messages or source chains.
#[derive(Clone, Copy, Debug)]
pub struct OracleErrorCodes {
    oci: Option<i32>,
    dpi: Option<i32>,
}

impl From<oracle::Error> for OracleErrorCodes {
    fn from(error: oracle::Error) -> Self {
        Self {
            oci: error.oci_code(),
            dpi: error.dpi_code(),
        }
    }
}

impl OracleErrorCodes {
    /// Returns the Oracle database error code, when available.
    pub const fn oci_code(&self) -> Option<i32> {
        self.oci
    }

    /// Returns the ODPI-C error code, when available.
    pub const fn dpi_code(&self) -> Option<i32> {
        self.dpi
    }
}

/// OS diagnostics without retained filenames, custom error text or source chains.
#[derive(Clone, Copy, Debug)]
pub struct OracleIoError {
    kind: std::io::ErrorKind,
    code: Option<i32>,
}

impl From<std::io::Error> for OracleIoError {
    fn from(error: std::io::Error) -> Self {
        Self {
            kind: error.kind(),
            code: error.raw_os_error(),
        }
    }
}

/// Oracle connection, query, or conversion failure.
///
/// Native error messages may contain SQL, endpoint, row, or cursor data.
/// Expose only the operation and numeric codes, never native Debug/source chains.
#[derive(thiserror::Error)]
pub enum OracleAdapterError {
    /// The common source-query contract was violated.
    #[error(transparent)]
    SourceQuery(#[from] otel_arrow_dfe_scraper::database::SourceQueryError),
    /// The bound provider could not supply a usable credential.
    #[error("Oracle authentication provider has no usable credential")]
    CredentialUnavailable,
    /// Credential acquisition exceeded the configured query timeout.
    #[error("Oracle authentication provider acquisition timed out")]
    CredentialTimeout,
    /// The operation deadline expired and all native work/session cleanup joined.
    #[error("Oracle query operation timed out; cancellation and session cleanup confirmed")]
    QueryTimeout,
    /// Deadline cleanup is unconfirmed; shared shutdown retains source ownership.
    #[error("Oracle query timeout cleanup could not be confirmed")]
    QueryTimeoutCleanup,
    /// A complete snapshot has more rows than the configured row bound.
    #[error("complete snapshot exceeds query.max_rows_per_poll ({limit} rows)")]
    SnapshotRowLimit {
        /// Configured maximum number of rows in one complete snapshot.
        limit: usize,
    },
    /// A complete snapshot exceeds the normalized-memory bound after a safe prefix.
    #[error(
        "complete snapshot exceeds normalized query.max_batch_bytes ({limit} bytes) after {rows} complete rows"
    )]
    SnapshotNormalizedByteLimit {
        /// Number of complete rows that fit before the rejected row.
        rows: usize,
        /// Configured normalized-memory limit.
        limit: u64,
    },
    /// Declared scalar type cannot be fetched without coercion from the result column.
    #[error("Oracle scalar watermark column has an incompatible type")]
    UnsupportedScalarType,
    /// The configured output timestamp is missing or is not a native temporal column.
    #[error("Oracle event-time result column is missing or has an incompatible type")]
    InvalidEventTimeColumn,
    /// String ordering cannot match shared UTF-8 comparison in this database.
    #[error("Oracle string watermarks require AL32UTF8 database character set and VARCHAR2 keys")]
    UnsupportedScalarCharset,
    /// A typed position is malformed or incompatible with its compiled query.
    #[error("invalid or incompatible Oracle scalar cursor")]
    InvalidScalarCursor,
    /// Oracle client initialization failed.
    #[error("Oracle client initialization failed (OCI {oci:?}, DPI {dpi:?})", oci = .0.oci_code(), dpi = .0.dpi_code())]
    Initialize(OracleErrorCodes),
    /// Oracle was already initialized outside this adapter.
    #[error("Oracle client was initialized before instant_client_dir was applied")]
    ClientAlreadyInitialized,
    /// Another adapter selected a different process-global client directory.
    #[error("instant_client_dir conflicts with the initialized Oracle client")]
    ClientDirectoryConflict,
    /// Oracle client initialization state was poisoned.
    #[error("Oracle client initialization lock was poisoned")]
    ClientInitializationLock,
    /// Connection establishment or validation failed.
    #[error("Oracle connection failed (OCI {oci:?}, DPI {dpi:?})", oci = .0.oci_code(), dpi = .0.dpi_code())]
    Connect(OracleErrorCodes),
    /// The first slice cannot safely inject bounds into a connect descriptor.
    #[error("Oracle connect descriptors are not supported; use an Easy Connect string")]
    ConnectDescriptorUnsupported,
    /// Connection timeout properties are owned by the receiver's query timeout.
    #[error("Oracle connect string must not override receiver connection timeouts")]
    ConnectTimeoutOverride,
    /// Connection retry controls would defeat the bounded startup attempt.
    #[error("Oracle connect string must not configure retry_count or retry_delay")]
    ConnectRetryUnsupported,
    /// Multiple addresses would multiply the per-attempt startup timeout.
    #[error("Oracle connect string must contain exactly one database address")]
    MultipleAddressUnsupported,
    /// Session or timeout setup failed.
    #[error("Oracle session configuration failed (OCI {oci:?}, DPI {dpi:?})", oci = .0.oci_code(), dpi = .0.dpi_code())]
    Configure(OracleErrorCodes),
    /// Statement preparation failed.
    #[error("Oracle query preparation failed (OCI {oci:?}, DPI {dpi:?})", oci = .0.oci_code(), dpi = .0.dpi_code())]
    Prepare(OracleErrorCodes),
    /// Query execution failed.
    #[error("Oracle query execution failed (OCI {oci:?}, DPI {dpi:?})", oci = .0.oci_code(), dpi = .0.dpi_code())]
    Query(OracleErrorCodes),
    /// Row fetching failed.
    #[error("Oracle row fetch failed (OCI {oci:?}, DPI {dpi:?})", oci = .0.oci_code(), dpi = .0.dpi_code())]
    Fetch(OracleErrorCodes),
    /// Native value conversion failed.
    #[error("Oracle value conversion failed (OCI {oci:?}, DPI {dpi:?})", oci = .0.oci_code(), dpi = .0.dpi_code())]
    Convert(OracleErrorCodes),
    /// A floating-point result cannot be represented faithfully.
    #[error("Oracle returned a non-finite floating-point value")]
    NonFiniteFloat,
    /// The result type does not have bounded conversion support.
    #[error("Oracle result contains an unsupported type")]
    UnsupportedType,
    /// A cached statement was invalidated with a different result shape.
    #[error("Oracle query result metadata changed after startup validation")]
    ResultMetadataChanged,
    /// A configured cursor column is absent from live result metadata.
    #[error("a configured watermark cursor column is not present in the query result")]
    MissingCursorColumn,
    /// Duplicate output names would make the shared row mapping ambiguous.
    #[error("Oracle query result column names must be distinct, ignoring ASCII case")]
    DuplicateColumns,
    /// Cursor nullability must be excluded by the source schema.
    #[error("watermark cursor columns must be declared NOT NULL")]
    NullableCursorColumn,
    /// The timestamp cursor column is not an Oracle date or timestamp type.
    #[error(
        "watermark timestamp column has an unsupported type; DATE and TIMESTAMP family types are required"
    )]
    UnsupportedCursorTimestamp,
    /// The tie-breaker cursor column is not an integral Oracle type.
    #[error(
        "watermark tie-breaker column has an unsupported type; a scale-zero integral type is required"
    )]
    UnsupportedCursorTieBreaker,
    /// A row's cursor component was SQL NULL.
    #[error("a watermark cursor column returned NULL; watermark cursors must be non-null")]
    NullCursorValue,
    /// A cursor value failed its already-validated watermark contract.
    #[error("a watermark cursor value cannot be represented by its configured type")]
    InvalidCursorValue,
    /// The committed cursor timestamp cannot be bound to Oracle.
    #[error("committed watermark timestamp is not a valid Oracle timestamp")]
    InvalidCursorTimestamp,
    /// Binding the cursor would move its timestamp before the requested lower bound.
    #[error(
        "watermark timestamp cannot be represented exactly at the cursor column's {precision}-digit fractional precision"
    )]
    CursorTimestampPrecisionLoss {
        /// Fractional-second precision supported by the cursor column.
        precision: u8,
    },
    /// The normalized page cannot be retained within the configured resources.
    #[error(
        "cannot retain normalized page requiring {normalized_bytes} bytes within the {limit}-byte budget from query.max_batch_bytes"
    )]
    NormalizedByteLimit {
        /// Accounted normalized storage required by the rejected page.
        normalized_bytes: u64,
        /// Configured normalized-byte ceiling.
        limit: u64,
    },
    /// The Oracle query worker could not start, accept work, or confirm completion.
    #[error("Oracle worker failed (kind {kind:?}, OS {code:?})", kind = .0.kind, code = .0.code)]
    Worker(OracleIoError),
    /// Cancellation state could not be synchronized with the blocking worker.
    #[error("Oracle cancellation state is unavailable")]
    CancellationState,
    /// The native cancellation worker could not start, accept work, or confirm completion.
    #[error("Oracle cancellation worker failed (kind {kind:?}, OS {code:?})", kind = .0.kind, code = .0.code)]
    CancellationWorker(OracleIoError),
    /// Oracle rejected a request to interrupt the active call.
    #[error("Oracle cancellation failed (OCI {oci:?}, DPI {dpi:?})", oci = .0.oci_code(), dpi = .0.dpi_code())]
    Cancellation(OracleErrorCodes),
    /// An operation was cancelled before it registered its connection.
    #[error("Oracle operation was cancelled")]
    Cancelled,
}

impl std::fmt::Debug for OracleAdapterError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, formatter)
    }
}

#[cfg(test)]
oracle_module_tests!(adapter);

#[cfg(test)]
#[path = "deadline_tests.rs"]
mod deadline_tests;

#[cfg(test)]
#[path = "scalar_adapter_tests.rs"]
mod scalar_tests;

#[cfg(test)]
#[path = "snapshot_adapter_tests.rs"]
mod snapshot_tests;
