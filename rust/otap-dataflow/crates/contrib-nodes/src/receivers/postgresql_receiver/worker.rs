// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Single connection owner with read-only portal pages and observed cleanup.

use super::{
    adapter::{CachedSchema, Error, Operation, PostgreSqlAdapter, Result, database, tls_ca_read},
    query::{Plan, ResolvedSchema},
    value as convert,
};
use futures::{StreamExt, future::poll_fn};
use otel_arrow_dfe_engine::capability::auth::BasicAuthCredential;
use otel_arrow_dfe_otap::tls_utils::{
    add_system_trust_anchors_to_root_cert_store, read_file_with_limit_async,
};
#[cfg(test)]
use otel_arrow_dfe_scraper::database::ScalarValue;
use otel_arrow_dfe_scraper::database::{
    ColumnMetadata, CompiledWatermark, Cursor, CursorRow, QueryCompletion, QueryPage,
    RowAdmissionError, push_bounded_row_with_validation, row_heap_bytes,
};
use rustls::RootCertStore;
use rustls_pki_types::{CertificateDer, pem::PemObject};
use secrecy::ExposeSecret;
use std::{
    cell::{Cell, RefCell},
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    task::JoinHandle,
    time::Instant,
};
use tokio_postgres::{
    CancelToken, Client, IsolationLevel, Statement,
    config::SslMode,
    tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream},
    types::{ToSql, Type},
};
use tokio_postgres_rustls::MakeRustlsConnect;

#[derive(Clone)]
pub(crate) struct CancelSession {
    token: CancelToken,
    address: SocketAddr,
    tls: Option<MakeRustlsConnect>,
    host: String,
}

pub(crate) type CancelSlot = Rc<RefCell<Option<CancelSession>>>;

const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);
const FETCH_SIZE_WINDOW: usize = 32;
const CANCEL_REQUEST_TIMEOUT: Duration = Duration::from_secs(1);
const CANCEL_COMPLETION_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECTION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Non-row startup, authentication, and catalog descriptions need room even
/// when the customer selects a tiny page budget. DataRows never use this floor.
const CONTROL_FRAME_BYTES: usize = 64 * 1024;
/// Fixed socket read-ahead; independent of any advertised backend frame size.
const READ_BUFFER_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy)]
struct FrameLimits {
    data_row: usize,
    control: usize,
    normalized_bytes: u64,
    snapshot: bool,
}

impl FrameLimits {
    fn new(normalized_bytes: u64) -> Result<Self> {
        // Wire and normalized sizes are not interchangeable: a DataRow has a
        // tag, length, field count, and one length per selected column (<=128).
        // This is only a receive bound; decoded allocations and encoded OTLP
        // still undergo their own page-budget checks, including expansion.
        let data_row = usize::try_from(normalized_bytes)
            .ok()
            .and_then(|bytes| bytes.checked_add(5 + 2 + 4 * 128))
            .ok_or(Error::Limit)?;
        Ok(Self {
            data_row,
            control: data_row.max(CONTROL_FRAME_BYTES),
            normalized_bytes,
            snapshot: false,
        })
    }

    const fn for_snapshot(mut self) -> Self {
        self.snapshot = true;
        self
    }

    fn for_tag(self, tag: u8) -> usize {
        if tag == b'D' {
            self.data_row
        } else {
            self.control
        }
    }

    fn raw_row(self) -> usize {
        self.data_row - 5
    }
}

/// Driver I/O errors otherwise reach waiting requests only as Error::closed().
/// This latch is shared solely by tasks on the worker's local runtime.
type ReceiveFailure = Rc<Cell<Option<Error>>>;

/// Bounds plaintext before decoding: tokio-postgres 0.7.18 batches all buffered
/// frames, so its capacity-one channel alone cannot bound bytes. One frame per
/// read bounds its receive buffer and queued/current BackendMessages values,
/// even for 300-row fetches. Recheck this invariant when updating the driver.
struct BoundedBackend<S> {
    inner: S,
    failure: ReceiveFailure,
    limits: FrameLimits,
    header: [u8; 5],
    header_read: usize,
    header_sent: usize,
    body_left: usize,
}

struct BoundedTlsConnect<T> {
    inner: T,
    failure: ReceiveFailure,
    limits: FrameLimits,
    handshake_completed: Rc<Cell<bool>>,
}

impl<S: TlsStream + Unpin> TlsStream for BoundedBackend<S> {
    fn channel_binding(&self) -> ChannelBinding {
        self.inner.channel_binding()
    }
}

impl<S, T> TlsConnect<S> for BoundedTlsConnect<T>
where
    S: 'static,
    T: TlsConnect<S> + 'static,
    T::Stream: Unpin,
    T::Error: 'static,
{
    type Stream = BoundedBackend<T::Stream>;
    type Error = T::Error;
    type Future = Pin<Box<dyn Future<Output = std::result::Result<Self::Stream, Self::Error>>>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            // Preserve the I/O error kind so interrupted handshakes remain retryable.
            let stream = self.inner.connect(stream).await?;
            self.handshake_completed.set(true);
            // Frame limits apply to decrypted PostgreSQL messages, not TLS records.
            Ok(BoundedBackend::new(stream, self.failure, self.limits))
        })
    }
}

