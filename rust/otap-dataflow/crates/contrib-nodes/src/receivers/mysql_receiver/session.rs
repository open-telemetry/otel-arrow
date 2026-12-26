// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Verified session setup with published mysql_async 0.37.1 allocation controls.

use super::{MySqlConnectionConfig, MySqlOperation, MySqlWorker, MySqlWorkerError};
use futures::future::LocalBoxFuture;
use mysql_async::{
    Conn, DriverError, IoError, Opts, OptsBuilder, Row, SslOpts, prelude::Queryable,
};
use mysql_common::proto::codec::error::PacketCodecError;
use otel_arrow_dfe_engine::{
    capability::auth::{
        BasicAuthCredential, basic_auth_provider::BASIC_AUTH_CREDENTIAL_USABLE_MARGIN,
    },
    local::capability::auth::basic_auth_provider::BasicAuthProvider,
};
use otel_arrow_dfe_otap::tls_utils::{load_system_certificates_der, read_file_with_limit_async};
use rustls_pki_types::{CertificateDer, pem::PemObject};
use std::{ffi::OsStr, io::ErrorKind, net::IpAddr, sync::OnceLock, time::Duration};

// Published mysql_async 0.37.1 / mysql_common 0.37.3 already enforces the
// default 4 MiB pre-auth packet limit via DEFAULT_MAX_ALLOWED_PACKET and
// enforces max_allowed_packet(4 MiB) post-auth. Custom pre-auth overrides and
// prepare/result-set metadata-block limits (blackbeam/mysql_async#415) are
// deferred until an upstream crates.io release newer than 0.37.1 is published.
const PACKET_BYTES: usize = 4 * 1024 * 1024;
const ROOT_BYTES: usize = 4 * 1024 * 1024;
// Ample for MySQL 8.4's mode names, without trusting arbitrary server text.
const SQL_MODE_BYTES: usize = 4096;
const INCOMPATIBLE_MODES: [&str; 5] = [
    "ANSI", // This composite mode would re-enable two of the modes below.
    "ANSI_QUOTES",
    "NO_BACKSLASH_ESCAPES",
    "PIPES_AS_CONCAT",
    "HIGH_NOT_PRECEDENCE",
];

const BUFFER_PROFILE_VARIABLES: [&str; 3] = [
    "MYSQL_ASYNC_BUFFER_POOL_CAP",
    "MYSQL_ASYNC_BUFFER_SIZE_CAP",
    "MYSQL_ASYNC_BUFFER_INIT_CAP",
];
const DEFAULT_BUFFER_PROFILE: BufferProfile = BufferProfile {
    pool_cap: 128,
    size_cap: 4_194_304,
    init_cap: 0,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BufferProfile {
    pool_cap: usize,
    size_cap: usize,
    init_cap: usize,
}

// The driver pool is process-global, so supported callers must agree across
// workers. This records our checked policy, not the driver's private OnceLock.
static CHECKED_BUFFER_PROFILE: OnceLock<BufferProfile> = OnceLock::new();

/// Validates and records the process-wide MySQL packet-buffer policy.
///
/// Establish the environment before ANY `mysql_async` use and never mutate it
/// at runtime. Call this during factory/startup preparation, before admission.
/// This cannot prove that an unsupported earlier direct-driver caller did not
/// already initialize the driver's private pool; it neither inspects nor resets it.
///
/// Only `MYSQL_ASYNC_BUFFER_POOL_CAP`, `MYSQL_ASYNC_BUFFER_SIZE_CAP`, and
/// `MYSQL_ASYNC_BUFFER_INIT_CAP` are read. Missing values mean 128, 4194304, and 0.
/// Explicit values must be nonempty ASCII decimal digits: pool count 1..128,
/// retained bytes 0..4194304, and initial bytes 0..retained bytes. Zero pool count
/// is NOT a disable switch. Invalid inputs do not record a profile; subsequent
/// valid reads must match the first valid numeric tuple.
///
/// No connection, worker, or crypto provider is created. This is not an isolated
/// heap/RSS cap or proof of actual pool occupancy; see the module README.
pub fn validate_mysql_process_configuration() -> Result<(), MySqlSessionError> {
    let values = BUFFER_PROFILE_VARIABLES.map(std::env::var_os);
    record_buffer_profile(parse_buffer_profile(
        values.each_ref().map(|value| value.as_deref()),
    )?)
}

fn parse_buffer_profile(values: [Option<&OsStr>; 3]) -> Result<BufferProfile, MySqlSessionError> {
    fn decimal(value: Option<&OsStr>, default: usize) -> Result<usize, MySqlSessionError> {
        let Some(value) = value else {
            return Ok(default);
        };
        let value = value
            .to_str()
            .ok_or(MySqlSessionError::ProcessConfiguration)?;
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(MySqlSessionError::ProcessConfiguration);
        }
        value
            .parse()
            .map_err(|_| MySqlSessionError::ProcessConfiguration)
    }

    let [pool, size, init] = values;
    let profile = BufferProfile {
        pool_cap: decimal(pool, DEFAULT_BUFFER_PROFILE.pool_cap)?,
        size_cap: decimal(size, DEFAULT_BUFFER_PROFILE.size_cap)?,
        init_cap: decimal(init, DEFAULT_BUFFER_PROFILE.init_cap)?,
    };
    if !(1..=DEFAULT_BUFFER_PROFILE.pool_cap).contains(&profile.pool_cap)
        || profile.size_cap > DEFAULT_BUFFER_PROFILE.size_cap
        || profile.init_cap > profile.size_cap
    {
        return Err(MySqlSessionError::ProcessConfiguration);
    }
    Ok(profile)
}

