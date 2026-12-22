// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::super::worker::tests::Owned as OwnedWorker;
use super::*;
use async_trait::async_trait;
use futures::poll;
use otel_arrow_dfe_engine::capability::{
    CapabilityError, auth::basic_auth_provider::BasicAuthCredentialStream,
};
use otel_arrow_dfe_test_tls_certs::generate_ca;
use std::{
    cell::Cell,
    ops::{Deref, DerefMut},
    rc::Rc,
    time::Duration,
};

pub(super) const LIMIT: Duration = Duration::from_secs(30);

pub(super) fn operation() -> MySqlOperation {
    MySqlOperation::new(LIMIT).expect("valid operation")
}

pub(super) fn config(tls: serde_json::Value) -> MySqlConnectionConfig {
    serde_json::from_value(serde_json::json!({
        "host": "127.0.0.1", "database": "fixture", "tls": tls
    }))
    .expect("fixture configuration")
}

pub(in super::super) struct Credentials {
    pub(in super::super) credential: BasicAuthCredential,
    pub(in super::super) calls: Rc<Cell<usize>>,
    pub(in super::super) pending: bool,
    thread: std::thread::ThreadId,
}

impl Credentials {
    pub(in super::super) fn new(credential: BasicAuthCredential) -> Self {
        Self {
            credential,
            calls: Rc::default(),
            pending: false,
            thread: std::thread::current().id(),
        }
    }
}

#[async_trait(?Send)]
impl BasicAuthProvider for Credentials {
    async fn get_credential(&self) -> Result<BasicAuthCredential, CapabilityError> {
        assert_eq!(
            self.thread,
            std::thread::current().id(),
            "provider stays local"
        );
        self.calls.set(self.calls.get() + 1);
        if self.pending {
            std::future::pending::<()>().await;
        }
        Ok(self.credential.clone())
    }

    fn credential_stream(&self) -> BasicAuthCredentialStream {
        Box::pin(futures::stream::empty())
    }
}

pub(in super::super) fn credential() -> BasicAuthCredential {
    BasicAuthCredential::new("fixture-user", "fixture-password").expect("test credential")
}

// Assertion failures must also join. Normal paths explicitly await shutdown;
// this test-only fallback moves cleanup to a fresh runtime outside the test one.
pub(in super::super) struct Owned(Option<MySqlSession>);

impl Owned {
    pub(in super::super) fn new(timeout: Duration) -> Self {
        Self(Some(MySqlSession::new(timeout).expect("session owner")))
    }
}

impl Deref for Owned {
    type Target = MySqlSession;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("owned session")
    }
}

impl DerefMut for Owned {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("owned session")
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        let mut session = self.0.take().expect("owned session");
        let cleanup = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("cleanup runtime")
                .block_on(session.shutdown())
        })
        .join();
        if !std::thread::panicking() {
            assert_eq!(cleanup.expect("cleanup thread"), Ok(()));
        }
    }
}

/// Scenario: Server values distinguish supported Oracle releases from compatible products and versions.
/// Guarantees: Only recognized 8.4 Community/Enterprise identities pass, never a handshake-only version.
#[test]
fn identity_is_narrow_and_versioned() {
    for version in ["8.4.0", "8.4.13", "8.4.999"] {
        assert!(supported_identity(
            version,
            "MySQL Community Server - GPL",
            "GPL"
        ));
    }
    assert!(supported_identity(
        "8.4.13-commercial",
        "MySQL Enterprise Server - Commercial",
        "Commercial"
    ));
    for (version, comment, license) in [
        ("8.0.40", "MySQL Community Server - GPL", "GPL"),
        ("9.0.0", "MySQL Community Server - GPL", "GPL"),
        ("8.4", "MySQL Community Server - GPL", "GPL"),
        ("8.4.1-rc", "MySQL Community Server - GPL", "GPL"),
        ("8.4.1-percona", "MySQL Community Server - GPL", "GPL"),
        ("8.4.1", "Percona Server (GPL)", "GPL"),
        ("8.4.1", "MariaDB Server", "GPL"),
        ("8.4.1", "Source distribution", "GPL"),
        ("8.4.1", "MySQL Community Server - GPL", "unknown"),
        ("8.4.+1", "MySQL Community Server - GPL", "GPL"),
    ] {
        assert!(!supported_identity(version, comment, license));
    }
}

/// Scenario: The session read-back contains the expected database, execution deadline, and enforced policy.
/// Guarantees: Named fields validate as a unit and a mismatched database, select limit, or character set rejects initialization.
#[test]
fn session_state_validates_named_read_back_fields() {
    let mut state = SessionState {
        database: Some("fixture".into()),
        lower_case_table_names: 1,
        time_zone: "+00:00".into(),
        character_set_client: "utf8mb4".into(),
        character_set_connection: "utf8mb4".into(),
        character_set_results: "utf8mb4".into(),
        transaction_isolation: "READ-COMMITTED".into(),
        transaction_read_only: 1,
        autocommit: 1,
        sql_select_limit: u64::MAX,
        max_execution_time: 30_000,
        sql_mode: "STRICT_TRANS_TABLES".into(),
    };
    assert_eq!(state.validate("fixture", 30_000), Ok(()));

    assert_eq!(
        state.validate("different", 30_000),
        Err(MySqlSessionError::Protocol)
    );
    state.sql_select_limit = 0;
    assert_eq!(
        state.validate("fixture", 30_000),
        Err(MySqlSessionError::Protocol)
    );
    state.sql_select_limit = u64::MAX;
    state.character_set_results = "latin1".into();
    assert_eq!(
        state.validate("fixture", 30_000),
        Err(MySqlSessionError::Protocol)
    );
}

/// Scenario: A local non-Send provider is slow, pre-cancelled, refreshed, or returns a near-expiry snapshot.
/// Guarantees: One total deadline applies before submission, expiry is deterministic, and every acquisition is fresh.
#[tokio::test(start_paused = true)]
async fn credentials_use_local_scope_and_shared_margin() {
    let mut provider = Credentials::new(credential());
    provider.pending = true;
    let scope = operation();
    let mut wait = Box::pin(acquire_mysql_credential(&scope, &provider));
    assert!(poll!(wait.as_mut()).is_pending());
    tokio::time::advance(LIMIT).await;
    assert!(matches!(
        wait.await,
        Err(MySqlSessionError::Worker(MySqlWorkerError::Deadline))
    ));
    assert_eq!(provider.calls.get(), 1);
    let scope = operation();
    scope.cancel();
    assert!(matches!(
        acquire_mysql_credential(&scope, &provider).await,
        Err(MySqlSessionError::Worker(MySqlWorkerError::Cancelled))
    ));
    assert_eq!(provider.calls.get(), 1);
    provider.pending = false;
    for _ in 0..2 {
        let _ = acquire_mysql_credential(&operation(), &provider)
            .await
            .expect("fresh credential");
    }
    assert_eq!(provider.calls.get(), 3);
    let now = std::time::Instant::now();
    let short = credential().with_expiry(now + BASIC_AUTH_CREDENTIAL_USABLE_MARGIN + LIMIT);
    assert_eq!(usable_credential(&short, now), Ok(()));
    assert_eq!(
        usable_credential(&short, now + LIMIT),
        Err(MySqlSessionError::Credential)
    );
    for expiry in [now, now + BASIC_AUTH_CREDENTIAL_USABLE_MARGIN] {
        assert_eq!(
            usable_credential(&credential().with_expiry(expiry), now),
            Err(MySqlSessionError::Credential)
        );
    }
    assert_eq!(
        usable_credential(
            &credential()
                .with_expiry(now + BASIC_AUTH_CREDENTIAL_USABLE_MARGIN + Duration::from_nanos(1)),
            now
        ),
        Ok(())
    );
    let large =
        BasicAuthCredential::new("user", "x".repeat(64 * 1024 + 1)).expect("opaque password");
    assert_eq!(
        usable_credential(&large, now),
        Err(MySqlSessionError::Credential)
    );
}

