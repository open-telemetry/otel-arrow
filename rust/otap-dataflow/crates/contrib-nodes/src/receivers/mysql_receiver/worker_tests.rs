// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use futures::{StreamExt, future::poll_fn, poll};
use mysql_async::{OptsBuilder, SslOpts, prelude::Queryable};
use otel_arrow_dfe_test_tls_certs::{ExtendedKeyUsage, generate_ca};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::{
    ops::{Deref, DerefMut},
    sync::Arc,
    task::Poll,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};

const LIMIT: Duration = Duration::from_secs(30);
pub(in super::super) const EOF: &[u8] = &[0xfe, 0, 0, 2, 0];
pub(in super::super) const OK: &[u8] = &[0, 0, 0, 2, 0, 0, 0];

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Worker(#[from] MySqlWorkerError),
    #[error("fixture driver failure")]
    Driver,
}

impl From<mysql_async::Error> for Error {
    fn from(_: mysql_async::Error) -> Self {
        Self::Driver
    }
}

// Join on assertion failure as well. Retirement never depends on peer progress;
// tests declare native gate senders after this guard so unwinding releases them.
pub(in super::super) struct Owned(MySqlWorker);

impl Owned {
    pub(in super::super) fn new() -> Self {
        Self(MySqlWorker::new().expect("start worker"))
    }
}

impl Deref for Owned {
    type Target = MySqlWorker;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Owned {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        self.0.retire();
        if let Some(thread) = self.0.thread.take() {
            let result = thread.join();
            if !std::thread::panicking() {
                assert!(result.is_ok(), "worker panicked");
            }
        }
    }
}

pub(in super::super) fn observe_retirement(worker: &MySqlWorker) -> watch::Receiver<bool> {
    worker.stop.0.subscribe()
}

pub(in super::super) fn after_current_job(
    worker: &MySqlWorker,
) -> impl FnOnce() -> oneshot::Receiver<()> + use<> {
    let jobs = worker.jobs.as_ref().expect("worker admission").clone();
    move || {
        let (done, observed) = oneshot::channel();
        let job: Job = Box::new(move |_| {
            Box::pin(async move { done.send(()).expect("queue barrier observed") })
        });
        assert!(jobs.try_send(job).is_ok(), "bounded queue barrier admitted");
        observed
    }
}

fn scenario(future: impl Future<Output = ()>) {
    // Real TLS/socket progress cannot use a paused clock. Deadlines below are
    // failure guards; protocol/channel handoffs select the cancellation point.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("pipeline runtime");
    runtime.block_on(tokio::task::LocalSet::new().run_until(async {
        tokio::time::timeout(LIMIT, future)
            .await
            .expect("scenario completed");
    }));
}