fn record_buffer_profile(profile: BufferProfile) -> Result<(), MySqlSessionError> {
    if *CHECKED_BUFFER_PROFILE.get_or_init(|| profile) != profile {
        return Err(MySqlSessionError::ProcessConfiguration);
    }
    Ok(())
}

fn user_limit_resource(message: &str) -> Option<&str> {
    let resource = message.rsplit('\'').nth(1)?;
    matches!(
        resource,
        "max_user_connections" | "max_connections_per_hour" | "max_questions" | "max_updates"
    )
    .then_some(resource)
}

/// Redacted categories, never driver text, SQL, endpoint, row, or credential data.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum MySqlSessionError {
    /// Cancellation, deadline, or an unconfirmed worker lifecycle.
    #[error(transparent)]
    Worker(#[from] MySqlWorkerError),
    /// The local provider could not supply a usable credential snapshot.
    #[error("mysql: credential unavailable, expired, or invalid")]
    Credential,
    /// The process must install its workspace-selected provider before connecting.
    #[error("mysql: no installed TLS crypto provider")]
    TlsProvider,
    /// A CA read, parse, size, or native-trust failure.
    #[error("mysql: invalid or unavailable TLS trust roots")]
    TlsRoots,
    /// Mandatory certificate, identity, or TLS protocol verification failed.
    #[error("mysql: verified TLS failed")]
    Tls,
    /// The authenticated server did not report a supported Oracle MySQL release.
    #[error("mysql: unsupported server product or version")]
    Identity,
    /// Login or authorization was rejected permanently.
    #[error("mysql: authentication or authorization rejected")]
    Authentication,
    /// Explicit database/options were invalid.
    #[error("mysql: invalid connection configuration")]
    Configuration,
    /// The process packet-buffer profile is invalid or differs from the first valid check.
    #[error("mysql: invalid or changed process buffer configuration")]
    ProcessConfiguration,
    /// A transient transport or server-availability failure, not cleanup evidence.
    #[error("mysql: server temporarily unavailable")]
    Unavailable,
    /// MySQL reported a native statement timeout/interruption.
    #[error("mysql: server statement deadline or interruption")]
    StatementDeadline,
    /// The server rejected a statement without exposing its text.
    #[error("mysql: statement rejected")]
    Statement,
    /// A packet or bounded session input exceeded its limit.
    #[error("mysql: session resource limit exceeded")]
    Limit,
    /// An unexpected protocol response or incompatible session state.
    #[error("mysql: invalid protocol or session state")]
    Protocol,
}

impl MySqlSessionError {
    /// Only availability is retryable, AND only after successful session shutdown.
    #[must_use]
    pub const fn is_transient_availability(self) -> bool {
        matches!(self, Self::Unavailable)
    }
}