impl<S> BoundedBackend<S> {
    fn new(inner: S, failure: ReceiveFailure, limits: FrameLimits) -> Self {
        Self {
            inner,
            failure,
            limits,
            header: [0; 5],
            header_read: 0,
            header_sent: 0,
            body_left: 0,
        }
    }

    fn fail(&self, error: Error, kind: io::ErrorKind, message: &'static str) -> io::Error {
        if self.failure.get().is_none() {
            self.failure.set(Some(error));
        }
        io::Error::new(kind, message)
    }

    fn finish_frame(&mut self) {
        if self.header_sent == self.header.len() && self.body_left == 0 {
            self.header_read = 0;
            self.header_sent = 0;
        }
    }

    fn read_error(&self, error: io::Error) -> io::Error {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            self.fail(
                Error::Unavailable,
                io::ErrorKind::UnexpectedEof,
                "postgresql backend frame truncated",
            )
        } else {
            error
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for BoundedBackend<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if output.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if this.failure.get().is_some() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "postgresql backend receive stopped",
            )));
        }
        while this.header_read < this.header.len() {
            let mut header = ReadBuf::new(&mut this.header[this.header_read..]);
            let read = match ready!(Pin::new(&mut this.inner).poll_read(cx, &mut header)) {
                Ok(()) => header.filled().len(),
                Err(error) => return Poll::Ready(Err(this.read_error(error))),
            };
            if read == 0 {
                return Poll::Ready(if this.header_read == 0 {
                    Ok(())
                } else {
                    Err(this.fail(
                        Error::Unavailable,
                        io::ErrorKind::UnexpectedEof,
                        "postgresql backend header truncated",
                    ))
                });
            }
            this.header_read += read;
            if this.header_read == this.header.len() {
                let length = i32::from_be_bytes([
                    this.header[1],
                    this.header[2],
                    this.header[3],
                    this.header[4],
                ]);
                if length < 4 {
                    return Poll::Ready(Err(this.fail(
                        Error::Database,
                        io::ErrorKind::InvalidData,
                        "postgresql backend frame length invalid",
                    )));
                }
                if length as usize >= this.limits.for_tag(this.header[0]) {
                    return Poll::Ready(Err(this.fail(
                        if this.header[0] == b'D' && this.limits.snapshot {
                            Error::SnapshotByteLimit {
                                limit: this.limits.normalized_bytes,
                            }
                        } else {
                            Error::Limit
                        },
                        io::ErrorKind::InvalidData,
                        "postgresql backend frame exceeds receive limit",
                    )));
                }
                this.body_left = length as usize - 4;
            }
        }
        if this.header_sent < this.header.len() {
            let count = output.remaining().min(this.header.len() - this.header_sent);
            output.put_slice(&this.header[this.header_sent..this.header_sent + count]);
            this.header_sent += count;
            this.finish_frame();
            return Poll::Ready(Ok(()));
        }

        let count = output.remaining().min(this.body_left);
        let mut body = ReadBuf::new(output.initialize_unfilled_to(count));
        let read = match ready!(Pin::new(&mut this.inner).poll_read(cx, &mut body)) {
            Ok(()) => body.filled().len(),
            Err(error) => return Poll::Ready(Err(this.read_error(error))),
        };
        if read == 0 {
            return Poll::Ready(Err(this.fail(
                Error::Unavailable,
                io::ErrorKind::UnexpectedEof,
                "postgresql backend body truncated",
            )));
        }
        output.advance(read);
        this.body_left -= read;
        this.finish_frame();
        // Return at this frame's boundary even if the destination has room.
        // Reading the next header here would let the driver coalesce more frames.
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for BoundedBackend<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

pub(crate) struct Session {
    client: Option<Client>,
    driver: JoinHandle<Result<()>>,
    statement: Option<Statement>,
    receive_failure: ReceiveFailure,
}
fn resolve_schema<'a>(
    cache: &'a mut Option<CachedSchema>,
    validated: &super::config::Validated,
    resolved: ResolvedSchema,
) -> Result<&'a CachedSchema> {
    if let Some(cached) = cache {
        if cached.resolved != resolved {
            return Err(Error::Metadata);
        }
    } else {
        let plan = Plan::resolve(&validated.common, &validated.source, &resolved)?;
        *cache = Some(CachedSchema { plan, resolved });
    }
    cache.as_ref().ok_or(Error::Metadata)
}