/// Scenario: CA input is valid, missing, malformed, empty, or exceeds the shared file limit.
/// Guarantees: Worker-local options enforce bounded roots, credential usability, and certificate/name verification without connecting.
#[tokio::test]
async fn roots_and_connection_options_are_verified() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let mut worker = OwnedWorker::new();
    let scope = operation();
    let work = scope.clone();
    worker
        .run::<(), MySqlSessionError>(&scope, move |slot| {
            Box::pin(async move {
                let dir = tempfile::tempdir().expect("isolated directory");
                let path = dir.path().join("ca.pem");
                let connection = config(serde_json::json!({
                    "ca_file": path, "server_name_override": "localhost"
                }));
                let snapshot = credential();
                assert!(matches!(
                    prepare_mysql_connection_options(&work, &connection, &snapshot).await,
                    Err(MySqlSessionError::TlsRoots)
                ));
                for bytes in [
                    b"".as_slice(),
                    b"not a certificate",
                    b"-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----",
                ] {
                    std::fs::write(&path, bytes).expect("invalid CA fixture");
                    assert!(matches!(
                        prepare_mysql_connection_options(&work, &connection, &snapshot).await,
                        Err(MySqlSessionError::TlsRoots)
                    ));
                }
                std::fs::File::create(&path)
                    .expect("CA file")
                    .set_len(4 * 1024 * 1024 + 1)
                    .expect("oversized CA");
                assert!(matches!(
                    prepare_mysql_connection_options(&work, &connection, &snapshot).await,
                    Err(MySqlSessionError::TlsRoots)
                ));
                std::fs::write(&path, generate_ca("preparation test CA").cert_pem)
                    .expect("CA fixture");
                let expired = snapshot.clone().with_expiry(std::time::Instant::now());
                assert!(matches!(
                    prepare_mysql_connection_options(&work, &connection, &expired).await,
                    Err(MySqlSessionError::Credential)
                ));
                let opts = prepare_mysql_connection_options(&work, &connection, &snapshot)
                    .await
                    .expect("bounded options");
                let ssl = opts.ssl_opts().expect("mandatory TLS");
                assert!(ssl.disable_built_in_roots());
                assert!(!ssl.accept_invalid_certs());
                assert!(!ssl.skip_domain_validation());
                assert_eq!(ssl.tls_hostname_override(), Some("localhost"));
                assert_eq!(opts.max_allowed_packet(), Some(PACKET_BYTES));
                assert_eq!(opts.stmt_cache_size(), 1);
                assert!(opts.wait_timeout().is_some());
                assert!(!opts.prefer_socket());
                assert!(opts.socket().is_none() && opts.compression().is_none());
                assert!(opts.local_infile_handler().is_none());
                assert!(
                    opts.init().is_empty()
                        && opts.setup().is_empty()
                        && opts.after_connect().is_none()
                );
                assert!(opts.secure_auth() && !opts.enable_cleartext_plugin());
                let default_host_opts = prepare_mysql_connection_options(
                    &work,
                    &config(serde_json::json!({"ca_file": path})),
                    &snapshot,
                )
                .await
                .expect("default host TLS identity");
                assert_eq!(
                    default_host_opts
                        .ssl_opts()
                        .expect("mandatory TLS")
                        .tls_hostname_override(),
                    Some("127.0.0.1")
                );
                assert!(slot.is_none(), "preparation never connects");
                Ok(())
            })
        })
        .await
        .expect("worker preparation");
    worker.shutdown().await.expect("preparation worker joined");
}

/// Scenario: Platform trust is requested without an explicit CA bundle.
/// Guarantees: The adapter uses the shared native DER snapshot, never the driver's static WebPKI roots.
#[tokio::test]
async fn platform_trust_uses_native_der() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let mut worker = OwnedWorker::new();
    let scope = operation();
    let work = scope.clone();
    worker
        .run::<(), MySqlSessionError>(&scope, move |_| {
            Box::pin(async move {
                let native = load_system_certificates_der().await.expect("native load");
                let mut store = rustls::RootCertStore::empty();
                let (valid, _) = store.add_parsable_certificates(native.iter().cloned());
                let opts = prepare_mysql_connection_options(
                    &work,
                    &config(serde_json::json!({})),
                    &credential(),
                )
                .await;
                if valid == 0 || native.iter().map(|c| c.len()).sum::<usize>() > ROOT_BYTES {
                    assert!(matches!(opts, Err(MySqlSessionError::TlsRoots)));
                } else {
                    let opts = opts.expect("native roots");
                    let ssl = opts.ssl_opts().expect("mandatory TLS");
                    assert!(ssl.disable_built_in_roots());
                    assert_eq!(ssl.root_certs().len(), valid);
                }
                Ok(())
            })
        })
        .await
        .expect("worker native roots");
    worker.shutdown().await.expect("native-root worker joined");
}