impl From<mysql_async::Error> for MySqlSessionError {
    fn from(error: mysql_async::Error) -> Self {
        use mysql_async::Error;
        match error {
            Error::Io(IoError::Tls(_)) => Self::Tls,
            Error::Io(IoError::Io(error)) => {
                if matches!(
                    error
                        .get_ref()
                        .and_then(|e| e.downcast_ref::<PacketCodecError>()),
                    Some(PacketCodecError::PacketTooLarge)
                ) {
                    Self::Limit
                } else if error.get_ref().is_some_and(|e| e.is::<rustls::Error>()) {
                    Self::Tls
                } else if matches!(
                    error.kind(),
                    ErrorKind::AddrNotAvailable
                        | ErrorKind::ConnectionRefused
                        | ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::NotConnected
                        | ErrorKind::HostUnreachable
                        | ErrorKind::NetworkUnreachable
                        | ErrorKind::NetworkDown
                        | ErrorKind::TimedOut
                        | ErrorKind::BrokenPipe
                        | ErrorKind::UnexpectedEof
                ) {
                    Self::Unavailable
                } else {
                    Self::Protocol
                }
            }
            Error::Server(error) => match error.code {
                1044 | 1045 | 1142 | 1143 | 1227 | 1251 | 1524 | 1698 | 3118 => {
                    Self::Authentication
                }
                1040 | 1053 | 1158..=1161 | 1203 | 3032 | 4031 => Self::Unavailable,
                1226 if user_limit_resource(&error.message) == Some("max_user_connections") => {
                    Self::Unavailable
                }
                1049 => Self::Configuration,
                1153 => Self::Limit,
                1317 | 3024 => Self::StatementDeadline,
                _ => Self::Statement,
            },
            Error::Driver(DriverError::PacketTooLarge) => Self::Limit,
            Error::Driver(DriverError::NoClientSslFlagFromServer) => Self::Tls,
            Error::Driver(
                DriverError::UnknownAuthPlugin { .. }
                | DriverError::MysqlOldPasswordDisabled
                | DriverError::CleartextPluginDisabled,
            ) => Self::Authentication,
            Error::Driver(DriverError::ConnectionClosed) => Self::Unavailable,
            Error::Url(_) => Self::Configuration,
            // Metadata and other protocol failures are permanent, never availability retries.
            _ => Self::Protocol,
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn probe_error(error: mysql_async::Error) -> MySqlSessionError {
    // No operator SQL has been submitted. An idle server can send an ERR at
    // sequence zero while this idempotent setup probe expects sequence one.
    // Keep sequence failures during the actual query permanently classified.
    if matches!(&error, mysql_async::Error::Io(IoError::Io(error))
        if matches!(error.get_ref().and_then(|error| error.downcast_ref::<PacketCodecError>()),
            Some(PacketCodecError::PacketsOutOfSync)))
    {
        MySqlSessionError::Unavailable
    } else {
        error.into()
    }
}

/// One verified session owner, retained until positive local resource completion.
///
/// No pool, provider, driver object, or reconnect loop lives on the pipeline.
/// F must retain this object AND its source lease after failed/timed-out shutdown.
/// Local completion does not prove a disconnected server query has stopped.
#[must_use = "retain the session and source lease until shutdown returns Ok"]
pub struct MySqlSession {
    worker: MySqlWorker,
    statement_timeout: Duration,
}

// Extend worker retirement to local acquisition and pre-submission failures.
// This only borrows the existing owner; it creates no additional resource.
struct OperationGuard<'a> {
    worker: &'a mut MySqlWorker,
    succeeded: bool,
}

impl Drop for OperationGuard<'_> {
    fn drop(&mut self) {
        if !self.succeeded {
            self.worker.retire();
        }
    }
}

impl MySqlSession {
    /// Checks the process profile, then creates an empty owner with a 1ms..5min SELECT ceiling.
    pub fn new(statement_timeout: Duration) -> Result<Self, MySqlSessionError> {
        validate_mysql_process_configuration()?;
        require_provider()?;
        let _ = MySqlOperation::new(statement_timeout)?;
        Ok(Self {
            worker: MySqlWorker::new()?,
            statement_timeout,
        })
    }

