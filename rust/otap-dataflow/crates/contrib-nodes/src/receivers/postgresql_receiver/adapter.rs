// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Pipeline-local PostgreSQL adapter.

use super::{
    config::Validated,
    query::{Plan, ResolvedSchema},
    value,
    worker::{CancelSlot, FetchSize, Session, SessionClose},
};
use async_trait::async_trait;
use otel_arrow_dfe_engine::capability::auth::BasicAuthCredential;
use otel_arrow_dfe_engine::capability::auth::basic_auth_provider::BASIC_AUTH_CREDENTIAL_USABLE_MARGIN;
use otel_arrow_dfe_engine::local::capability::auth::basic_auth_provider::BasicAuthProvider;
use otel_arrow_dfe_scraper::database::{
    ColumnMetadata, CompiledQuery, Cursor, DatabaseSystem, DriverAdapter, DriverCancellation,
    QueryPage,
};
use secrecy::SecretString;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use tokio::time::Instant;

#[derive(Default)]
pub(crate) struct Operation {
    cancelled: Cell<bool>,
    active: Cell<bool>,
    abandoned: Cell<bool>,
    pub(crate) notify: tokio::sync::Notify,
}

impl Operation {
    pub(crate) fn cancel(&self) {
        self.cancelled.set(true);
        self.notify.notify_one();
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.cancelled.get() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Tracks one in-flight adapter operation so a dropped request is observable.
pub(crate) struct OperationGuard {
    operation: Rc<Operation>,
    completed: bool,
}

impl OperationGuard {
    pub(crate) fn start(operation: Rc<Operation>) -> Result<Self> {
        operation.check()?;
        if operation.active.replace(true) {
            return Err(Error::Cleanup);
        }
        Ok(Self {
            operation,
            completed: false,
        })
    }

    fn complete(mut self) {
        self.operation.active.set(false);
        self.completed = true;
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        if !self.completed {
            // A dropped operation cannot prove that PostgreSQL stopped its work.
            // Quarantine this adapter until shutdown confirms session cleanup.
            self.operation.abandoned.set(true);
            self.operation.cancel();
        }
    }
}

#[derive(Clone)]
pub(crate) struct Cancellation(Rc<Operation>);

#[async_trait(?Send)]
impl DriverCancellation for Cancellation {
    type Error = Error;

    async fn cancel(&self) -> Result<()> {
        self.0.cancel();
        Ok(())
    }
}

pub(crate) struct CachedSchema {
    pub(crate) plan: Plan,
    pub(crate) resolved: ResolvedSchema,
}

pub(crate) struct PostgreSqlAdapter {
    pub(crate) credentials: Box<dyn BasicAuthProvider>,
    pub(crate) validated: Validated,
    pub(crate) session: Option<Session>,
    pub(crate) schema: Option<CachedSchema>,
    pub(crate) cancel: CancelSlot,
    pub(crate) poisoned: bool,
    pub(crate) principal: Option<SecretString>,
    pub(crate) fetch_size: FetchSize,
    pub(crate) timestamp_cache: value::CursorTimestampCache,
    pub(crate) operation: Rc<Operation>,
    pub(crate) reconnect_not_before: Option<Instant>,
    stopped: bool,
    shutdown_result: Option<Result<()>>,
}

impl PostgreSqlAdapter {
    pub(crate) fn new(
        validated: Validated,
        credentials: Box<dyn BasicAuthProvider>,
    ) -> Result<Self> {
        Ok(Self {
            credentials,
            validated,
            session: None,
            schema: None,
            cancel: Rc::new(RefCell::new(None)),
            poisoned: false,
            principal: None,
            fetch_size: FetchSize::default(),
            timestamp_cache: value::CursorTimestampCache::default(),
            operation: Rc::new(Operation::default()),
            reconnect_not_before: None,
            stopped: false,
            shutdown_result: None,
        })
    }

    async fn credential(
        &self,
        operation: &Operation,
        deadline: Instant,
    ) -> Result<BasicAuthCredential> {
        operation.check()?;
        let credential = tokio::select! {
            biased;
            _ = operation.notify.notified() => return Err(Error::Cancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(Error::Credential),
            result = self.credentials.get_credential() => result.map_err(|_| Error::Credential)?,
        };
        operation.check()?;
        if Instant::now() >= deadline {
            return Err(Error::Credential);
        }
        if credential.expires_on().is_some_and(|expiry| {
            expiry.saturating_duration_since(std::time::Instant::now())
                <= BASIC_AUTH_CREDENTIAL_USABLE_MARGIN
        }) {
            return Err(Error::Credential);
        }
        Ok(credential)
    }

    async fn run(
        &mut self,
        action: worker::Action,
        operation: Rc<Operation>,
        on_failure: &dyn Fn(),
    ) -> Result<worker::Reply> {
        let guard = OperationGuard::start(operation.clone())?;
        let ready = async {
            if matches!(action, worker::Action::Reconnect) {
                // Failed operations already closed their session before retry.
                _ = self.close_session(worker::CloseReason::Idle).await?;
            }
            // Prior session cleanup and fencing are separate from the new attempt.
            self.await_reconnect_fence(&operation).await?;
            let deadline = Instant::now() + self.validated.common.timeout();
            let credential = self.credential(&operation, deadline).await?;
            Ok((deadline, credential))
        }
        .await;
        let result = match ready {
            Ok((deadline, credential)) => {
                self.run_worker(action, &operation, &credential, deadline, on_failure)
                    .await
            }
            Err(error) => {
                on_failure();
                Err(error)
            }
        };
        guard.complete();
        result
    }
}

use super::worker;

#[async_trait(?Send)]
impl DriverAdapter for PostgreSqlAdapter {
    type Error = Error;
    type Cancellation = Cancellation;

    fn system(&self) -> DatabaseSystem {
        DatabaseSystem::PostgreSQL
    }

    fn begin_operation(&mut self) -> Result<Cancellation> {
        if self.stopped
            || self.poisoned
            || self.operation.active.get()
            || self.operation.abandoned.get()
        {
            return Err(Error::Cleanup);
        }
        self.operation = Rc::new(Operation::default());
        Ok(Cancellation(self.operation.clone()))
    }

    fn is_retryable(error: &Error) -> bool {
        matches!(
            error,
            Error::Unavailable | Error::Cancelled | Error::Timeout
        )
    }

    fn should_pause_source(error: &Error) -> bool {
        matches!(
            error,
            Error::SnapshotRowLimit { .. } | Error::SnapshotByteLimit { .. }
        )
    }

    async fn reconnect(&mut self, _: &CompiledQuery) -> Result<()> {
        let operation = self.operation.clone();
        match self
            .run(worker::Action::Reconnect, operation, &|| {})
            .await?
        {
            worker::Reply::Done => Ok(()),
            _ => Err(Error::Cleanup),
        }
    }

    async fn validate_query(&mut self, _: &CompiledQuery) -> Result<Vec<ColumnMetadata>> {
        let operation = self.operation.clone();
        match self
            .run(worker::Action::Validate, operation, &|| {})
            .await?
        {
            worker::Reply::Columns(columns) => Ok(columns),
            _ => Err(Error::Cleanup),
        }
    }

    async fn execute(
        &mut self,
        query: &CompiledQuery,
        cursor: &Cursor,
        on_failure: &dyn Fn(),
    ) -> Result<QueryPage> {
        query
            .watermark()
            .validate_cursor(cursor)
            .map_err(|_| Error::Value)?;
        let operation = self.operation.clone();
        match self
            .run(
                worker::Action::Execute(cursor.clone()),
                operation,
                on_failure,
            )
            .await?
        {
            worker::Reply::Page(page) => Ok(page),
            _ => Err(Error::Cleanup),
        }
    }

    async fn shutdown(&mut self) -> Result<()> {
        if let Some(result) = self.shutdown_result {
            return result;
        }
        self.stopped = true;
        self.operation.cancel();
        let abandoned = self.operation.abandoned.get();
        if abandoned {
            // A dropped operation never observed its own completion, so no later
            // local join can prove PostgreSQL stopped the abandoned statement.
            // Report unconfirmed cleanup instead of letting the controller clear
            // provisional abandonment and release source ownership.
            self.poisoned = true;
        }
        if self
            .reconnect_not_before
            .is_some_and(|deadline| deadline > Instant::now())
        {
            // Do not release source ownership while an abandoned server query
            // may still be running. Process shutdown remains the escape hatch.
            self.poisoned = true;
        }
        let reason = if abandoned {
            worker::CloseReason::OperationInFlight
        } else {
            worker::CloseReason::Idle
        };
        let result = match self.close_session(reason).await {
            Ok(SessionClose::Graceful) if !self.poisoned => Ok(()),
            Ok(SessionClose::Graceful | SessionClose::Aborted) | Err(_) => Err(Error::Cleanup),
        };
        self.shutdown_result = Some(result);
        result
    }

    fn classify_error(error: &Error) -> otel_arrow_dfe_engine::error::ReceiverErrorKind {
        use otel_arrow_dfe_engine::error::ReceiverErrorKind;
        match error {
            Error::Config
            | Error::SourceQuery(_)
            | Error::Metadata
            | Error::SnapshotRowLimit { .. }
            | Error::SnapshotByteLimit { .. }
            | Error::Credential
            | Error::TlsProvider
            | Error::TlsRoots
            | Error::TlsCaRead(_)
            | Error::TlsCaParse
            | Error::TlsCertificate
            | Error::TlsHandshake => ReceiverErrorKind::Configuration,
            Error::Value | Error::Limit | Error::Database | Error::Unavailable | Error::Timeout => {
                ReceiverErrorKind::Transport
            }
            Error::Cancelled | Error::Cleanup => ReceiverErrorKind::Shutdown,
        }
    }
}

impl Drop for PostgreSqlAdapter {
    fn drop(&mut self) {
        self.operation.cancel();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum Error {
    #[error("postgresql: invalid configuration")]
    Config,
    #[error(transparent)]
    SourceQuery(#[from] otel_arrow_dfe_scraper::database::SourceQueryError),
    #[error("postgresql: incompatible source metadata")]
    Metadata,
    #[error("postgresql: invalid or unsupported source value")]
    Value,
    #[error("postgresql: protocol or memory limit exceeded")]
    Limit,
    #[error("postgresql: complete snapshot exceeds query.max_rows_per_poll ({limit} rows)")]
    SnapshotRowLimit { limit: usize },
    #[error("postgresql: complete snapshot exceeds query.max_batch_bytes ({limit} bytes)")]
    SnapshotByteLimit { limit: u64 },
    #[error("postgresql: credential provider unavailable, expired, or invalid")]
    Credential,
    #[error(
        "postgresql: TLS crypto provider unavailable or incompatible; enable and initialize a crypto-* feature"
    )]
    TlsProvider,
    #[error(
        "postgresql: TLS trust store unavailable or empty; check platform CAs or connection.tls.ca_file"
    )]
    TlsRoots,
    #[error(
        "postgresql: failed to read connection.tls.ca_file ({0:?}); check file access and the 4 MiB size limit"
    )]
    TlsCaRead(std::io::ErrorKind),
    #[error("postgresql: connection.tls.ca_file must contain valid PEM-encoded CA certificates")]
    TlsCaParse,
    #[error(
        "postgresql: TLS server certificate verification failed; check the CA trust, certificate validity, and connection.host"
    )]
    TlsCertificate,
    #[error(
        "postgresql: TLS negotiation or handshake failed; check server TLS support and protocol configuration"
    )]
    TlsHandshake,
    #[error("postgresql: database operation rejected")]
    Database,
    #[error("postgresql: transport unavailable after cleanup")]
    Unavailable,
    #[error("postgresql: cancelled operation stopped")]
    Cancelled,
    #[error("postgresql: query timed out after cleanup")]
    Timeout,
    #[error("postgresql: cleanup unconfirmed; source requires process restart")]
    Cleanup,
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