/// Scenario: Native errors contain secrets, SQL, endpoints, or TLS errors wrapped as ordinary I/O.
/// Guarantees: Classification retains no raw text; only transient availability can be retried after cleanup.
#[test]
fn native_errors_are_redacted_and_classified() {
    for (code, expected) in [
        (1045, MySqlSessionError::Authentication),
        (1049, MySqlSessionError::Configuration),
        (1040, MySqlSessionError::Unavailable),
        (1203, MySqlSessionError::Unavailable),
        (3032, MySqlSessionError::Unavailable),
        (4031, MySqlSessionError::Unavailable),
        (1153, MySqlSessionError::Limit),
        (3024, MySqlSessionError::StatementDeadline),
        (1064, MySqlSessionError::Statement),
    ] {
        let error = MySqlSessionError::from(mysql_async::Error::Server(mysql_async::ServerError {
            code,
            message: "secret-query-password-host".into(),
            state: "secret-state".into(),
        }));
        assert_eq!(error, expected);
        assert!(!format!("{error:?} {error}").contains("secret"));
        assert_eq!(
            error.is_transient_availability(),
            matches!(code, 1040 | 1203 | 3032 | 4031)
        );
    }
    for (resource, expected) in [
        ("max_user_connections", MySqlSessionError::Unavailable),
        ("max_connections_per_hour", MySqlSessionError::Statement),
        ("max_questions", MySqlSessionError::Statement),
        ("max_updates", MySqlSessionError::Statement),
    ] {
        let error = MySqlSessionError::from(mysql_async::Error::Server(mysql_async::ServerError {
            code: 1226,
            message: format!(
                "User 'secret-user' has exceeded the '{resource}' resource (current value: 1)"
            ),
            state: "secret-state".into(),
        }));
        assert_eq!(error, expected, "{resource}");
        assert!(!format!("{error:?} {error}").contains("secret"));
        assert_eq!(
            error.is_transient_availability(),
            resource == "max_user_connections"
        );
    }
    let username_only = MySqlSessionError::from(mysql_async::Error::Server(
        mysql_async::ServerError {
            code: 1226,
            message: "User 'max_user_connections' has exceeded the 'max_questions' resource (current value: 1)"
                .into(),
            state: "secret-state".into(),
        },
    ));
    assert_eq!(username_only, MySqlSessionError::Statement);
    for message in [
        "User 'secret-user' has exceeded the 'max_connections' resource (current value: 1)",
        "User 'secret-user' has exceeded a resource limit",
    ] {
        let error = MySqlSessionError::from(mysql_async::Error::Server(mysql_async::ServerError {
            code: 1226,
            message: message.into(),
            state: "secret-state".into(),
        }));
        assert_eq!(error, MySqlSessionError::Statement);
        assert!(!format!("{error:?} {error}").contains("secret"));
        assert!(!error.is_transient_availability());
    }
    let tls = std::io::Error::new(
        ErrorKind::InvalidData,
        rustls::Error::General("secret".into()),
    );
    assert_eq!(
        MySqlSessionError::from(mysql_async::Error::from(tls)),
        MySqlSessionError::Tls
    );
    assert_eq!(
        MySqlSessionError::from(mysql_async::Error::from(
            DriverError::NoClientSslFlagFromServer
        )),
        MySqlSessionError::Tls
    );
    assert_eq!(
        MySqlSessionError::from(mysql_async::Error::from(DriverError::PacketTooLarge)),
        MySqlSessionError::Limit
    );
    assert_eq!(
        MySqlSessionError::from(mysql_async::Error::from(std::io::Error::new(
            ErrorKind::InvalidData,
            PacketCodecError::PacketTooLarge,
        ))),
        MySqlSessionError::Limit
    );
    assert_eq!(
        MySqlSessionError::from(mysql_async::Error::from(std::io::Error::new(
            ErrorKind::ConnectionReset,
            "secret"
        ))),
        MySqlSessionError::Unavailable
    );
    for kind in [
        ErrorKind::AddrNotAvailable,
        ErrorKind::NetworkDown,
        ErrorKind::TimedOut,
    ] {
        let error = MySqlSessionError::from(mysql_async::Error::from(std::io::Error::new(
            kind, "private",
        )));
        assert_eq!(error, MySqlSessionError::Unavailable);
        assert!(error.is_transient_availability());
    }
    let sequence_error = || {
        mysql_async::Error::from(std::io::Error::new(
            ErrorKind::InvalidData,
            PacketCodecError::PacketsOutOfSync,
        ))
    };
    assert_eq!(
        MySqlSessionError::from(sequence_error()),
        MySqlSessionError::Protocol
    );
    assert_eq!(
        probe_error(sequence_error()),
        MySqlSessionError::Unavailable
    );
}

/// Scenario: An idle connection returns an offline/idle ERR with sequence zero or an ordinary reply sequence.
/// Guarantees: Only the pre-query probe treats stale sequence failures as availability; the callback is not run and the owner must join.
#[tokio::test]
async fn idle_probe_disconnects_are_availability() {
    use super::super::worker::tests::{Fixture, closed, command, listen, packet};
    tokio::time::timeout(LIMIT, async {
        for code in [1053_u16, 3032, 4031] {
            for sequence in [0, 1] {
                let fixture = Fixture::new("localhost");
                let (listener, port) = listen().await;
                let options = fixture.options(port);
                let mut session = Owned::new(LIMIT);
                let server = async {
                    let mut stream = fixture.authenticated(&listener).await;
                    assert!(
                        command(&mut stream, 3).await[1..]
                            .starts_with(b"SET SESSION max_execution_time")
                    );
                    let mut bytes = vec![0xff];
                    bytes.extend_from_slice(&code.to_le_bytes());
                    bytes.extend_from_slice(b"#HY000private");
                    packet(&mut stream, sequence, &bytes).await;
                    closed(stream.get_mut().0).await;
                };
                let client = async {
                    session
                        .worker
                        .run::<_, MySqlSessionError>(&operation(), move |slot| {
                            Box::pin(async move {
                                *slot = Some(Conn::new(options).await?);
                                Ok(())
                            })
                        })
                        .await
                        .unwrap();
                    let result = session
                        .run::<(), MySqlSessionError>(&operation(), |_| {
                            Box::pin(async { panic!("failed probe must not execute the query") })
                        })
                        .await;
                    assert_eq!(result, Err(MySqlSessionError::Unavailable));
                    session.shutdown().await.expect("failed idle owner joined");
                };
                tokio::join!(server, client);
            }
        }
    })
    .await
    .expect("bounded idle probe scenarios");
}

/// Scenario: A real TCP connection stalls before its greeting until the configured connection ceiling expires, including with a short-lived credential valid past `connect_timeout`.
/// Guarantees: Credential usability is checked against `min(operation.remaining(), connect_timeout)`, connection deadlines report retryable availability, cancellation stays explicit, and the retired owner joins before replacement.
#[tokio::test]
async fn connection_deadlines_are_availability() {
    use super::super::worker::tests::listen;
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let directory = tempfile::tempdir().unwrap();
    let ca = generate_ca("connection deadline");
    let ca_path = directory.path().join("ca.pem");
    std::fs::write(&ca_path, ca.cert_pem).unwrap();
    let connect_ceiling = Duration::from_secs(15);
    // Run the unpaused cancellation check before advancing the test runtime's
    // mock clock, so `tokio::time::Instant` stays aligned with the worker's
    // independent runtime during credential preparation.
    for cancel in [true, false] {
        let (listener, port) = listen().await;
        let config: MySqlConnectionConfig = serde_json::from_value(serde_json::json!({
            "host": "127.0.0.1", "port": port, "database": "fixture",
            "connect_timeout": "15s", "tls": {"ca_file": ca_path}
        }))
        .unwrap();
        let mut session = Owned::new(LIMIT);
        let scope = operation();
        // Expires before `scope`'s 30s LIMIT, but well after the 15s connect ceiling.
        let short_lived = credential().with_expiry(
            std::time::Instant::now()
                + connect_ceiling
                + BASIC_AUTH_CREDENTIAL_USABLE_MARGIN
                + Duration::from_secs(5),
        );
        let provider = Credentials::new(short_lived);
        let mut connect = Box::pin(session.connect(&scope, &config, &provider));
        let socket = tokio::select! {
            socket = listener.accept() => socket.unwrap().0,
            result = connect.as_mut() => panic!("connect finished before greeting: {result:?}"),
        };
        if cancel {
            scope.cancel();
        } else {
            tokio::time::pause();
            tokio::time::advance(connect_ceiling + Duration::from_secs(1)).await;
        }
        let result = poll!(connect.as_mut());
        if !cancel {
            tokio::time::resume();
        }
        let result = match result {
            std::task::Poll::Ready(result) => result,
            std::task::Poll::Pending => connect.as_mut().await,
        };
        assert_eq!(
            result,
            Err(if cancel {
                MySqlSessionError::Worker(MySqlWorkerError::Cancelled)
            } else {
                MySqlSessionError::Unavailable
            })
        );
        drop(connect);
        drop(socket);
        session
            .shutdown()
            .await
            .expect("timed-out connect owner joined");
    }
}