    /// Acquires credentials locally, then connects and validates on the worker.
    ///
    /// Create `operation` BEFORE this call using `config.connect_timeout()`.
    /// Its deadline covers provider acquisition, roots, DNS, TLS, auth, and setup.
    /// A separate config ceiling also prevents a longer caller scope extending
    /// connection setup. Reconnect requires a new owner AFTER shutdown succeeds;
    /// calling connect again on a populated owner is an error, not replacement.
    /// Errors or abandonment after polling retire even during local acquisition.
    pub async fn connect(
        &mut self,
        operation: &MySqlOperation,
        config: &MySqlConnectionConfig,
        provider: &dyn BasicAuthProvider,
    ) -> Result<(), MySqlSessionError> {
        self.connect_with_resolver(operation, config, provider, |host, port| async move {
            let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
            Ok(addrs.map(|addr| addr.ip()).collect())
        })
        .await
    }

    async fn connect_with_resolver<F, Fut>(
        &mut self,
        operation: &MySqlOperation,
        config: &MySqlConnectionConfig,
        provider: &dyn BasicAuthProvider,
        resolve: F,
    ) -> Result<(), MySqlSessionError>
    where
        F: FnOnce(String, u16) -> Fut + Send + 'static,
        Fut: Future<Output = std::io::Result<Vec<IpAddr>>>,
    {
        let config = config.clone();
        let timeout = self.statement_timeout;
        let connect_deadline = tokio::time::Instant::now() + config.connect_timeout();
        let connect_scope = operation.with_deadline(operation.deadline().min(connect_deadline));
        let worker_scope = connect_scope.clone();
        let mut guard = OperationGuard {
            worker: &mut self.worker,
            succeeded: false,
        };
        let result = connect_scope
            .wait(async {
                let credential = acquire_mysql_credential(&connect_scope, provider).await?;
                guard
                    .worker
                    .run(&connect_scope, move |slot| {
                        Box::pin(async move {
                            if slot.is_some() {
                                return Err(MySqlSessionError::Protocol);
                            }
                            let options = prepare_mysql_connection_options(
                                &worker_scope,
                                &config,
                                &credential,
                            )
                            .await?;
                            let ips = resolve(config.host().to_owned(), config.port())
                                .await
                                .map_err(|_| MySqlSessionError::Unavailable)?;
                            let mut conn = dial_resolved(options, ips).await?;
                            initialize(&mut conn, config.database(), timeout).await?;
                            usable_credential(&credential, std::time::Instant::now())?;
                            *slot = Some(conn);
                            Ok(())
                        })
                    })
                    .await
            })
            .await
            .map_err(|error| match error {
                MySqlSessionError::Worker(MySqlWorkerError::Deadline) => {
                    MySqlSessionError::Unavailable
                }
                error => error,
            });
        guard.succeeded = result.is_ok();
        result
    }

    /// Runs a prepared/binary operation on the already verified connection.
    ///
    /// The callback future stays local to the worker; captured inputs and bounded
    /// replies cross its OS-thread boundary. Use `prep`/`exec_iter`, validate column
    /// flags, bound conversion, and drain ALL results before Ok. Do not change
    /// session settings, issue operator SQL through text protocol, or return
    /// driver objects. B supplies SQL/binds; C/F supply metadata/row validation.
    /// Every error or abandoned polled wait permanently retires the worker.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) async fn run<T, E>(
        &mut self,
        operation: &MySqlOperation,
        callback: impl for<'a> FnOnce(&'a mut Conn) -> LocalBoxFuture<'a, Result<T, E>> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<MySqlSessionError> + From<MySqlWorkerError> + Send + 'static,
    {
        let scope = operation.clone();
        let timeout = self.statement_timeout;
        let mut guard = OperationGuard {
            worker: &mut self.worker,
            succeeded: false,
        };
        let result = guard
            .worker
            .run(operation, move |slot| {
                Box::pin(async move {
                    let conn = slot.as_mut().ok_or(MySqlSessionError::Protocol)?;
                    let millis = native_millis(timeout.min(scope.remaining()?));
                    conn.query_drop(format!("SET SESSION max_execution_time = {millis}"))
                        .await
                        .map_err(probe_error)?;
                    callback(conn).await
                })
            })
            .await;
        guard.succeeded = result.is_ok();
        result
    }

    /// Requests retirement; neither this request nor Drop confirms cleanup.
    pub fn retire(&mut self) {
        self.worker.retire();
    }

    #[cfg(test)]
    pub(super) fn worker_for_test(&mut self) -> &mut MySqlWorker {
        &mut self.worker
    }