fn cursor_parameter_types(
    watermark: &CompiledWatermark,
    columns: &[tokio_postgres::Column],
) -> Result<Vec<Type>> {
    let names = match watermark {
        CompiledWatermark::Snapshot => vec![],
        CompiledWatermark::Scalar(cursor) => vec![cursor.column.as_str()],
        CompiledWatermark::Composite(cursor) => vec![
            cursor.timestamp_column.as_str(),
            cursor.tie_breaker_column.as_str(),
        ],
    };
    names
        .into_iter()
        .map(|name| {
            let mut matching = columns
                .iter()
                .filter(|column| column.name().eq_ignore_ascii_case(name));
            let column = matching.next().ok_or(Error::Metadata)?;
            if matching.next().is_some() {
                return Err(Error::Metadata);
            }
            Ok(column.type_().clone())
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct FetchSize {
    recent_row_bytes: [u64; FETCH_SIZE_WINDOW],
    observed: usize,
    next: usize,
}

impl FetchSize {
    fn target(&self, row_limit: usize, bytes_left: u64) -> usize {
        self.recent_row_bytes[..self.observed]
            .iter()
            .copied()
            .max()
            .map_or(1, |size| bytes_left / size)
            .min(row_limit as u64) as usize
    }

    fn observe(&mut self, row_bytes: u64) {
        self.recent_row_bytes[self.next] = row_bytes.max(1);
        self.next = (self.next + 1) % FETCH_SIZE_WINDOW;
        self.observed = self.observed.saturating_add(1).min(FETCH_SIZE_WINDOW);
    }
}

pub(crate) enum Action {
    Validate,
    Reconnect,
    Execute(Cursor),
}

pub(crate) enum Reply {
    Columns(Vec<ColumnMetadata>),
    Page(QueryPage),
    Done,
}

enum OperationCompletion<T> {
    Completed(Result<T>),
    Incomplete(Error),
}

enum OperationError {
    Query(Error),
    Rollback(Error),
}

impl From<Error> for OperationError {
    fn from(error: Error) -> Self {
        Self::Query(error)
    }
}

impl OperationError {
    fn into_error(self) -> Error {
        match self {
            Self::Query(error) | Self::Rollback(error) => error,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SessionClose {
    Graceful,
    Aborted,
}

/// Whether a statement could still be executing on the server when a session
/// closes. A joined driver only proves the local task stopped, so this decides
/// if an unexplained driver failure needs a server-query fence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CloseReason {
    /// An operation was in flight. A transport failure may have interrupted the
    /// client without stopping the backend statement.
    OperationInFlight,
    /// No statement was running, so nothing can outlive the local driver.
    Idle,
}

/// Classifies a joined driver result. A driver error proves local completion
/// only; during an active statement it cannot prove the server stopped.
fn driver_outcome(result: Result<()>, reason: CloseReason) -> SessionClose {
    match (result, reason) {
        (Ok(()), _) | (Err(_), CloseReason::Idle) => SessionClose::Graceful,
        (Err(_), CloseReason::OperationInFlight) => SessionClose::Aborted,
    }
}

async fn cancel_native(slot: &CancelSlot) {
    let token = slot.borrow().clone();
    if let Some(mut session) = token {
        // This is only a request. The operation and driver are still awaited.
        let _ = tokio::time::timeout(CANCEL_REQUEST_TIMEOUT, async {
            let stream = tokio::net::TcpStream::connect(session.address).await?;
            if let Some(tls) = session.tls.as_mut() {
                let connector = match <MakeRustlsConnect as MakeTlsConnect<
                    tokio::net::TcpStream,
                >>::make_tls_connect(tls, &session.host)
                {
                    Ok(connector) => connector,
                    Err(error) => match error {},
                };
                session
                    .token
                    .cancel_query_raw(stream, connector)
                    .await
                    .map_err(io::Error::other)
            } else {
                session
                    .token
                    .cancel_query_raw(stream, tokio_postgres::NoTls)
                    .await
                    .map_err(io::Error::other)
            }
        })
        .await;
    }
}

async fn tls_connector(config: &super::config::Connection) -> Result<Option<MakeRustlsConnect>> {
    tls_connector_with_system_roots(config, async {
        let mut roots = RootCertStore::empty();
        add_system_trust_anchors_to_root_cert_store(&mut roots)
            .await
            .map_err(|_| Error::TlsRoots)?;
        Ok(roots)
    })
    .await
}

// Keep platform trust loading lazy so CA-only connections never consult the
// system store, including when it is unavailable. Tests supply isolated roots.
async fn tls_connector_with_system_roots(
    config: &super::config::Connection,
    system_roots: impl Future<Output = Result<RootCertStore>>,
) -> Result<Option<MakeRustlsConnect>> {
    if !config.tls_enabled() {
        return Ok(None);
    }
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .ok_or(Error::TlsProvider)?;
    let mut roots = if config.include_system_ca_certs_pool() {
        system_roots.await?
    } else {
        RootCertStore::empty()
    };
    if let Some(path) = config.ca_file() {
        let pem = read_file_with_limit_async(path)
            .await
            .map_err(tls_ca_read)?;
        let certificates = CertificateDer::pem_slice_iter(&pem)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| Error::TlsCaParse)?;
        if certificates.is_empty() {
            return Err(Error::TlsCaParse);
        }
        for certificate in certificates {
            roots.add(certificate).map_err(|_| Error::TlsCaParse)?;
        }
    }
    if roots.is_empty() {
        return Err(Error::TlsRoots);
    }
    Ok(Some(MakeRustlsConnect::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| Error::TlsProvider)?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )))
}

fn spawn_driver<S, T>(
    mut connection: tokio_postgres::Connection<S, T>,
    failure: ReceiveFailure,
) -> JoinHandle<Result<()>>
where
    S: AsyncRead + AsyncWrite + Unpin + 'static,
    T: AsyncRead + AsyncWrite + Unpin + 'static,
{
    tokio::task::spawn_local(async move {
        loop {
            match poll_fn(|cx| connection.poll_message(cx)).await {
                None => return Ok(()),
                Some(Err(e)) => {
                    let error = failure.get().unwrap_or_else(|| database(e));
                    failure.set(Some(error));
                    return Err(error);
                }
                Some(Ok(tokio_postgres::AsyncMessage::Notice(_))) => {}
                Some(Ok(_)) => {
                    failure.set(Some(Error::Limit));
                    return Err(Error::Limit);
                }
            }
        }
    })
}

async fn await_operation<T>(
    future: impl Future<Output = std::result::Result<T, OperationError>>,
    operation: &Operation,
    cancel: &CancelSlot,
    deadline: Instant,
    on_failure: &dyn Fn(),
) -> OperationCompletion<T> {
    tokio::pin!(future);
    tokio::select! {
        biased;
        _ = operation.notify.notified() => {
            on_failure();
            operation.cancel();
            cancel_native(cancel).await;
            match tokio::time::timeout(CANCEL_COMPLETION_TIMEOUT, &mut future).await {
                Ok(Err(OperationError::Rollback(error) | OperationError::Query(error @ Error::Cleanup))) => {
                    OperationCompletion::Completed(Err(error))
                }
                Ok(_) => OperationCompletion::Completed(Err(Error::Cancelled)),
                Err(_) => OperationCompletion::Incomplete(Error::Cancelled),
            }
        }
        _ = tokio::time::sleep_until(deadline) => {
            on_failure();
            operation.cancel();
            cancel_native(cancel).await;
            match tokio::time::timeout(CANCEL_COMPLETION_TIMEOUT, &mut future).await {
                Ok(Err(OperationError::Rollback(error) | OperationError::Query(error @ (
                    Error::Cleanup | Error::Database | Error::Metadata | Error::Value | Error::Limit
                    | Error::SnapshotRowLimit { .. } | Error::SnapshotByteLimit { .. }
                )))) => OperationCompletion::Completed(Err(error)),
                Ok(_) => OperationCompletion::Completed(Err(Error::Timeout)),
                Err(_) => OperationCompletion::Incomplete(Error::Timeout),
            }
        }
        result = &mut future => OperationCompletion::Completed(result.map_err(OperationError::into_error)),
    }
}

async fn await_connection_setup<T>(
    deadline: Instant,
    timeout_error: Error,
    setup: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => Err(timeout_error),
        result = setup => result,
    }
}

async fn finish_transaction<T>(
    result: Result<T>,
    rollback: impl Future<Output = Result<()>>,
    op: &Operation,
) -> std::result::Result<T, OperationError> {
    rollback.await.map_err(OperationError::Rollback)?;
    // Cancellation must not hide an error already detected before rollback.
    if result.is_ok() {
        op.check()?;
    }
    Ok(result?)
}

fn session_options(timeout: Duration) -> String {
    format!(
        "-c search_path=pg_catalog -c TimeZone=UTC \
         -c default_transaction_read_only=on -c statement_timeout={} \
         -c idle_in_transaction_session_timeout={} \
         -c application_name=otel_arrow_postgresql_receiver",
        timeout.as_millis(),
        timeout.as_millis(),
    )
}

impl PostgreSqlAdapter {
    pub(crate) async fn run_worker(
        &mut self,
        action: Action,
        operation: &Operation,
        credential: &BasicAuthCredential,
        deadline: Instant,
        on_failure: &dyn Fn(),
    ) -> Result<Reply> {
        let cancel = self.cancel.clone();
        let completion = await_operation(
            self.perform(action, operation, credential, deadline, on_failure),
            operation,
            &cancel,
            deadline,
            on_failure,
        )
        .await;
        let mut result = match completion {
            OperationCompletion::Completed(result) => result,
            OperationCompletion::Incomplete(error) => {
                return Err(self.recover_incomplete_operation(error).await);
            }
        };
        // Requests see only a closed driver after a framing failure. Preserve the
        // actual receive limit instead of retrying an unavailable database.
        if result.as_ref().err() != Some(&Error::Cleanup)
            && let Some(error) = self
                .session
                .as_ref()
                .and_then(|session| session.receive_failure.get())
        {
            result = Err(error);
        }
        if result.as_ref().err() == Some(&Error::Cleanup) {
            // A later successful close cannot prove an earlier abandoned operation
            // stopped. Keep shutdown terminal so source ownership is quarantined.
            self.poisoned = true;
        }
        if result.is_err() {
            on_failure();
            operation.cancel();
            // The failed operation may have left the backend executing, so a
            // driver error here must fence rather than look graceful.
            if self
                .close_session(CloseReason::OperationInFlight)
                .await
                .is_err()
            {
                self.poisoned = true;
                result = Err(Error::Cleanup);
            }
        }
        result
    }

    async fn recover_incomplete_operation(&mut self, error: Error) -> Error {
        let had_session = self.session.is_some();
        let close = match self.close_session(CloseReason::OperationInFlight).await {
            Ok(close) => close,
            Err(_) => {
                self.poisoned = true;
                return Error::Cleanup;
            }
        };
        if had_session && close == SessionClose::Graceful {
            // The joined local driver proves that it cannot send more work, but
            // a partitioned server may still be executing the last statement.
            // Every session uses this same statement timeout, so waiting one
            // full interval after the join safely fences that old backend work.
            self.fence_server_query();
        }
        error
    }

    /// Delays the next connection until an orphaned backend statement must have
    /// ended.
    ///
    /// What this protects: server resources, not receiver correctness. Pages are
    /// read-only and a failed page is discarded without advancing the
    /// checkpoint, so a stale backend query overlapping a new one cannot corrupt
    /// the cursor. The fence keeps the receiver from stacking duplicate
    /// expensive queries and from pinning extra snapshots against VACUUM.
    ///
    /// One rule decides when it applies: fence whenever a backend statement may
    /// still be running. A joined driver only proves the local task stopped, so
    /// an interrupted statement still needs the wait, while an idle teardown
    /// needs none. See `CloseReason`.
    ///
    /// The wait is one operation timeout, which is also the `statement_timeout`
    /// set by `session_options`, so the server has terminated the orphan by the
    /// time the fence expires.
    fn fence_server_query(&mut self) {
        let deadline = Instant::now() + self.validated.common.timeout();
        self.reconnect_not_before = Some(
            self.reconnect_not_before
                .map_or(deadline, |existing| existing.max(deadline)),
        );
    }

    pub(crate) async fn await_reconnect_fence(&mut self, op: &Operation) -> Result<()> {
        let Some(deadline) = self.reconnect_not_before else {
            return Ok(());
        };
        if deadline > Instant::now() {
            tokio::select! {
                biased;
                _ = op.notify.notified() => return Err(Error::Cancelled),
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
        op.check()?;
        self.reconnect_not_before = None;
        Ok(())
    }

    pub(crate) async fn close_session(&mut self, reason: CloseReason) -> Result<SessionClose> {
        let _ = self.cancel.borrow_mut().take();
        if let Some(session) = self.session.as_mut() {
            let _ = session.statement.take();
            let _ = session.client.take();
            let outcome = match tokio::time::timeout(
                CONNECTION_SHUTDOWN_TIMEOUT,
                &mut session.driver,
            )
            .await
            {
                // A joined task confirms the driver stopped, but only a driver
                // that ended without error rules out interrupted server work.
                // A panic-style JoinError means cleanup itself was not observed.
                Ok(Ok(result)) => Ok(driver_outcome(result, reason)),
                Ok(Err(_)) => Err(Error::Cleanup),
                Err(_) => {
                    // Aborting and then observing a cancellation-style JoinError
                    // proves the local task stopped. It does not prove the server
                    // query stopped, so the outcome installs a reconnect fence.
                    session.driver.abort();
                    match (&mut session.driver).await {
                        Err(error) if error.is_cancelled() => Ok(SessionClose::Aborted),
                        Ok(result) => Ok(driver_outcome(result, reason)),
                        Err(_) => Err(Error::Cleanup),
                    }
                }
            };
            let _ = self.session.take();
            match outcome {
                Ok(SessionClose::Aborted) => self.fence_server_query(),
                Err(_) => self.poisoned = true,
                Ok(SessionClose::Graceful) => {}
            }
            return outcome;
        }
        Ok(SessionClose::Graceful)
    }

    async fn connect(
        &mut self,
        op: &Operation,
        credential: &BasicAuthCredential,
        operation_deadline: Instant,
    ) -> Result<()> {
        if self.poisoned {
            return Err(Error::Cleanup);
        }
        op.check()?;
        let config = &self.validated.config.connection;
        // Password refresh may reconnect the same principal, but switching users
        // could change visible rows/grants underneath an existing source cursor.
        if self
            .principal
            .as_ref()
            .is_some_and(|principal| principal.expose_secret() != credential.expose_username())
        {
            return Err(Error::Credential);
        }
        op.check()?;
        let mut pg = tokio_postgres::Config::new();
        let _ = pg
            .host(&config.host)
            .port(config.port)
            .dbname(&config.database)
            .user(credential.expose_username())
            .password(credential.expose_password())
            .ssl_mode(if config.tls_enabled() {
                SslMode::Require
            } else {
                SslMode::Disable
            })
            .connect_timeout(CONNECTION_TIMEOUT)
            .options(session_options(self.validated.common.timeout()));
        let receive_failure = ReceiveFailure::default();
        let limits = FrameLimits::new(self.validated.common.max_normalized_bytes())?;
        let limits = if matches!(
            self.validated.common.watermark(),
            CompiledWatermark::Snapshot
        ) {
            limits.for_snapshot()
        } else {
            limits
        };
        let cap = Instant::now() + CONNECTION_TIMEOUT;
        let deadline = operation_deadline.min(cap);
        let timeout_error = if operation_deadline <= cap {
            Error::Timeout
        } else {
            Error::Unavailable
        };
        let check_setup = || {
            op.check()?;
            if Instant::now() >= deadline {
                return Err(timeout_error);
            }
            Ok(())
        };
        let setup = async {
            check_setup()?;
            let mut tls = tls_connector(config).await?;
            check_setup()?;
            let cancel_tls = tls.clone();
            let stream = tokio::net::TcpStream::connect((config.host.as_str(), config.port))
                .await
                .map_err(|_| Error::Unavailable)?;
            check_setup()?;
            let address = stream.peer_addr().map_err(|_| Error::Unavailable)?;
            // Match the native driver's socket setting when supplying our own stream.
            stream.set_nodelay(true).map_err(|_| Error::Unavailable)?;
            let stream = tokio::io::BufReader::with_capacity(READ_BUFFER_BYTES, stream);
            let driver_failure = receive_failure.clone();
            let (client, driver) = if let Some(tls) = tls.as_mut() {
                let inner = match <MakeRustlsConnect as MakeTlsConnect<
                    tokio::io::BufReader<tokio::net::TcpStream>,
                >>::make_tls_connect(tls, &config.host)
                {
                    Ok(connector) => connector,
                    Err(error) => match error {},
                };
                let handshake_completed = Rc::new(Cell::new(false));
                let connector = BoundedTlsConnect {
                    inner,
                    failure: receive_failure.clone(),
                    limits,
                    handshake_completed: handshake_completed.clone(),
                };
                let (client, connection) =
                    pg.connect_raw(stream, connector).await.map_err(|error| {
                        receive_failure.get().unwrap_or_else(|| {
                            let error = database(error);
                            if error == Error::Database && !handshake_completed.get() {
                                Error::TlsHandshake
                            } else {
                                error
                            }
                        })
                    })?;
                check_setup()?;
                let driver = spawn_driver(connection, driver_failure);
                (client, driver)
            } else {
                let stream = BoundedBackend::new(stream, receive_failure.clone(), limits);
                let (client, connection) = pg
                    .connect_raw(stream, tokio_postgres::NoTls)
                    .await
                    .map_err(|error| receive_failure.get().unwrap_or_else(|| database(error)))?;
                check_setup()?;
                let driver = spawn_driver(connection, driver_failure);
                (client, driver)
            };
            Ok::<_, Error>((client, driver, address, cancel_tls))
        };
        let (client, driver, address, tls) = await_connection_setup(deadline, timeout_error, setup)
            .await
            .map_err(|error| receive_failure.get().unwrap_or(error))?;
        *self.cancel.borrow_mut() = Some(CancelSession {
            token: client.cancel_token(),
            address,
            tls,
            host: config.host.clone(),
        });
        if self.principal.is_none() {
            self.principal = Some(credential.expose_username().to_owned().into());
        }
        self.session = Some(Session {
            client: Some(client),
            driver,
            statement: None,
            receive_failure,
        });
        op.check()
    }

    async fn perform(
        &mut self,
        action: Action,
        op: &Operation,
        credential: &BasicAuthCredential,
        deadline: Instant,
        on_failure: &dyn Fn(),
    ) -> std::result::Result<Reply, OperationError> {
        op.check()?;
        if self.poisoned {
            return Err(Error::Cleanup.into());
        }
        if matches!(action, Action::Reconnect) {
            self.connect(op, credential, deadline).await?;
            return Ok(Reply::Done);
        }
        if self.session.is_none() {
            self.connect(op, credential, deadline).await?;
        }
        let session = self.session.as_mut().ok_or(Error::Cleanup)?;
        let tx = session
            .client
            .as_mut()
            .ok_or(Error::Cleanup)?
            .build_transaction()
            .read_only(true)
            .isolation_level(IsolationLevel::ReadCommitted)
            .start()
            .await
            .map_err(database)?;
        let result = async {
            op.check()?;
            let mut described = tx
                .prepare(self.validated.source.sql())
                .await
                .map_err(database)?;
            op.check()?;
            let native_parameter_types =
                cursor_parameter_types(self.validated.common.watermark(), described.columns())?;
            if described.params() != native_parameter_types {
                // Other expressions can bias untyped inference (for example,
                // COALESCE($1, 0) infers int4 for a bigint cursor). Only the
                // description prepared with cursor-native types may be cached.
                described = tx
                    .prepare_typed(self.validated.source.sql(), &native_parameter_types)
                    .await
                    .map_err(database)?;
                op.check()?;
            }
            let cached = resolve_schema(
                &mut self.schema,
                &self.validated,
                ResolvedSchema::discover(described.columns())?,
            )?;
            let schema = &cached.resolved;
            let plan = &cached.plan;
            let parameter_types: Vec<_> = plan
                .cursor
                .indices()
                .iter()
                .map(|&index| schema.native_types[index].clone())
                .collect();
            if described.params() != parameter_types {
                return Err(Error::Metadata);
            }
            if session.statement.is_none() {
                let statement = tx
                    .prepare_typed(&plan.sql, &parameter_types)
                    .await
                    .map_err(database)?;
                op.check()?;
                if statement.params() != parameter_types
                    || statement.columns().len() != schema.columns.len()
                {
                    return Err(Error::Metadata);
                }
                if ResolvedSchema::discover(statement.columns())? != *schema {
                    return Err(Error::Metadata);
                }
                session.statement = Some(statement);
            }
            let columns = metadata(schema);
            let Action::Execute(cursor) = action else {
                return Ok(Reply::Columns(columns));
            };
            self.validated
                .common
                .watermark()
                .validate_cursor(&cursor)
                .map_err(|_| Error::Value)?;
            let parameters = convert::parameters(&cursor, plan, schema)?;
            let parameters: Vec<&(dyn ToSql + Sync)> = parameters
                .iter()
                .map(|parameter| parameter.as_ref())
                .collect();
            let mut previous = convert::cursor_position(&cursor)?;
            let snapshot = matches!(plan.cursor, super::query::CursorColumns::Snapshot);
            op.check()?;
            let statement = session.statement.as_ref().ok_or(Error::Metadata)?;
            let portal = tx.bind(statement, &parameters).await.map_err(database)?;
            op.check()?;
            let mut page = QueryPage {
                completion: QueryCompletion::Incomplete,
                columns,
                rows: Vec::new(),
            };
            let max_rows = self.validated.common.max_rows();
            let limit = self.validated.common.max_normalized_bytes();
            let raw_limit = FrameLimits::new(limit)?.raw_row();
            let mut payload = page_metadata_bytes(&page);
            if payload > limit {
                return Err(if snapshot {
                    Error::SnapshotByteLimit { limit }
                } else {
                    Error::Limit
                });
            }
            let probe_rows = max_rows + 1;
            'page: while page.rows.len() < probe_rows {
                op.check()?;
                // Probe one row initially; retain the largest observed size across
                // pages so wide rows do not repeatedly drain oversized fetch groups.
                // A historical wide row or spare capacity must not prevent a
                // smaller next row from fitting: probe one when the estimate is
                // exhausted, and let actual admission decide.
                let used = payload + (page.rows.capacity() * size_of::<CursorRow>()) as u64;
                let target = self
                    .fetch_size
                    .target(
                        (probe_rows - page.rows.len()).min(self.validated.common.fetch_size_rows()),
                        limit.saturating_sub(used),
                    )
                    .max(1);
                let stream = tx
                    .query_portal_raw(&portal, target as i32)
                    .await
                    .map_err(database)?;
                op.check()?;
                tokio::pin!(stream);
                let mut fetched = 0;
                while let Some(native) = stream.next().await {
                    op.check()?;
                    let native = native.map_err(database)?;
                    if snapshot && page.rows.len() == max_rows {
                        return Err(Error::SnapshotRowLimit { limit: max_rows });
                    }
                    let decoded =
                        convert::row(&native, plan, schema, &mut self.timestamp_cache, raw_limit)?;
                    op.check()?;
                    let size = row_heap_bytes(&decoded.row) + size_of::<CursorRow>() as u64;
                    // Fetch sizing is only an estimate. Enforce the byte ceiling
                    // without advancing the returned cursor past an unaccepted row.
                    let admitted = admit_row(
                        &mut page.rows,
                        &mut payload,
                        decoded,
                        max_rows,
                        limit,
                        &previous,
                    )?;
                    self.fetch_size.observe(size);
                    let Some(position) = admitted else {
                        break 'page;
                    };
                    previous = position;
                    fetched += 1;
                }
                op.check()?;
                if fetched < target {
                    page.completion = QueryCompletion::Complete;
                    break;
                }
            }
            Ok(Reply::Page(page))
        }
        .await;
        if result.is_err() {
            on_failure();
        }
        // Rollback also closes discarded portal rows. Never hold a snapshot over ACK.
        // An error discards the entire partial page; rollback failure takes precedence
        // so no otherwise-successful page escapes without transaction cleanup.
        finish_transaction(result, async { tx.rollback().await.map_err(database) }, op).await
    }
}

fn page_metadata_bytes(page: &QueryPage) -> u64 {
    (size_of::<QueryPage>() + page.columns.capacity() * size_of::<ColumnMetadata>()) as u64
        + page
            .columns
            .iter()
            .map(|column| (column.name.capacity() + column.source_type.capacity()) as u64)
            .sum::<u64>()
}

pub(crate) fn admit_row(
    rows: &mut Vec<CursorRow>,
    payload: &mut u64,
    decoded: convert::DecodedRow,
    max_rows: usize,
    limit: u64,
    previous: &convert::CursorPosition,
) -> Result<Option<convert::CursorPosition>> {
    let snapshot = matches!(previous, convert::CursorPosition::Snapshot);
    if snapshot && rows.len() >= max_rows {
        return Err(Error::SnapshotRowLimit { limit: max_rows });
    }
    let result =
        push_bounded_row_with_validation(rows, payload, decoded.row, max_rows, limit, |_, _| {
            if !(snapshot && matches!(decoded.position, convert::CursorPosition::Snapshot)) {
                ensure_advance(previous, &decoded.position)
                    .map_err(|_| RowAdmissionError::InvalidCursor)?;
            }
            Ok(())
        })
        .map_err(|error| match error {
            RowAdmissionError::InvalidCursor => Error::Value,
            RowAdmissionError::Limit { .. } => Error::Limit,
        });
    match result {
        Ok(false) | Err(Error::Limit) if snapshot => Err(Error::SnapshotByteLimit { limit }),
        result => result.map(|admitted| admitted.then_some(decoded.position)),
    }
}

fn metadata(schema: &ResolvedSchema) -> Vec<ColumnMetadata> {
    schema
        .columns
        .iter()
        .map(|c| ColumnMetadata {
            name: c.name.clone(),
            source_type: c.source_type.clone(),
            nullable: c.nullable,
        })
        .collect()
}

fn ensure_advance(
    previous: &convert::CursorPosition,
    next: &convert::CursorPosition,
) -> Result<()> {
    if !previous.strictly_precedes(next)? {
        return Err(Error::Value);
    }

    Ok(())
}

#[cfg(test)]
mod source_boundary_tests {
    use super::*;
    use otel_arrow_dfe_scraper::database::{CellValue, Row, ScalarValue};

    fn row(id: i64) -> convert::DecodedRow {
        convert::DecodedRow {
            row: CursorRow {
                row: Row {
                    values: vec![CellValue::Int64(id)],
                },
                cursor: ScalarValue::Int64(id).into(),
            },
            position: convert::CursorPosition::Int64(id),
        }
    }

    fn timestamp_row(micros: i64, tie: Option<i64>) -> convert::DecodedRow {
        let value = convert::decode(&Type::TIMESTAMP, &micros.to_be_bytes()).unwrap();
        let CellValue::Timestamp(text) = &value else {
            panic!("timestamp decoder returned a different type");
        };
        let native = chrono::NaiveDate::from_ymd_opt(2000, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            + chrono::Duration::microseconds(micros);
        let (cursor, position) = match tie {
            Some(tie) => (
                Cursor::composite(text.clone(), tie),
                convert::CursorPosition::Composite(native, tie),
            ),
            None => (
                ScalarValue::Timestamp(text.clone()).into(),
                convert::CursorPosition::Timestamp(native),
            ),
        };
        convert::DecodedRow {
            row: CursorRow {
                row: Row {
                    values: vec![value],
                },
                cursor,
            },
            position,
        }
    }

    /// Scenario: A duplicate successor would be deferred at a row or normalized-byte limit.
    /// Guarantees: Admission rejects the cursor before dropping the successor or changing the prefix.
    #[test]
    fn deferred_rows_cannot_hide_duplicate_cursors() {
        let one_row = row_heap_bytes(&row(1).row) + size_of::<CursorRow>() as u64;
        for (max_rows, limit) in [(1, 4096), (2, one_row)] {
            let mut rows = Vec::new();
            let mut payload = 0;
            let previous = admit_row(
                &mut rows,
                &mut payload,
                row(1),
                max_rows,
                limit,
                &convert::CursorPosition::Int64(0),
            )
            .unwrap()
            .unwrap();
            let retained = payload;
            assert_eq!(
                admit_row(&mut rows, &mut payload, row(1), max_rows, limit, &previous),
                Err(Error::Value)
            );
            assert!(
                admit_row(&mut rows, &mut payload, row(2), max_rows, limit, &previous)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(rows.len(), 1);
            assert_eq!(payload, retained);
        }
    }

    /// Scenario: Native scalar and composite timestamps reach row or byte ceilings.
    /// Guarantees: Duplicate, backwards and incompatible positions fail before deferral; valid
    /// successors preserve the exact prefix, payload and capacity when they cannot fit.
    #[test]
    fn native_timestamp_ordering_is_checked_before_deferral() {
        for tie in [None, Some(7)] {
            let first = timestamp_row(1, tie);
            let one_row = row_heap_bytes(&first.row) + size_of::<CursorRow>() as u64;
            for (max_rows, limit) in [(1, 4096), (2, one_row)] {
                let mut rows = Vec::new();
                let mut payload = 0;
                let committed = timestamp_row(0, tie).position;
                let previous = admit_row(
                    &mut rows,
                    &mut payload,
                    timestamp_row(1, tie),
                    max_rows,
                    limit,
                    &committed,
                )
                .unwrap()
                .unwrap();
                let prefix = rows.clone();
                let retained = payload;
                let capacity = rows.capacity();
                let mut invalid = vec![timestamp_row(1, tie), timestamp_row(0, tie), row(2)];
                if tie.is_some() {
                    invalid.push(timestamp_row(1, Some(6)));
                }
                for candidate in invalid {
                    assert_eq!(
                        admit_row(
                            &mut rows,
                            &mut payload,
                            candidate,
                            max_rows,
                            limit,
                            &previous
                        ),
                        Err(Error::Value)
                    );
                }
                assert!(
                    admit_row(
                        &mut rows,
                        &mut payload,
                        timestamp_row(2, tie.map(|_| 0)),
                        max_rows,
                        limit,
                        &previous,
                    )
                    .unwrap()
                    .is_none()
                );
                assert_eq!(rows, prefix);
                assert_eq!(payload, retained);
                assert_eq!(rows.capacity(), capacity);
            }
        }
    }

    /// Scenario: Scalar timestamps advance by a microsecond, or composite ties advance at one time.
    /// Guarantees: Native ordering admits both page modes and validates the first row against the
    /// committed position even when no row or byte budget is available.
    #[test]
    fn native_timestamp_pages_validate_the_committed_position() {
        for tie in [None, Some(7)] {
            let committed = timestamp_row(0, tie).position;
            let mut rows = Vec::new();
            let mut payload = 0;
            assert_eq!(
                admit_row(
                    &mut rows,
                    &mut payload,
                    timestamp_row(0, tie),
                    0,
                    0,
                    &committed
                ),
                Err(Error::Value)
            );
            assert!(rows.is_empty());
            assert_eq!(payload, 0);
            let previous = admit_row(
                &mut rows,
                &mut payload,
                timestamp_row(1, tie),
                2,
                4096,
                &committed,
            )
            .unwrap()
            .unwrap();
            let second = if tie.is_some() {
                timestamp_row(1, Some(8))
            } else {
                timestamp_row(2, None)
            };
            assert!(
                admit_row(&mut rows, &mut payload, second, 2, 4096, &previous)
                    .unwrap()
                    .is_some()
            );
            assert_eq!(rows.len(), 2);
        }
    }
}

#[cfg(test)]
postgresql_module_tests!(worker);

#[cfg(test)]
postgresql_module_tests!(framing);

#[cfg(test)]
#[path = "tls_tests.rs"]
mod tls_tests;

#[cfg(test)]
#[path = "ci/live_tests.rs"]
mod live_tests;