/// Scenario: An injected host resolver returns an uncategorized transient DNS error, multiple resolved IPs hit a post-TCP disconnect, or `localhost` resolves to a loopback IP whose certificate presents the wrong name without `server_name_override`.
/// Guarantees: DNS lookup failures deterministically report transient availability (`MySqlSessionError::Unavailable`, never `Protocol`) without relying on system DNS or attempting TCP, `dial_resolved` invokes `Conn::new` once via `resolved_ips` so post-TCP failures never loop across `Conn::new` attempts and always retire the worker, and dialing pre-resolved IPs preserves TLS hostname verification against `config.host()`.
#[tokio::test]
async fn dns_lookup_failure_and_resolved_host_verification() {
    use super::super::worker::tests::{greeting, listen};
    use std::net::Ipv4Addr;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let directory = tempfile::tempdir().unwrap();
    let ca = generate_ca("dns test CA");
    let ca_path = directory.path().join("ca.pem");
    std::fs::write(&ca_path, &ca.cert_pem).unwrap();

    let dns_config: MySqlConnectionConfig = serde_json::from_value(serde_json::json!({
        "host": "unresolvable-mysql-host.invalid",
        "port": 3306,
        "database": "fixture",
        "connect_timeout": "15s",
        "tls": {"ca_file": ca_path}
    }))
    .unwrap();
    let mut session = Owned::new(LIMIT);
    let provider = Credentials::new(credential());
    let resolver_called = Arc::new(AtomicBool::new(false));
    let resolver_flag = Arc::clone(&resolver_called);
    let dns_err = session
        .connect_with_resolver(&operation(), &dns_config, &provider, move |host, port| {
            let resolver_flag = Arc::clone(&resolver_flag);
            async move {
                assert_eq!(host, "unresolvable-mysql-host.invalid");
                assert_eq!(port, 3306);
                resolver_flag.store(true, Ordering::SeqCst);
                Err(std::io::Error::other("simulated EAI_AGAIN"))
            }
        })
        .await
        .expect_err("injected DNS resolver error must fail connect");
    assert!(
        resolver_called.load(Ordering::SeqCst),
        "injected resolver must be invoked"
    );
    assert_eq!(dns_err, MySqlSessionError::Unavailable);
    assert!(dns_err.is_transient_availability());
    assert_eq!(
        session.connect(&operation(), &dns_config, &provider).await,
        Err(MySqlSessionError::Worker(MySqlWorkerError::Retired))
    );
    session
        .shutdown()
        .await
        .expect("DNS-failed connect owner joined");

    // Multiple resolved IPs pass through `OptsBuilder::resolved_ips` into one
    // `Conn::new` call, so a post-TCP transient disconnect never starts a second
    // `Conn::new` handshake on remaining addresses.
    let (single_listener, single_port) = listen().await;
    let single_config: MySqlConnectionConfig = serde_json::from_value(serde_json::json!({
        "host": "localhost",
        "port": single_port,
        "database": "fixture",
        "connect_timeout": "15s",
        "tls": {"ca_file": ca_path}
    }))
    .unwrap();
    let mut single_worker = OwnedWorker::new();
    let scope = operation();
    let worker_scope = scope.clone();
    let ca_for_worker = ca_path.clone();
    let single_server = async {
        let (socket, _) = single_listener.accept().await.unwrap();
        drop(socket);
    };
    let single_client = async {
        let err = single_worker
            .run::<(), MySqlSessionError>(&scope, move |_| {
                Box::pin(async move {
                    let opts = prepare_mysql_connection_options(
                        &worker_scope,
                        &single_config,
                        &credential(),
                    )
                    .await?;
                    assert!(matches!(
                        dial_resolved(opts.clone(), Vec::new()).await,
                        Err(MySqlSessionError::Unavailable)
                    ));
                    let _ = dial_resolved(
                        opts,
                        vec![
                            IpAddr::V4(Ipv4Addr::LOCALHOST),
                            IpAddr::V4(Ipv4Addr::LOCALHOST),
                        ],
                    )
                    .await?;
                    let _ = ca_for_worker;
                    Ok(())
                })
            })
            .await
            .expect_err("closed socket before greeting must fail");
        assert_eq!(err, MySqlSessionError::Unavailable);
    };
    tokio::time::timeout(LIMIT, async {
        tokio::join!(single_server, single_client);
    })
    .await
    .expect("single-attempt client/server wait must finish within budget");
    assert!(
        poll!(Box::pin(single_listener.accept())).is_pending(),
        "post-TCP failure must not open a second Conn::new"
    );
    assert_eq!(
        single_worker
            .run::<(), MySqlSessionError>(&operation(), |_| {
                Box::pin(async { panic!("retired worker must not run") })
            })
            .await,
        Err(MySqlSessionError::Worker(MySqlWorkerError::Retired))
    );
    single_worker
        .shutdown()
        .await
        .expect("single-attempt worker joined");

    // Dialing `localhost` resolves to pre-resolved IPs, yet TLS must still verify
    // `localhost` rather than accepting a certificate issued only for `127.0.0.1`.
    let leaf = ca.issue_leaf(
        "127.0.0.1",
        Some("127.0.0.1"),
        Some(otel_arrow_dfe_test_tls_certs::ExtendedKeyUsage::ServerAuth),
    );
    let certs = CertificateDer::pem_slice_iter(leaf.cert_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = rustls_pki_types::PrivateKeyDer::from_pem_slice(leaf.key_pem.as_bytes()).unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap(),
    ));
    let (listener, port) = listen().await;
    let host_config: MySqlConnectionConfig = serde_json::from_value(serde_json::json!({
        "host": "localhost",
        "port": port,
        "database": "fixture",
        "connect_timeout": "15s",
        "tls": {"ca_file": ca_path}
    }))
    .unwrap();
    let mut mismatch_session = Owned::new(LIMIT);
    let server = async {
        let socket = greeting(&listener).await;
        assert!(acceptor.accept(socket).await.is_err());
    };
    let client = async {
        let result = mismatch_session
            .connect(&operation(), &host_config, &provider)
            .await;
        assert_eq!(result, Err(MySqlSessionError::Tls));
        assert_eq!(
            mismatch_session
                .connect(&operation(), &host_config, &provider)
                .await,
            Err(MySqlSessionError::Worker(MySqlWorkerError::Retired))
        );
        mismatch_session
            .shutdown()
            .await
            .expect("TLS name mismatch owner joined");
    };
    tokio::time::timeout(LIMIT, async {
        tokio::join!(server, client);
    })
    .await
    .expect("resolved-host TLS mismatch client/server wait must finish within budget");
}