    /// Confirms runtime disposal and off-pipeline native-thread join, not remote cancellation.
    pub async fn shutdown(&mut self) -> Result<(), MySqlWorkerError> {
        self.worker.shutdown().await
    }
}

fn require_provider() -> Result<(), MySqlSessionError> {
    rustls::crypto::CryptoProvider::get_default()
        .map(|_| ())
        .ok_or(MySqlSessionError::TlsProvider)
}

/// Acquires a fresh snapshot without moving the provider or its !Send future.
///
/// Create `operation` with the connection timeout BEFORE calling this function.
/// Expiry must cover its remaining budget plus the shared usable margin.
/// Move only the acquired snapshot into the worker; never log its contents.
/// The process buffer profile is checked before invoking the local provider.
pub(super) async fn acquire_mysql_credential(
    operation: &MySqlOperation,
    provider: &dyn BasicAuthProvider,
) -> Result<BasicAuthCredential, MySqlSessionError> {
    operation
        .wait(async {
            validate_mysql_process_configuration()?;
            let credential = provider
                .get_credential()
                .await
                .map_err(|_| MySqlSessionError::Credential)?;
            usable_credential(
                &credential,
                std::time::Instant::now() + operation.remaining()?,
            )?;
            Ok(credential)
        })
        .await
}

/// Prepares mandatory verified-TLS inputs without opening a connection.
///
/// Call ONLY inside `MySqlWorker::run`, using the original acquisition scope.
/// Roots load under that total deadline; credential usability is checked again
/// against the remaining budget before copying login inputs. Options and the
/// credential stay on the worker and must never be returned or logged.
/// The process buffer profile is checked before loading trust or driver options.
pub(super) async fn prepare_mysql_connection_options(
    operation: &MySqlOperation,
    config: &MySqlConnectionConfig,
    credential: &BasicAuthCredential,
) -> Result<Opts, MySqlSessionError> {
    operation
        .wait(async {
            validate_mysql_process_configuration()?;
            let ssl = tls_options(config).await?;
            usable_credential(
                credential,
                std::time::Instant::now() + operation.remaining()?,
            )?;
            Ok(options(config, credential, ssl).into())
        })
        .await
}

fn usable_credential(
    credential: &BasicAuthCredential,
    now: std::time::Instant,
) -> Result<(), MySqlSessionError> {
    if credential.expose_username().len() > 128
        || credential.expose_password().len() > 64 * 1024
        || credential.expires_on().is_some_and(|expiry| {
            expiry.saturating_duration_since(now) <= BASIC_AUTH_CREDENTIAL_USABLE_MARGIN
        })
    {
        return Err(MySqlSessionError::Credential);
    }
    Ok(())
}

async fn tls_options(config: &MySqlConnectionConfig) -> Result<SslOpts, MySqlSessionError> {
    require_provider()?;
    let certificates = if let Some(path) = config.ca_file() {
        let pem = read_file_with_limit_async(path)
            .await
            .map_err(|_| MySqlSessionError::TlsRoots)?;
        CertificateDer::pem_slice_iter(&pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| MySqlSessionError::TlsRoots)?
    } else {
        load_system_certificates_der()
            .await
            .map_err(|_| MySqlSessionError::TlsRoots)?
    };
    let mut store = rustls::RootCertStore::empty();
    let mut bytes_left = ROOT_BYTES;
    let mut roots = Vec::new();
    let mut ignored = 0;
    for certificate in certificates {
        bytes_left = bytes_left
            .checked_sub(certificate.len())
            .ok_or(MySqlSessionError::TlsRoots)?;
        // Native stores may include certificates unsupported by WebPKI.
        // Match the shared helper's best-effort policy, but never an empty store.
        if store.add(certificate.clone()).is_ok() {
            roots.push(certificate.as_ref().to_vec().into());
        } else if config.ca_file().is_some() {
            return Err(MySqlSessionError::TlsRoots);
        } else {
            ignored += 1;
        }
    }
    if ignored > 0 {
        otel_arrow_dfe_telemetry::otel_warn!(
            "mysql.tls.native_roots_ignored",
            count = ignored,
            message = "Native certificates unsupported by WebPKI were ignored"
        );
    }
    if roots.is_empty() {
        return Err(MySqlSessionError::TlsRoots);
    }
    let server_name = config.server_name_override().unwrap_or(config.host());
    Ok(SslOpts::default()
        .with_root_certs(roots)
        .with_disable_built_in_roots(true)
        // Despite its name, this only selects the identity to verify, preserving
        // host verification when TCP dials pre-resolved IP addresses.
        .with_danger_tls_hostname_override(Some(server_name.to_owned())))
}