pub(crate) fn tls_ca_read(error: std::io::Error) -> Error {
    let kind = error.kind();
    if matches!(
        kind,
        std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::BrokenPipe
    ) {
        Error::Unavailable
    } else {
        Error::TlsCaRead(kind)
    }
}

pub(crate) fn database(error: tokio_postgres::Error) -> Error {
    if let Some(code) = error.code() {
        sqlstate(code.code())
    } else if error.is_closed() {
        Error::Unavailable
    } else {
        use std::error::Error as _;
        let mut source = error.source();
        while let Some(value) = source {
            if let Some(tls) = value.downcast_ref::<rustls::Error>() {
                return match tls {
                    rustls::Error::InvalidCertificate(_) => Error::TlsCertificate,
                    _ => Error::TlsHandshake,
                };
            }
            if let Some(io) = value.downcast_ref::<std::io::Error>() {
                if matches!(
                    io.kind(),
                    std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::NotConnected
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::BrokenPipe
                ) {
                    return Error::Unavailable;
                }
                // io::Error::source() skips its wrapped error. Inspect that error
                // directly to retain rustls certificate diagnostics.
                source = io.get_ref().map(|inner| inner as &dyn std::error::Error);
            } else {
                source = value.source();
            }
        }
        Error::Database
    }
}

fn sqlstate(code: &str) -> Error {
    if code == "57014" {
        Error::Timeout
    } else if code.starts_with("28") {
        Error::Credential
    } else if code.starts_with("08")
        || matches!(
            code,
            "53300" | "55P03" | "57P01" | "57P02" | "57P03" | "57P05" | "40001" | "40P01"
        )
    {
        Error::Unavailable
    } else {
        Error::Database
    }
}

#[cfg(test)]
postgresql_module_tests!();