/// Scenario: No crypto provider has been installed in an isolated process.
/// Guarantees: Worker-local preparation fails explicitly rather than choosing a driver-default TLS backend.
#[tokio::test]
async fn installed_provider_is_required() {
    const CHILD: &str = "MYSQL_PREPARATION_PROVIDER_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
        assert!(matches!(
            MySqlSession::new(LIMIT),
            Err(MySqlSessionError::TlsProvider)
        ));
        let mut worker = OwnedWorker::new();
        let scope = operation();
        let work = scope.clone();
        let result = worker
            .run::<(), MySqlSessionError>(&scope, move |_| {
                Box::pin(async move {
                    let _ = prepare_mysql_connection_options(
                        &work,
                        &config(serde_json::json!({})),
                        &credential(),
                    )
                    .await?;
                    Ok(())
                })
            })
            .await;
        assert_eq!(result, Err(MySqlSessionError::TlsProvider));
        worker
            .shutdown()
            .await
            .expect("provider-failure worker joined");
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "receivers::mysql_receiver::session::tests::installed_provider_is_required",
        ])
        .env(CHILD, "1")
        .output()
        .expect("isolated provider test");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("running 1 test"));
    assert!(stdout.contains("test result: ok. 1 passed; 0 failed;"));
}

/// Scenario: A session operation is submitted before connect, then submitted again after failure.
/// Guarantees: No callback runs without verification; the error retires admission until confirmed shutdown.
#[tokio::test]
async fn uninitialized_session_is_not_usable() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let mut session = Owned::new(LIMIT);
    let outcome = session
        .run::<(), MySqlSessionError>(&operation(), |_| {
            Box::pin(async { panic!("unverified callback") })
        })
        .await;
    assert_eq!(outcome, Err(MySqlSessionError::Protocol));
    let outcome = session
        .run::<(), MySqlSessionError>(&operation(), |_| {
            Box::pin(async { panic!("retired callback") })
        })
        .await;
    assert_eq!(
        outcome,
        Err(MySqlSessionError::Worker(MySqlWorkerError::Retired))
    );
    session.shutdown().await.expect("retirement");
}

/// Scenario: A polled connect is abandoned during local acquisition, or run is cancelled before submission.
/// Guarantees: Neither path leaves an owner eligible for reuse; both require positive shutdown.
#[tokio::test]
async fn local_abandonment_and_cancellation_retire() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    for during_acquisition in [true, false] {
        let mut session = Owned::new(LIMIT);
        let scope = operation();
        if during_acquisition {
            let mut provider = Credentials::new(credential());
            provider.pending = true;
            let config = config(serde_json::json!({}));
            let mut wait = Box::pin(session.connect(&scope, &config, &provider));
            assert!(poll!(wait.as_mut()).is_pending());
            assert_eq!(provider.calls.get(), 1);
            drop(wait);
        } else {
            scope.cancel();
            assert_eq!(
                session
                    .run::<(), MySqlSessionError>(&scope, |_| {
                        Box::pin(async { panic!("pre-cancelled callback") })
                    })
                    .await,
                Err(MySqlSessionError::Worker(MySqlWorkerError::Cancelled))
            );
        }
        assert_eq!(
            session
                .run::<(), MySqlSessionError>(&operation(), |_| {
                    Box::pin(async { panic!("retired callback") })
                })
                .await,
            Err(MySqlSessionError::Worker(MySqlWorkerError::Retired))
        );
        session.shutdown().await.expect("local retirement joined");
    }
}

/// Scenario: Native deadline conversion receives sub-millisecond and maximum supported budgets.
/// Guarantees: The timer never becomes zero/unlimited and never exceeds the configured five-minute ceiling.
#[test]
fn native_deadline_is_nonzero_and_capped() {
    assert_eq!(native_millis(Duration::from_nanos(1)), 1);
    assert_eq!(native_millis(Duration::from_micros(1500)), 1);
    assert_eq!(native_millis(Duration::from_secs(300)), 300_000);
}

fn profile(values: [Option<&str>; 3]) -> Result<BufferProfile, MySqlSessionError> {
    parse_buffer_profile(values.map(|value| value.map(OsStr::new)))
}

/// Scenario: Buffer settings are missing, explicitly decimal, or at supported boundary values.
/// Guarantees: Defaults remain 128/4194304/0; low retention, maximum initialization, and numeric equality are supported.
#[test]
fn buffer_profile_defaults_and_presets() {
    for (values, expected) in [
        ([None; 3], DEFAULT_BUFFER_PROFILE),
        (
            [Some("000128"), Some("04194304"), Some("000")],
            DEFAULT_BUFFER_PROFILE,
        ),
        (
            [Some("1"), Some("0"), Some("0")],
            BufferProfile {
                pool_cap: 1,
                size_cap: 0,
                init_cap: 0,
            },
        ),
        (
            [None, Some("0"), None],
            BufferProfile {
                size_cap: 0,
                ..DEFAULT_BUFFER_PROFILE
            },
        ),
        (
            [Some("127"), Some("1"), Some("1")],
            BufferProfile {
                pool_cap: 127,
                size_cap: 1,
                init_cap: 1,
            },
        ),
        (
            [None, None, Some("4194304")],
            BufferProfile {
                init_cap: 4_194_304,
                ..DEFAULT_BUFFER_PROFILE
            },
        ),
    ] {
        assert_eq!(profile(values), Ok(expected));
    }
}

/// Scenario: Any explicit buffer setting is malformed, overflows, or violates the bounded domain.
/// Guarantees: No driver-style fallback accepts signs, whitespace, units, non-ASCII digits, cap zero, or oversized initialization.
#[test]
fn buffer_profile_rejects_invalid_values() {
    for invalid in [
        "",
        " ",
        "+1",
        "-1",
        "1 ",
        " 1",
        "1\n",
        "\t1",
        "1\0",
        "1.0",
        "1e2",
        "0x80",
        "1_000",
        "4MiB",
        "\u{ff11}",
        "18446744073709551616",
    ] {
        for index in 0..3 {
            let mut values = [None; 3];
            values[index] = Some(invalid);
            assert_eq!(
                profile(values),
                Err(MySqlSessionError::ProcessConfiguration)
            );
        }
    }
    for values in [
        [Some("0"), None, None],
        [Some("129"), None, None],
        [None, Some("4194305"), None],
        [None, None, Some("4194305")],
        [None, Some("0"), Some("1")],
        [None, Some("1"), Some("2")],
    ] {
        assert_eq!(
            profile(values),
            Err(MySqlSessionError::ProcessConfiguration)
        );
    }
}