async fn dial_resolved(options: Opts, ips: Vec<IpAddr>) -> Result<Conn, MySqlSessionError> {
    if ips.is_empty() {
        return Err(MySqlSessionError::Unavailable);
    }
    Ok(Conn::new(OptsBuilder::from_opts(options).resolved_ips(Some(ips))).await?)
}

fn options(
    config: &MySqlConnectionConfig,
    credential: &BasicAuthCredential,
    ssl: SslOpts,
) -> OptsBuilder {
    OptsBuilder::default()
        .ip_or_hostname(config.host())
        .tcp_port(config.port())
        .db_name(Some(config.database()))
        .user(Some(credential.expose_username()))
        .pass(Some(credential.expose_password()))
        .prefer_socket(false)
        .compression(None)
        .secure_auth(true)
        .enable_cleartext_plugin(false)
        .max_allowed_packet(Some(PACKET_BYTES))
        .wait_timeout(Some(300))
        .stmt_cache_size(1)
        .init(Vec::<String>::new())
        .setup(Vec::<String>::new())
        .ssl_opts(Some(ssl))
}

fn native_millis(timeout: Duration) -> u64 {
    // Round down within the remaining budget, except sub-ms must never disable the timer.
    timeout.as_millis().clamp(1, 300_000) as u64
}

fn supported_identity(version: &str, comment: &str, license: &str) -> bool {
    let version = match (comment, license) {
        ("MySQL Community Server - GPL", "GPL") => version,
        ("MySQL Enterprise Server - Commercial", "Commercial") => {
            version.strip_suffix("-commercial").unwrap_or(version)
        }
        _ => return false,
    };
    version.strip_prefix("8.4.").is_some_and(|patch| {
        !patch.is_empty()
            && patch.bytes().all(|b| b.is_ascii_digit())
            && patch.parse::<u32>().is_ok()
    })
}

async fn one_row(conn: &mut Conn, sql: &str) -> Result<Row, MySqlSessionError> {
    let mut result = conn.exec_iter(sql, ()).await?;
    let row = result.next().await?.ok_or(MySqlSessionError::Protocol)?;
    if result.next().await?.is_some() || !result.is_empty() {
        return Err(MySqlSessionError::Protocol);
    }
    result.drop_result().await?;
    Ok(row)
}

fn checked_sql_modes(modes: &str) -> Result<impl Iterator<Item = &str>, MySqlSessionError> {
    if modes.len() > SQL_MODE_BYTES {
        return Err(MySqlSessionError::Limit);
    }
    let parts = modes.split(',');
    if !modes.is_empty()
        && parts.clone().any(|mode| {
            mode.is_empty()
                || !mode
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        })
    {
        return Err(MySqlSessionError::Protocol);
    }
    Ok(parts)
}

fn compatible_sql_modes(modes: &str) -> Result<String, MySqlSessionError> {
    Ok(checked_sql_modes(modes)?
        .filter(|mode| !INCOMPATIBLE_MODES.contains(mode))
        .collect::<Vec<_>>()
        .join(","))
}

struct SessionState {
    database: Option<String>,
    lower_case_table_names: u64,
    time_zone: String,
    character_set_client: String,
    character_set_connection: String,
    character_set_results: String,
    transaction_isolation: String,
    transaction_read_only: u64,
    autocommit: u64,
    sql_select_limit: u64,
    max_execution_time: u64,
    sql_mode: String,
}

impl SessionState {
    const READ_BACK_QUERY: &str = "SELECT
        DATABASE() AS database_name,
        @@lower_case_table_names AS lower_case_table_names,
        @@session.time_zone AS time_zone,
        @@session.character_set_client AS character_set_client,
        @@session.character_set_connection AS character_set_connection,
        @@session.character_set_results AS character_set_results,
        @@session.transaction_isolation AS transaction_isolation,
        @@session.transaction_read_only AS transaction_read_only,
        @@session.autocommit AS autocommit,
        @@session.sql_select_limit AS sql_select_limit,
        @@session.max_execution_time AS max_execution_time,
        @@session.sql_mode AS sql_mode";