#[cfg(windows)]
fn native_exit_in_child(test_name: &str) -> bool {
    use std::io::Read;

    const CHILD: &str = "MYSQL_NATIVE_EXIT_TEST_CHILD";
    let name = format!("receivers::mysql_receiver::worker::tests::{test_name}");
    if std::env::var_os(CHILD).as_deref() == Some(std::ffi::OsStr::new(&name)) {
        return false;
    }

    struct OwnedChild(std::process::Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if self
                .0
                .try_wait()
                .expect("observe native-exit child")
                .is_none()
            {
                self.0.kill().expect("stop native-exit child");
                let _ = self.0.wait().expect("reap native-exit child");
            }
        }
    }

    // Rust 1.96 Windows TLS destructors can hold the process loader lock.
    // Deliberately gating one must not stall unrelated tests' thread startup.
    let mut child = OwnedChild(
        std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", &name])
            .env(CHILD, &name)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start isolated native-exit test"),
    );
    let deadline = std::time::Instant::now() + LIMIT;
    loop {
        if let Some(status) = child.0.try_wait().expect("observe native-exit test") {
            assert!(status.success(), "isolated native-exit test failed: {name}");
            let mut stdout = String::new();
            let _ = child
                .0
                .stdout
                .take()
                .expect("native-exit test output")
                .take(4096)
                .read_to_string(&mut stdout)
                .expect("read bounded native-exit test summary");
            assert!(stdout.contains("running 1 test"));
            assert!(stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"));
            return true;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "isolated native-exit test exceeded its deadline: {name}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn operation() -> MySqlOperation {
    MySqlOperation::new(LIMIT).expect("valid budget")
}

pub(in super::super) struct Fixture {
    ssl: SslOpts,
    acceptor: TlsAcceptor,
}

impl Fixture {
    pub(in super::super) fn new(name: &str) -> Self {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let ca = generate_ca("MySQL worker test CA");
        let leaf = ca.issue_leaf(name, Some(name), Some(ExtendedKeyUsage::ServerAuth));
        let certs = CertificateDer::pem_slice_iter(leaf.cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .expect("leaf certificate");
        let key = PrivateKeyDer::from_pem_slice(leaf.key_pem.as_bytes()).expect("leaf key");
        let server = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .expect("server config");
        Self {
            ssl: SslOpts::default()
                .with_root_certs(vec![ca.cert_pem.into_bytes().into()])
                .with_disable_built_in_roots(true)
                .with_danger_tls_hostname_override(Some("localhost")),
            // Rustls's API shares immutable configuration; no shared session.
            acceptor: TlsAcceptor::from(Arc::new(server)),
        }
    }

    // TEST ONLY: not production setup or proof of packet/product/session policy.
    pub(in super::super) fn options(&self, port: u16) -> OptsBuilder {
        OptsBuilder::default()
            .ip_or_hostname("127.0.0.1")
            .tcp_port(port)
            .user(Some("reader"))
            .pass(Some("fixture-password"))
            .prefer_socket(false)
            .compression(None)
            .max_allowed_packet(Some(1024 * 1024))
            .wait_timeout(Some(60))
            .stmt_cache_size(1)
            .init(Vec::<String>::new())
            .setup(Vec::<String>::new())
            .ssl_opts(Some(self.ssl.clone()))
    }

    pub(in super::super) async fn authenticated(
        &self,
        listener: &TcpListener,
    ) -> TlsStream<TcpStream> {
        let socket = greeting(listener).await;
        let mut tls = self.acceptor.accept(socket).await.expect("verified TLS");
        let (seq, auth) = read_packet(&mut tls).await;
        assert_eq!(seq, 2);
        assert_eq!(&auth[32..39], b"reader\0");
        packet(&mut tls, 3, OK).await;
        tls
    }
}

pub(in super::super) async fn listen() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("bound address").port();
    (listener, port)
}

pub(in super::super) async fn packet<S: AsyncWrite + Unpin>(stream: &mut S, seq: u8, bytes: &[u8]) {
    assert!(bytes.len() < 4096);
    let length = u32::try_from(bytes.len())
        .expect("fixture length")
        .to_le_bytes();
    stream
        .write_all(&[length[0], length[1], length[2], seq])
        .await
        .expect("header");
    stream.write_all(bytes).await.expect("payload");
    stream.flush().await.expect("flush packet");
}

pub(in super::super) async fn read_packet<S: AsyncRead + Unpin>(stream: &mut S) -> (u8, Vec<u8>) {
    let mut header = [0; 4];
    let _ = stream.read_exact(&mut header).await.expect("header");
    let length = u32::from_le_bytes([header[0], header[1], header[2], 0]) as usize;
    assert!((1..4096).contains(&length));
    let mut bytes = vec![0; length];
    let _ = stream.read_exact(&mut bytes).await.expect("payload");
    (header[3], bytes)
}

pub(in super::super) async fn greeting(listener: &TcpListener) -> TcpStream {
    let (mut socket, _) = listener.accept().await.expect("accept");
    let flags: u32 = 1 | 4 | 0x200 | 0x800 | 0x2000 | 0x8000 | 0x20000 | 0x40000 | 0x80000;
    let mut hello = b"\x0a8.4.0-fixture\0".to_vec();
    hello.extend_from_slice(&1u32.to_le_bytes());
    hello.extend_from_slice(b"12345678\0");
    hello.extend_from_slice(&(flags as u16).to_le_bytes());
    hello.push(45);
    hello.extend_from_slice(&2u16.to_le_bytes());
    hello.extend_from_slice(&((flags >> 16) as u16).to_le_bytes());
    hello.push(21);
    hello.extend_from_slice(&[0; 10]);
    hello.extend_from_slice(b"abcdefghijkl\0mysql_native_password\0");
    packet(&mut socket, 0, &hello).await;
    let (seq, ssl) = read_packet(&mut socket).await;
    assert_eq!((seq, ssl.len()), (1, 32));
    let client_flags = u32::from_le_bytes(ssl[..4].try_into().expect("capabilities"));
    assert_ne!(client_flags & 0x800, 0);
    assert_eq!(client_flags & (0x20 | 0x80 | 0x10000), 0);
    socket
}

fn is_tcp_close(result: &std::io::Result<usize>) -> bool {
    matches!(result, Ok(0))
        || matches!(result, Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset)
}

pub(in super::super) async fn closed(socket: &mut TcpStream) {
    // Observe raw TCP FIN/EOF or RST, never arbitrary TLS/I/O errors.
    // The peer neither closes nor sends a withheld result.
    let mut bytes = [0; 1024];
    let mut received = 0;
    loop {
        let result = socket.read(&mut bytes).await;
        if is_tcp_close(&result) {
            break;
        }
        received += result.expect("peer TCP read");
        assert!(received <= 64 * 1024, "unexpected cleanup traffic");
    }
}

/// Scenario: A raw TCP read reports EOF, a reset, data, or an unrelated I/O failure.
/// Guarantees: Only FIN/EOF and ConnectionReset are terminal close evidence; TLS framing and other I/O errors remain failures.
#[test]
fn tcp_close_evidence_excludes_unrelated_errors() {
    use std::io::{Error, ErrorKind};
    assert!(is_tcp_close(&Ok(0)));
    assert!(is_tcp_close(&Err(ErrorKind::ConnectionReset.into())));
    assert!(!is_tcp_close(&Ok(1)));
    #[cfg(windows)]
    assert!(is_tcp_close(&Err(Error::from_raw_os_error(10054)))); // WSAECONNRESET
    for kind in [
        ErrorKind::UnexpectedEof,
        ErrorKind::InvalidData,
        ErrorKind::ConnectionAborted,
        ErrorKind::BrokenPipe,
        ErrorKind::NotConnected,
        ErrorKind::TimedOut,
        ErrorKind::Interrupted,
        ErrorKind::Other,
    ] {
        assert!(!is_tcp_close(&Err(Error::from(kind))), "{kind:?}");
    }
}

async fn closed_with_limit(socket: &mut TcpStream, limit: usize) {
    // D2's partial large-command test permits only its bounded outstanding bytes.
    let mut bytes = [0; 1024];
    let mut received = 0;
    loop {
        let result = socket.read(&mut bytes).await;
        if is_tcp_close(&result) {
            return;
        }
        received += result.expect("peer TCP read");
        assert!(received <= limit, "unexpected cleanup traffic");
    }
}

pub(in super::super) async fn command<S: AsyncRead + Unpin>(stream: &mut S, tag: u8) -> Vec<u8> {
    let (seq, bytes) = read_packet(stream).await;
    assert_eq!((seq, bytes[0]), (0, tag));
    bytes
}

async fn result_prefix(stream: &mut TlsStream<TcpStream>) {
    assert_eq!(&command(stream, 0x16).await[1..], b"SELECT 7");
    packet(stream, 1, &[0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await;
    let mut column = Vec::new();
    for field in [&b"def"[..], b"", b"", b"", b"value", b""] {
        column.push(u8::try_from(field.len()).expect("column length"));
        column.extend_from_slice(field);
    }
    column.extend_from_slice(&[12, 63, 0, 20, 0, 0, 0, 8, 32, 0, 0, 0, 0]);
    packet(stream, 2, &column).await;
    packet(stream, 3, EOF).await;
    let _ = command(stream, 0x17).await;
    packet(stream, 1, &[1]).await;
    packet(stream, 2, &column).await;
    packet(stream, 3, EOF).await;
    let mut row = vec![0, 0];
    row.extend_from_slice(&7u64.to_le_bytes());
    packet(stream, 4, &row).await;
}

async fn signal_pending<F: Future>(future: F, ready: mpsc::Sender<()>) -> F::Output {
    let mut future = Box::pin(future);
    let mut ready = Some(ready);
    poll_fn(move |cx| {
        let state = future.as_mut().poll(cx);
        if state.is_pending()
            && let Some(ready) = ready.take()
        {
            ready.try_send(()).expect("first pending signal");
        }
        state
    })
    .await
}

async fn connect(worker: &mut MySqlWorker, opts: OptsBuilder) {
    worker
        .run(&operation(), move |slot| {
            Box::pin(async move {
                *slot = Some(Conn::new(opts).await?);
                Ok::<_, Error>(())
            })
        })
        .await
        .expect("worker connected");
}

/// Scenario: Two operations use one verified TLS session and an old scope is cancelled.
/// Guarantees: Prepared binary rows complete, connection/thread stay owned, and old cancellation cannot affect new work.
#[test]
fn verified_tls_prepared_success_and_scope_isolation() {
    scenario(async {
        let fixture = Fixture::new("localhost");
        let (listener, port) = listen().await;
        let mut worker = Owned::new();
        let pipeline = std::thread::current().id();
        let server = async {
            let mut stream = fixture.authenticated(&listener).await;
            result_prefix(&mut stream).await;
            packet(&mut stream, 5, EOF).await;
            closed(stream.get_mut().0).await;
        };
        let client = async {
            connect(&mut worker, fixture.options(port)).await;
            let old = operation();
            let owner = worker
                .run(&old, |slot| {
                    Box::pin(async move {
                        let local = std::rc::Rc::new(7_u64);
                        let conn = slot.as_mut().expect("session");
                        let stmt = conn.prep("SELECT 7").await?;
                        let mut result = conn.exec_iter(stmt, ()).await?;
                        let mut rows = result.stream::<(u64,)>().await?.expect("rows");
                        assert_eq!(rows.next().await.expect("row")?, (*local,));
                        assert!(rows.next().await.is_none());
                        Ok::<_, Error>(std::thread::current().id())
                    })
                })
                .await
                .expect("prepared operation");
            assert_ne!(owner, pipeline);
            old.cancel();
            let next = worker
                .run(&operation(), |slot| {
                    Box::pin(async move {
                        assert_eq!(slot.as_ref().expect("same session").id(), 1);
                        Ok::<_, Error>(std::thread::current().id())
                    })
                })
                .await
                .expect("independent operation");
            assert_eq!(owner, next);
            assert!(!worker.completed);
            worker.shutdown().await.expect("resource completion");
            worker.shutdown().await.expect("idempotent completion");
            assert!(worker.thread.is_none());
        };
        tokio::join!(server, client);
    });
}

/// Scenario: A peer presents an untrusted CA or a certificate for the wrong name.
/// Guarantees: Verified TLS rejects both before authentication and the failed worker is fully retired.
#[test]
fn certificates_and_names_are_verified() {
    scenario(async {
        for mismatch in [false, true] {
            let trusted = Fixture::new("localhost");
            let remote = Fixture::new(if mismatch {
                "wrong.example"
            } else {
                "localhost"
            });
            let (listener, port) = listen().await;
            let opts = if mismatch {
                remote.options(port)
            } else {
                trusted.options(port)
            };
            let mut worker = Owned::new();
            let server = async {
                let socket = greeting(&listener).await;
                assert!(remote.acceptor.accept(socket).await.is_err());
            };
            let client = async {
                let result = worker
                    .run(&operation(), move |slot| {
                        Box::pin(async move {
                            *slot = Some(Conn::new(opts).await?);
                            Ok::<_, Error>(())
                        })
                    })
                    .await;
                assert!(matches!(result, Err(Error::Driver)));
                assert!(worker.stop.requested());
                worker.shutdown().await.expect("TLS failure cleanup");
            };
            tokio::join!(server, client);
        }
    });
}

/// Scenario: Initial connect is cancelled before greeting, during TLS, or after the encrypted auth response.
/// Guarantees: Cancellation applies without a published Conn and retirement closes the peer socket in every state.
#[test]
fn cancellation_contains_connect_phases() {
    scenario(async {
        for phase in 0..3 {
            let fixture = Fixture::new("localhost");
            let (listener, port) = listen().await;
            let opts = fixture.options(port);
            let mut worker = Owned::new();
            let scope = operation();
            let (ready, observed) = oneshot::channel();
            let server = async {
                if phase == 0 {
                    let (mut socket, _) = listener.accept().await.expect("accepted TCP");
                    ready.send(()).expect("accepted signal");
                    closed(&mut socket).await;
                } else {
                    let mut socket = greeting(&listener).await;
                    if phase == 1 {
                        let mut header = [0; 5];
                        let _ = socket
                            .read_exact(&mut header)
                            .await
                            .expect("ClientHello header");
                        assert_eq!(header[0], 22);
                        let size = u16::from_be_bytes([header[3], header[4]]) as usize;
                        assert!(size <= 16 * 1024);
                        let _ = socket
                            .read_exact(&mut vec![0; size])
                            .await
                            .expect("ClientHello");
                        ready.send(()).expect("TLS pending signal");
                        closed(&mut socket).await;
                    } else {
                        let mut stream = fixture.acceptor.accept(socket).await.expect("TLS");
                        assert_eq!(read_packet(&mut stream).await.0, 2);
                        ready.send(()).expect("auth pending signal");
                        closed(stream.get_mut().0).await;
                    }
                }
            };
            let client = async {
                let run = worker.run(&scope, move |slot| {
                    Box::pin(async move {
                        *slot = Some(Conn::new(opts).await?);
                        Ok::<_, Error>(())
                    })
                });
                let cancel = async {
                    observed.await.expect("exact connect state");
                    scope.cancel();
                };
                let (result, ()) = tokio::join!(run, cancel);
                assert!(matches!(
                    result,
                    Err(Error::Worker(MySqlWorkerError::Cancelled))
                ));
                worker.shutdown().await.expect("connect retirement");
            };
            tokio::join!(server, client);
        }
    });
}

/// Scenario: A TLS result stalls during late connect, streaming, or an unpolled disconnect.
/// Guarantees: Cancellation and dropping the caller wait contain detached cleanup without releasing result EOF.
#[test]
fn dirty_tls_results_retire_the_entire_runtime() {
    scenario(async {
        for phase in 0..4 {
            let fixture = Fixture::new("localhost");
            let (listener, port) = listen().await;
            let mut opts = fixture.options(port);
            let mut worker = Owned::new();
            let (ready, mut observed) = mpsc::channel(1);
            if phase == 0 {
                let ready = ready.clone();
                opts = opts.after_connect(move |conn| {
                    let ready = ready.clone();
                    Box::pin(async move {
                        let stmt = conn.prep("SELECT 7").await?;
                        let mut result = conn.exec_iter(stmt, ()).await?;
                        let row = result.next().await?.expect("binary row");
                        assert_eq!(mysql_async::from_row::<(u64,)>(row), (7,));
                        let _ = signal_pending(result.next(), ready).await?;
                        panic!("withheld result unexpectedly completed");
                    })
                });
            }
            let server = async {
                let mut stream = fixture.authenticated(&listener).await;
                result_prefix(&mut stream).await;
                closed(stream.get_mut().0).await;
            };
            let client = async {
                if phase != 0 {
                    connect(&mut worker, opts.clone()).await;
                }
                let scope = operation();
                let mut run = Box::pin(worker.run::<(), Error>(&scope, move |slot| {
                    Box::pin(async move {
                        if phase == 0 {
                            *slot = Some(Conn::new(opts).await?);
                        } else {
                            let conn = slot.as_mut().expect("session");
                            let stmt = conn.prep("SELECT 7").await?;
                            let mut result = conn.exec_iter(stmt, ()).await?;
                            let mut rows = result.stream::<(u64,)>().await?.expect("rows");
                            assert_eq!(rows.next().await.expect("first row")?, (7,));
                            if phase == 3 {
                                // Deliberately dirty test state, not a successful
                                // production operation. Construct but never poll
                                // the owning disconnect future before cancellation.
                                drop(rows);
                                drop(result);
                                let disconnect = slot.take().expect("session").disconnect();
                                ready.try_send(()).expect("disconnect constructed");
                                std::future::pending::<()>().await;
                                disconnect.await?;
                            } else {
                                let _ = signal_pending(rows.next(), ready).await;
                            }
                        }
                        panic!("withheld result unexpectedly completed");
                    })
                }));
                tokio::select! {
                    signal = observed.recv() => assert_eq!(signal, Some(())),
                    result = &mut run => panic!("operation completed before pending: {result:?}"),
                }
                if phase != 2 {
                    scope.cancel();
                    assert!(matches!(
                        run.as_mut().await,
                        Err(Error::Worker(MySqlWorkerError::Cancelled))
                    ));
                }
                drop(run);
                assert!(worker.stop.requested());
                worker
                    .shutdown()
                    .await
                    .expect("dirty-result resource completion");
            };
            tokio::join!(server, client);
        }
    });
}

/// Scenario: Native work remains blocked after cancellation and the shutdown wait is dropped.
/// Guarantees: Completion stays pending, ownership/admission are retained, and the pipeline runs until native work is released.
#[test]
fn blocking_work_withholds_completion_without_blocking_pipeline() {
    scenario(async {
        let mut worker = Owned::new();
        let (release, gate) = std::sync::mpsc::sync_channel(1);
        let (started, observed) = oneshot::channel();
        let (finished, mut disposed) = oneshot::channel();
        let scope = operation();
        let run = worker.run(&scope, move |_| {
            Box::pin(async move {
                // Models the driver's uninterruptible DNS/filesystem work, bounded
                // to this worker's one blocking thread, not the pipeline's pool.
                tokio::task::spawn_blocking(move || {
                    started.send(()).expect("native started");
                    let _ = gate.recv();
                    finished.send(()).expect("native finished");
                })
                .await
                .expect("native join");
                Ok::<_, Error>(())
            })
        });
        let cancel = async {
            observed.await.expect("native work started");
            scope.cancel();
        };
        let (result, ()) = tokio::join!(run, cancel);
        assert!(matches!(
            result,
            Err(Error::Worker(MySqlWorkerError::Cancelled))
        ));
        let mut shutdown = Box::pin(worker.shutdown());
        assert!(poll!(shutdown.as_mut()).is_pending());
        drop(shutdown);
        assert!(worker.thread.is_some());
        assert!(!worker.completed);
        assert!(matches!(
            disposed.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(
            tokio::task::spawn_local(async { 7 })
                .await
                .expect("pipeline checkpoint"),
            7
        );
        let result = worker
            .run(&operation(), |_| Box::pin(async { Ok::<_, Error>(()) }))
            .await;
        assert!(matches!(
            result,
            Err(Error::Worker(MySqlWorkerError::Retired))
        ));
        release.try_send(()).expect("release native work");
        worker.shutdown().await.expect("actual runtime completion");
        disposed.await.expect("native disposal preceded completion");
    });
}

/// Scenario: The worker runs sequential blocking calls and shuts down during native thread-local cleanup.
/// Guarantees: Lifetime-pinned work reuses one thread and cleanup waits for its real destructor; non-Windows controls expose the idle-expiry gap.
#[test]
fn blocking_thread_lifetime_includes_native_destruction() {
    #[cfg(windows)]
    if native_exit_in_child("blocking_thread_lifetime_includes_native_destruction") {
        return;
    }

    struct NativeExit {
        started: Option<oneshot::Sender<std::thread::ThreadId>>,
        release: std::sync::mpsc::Receiver<()>,
    }
    thread_local! {
        static EXIT: std::cell::RefCell<Option<NativeExit>> = const { std::cell::RefCell::new(None) };
    }
    impl Drop for NativeExit {
        fn drop(&mut self) {
            if let Some(started) = self.started.take() {
                let _ = started.send(std::thread::current().id());
            }
            // Failure guard only; the controller releases native destruction.
            // Do not panic in a thread-local destructor.
            let _ = self.release.recv_timeout(LIMIT);
        }
    }
    fn install_exit(exit: NativeExit) -> std::thread::ThreadId {
        EXIT.with(|slot| *slot.borrow_mut() = Some(exit));
        std::thread::current().id()
    }

    // A real idle-expiry control, not a sleep/absence assertion. ZERO makes the
    // next idle wait expire; the destructor signal establishes actual exit.
    // On Windows/Rust 1.96 the gated TLS destructor holds the loader lock, so a
    // replacement cannot start until release. That counterexample is inapplicable;
    // actual worker reuse, withheld completion, and joined teardown remain below.
    #[cfg(not(windows))]
    {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .thread_keep_alive(Duration::ZERO)
            .build()
            .expect("idle-expiry control");
        let (release, gate) = std::sync::mpsc::sync_channel(1);
        let (started, observed) = oneshot::channel();
        let first = runtime.block_on(async {
            let task = tokio::task::spawn_blocking(move || {
                install_exit(NativeExit {
                    started: Some(started),
                    release: gate,
                })
            });
            tokio::time::timeout(LIMIT, task)
                .await
                .expect("first control task completed")
                .expect("first control task")
        });
        let exiting = runtime.block_on(async {
            tokio::time::timeout(LIMIT, observed)
                .await
                .expect("control reached native destructor")
                .expect("native exit signal")
        });
        assert_eq!(first, exiting);
        let replacement = runtime.block_on(async {
            let task = tokio::task::spawn_blocking(|| std::thread::current().id());
            tokio::time::timeout(LIMIT, task)
                .await
                .expect("replacement completed")
                .expect("replacement admitted while prior native exit is gated")
        });
        assert_ne!(first, replacement);
        release.try_send(()).expect("release control destructor");
        drop(runtime);
    }

    // A finite observation window cannot prove an infinite lifetime. Assert the
    // no-expiry policy as well as real reuse and shutdown/destructor behavior.
    assert_eq!(BLOCKING_THREAD_KEEP_ALIVE, Duration::MAX);
    scenario(async {
        let mut worker = Owned::new();
        let (release, gate) = std::sync::mpsc::sync_channel(1);
        let (started, observed) = oneshot::channel();
        let first = worker
            .run(&operation(), move |_| {
                Box::pin(async move {
                    let id = tokio::task::spawn_blocking(move || {
                        install_exit(NativeExit {
                            started: Some(started),
                            release: gate,
                        })
                    })
                    .await
                    .expect("native task");
                    Ok::<_, Error>(id)
                })
            })
            .await
            .expect("ordinary operation completed");
        let next = worker
            .run(&operation(), |_| {
                Box::pin(async {
                    let id = tokio::task::spawn_blocking(|| {
                        EXIT.with(|slot| assert!(slot.borrow().is_some()));
                        std::thread::current().id()
                    })
                    .await
                    .expect("second native task");
                    Ok::<_, Error>(id)
                })
            })
            .await
            .expect("next ordinary operation completed");
        assert_eq!(first, next);
        worker.retire();
        assert_eq!(observed.await.expect("blocking native destructor"), first);
        let mut shutdown = Box::pin(worker.shutdown());
        assert!(poll!(shutdown.as_mut()).is_pending());
        drop(shutdown);
        assert!(worker.thread.is_some());
        assert!(!worker.completed);
        assert_eq!(
            tokio::task::spawn_local(async { 7 })
                .await
                .expect("pipeline checkpoint"),
            7
        );
        release.try_send(()).expect("release blocking destructor");
        worker.shutdown().await.expect("native thread fully joined");
    });
}

/// Scenario: Native thread-local destruction stalls after the worker runtime is disposed.
/// Guarantees: The supervisor withholds completion, the pipeline stays responsive, and a cancelled wait retains ownership.
#[test]
fn thread_exit_is_observed_before_join() {
    #[cfg(windows)]
    if native_exit_in_child("thread_exit_is_observed_before_join") {
        return;
    }

    struct ExitGate(Option<oneshot::Sender<()>>, std::sync::mpsc::Receiver<()>);
    thread_local! {
        static GATE: std::cell::RefCell<Option<ExitGate>> = const { std::cell::RefCell::new(None) };
    }
    impl Drop for ExitGate {
        fn drop(&mut self) {
            // No panic in a TLS destructor. Its wait has an independent failure
            // guard so a regressed blocking join cannot hang the test process.
            if let Some(started) = self.0.take() {
                let _ = started.send(());
            }
            let _ = self.1.recv_timeout(LIMIT);
        }
    }
    scenario(async {
        let mut worker = Owned::new();
        let (release, gate) = std::sync::mpsc::sync_channel(1);
        let (started, observed) = oneshot::channel();
        worker
            .run(&operation(), move |_| {
                Box::pin(async move {
                    GATE.with(|slot| *slot.borrow_mut() = Some(ExitGate(Some(started), gate)));
                    Ok::<_, Error>(())
                })
            })
            .await
            .expect("install native exit gate");
        worker.retire();
        observed.await.expect("native destructor started");
        let mut shutdown = Box::pin(worker.shutdown());
        assert!(poll!(shutdown.as_mut()).is_pending());
        drop(shutdown);
        assert!(worker.thread.is_some());
        assert!(!worker.completed);
        assert_eq!(
            tokio::task::spawn_local(async { 7 })
                .await
                .expect("pipeline checkpoint"),
            7
        );
        release.try_send(()).expect("release native destructor");
        worker.shutdown().await.expect("observed thread exit");
    });
}

/// Scenario: A session panics or its resource-completion sender is disconnected.
/// Guarantees: Neither failed nor missing completion becomes success on repeated shutdown calls.
#[test]
fn disconnected_completion_is_never_success() {
    scenario(async {
        for panic in [true, false] {
            let mut worker = Owned::new();
            if panic {
                let result = worker
                    .run::<(), Error>(&operation(), |_| {
                        Box::pin(async { panic!("intentional worker fixture panic") })
                    })
                    .await;
                assert!(matches!(
                    result,
                    Err(Error::Worker(MySqlWorkerError::Completion))
                ));
            } else {
                let (sender, receiver) = oneshot::channel();
                drop(sender);
                worker.exited = Some(receiver);
            }
            for _ in 0..2 {
                assert_eq!(worker.shutdown().await, Err(MySqlWorkerError::Completion));
                assert!(worker.thread.is_some());
            }
            worker
                .thread
                .take()
                .expect("retained supervisor")
                .join()
                .expect("supervisor joined");
        }
    });
}

/// Scenario: The session thread fails before building its runtime (`MySqlWorkerError::Startup`).
/// Guarantees: Work submission fails closed, while shutdown confirms clean teardown idempotently so leases can be released.
#[test]
fn startup_failure_confirms_teardown_without_wedging_shutdown() {
    scenario(async {
        let mut worker = Owned(
            MySqlWorker::spawn_with(|_requests, _stop| Err(MySqlWorkerError::Startup))
                .expect("start supervisor"),
        );
        let result = worker
            .run::<(), Error>(&operation(), |_| {
                Box::pin(async { panic!("startup failure must not run callbacks") })
            })
            .await;
        assert!(matches!(
            result,
            Err(Error::Worker(
                MySqlWorkerError::Submission | MySqlWorkerError::Completion
            ))
        ));
        assert!(!worker.completed);
        assert_eq!(worker.shutdown().await, Ok(()));
        assert!(worker.completed);
        assert!(worker.thread.is_none());
        assert_eq!(worker.shutdown().await, Ok(()));
    });
}

/// Scenario: The operation is cancelled before submission, or its worker-local deadline expires.
/// Guarantees: Pre-cancelled callbacks never run; an expired submitted operation retires instead of returning to service.
#[test]
fn first_poll_cancellation_and_worker_deadline() {
    scenario(async {
        let mut worker = Owned::new();
        let scope = operation();
        scope.cancel();
        let (called, observed) = oneshot::channel();
        let result = worker
            .run(&scope, move |_| {
                Box::pin(async {
                    called.send(()).expect("unexpected callback");
                    Ok::<_, Error>(())
                })
            })
            .await;
        assert!(matches!(
            result,
            Err(Error::Worker(MySqlWorkerError::Cancelled))
        ));
        assert!(observed.await.is_err());
        let result = worker
            .run(&operation(), |_| {
                Box::pin(async {
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(60)).await;
                    std::future::pending::<Result<(), Error>>().await
                })
            })
            .await;
        assert!(matches!(
            result,
            Err(Error::Worker(MySqlWorkerError::Deadline))
        ));
        worker.shutdown().await.expect("expired worker cleanup");
    });
}

/// Scenario: Local credential-style work is !Send and consumes the operation's budget before submission.
/// Guarantees: The same scope enforces total deadlines without requiring a provider or its future to be Send.
#[tokio::test(start_paused = true)]
async fn local_wait_uses_total_budget() {
    for timeout in [Duration::ZERO, Duration::from_secs(301)] {
        assert!(matches!(
            MySqlOperation::new(timeout),
            Err(MySqlWorkerError::Budget)
        ));
    }
    let scope = operation();
    let local = std::rc::Rc::new(7);
    assert_eq!(
        scope
            .wait(async { Ok::<_, MySqlWorkerError>(*local) })
            .await,
        Ok(7)
    );
    let wait = scope.wait(std::future::pending::<Result<(), MySqlWorkerError>>());
    tokio::pin!(wait);
    assert_eq!(poll!(wait.as_mut()), Poll::Pending);
    tokio::time::advance(LIMIT).await;
    assert_eq!(wait.await, Err(MySqlWorkerError::Deadline));
    assert_eq!(
        scope.wait(async { Ok::<_, MySqlWorkerError>(()) }).await,
        Err(MySqlWorkerError::Deadline)
    );
}

/// Scenario: A greeting or encrypted auth response declares a payload over the default 4 MiB budget.
/// Guarantees: The actual pre-settings codec rejects the header without receiving its body and retirement closes the socket.
#[test]
fn initial_packet_budget_rejects_oversized_headers() {
    use super::super::MySqlSessionError;
    scenario(async {
        for encrypted in [false, true] {
            let fixture = Fixture::new("localhost");
            let (listener, port) = listen().await;
            let opts = fixture
                .options(port)
                .max_allowed_packet(Some(4 * 1024 * 1024));
            let mut worker = Owned::new();
            let server = async {
                // 0x400001, one byte above the actual default codec payload cap.
                if encrypted {
                    let socket = greeting(&listener).await;
                    let mut stream = fixture.acceptor.accept(socket).await.expect("TLS");
                    let _ = read_packet(&mut stream).await;
                    stream.write_all(&[1, 0, 64, 3]).await.expect("auth header");
                    stream.flush().await.expect("auth header flush");
                    closed(stream.get_mut().0).await;
                } else {
                    let (mut socket, _) = listener.accept().await.expect("accept");
                    socket
                        .write_all(&[1, 0, 64, 0])
                        .await
                        .expect("greeting header");
                    closed(&mut socket).await;
                }
            };
            let client = async {
                let result = worker
                    .run::<(), MySqlSessionError>(&operation(), move |slot| {
                        Box::pin(async move {
                            *slot = Some(Conn::new(opts).await?);
                            Ok(())
                        })
                    })
                    .await;
                assert_eq!(result, Err(MySqlSessionError::Limit));
                worker
                    .shutdown()
                    .await
                    .expect("oversized header retirement");
            };
            tokio::join!(server, client);
        }
    });
}

/// Scenario: Cancellation interrupts partial greeting/auth/result bytes or a large outbound prepared command.
/// Guarantees: Withheld protocol completion is unnecessary for joined retirement, even after partial peer receipt.
#[test]
fn partial_protocol_io_is_contained() {
    scenario(async {
        for phase in 0..4 {
            let fixture = Fixture::new("localhost");
            let (listener, port) = listen().await;
            let opts = fixture
                .options(port)
                .max_allowed_packet(Some(4 * 1024 * 1024));
            let mut worker = Owned::new();
            let scope = operation();
            let (ready, observed) = oneshot::channel();
            let server = async {
                if phase == 0 {
                    let (mut socket, _) = listener.accept().await.expect("accept");
                    socket.write_all(&[80, 0]).await.expect("partial greeting");
                    ready.send(()).expect("partial greeting ready");
                    closed_with_limit(&mut socket, 8 * 1024 * 1024).await;
                    return;
                }
                let socket = greeting(&listener).await;
                let mut stream = fixture.acceptor.accept(socket).await.expect("TLS");
                let _ = read_packet(&mut stream).await;
                if phase == 1 {
                    stream
                        .write_all(&[7, 0])
                        .await
                        .expect("partial auth packet");
                } else {
                    packet(&mut stream, 3, OK).await;
                    if phase == 2 {
                        result_prefix(&mut stream).await;
                        stream.write_all(&[5, 0]).await.expect("partial result EOF");
                    } else {
                        let mut prefix = [0; 1024];
                        let _ = stream
                            .read_exact(&mut prefix)
                            .await
                            .expect("partial large command");
                        assert_eq!(&prefix[..5], &[0, 0, 64, 0, 0x16]);
                    }
                }
                stream.flush().await.expect("flush partial bytes");
                ready.send(()).expect("partial I/O ready");
                closed_with_limit(stream.get_mut().0, 8 * 1024 * 1024).await;
            };
            let client = async {
                let run = worker.run::<(), Error>(&scope, move |slot| {
                    Box::pin(async move {
                        *slot = Some(Conn::new(opts).await?);
                        let conn = slot.as_mut().expect("connection");
                        if phase == 3 {
                            let mut sql = String::from("SELECT 7");
                            sql.extend(std::iter::repeat_n(' ', 4 * 1024 * 1024 - 1 - sql.len()));
                            let _ = conn.prep(sql).await?;
                        } else {
                            let mut result = conn.exec_iter("SELECT 7", ()).await?;
                            let _ = result.next().await?;
                            let _ = result.next().await?;
                        }
                        panic!("withheld response completed");
                    })
                });
                let cancel = async {
                    observed.await.expect("partial protocol state");
                    scope.cancel();
                };
                let (result, ()) = tokio::join!(run, cancel);
                assert!(matches!(
                    result,
                    Err(Error::Worker(MySqlWorkerError::Cancelled))
                ));
                worker.shutdown().await.expect("partial I/O retirement");
            };
            tokio::join!(server, client);
        }
    });
}