#[cfg(any(unix, windows))]
fn non_unicode_profile_value() -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(vec![0xff])
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0xd800])
    }
}

/// Scenario: An explicit setting cannot be represented as Unicode on the host platform.
/// Guarantees: Each setting rejects it rather than treating it as missing or using lossy conversion.
#[cfg(any(unix, windows))]
#[test]
fn buffer_profile_rejects_non_unicode() {
    let invalid = non_unicode_profile_value();
    for index in 0..3 {
        let mut values = [None; 3];
        values[index] = Some(invalid.as_os_str());
        assert_eq!(
            parse_buffer_profile(values),
            Err(MySqlSessionError::ProcessConfiguration)
        );
    }
}

async fn assert_profile_rejects_preparation() {
    let expected = MySqlSessionError::ProcessConfiguration;
    assert_eq!(validate_mysql_process_configuration(), Err(expected));
    assert_eq!(
        expected.to_string(),
        "mysql: invalid or changed process buffer configuration"
    );
    assert_eq!(format!("{expected:?}"), "ProcessConfiguration");
    assert!(std::error::Error::source(&expected).is_none());
    assert!(!expected.is_transient_availability());
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    assert!(matches!(
        MySqlSession::new(LIMIT),
        Err(MySqlSessionError::ProcessConfiguration)
    ));
    let provider = Credentials::new(credential());
    assert!(matches!(
        acquire_mysql_credential(&operation(), &provider).await,
        Err(MySqlSessionError::ProcessConfiguration)
    ));
    assert_eq!(provider.calls.get(), 0);

    let mut worker = OwnedWorker::new();
    let scope = operation();
    let work = scope.clone();
    let outcome = worker
        .run::<(), MySqlSessionError>(&scope, move |slot| {
            Box::pin(async move {
                let result = prepare_mysql_connection_options(
                    &work,
                    &config(serde_json::json!({})),
                    &credential(),
                )
                .await;
                assert!(slot.is_none(), "profile rejection precedes native login");
                result.map(|_| ())
            })
        })
        .await;
    assert_eq!(outcome, Err(expected));
    worker.shutdown().await.expect("profile rejection joined");

    // A raw empty owner is a test seam, not supported construction. Exercise
    // connect's pre-submission rejection and retirement with an invalid profile.
    let mut session = Owned(Some(MySqlSession {
        worker: MySqlWorker::new().expect("empty test worker"),
        statement_timeout: LIMIT,
    }));
    assert_eq!(
        session
            .connect(&operation(), &config(serde_json::json!({})), &provider)
            .await,
        Err(expected)
    );
    assert_eq!(provider.calls.get(), 0);
    assert_eq!(
        session
            .run::<(), MySqlSessionError>(&operation(), |_| {
                Box::pin(async { panic!("rejected profile callback") })
            })
            .await,
        Err(MySqlSessionError::Worker(MySqlWorkerError::Retired))
    );
    session
        .shutdown()
        .await
        .expect("profile connect rejection joined");
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
}

fn profile_child(case: &str, values: [Option<&OsStr>; 3]) {
    let mut command = std::process::Command::new(std::env::current_exe().expect("test executable"));
    let _ = command
        .args([
            "--exact",
            "receivers::mysql_receiver::session::tests::process_buffer_profile_isolated",
        ])
        .env("MYSQL_BUFFER_PROFILE_TEST_CHILD", case);
    for (name, value) in BUFFER_PROFILE_VARIABLES.into_iter().zip(values) {
        let _ = command.env_remove(name);
        if let Some(value) = value {
            let _ = command.env(name, value);
        }
    }
    let output = command.output().expect("isolated profile process");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("running 1 test"));
    assert!(stdout.contains("test result: ok. 1 passed; 0 failed;"));
}

/// Scenario: Independent child processes read actual settings, check subsequent profiles, and race first valid checks.
/// Guarantees: Only the first valid tuple sticks; unsafe/changed profiles fail before native admission without global environment mutation.
#[tokio::test]
async fn process_buffer_profile_isolated() {
    if let Some(case) = std::env::var_os("MYSQL_BUFFER_PROFILE_TEST_CHILD") {
        assert!(CHECKED_BUFFER_PROFILE.get().is_none());
        match case.to_str().expect("child scenario") {
            "default" | "preset" | "max_init" => {
                let expected = match case.to_str().expect("child scenario") {
                    "preset" => BufferProfile {
                        pool_cap: 1,
                        size_cap: 0,
                        init_cap: 0,
                    },
                    "max_init" => BufferProfile {
                        init_cap: 4_194_304,
                        ..DEFAULT_BUFFER_PROFILE
                    },
                    _ => DEFAULT_BUFFER_PROFILE,
                };
                assert_eq!(validate_mysql_process_configuration(), Ok(()));
                assert_eq!(validate_mysql_process_configuration(), Ok(()));
                assert_eq!(CHECKED_BUFFER_PROFILE.get(), Some(&expected));
                assert_eq!(record_buffer_profile(expected), Ok(()));
                assert!(matches!(
                    MySqlSession::new(LIMIT),
                    Err(MySqlSessionError::TlsProvider)
                ));
                assert!(rustls::crypto::CryptoProvider::get_default().is_none());
            }
            "invalid" | "changed" => {
                let changed = case == "changed";
                if changed {
                    assert_eq!(record_buffer_profile(DEFAULT_BUFFER_PROFILE), Ok(()));
                }
                assert_profile_rejects_preparation().await;
                assert_eq!(
                    CHECKED_BUFFER_PROFILE.get(),
                    changed.then_some(&DEFAULT_BUFFER_PROFILE)
                );
                assert_eq!(record_buffer_profile(DEFAULT_BUFFER_PROFILE), Ok(()));
                assert_eq!(CHECKED_BUFFER_PROFILE.get(), Some(&DEFAULT_BUFFER_PROFILE));
            }
            "race" => {
                let profiles = [
                    DEFAULT_BUFFER_PROFILE,
                    profile([Some("1"), Some("0"), Some("0")]).expect("valid preset"),
                ];
                // Simultaneous contenders share only the production OnceLock.
                let barrier = std::sync::Barrier::new(2);
                let results = std::thread::scope(|scope| {
                    let first = scope.spawn(|| {
                        let _ = barrier.wait();
                        record_buffer_profile(profiles[0])
                    });
                    let second = scope.spawn(|| {
                        let _ = barrier.wait();
                        record_buffer_profile(profiles[1])
                    });
                    [
                        first.join().expect("first check"),
                        second.join().expect("second check"),
                    ]
                });
                assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
                for (profile, result) in profiles.into_iter().zip(results) {
                    assert_eq!(
                        CHECKED_BUFFER_PROFILE.get() == Some(&profile),
                        result.is_ok()
                    );
                    assert_eq!(record_buffer_profile(profile), result);
                }
            }
            _ => panic!("unknown profile child scenario"),
        }
        return;
    }

    for (case, values) in [
        ("default", [None; 3]),
        ("default", [Some("000128"), Some("04194304"), Some("000")]),
        ("preset", [Some("1"), Some("0"), Some("0")]),
        ("max_init", [None, None, Some("4194304")]),
        ("invalid", [Some("0"), None, None]),
        ("invalid", [Some("129"), None, None]),
        ("invalid", [None, Some("4194305"), None]),
        ("invalid", [None, None, Some("18446744073709551615")]),
        ("invalid", [None, Some("0"), Some("1")]),
        ("changed", [Some("127"), None, None]),
        ("changed", [None, Some("4194303"), None]),
        ("changed", [None, None, Some("1")]),
        ("race", [None; 3]),
    ] {
        profile_child(case, values.map(|value| value.map(OsStr::new)));
    }
    for index in 0..3 {
        let mut values = [None; 3];
        values[index] = Some(OsStr::new("malformed-profile-sentinel"));
        profile_child("invalid", values);
        #[cfg(any(unix, windows))]
        {
            let invalid = non_unicode_profile_value();
            values[index] = Some(invalid.as_os_str());
            profile_child("invalid", values);
        }
    }
}