    fn decode(mut row: Row) -> Result<Self, MySqlSessionError> {
        fn field<T: mysql_async::prelude::FromValue>(
            row: &mut Row,
            name: &str,
        ) -> Result<T, MySqlSessionError> {
            row.take_opt(name)
                .ok_or(MySqlSessionError::Protocol)?
                .map_err(|_| MySqlSessionError::Protocol)
        }

        if row.len() != 12 {
            return Err(MySqlSessionError::Protocol);
        }
        Ok(Self {
            database: field(&mut row, "database_name")?,
            lower_case_table_names: field(&mut row, "lower_case_table_names")?,
            time_zone: field(&mut row, "time_zone")?,
            character_set_client: field(&mut row, "character_set_client")?,
            character_set_connection: field(&mut row, "character_set_connection")?,
            character_set_results: field(&mut row, "character_set_results")?,
            transaction_isolation: field(&mut row, "transaction_isolation")?,
            transaction_read_only: field(&mut row, "transaction_read_only")?,
            autocommit: field(&mut row, "autocommit")?,
            sql_select_limit: field(&mut row, "sql_select_limit")?,
            max_execution_time: field(&mut row, "max_execution_time")?,
            sql_mode: field(&mut row, "sql_mode")?,
        })
    }

    fn validate(
        &self,
        expected_database: &str,
        expected_execution_time: u64,
    ) -> Result<(), MySqlSessionError> {
        let incompatible_mode =
            checked_sql_modes(&self.sql_mode)?.any(|mode| INCOMPATIBLE_MODES.contains(&mode));
        if !database_matches(
            expected_database,
            self.database.as_deref(),
            self.lower_case_table_names,
        ) || self.time_zone != "+00:00"
            || self.character_set_client != "utf8mb4"
            || self.character_set_connection != "utf8mb4"
            || self.character_set_results != "utf8mb4"
            || self.transaction_isolation != "READ-COMMITTED"
            || self.transaction_read_only != 1
            || self.autocommit != 1
            || self.sql_select_limit != u64::MAX
            || self.max_execution_time != expected_execution_time
            || incompatible_mode
        {
            return Err(MySqlSessionError::Protocol);
        }
        Ok(())
    }
}

fn database_matches(expected: &str, actual: Option<&str>, lower_case_table_names: u64) -> bool {
    let Some(actual) = actual else {
        return false;
    };
    match lower_case_table_names {
        0 => actual == expected,
        1 | 2 => actual.to_lowercase() == expected.to_lowercase(),
        _ => false,
    }
}

async fn initialize(
    conn: &mut Conn,
    expected_database: &str,
    timeout: Duration,
) -> Result<(), MySqlSessionError> {
    // Override an inherited sql_select_limit = 0 before we can reset the session.
    let row = one_row(
        conn,
        "SELECT @@version, @@version_comment, @@license, @@session.sql_mode LIMIT 1",
    )
    .await?;
    let (version, comment, license, modes): (String, String, String, String) =
        mysql_async::from_row_opt(row).map_err(|_| MySqlSessionError::Identity)?;
    if !supported_identity(&version, &comment, &license) {
        return Err(MySqlSessionError::Identity);
    }
    let modes = compatible_sql_modes(&modes)?;
    let millis = native_millis(timeout);
    // Enabling autocommit would commit inherited work, while a bare ROLLBACK
    // obeys completion_type (RELEASE disconnects; CHAIN opens a new snapshot).
    // Discard any transaction first without chaining or releasing.
    conn.query_drop("ROLLBACK AND NO CHAIN NO RELEASE").await?;
    conn.query_drop("SET NAMES utf8mb4").await?;
    conn.exec_drop(
        "SET SESSION time_zone = '+00:00', transaction_isolation = 'READ-COMMITTED', transaction_read_only = 1, autocommit = 1, sql_select_limit = ?, sql_mode = ?, max_execution_time = ?",
        (u64::MAX, modes, millis),
    ).await?;
    let row = one_row(conn, SessionState::READ_BACK_QUERY).await?;
    SessionState::decode(row)?.validate(expected_database, millis)
}

#[cfg(test)]
#[path = "session_tests.rs"]
pub(super) mod tests;

#[cfg(test)]
#[path = "session_live_tests.rs"]
pub(super) mod live_tests;