/// Scenario: Inherited or read-back mode text reaches the byte boundary or has malformed separators/names.
/// Guarantees: The limit is checked before splitting/copying; malformed text fails redacted, and output never expands past it.
#[test]
fn sql_mode_input_is_bounded_and_canonical() {
    for valid in [
        "X".repeat(SQL_MODE_BYTES),
        format!("{}A", "A,".repeat(SQL_MODE_BYTES / 2 - 1)),
    ] {
        assert_eq!(compatible_sql_modes(&valid), Ok(valid));
    }
    for oversized in [
        "X".repeat(SQL_MODE_BYTES + 1),
        "\0".repeat(SQL_MODE_BYTES + 1),
    ] {
        assert_eq!(
            compatible_sql_modes(&oversized),
            Err(MySqlSessionError::Limit)
        );
        assert!(matches!(
            checked_sql_modes(&oversized),
            Err(MySqlSessionError::Limit)
        ));
    }
    for malformed in [
        ",",
        ",ANSI",
        "ANSI,",
        "ANSI,,STRICT_ALL_TABLES",
        "ansi",
        "ANSI_QUOTES ",
        "NO ZERO DATE",
        "ANSI\n",
        "X'Y",
        "\u{ff21}",
        "\0",
    ] {
        assert_eq!(
            compatible_sql_modes(malformed),
            Err(MySqlSessionError::Protocol)
        );
        assert!(matches!(
            checked_sql_modes(malformed),
            Err(MySqlSessionError::Protocol)
        ));
    }
}

/// Scenario: MySQL 8.4 supplies empty modes or supported inherited modes mixed with incompatible aliases.
/// Guarantees: The same five removals apply; other modes and their order survive unchanged.
#[test]
fn sql_mode_preserves_compatible_inheritance() {
    assert_eq!(compatible_sql_modes(""), Ok(String::new()));
    assert_eq!(
        compatible_sql_modes(&INCOMPATIBLE_MODES.join(",")),
        Ok(String::new())
    );
    assert_eq!(
        compatible_sql_modes("STRICT_TRANS_TABLES,ANSI_QUOTES,ONLY_FULL_GROUP_BY,ANSI,NO_ZERO_IN_DATE,NO_BACKSLASH_ESCAPES,ERROR_FOR_DIVISION_BY_ZERO,PIPES_AS_CONCAT,NO_ENGINE_SUBSTITUTION,HIGH_NOT_PRECEDENCE"),
        Ok("STRICT_TRANS_TABLES,ONLY_FULL_GROUP_BY,NO_ZERO_IN_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION".into())
    );
}

/// Scenario: Session initialization runs against a scripted MySQL 8.4 server with case-sensitive or case-insensitive database-name rules and matching or unsafe session state.
/// Guarantees: Reordered fields validate by name; missing aliases, wrong databases and unsafe settings fail closed.
#[tokio::test]
async fn session_initialization_verifies_database_select_limit_and_rollback_clauses() {
    use super::super::worker::tests::{EOF, Fixture, OK, closed, listen, packet, read_packet};

    fn column_def(name: &str, col_type: u8, charset: u8, flags: u8) -> Vec<u8> {
        let mut def = vec![3, b'd', b'e', b'f', 0, 0, 0];
        push_str(&mut def, name);
        def.extend_from_slice(&[0, 12, charset, 0, 64, 0, 0, 0, col_type, flags, 0, 0, 0, 0]);
        def
    }

    fn push_str(buf: &mut Vec<u8>, value: &str) {
        buf.push(u8::try_from(value.len()).expect("short fixture string"));
        buf.extend_from_slice(value.as_bytes());
    }

    async fn next_command<S: tokio::io::AsyncRead + Unpin>(stream: &mut S, tag: u8) -> Vec<u8> {
        loop {
            let (seq, bytes) = read_packet(stream).await;
            assert_eq!(seq, 0);
            if bytes[0] == 0x19 {
                continue;
            }
            assert_eq!(bytes[0], tag);
            return bytes;
        }
    }

    let varchar = |name: &str| column_def(name, 0xfd, 45, 0);
    let unsigned = |name: &str| column_def(name, 0x08, 63, 0x20);
    let varchar_col = varchar("c");
    let u64_col = unsigned("c");

    for (
        expected_database,
        reported_db,
        lower_case_table_names,
        reported_isolation,
        (limit_alias, reported_limit),
        expected,
    ) in [
        (
            "fixture",
            Some("fixture"),
            0_u64,
            "READ-COMMITTED",
            ("sql_select_limit", u64::MAX),
            Ok(()),
        ),
        (
            "Fixture",
            Some("fixture"),
            1_u64,
            "READ-COMMITTED",
            ("sql_select_limit", u64::MAX),
            Ok(()),
        ),
        (
            "Fixture",
            Some("Fixture"),
            2_u64,
            "READ-COMMITTED",
            ("sql_select_limit", u64::MAX),
            Ok(()),
        ),
        (
            "Fixture",
            Some("fixture"),
            0,
            "READ-COMMITTED",
            ("sql_select_limit", u64::MAX),
            Err(MySqlSessionError::Protocol),
        ),
        (
            "fixture",
            Some("hijacked_by_init_connect"),
            0,
            "READ-COMMITTED",
            ("sql_select_limit", u64::MAX),
            Err(MySqlSessionError::Protocol),
        ),
        (
            "fixture",
            None,
            0,
            "READ-COMMITTED",
            ("sql_select_limit", u64::MAX),
            Err(MySqlSessionError::Protocol),
        ),
        (
            "fixture",
            Some("fixture"),
            0,
            "READ-COMMITTED",
            ("unexpected_limit", u64::MAX),
            Err(MySqlSessionError::Protocol),
        ),
        (
            "fixture",
            Some("fixture"),
            3,
            "READ-COMMITTED",
            ("sql_select_limit", u64::MAX),
            Err(MySqlSessionError::Protocol),
        ),
        (
            "fixture",
            Some("fixture"),
            0,
            "READ-COMMITTED",
            ("sql_select_limit", u64::MAX - 1),
            Err(MySqlSessionError::Protocol),
        ),
        (
            "fixture",
            Some("fixture"),
            0,
            "READ-UNCOMMITTED",
            ("sql_select_limit", u64::MAX),
            Err(MySqlSessionError::Protocol),
        ),
    ] {
        let fixture = Fixture::new("localhost");
        let (listener, port) = listen().await;
        let options = fixture.options(port).db_name(Some(expected_database));
        let mut worker = OwnedWorker::new();
        let varchar_col = varchar_col.clone();
        let u64_col = u64_col.clone();
        let expected_database = expected_database.to_owned();
        let scenario = format!(
            "expected database {expected_database:?}, reported database {reported_db:?}, lower_case_table_names={lower_case_table_names}, reported isolation={reported_isolation:?}, sql_select_limit={reported_limit}"
        );

        let server = async move {
            let mut stream = fixture.authenticated(&listener).await;

            let prep1 = next_command(&mut stream, 0x16).await;
            assert_eq!(
                &prep1[1..],
                b"SELECT @@version, @@version_comment, @@license, @@session.sql_mode LIMIT 1"
            );
            packet(&mut stream, 1, &[0, 1, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0]).await;
            for seq in 2..=5 {
                packet(&mut stream, seq, &varchar_col).await;
            }
            packet(&mut stream, 6, EOF).await;

            let _ = next_command(&mut stream, 0x17).await;
            packet(&mut stream, 1, &[4]).await;
            for seq in 2..=5 {
                packet(&mut stream, seq, &varchar_col).await;
            }
            packet(&mut stream, 6, EOF).await;
            let mut row1 = vec![0, 0];
            for value in [
                "8.4.13",
                "MySQL Community Server - GPL",
                "GPL",
                "ANSI,STRICT_TRANS_TABLES",
            ] {
                push_str(&mut row1, value);
            }
            packet(&mut stream, 7, &row1).await;
            packet(&mut stream, 8, EOF).await;

            let rollback = next_command(&mut stream, 0x03).await;
            assert_eq!(&rollback[1..], b"ROLLBACK AND NO CHAIN NO RELEASE");
            packet(&mut stream, 1, OK).await;

            let names = next_command(&mut stream, 0x03).await;
            assert_eq!(&names[1..], b"SET NAMES utf8mb4");
            packet(&mut stream, 1, OK).await;

            let prep2 = next_command(&mut stream, 0x16).await;
            assert_eq!(
                &prep2[1..],
                b"SET SESSION time_zone = '+00:00', transaction_isolation = 'READ-COMMITTED', transaction_read_only = 1, autocommit = 1, sql_select_limit = ?, sql_mode = ?, max_execution_time = ?"
            );
            packet(&mut stream, 1, &[0, 2, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0]).await;
            packet(&mut stream, 2, &u64_col).await;
            packet(&mut stream, 3, &varchar_col).await;
            packet(&mut stream, 4, &u64_col).await;
            packet(&mut stream, 5, EOF).await;

            let exec2 = next_command(&mut stream, 0x17).await;
            assert!(
                exec2
                    .windows(b"STRICT_TRANS_TABLES".len())
                    .any(|w| w == b"STRICT_TRANS_TABLES")
            );
            assert!(!exec2.windows(b"ANSI".len()).any(|w| w == b"ANSI"));
            packet(&mut stream, 1, OK).await;

            let prep3 = next_command(&mut stream, 0x16).await;
            assert_eq!(&prep3[1..], SessionState::READ_BACK_QUERY.as_bytes());
            // Return the deadline before the limit, unlike the SELECT list.
            let cols = [
                varchar("database_name"),
                unsigned("lower_case_table_names"),
                varchar("time_zone"),
                varchar("character_set_client"),
                varchar("character_set_connection"),
                varchar("character_set_results"),
                varchar("transaction_isolation"),
                unsigned("transaction_read_only"),
                unsigned("autocommit"),
                unsigned("max_execution_time"),
                unsigned(limit_alias),
                varchar("sql_mode"),
            ];
            packet(&mut stream, 1, &[0, 3, 0, 0, 0, 12, 0, 0, 0, 0, 0, 0]).await;
            for (idx, col) in cols.iter().enumerate() {
                packet(&mut stream, u8::try_from(idx + 2).unwrap(), col).await;
            }
            packet(&mut stream, 14, EOF).await;

            let _ = next_command(&mut stream, 0x17).await;
            packet(&mut stream, 1, &[12]).await;
            for (idx, col) in cols.iter().enumerate() {
                packet(&mut stream, u8::try_from(idx + 2).unwrap(), col).await;
            }
            packet(&mut stream, 14, EOF).await;

            let mut row3 = vec![0x00, if reported_db.is_none() { 0x04 } else { 0x00 }, 0x00];
            if let Some(db) = reported_db {
                push_str(&mut row3, db);
            }
            row3.extend_from_slice(&lower_case_table_names.to_le_bytes());
            for text in [
                "+00:00",
                "utf8mb4",
                "utf8mb4",
                "utf8mb4",
                reported_isolation,
            ] {
                push_str(&mut row3, text);
            }
            for num in [1_u64, 1_u64, 30_000_u64, reported_limit] {
                row3.extend_from_slice(&num.to_le_bytes());
            }
            push_str(&mut row3, "STRICT_TRANS_TABLES");
            packet(&mut stream, 15, &row3).await;
            packet(&mut stream, 16, EOF).await;

            closed(stream.get_mut().0).await;
        };

        let client = async {
            let outcome = worker
                .run::<(), MySqlSessionError>(&operation(), move |slot| {
                    Box::pin(async move {
                        let mut conn = Conn::new(options).await?;
                        initialize(&mut conn, &expected_database, LIMIT).await?;
                        *slot = Some(conn);
                        Ok(())
                    })
                })
                .await;
            assert_eq!(outcome, expected, "{scenario}");
            worker
                .shutdown()
                .await
                .expect("initialization test worker joined");
        };

        tokio::time::timeout(LIMIT, async {
            tokio::join!(server, client);
        })
        .await
        .expect("scripted initialization scenario completed within budget");
    }
}
