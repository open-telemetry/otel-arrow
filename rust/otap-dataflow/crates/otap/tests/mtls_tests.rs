// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for mTLS functionality.

use otel_arrow_dfe_config::tls::{TlsConfig, TlsServerConfig};
use otel_arrow_dfe_otap::tls_utils::build_reloadable_server_config;
use otel_arrow_dfe_telemetry::{otel_debug, otel_info};
use otel_arrow_dfe_test_tls_certs::generate_self_signed_cert as generate_cert;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::fs;
use std::io;
use std::sync::Arc;
use tempfile::TempDir;

#[tokio::test]
async fn test_mtls_client_cert_verification() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let path = temp_dir.path();

    // 1. Generate self-signed client certificate (used directly for trust verification)
    let client_cert = generate_cert("Test Client", None, false);
    let client_cert_path = path.join("client.crt");
    let client_key_path = path.join("client.key");
    fs::write(&client_cert_path, &client_cert.cert_pem).expect("Write client cert");
    fs::write(&client_key_path, &client_cert.key_pem).expect("Write client key");

    // Server Cert (self-signed)
    let server_cert = generate_cert("localhost", Some("localhost"), false);
    let server_cert_path = path.join("server.crt");
    let server_key_path = path.join("server.key");
    fs::write(&server_cert_path, &server_cert.cert_pem).expect("Write server cert");
    fs::write(&server_key_path, &server_cert.key_pem).expect("Write server key");

    // 3. Configure Server to trust Client Cert
    let config = TlsServerConfig {
        config: TlsConfig {
            cert_file: Some(server_cert_path.clone()),
            key_file: Some(server_key_path),
            cert_pem: None,
            key_pem: None,
            strict_identity_validation: false,
            reload_interval: None,
        },
        client_ca_file: Some(client_cert_path.clone()),
        client_ca_pem: None,
        include_system_ca_certs_pool: None,
        watch_client_ca: false,
        handshake_timeout: None,
    };

    let server_config = build_reloadable_server_config(&config)
        .await
        .expect("Failed to build server config");
    let tls_acceptor = tokio_rustls::TlsAcceptor::from(server_config);

    // 4. Start Server
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind");
    let addr = listener.local_addr().expect("Failed to get addr");

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("Failed to accept");
        match tls_acceptor.accept(stream).await {
            Ok(_tls_stream) => true,
            Err(e) => {
                otel_debug!("handshake.failed", error = ?e, "Server handshake failed");
                false
            }
        }
    });

    // 5. Client Connection (Success Case)
    let mut root_store = rustls::RootCertStore::empty();
    let server_cert_pem = fs::read_to_string(&server_cert_path).expect("Read server cert");
    for cert in CertificateDer::pem_reader_iter(&mut io::BufReader::new(server_cert_pem.as_bytes()))
    {
        root_store
            .add(cert.expect("Parse cert"))
            .expect("Add cert to root store");
    }

    let client_cert_pem = fs::read_to_string(&client_cert_path).expect("Read client cert");
    let client_key_pem = fs::read_to_string(&client_key_path).expect("Read client key");

    let client_certs: Vec<_> =
        CertificateDer::pem_reader_iter(&mut io::BufReader::new(client_cert_pem.as_bytes()))
            .collect::<Result<_, _>>()
            .expect("Parse client certs");
    let client_key =
        PrivateKeyDer::from_pem_reader(&mut io::BufReader::new(client_key_pem.as_bytes()))
            .expect("Parse client key");

    let client_config = rustls::ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_client_auth_cert(client_certs, client_key)
        .expect("Failed to build client config");

    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
    let stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("Failed to connect");
    let domain = rustls::pki_types::ServerName::try_from("localhost").expect("Parse domain");

    let _ = connector
        .connect(domain, stream)
        .await
        .expect("Client handshake failed");

    assert!(
        server_task.await.expect("Server task panicked"),
        "Server should accept valid client cert"
    );
}

#[tokio::test]
async fn test_mtls_missing_client_cert() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let path = temp_dir.path();

    let client_cert = generate_cert("Test Client", None, false);
    let client_cert_path = path.join("client.crt");
    fs::write(&client_cert_path, &client_cert.cert_pem).expect("Write client cert");

    let server_cert = generate_cert("localhost", Some("localhost"), false);
    let server_cert_path = path.join("server.crt");
    let server_key_path = path.join("server.key");
    fs::write(&server_cert_path, &server_cert.cert_pem).expect("Write server cert");
    fs::write(&server_key_path, &server_cert.key_pem).expect("Write server key");

    let config = TlsServerConfig {
        config: TlsConfig {
            cert_file: Some(server_cert_path.clone()),
            key_file: Some(server_key_path),
            cert_pem: None,
            key_pem: None,
            strict_identity_validation: false,
            reload_interval: None,
        },
        client_ca_file: Some(client_cert_path.clone()),
        client_ca_pem: None,
        include_system_ca_certs_pool: None,
        watch_client_ca: false,
        handshake_timeout: None,
    };

    let server_config = build_reloadable_server_config(&config)
        .await
        .expect("Failed to build server config");
    let tls_acceptor = tokio_rustls::TlsAcceptor::from(server_config);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind");
    let addr = listener.local_addr().expect("Failed to get addr");

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("Failed to accept");
        match tls_acceptor.accept(stream).await {
            Ok(_) => true,
            Err(e) => {
                otel_info!(
                    "mtls_test.server_rejected_client",
                    message = "Server correctly rejected client",
                    error = ?e
                );
                false
            }
        }
    });

    let mut root_store = rustls::RootCertStore::empty();
    let server_cert_pem = fs::read_to_string(&server_cert_path).expect("Read server cert");
    for cert in CertificateDer::pem_reader_iter(&mut io::BufReader::new(server_cert_pem.as_bytes()))
    {
        root_store
            .add(cert.expect("Parse cert"))
            .expect("Add cert to root store");
    }

    let client_config = rustls::ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth();

    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
    let stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("Failed to connect");
    let domain = rustls::pki_types::ServerName::try_from("localhost").expect("Parse domain");

    // The TLS handshake might appear to succeed from the client side initially,
    // but the server will reject it. We need to try I/O to see the rejection.
    let handshake_or_io_failed = match connector.connect(domain, stream).await {
        Err(_) => true, // Handshake failed immediately
        Ok(mut tls_stream) => {
            // Try to write and read - this will fail if server rejected us
            let write_result = tls_stream.write_all(b"test").await;
            if write_result.is_err() {
                true
            } else {
                let mut buf = [0u8; 1];
                let read_result = tls_stream.read(&mut buf).await;
                // Connection should be closed/reset by server
                matches!(read_result, Err(_) | Ok(0))
            }
        }
    };

    let server_rejected = !server_task.await.expect("Server task panicked");
    assert!(server_rejected, "Server should reject missing client cert");
    assert!(
        handshake_or_io_failed,
        "Client should detect connection failure"
    );
}

#[tokio::test]
async fn test_mtls_wrong_client_cert() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let path = temp_dir.path();

    let trusted_client_cert = generate_cert("Trusted Client", None, false);
    let trusted_client_cert_path = path.join("trusted_client.crt");
    fs::write(&trusted_client_cert_path, &trusted_client_cert.cert_pem)
        .expect("Write trusted client cert");

    let untrusted_client_cert = generate_cert("Untrusted Client", None, false);
    let untrusted_client_cert_path = path.join("untrusted_client.crt");
    let untrusted_client_key_path = path.join("untrusted_client.key");
    fs::write(&untrusted_client_cert_path, &untrusted_client_cert.cert_pem)
        .expect("Write untrusted client cert");
    fs::write(&untrusted_client_key_path, &untrusted_client_cert.key_pem)
        .expect("Write untrusted client key");

    let server_cert = generate_cert("localhost", Some("localhost"), false);
    let server_cert_path = path.join("server.crt");
    let server_key_path = path.join("server.key");
    fs::write(&server_cert_path, &server_cert.cert_pem).expect("Write server cert");
    fs::write(&server_key_path, &server_cert.key_pem).expect("Write server key");

    let config = TlsServerConfig {
        config: TlsConfig {
            cert_file: Some(server_cert_path.clone()),
            key_file: Some(server_key_path),
            cert_pem: None,
            key_pem: None,
            strict_identity_validation: false,
            reload_interval: None,
        },
        client_ca_file: Some(trusted_client_cert_path.clone()),
        client_ca_pem: None,
        include_system_ca_certs_pool: None,
        watch_client_ca: false,
        handshake_timeout: None,
    };

    let server_config = build_reloadable_server_config(&config)
        .await
        .expect("Failed to build server config");
    let tls_acceptor = tokio_rustls::TlsAcceptor::from(server_config);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind");
    let addr = listener.local_addr().expect("Failed to get addr");

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("Failed to accept");
        match tls_acceptor.accept(stream).await {
            Ok(_) => true,
            Err(e) => {
                otel_info!(
                    "mtls_test.server_rejected_untrusted_client",
                    message = "Server correctly rejected untrusted client",
                    error = ?e
                );
                false
            }
        }
    });

    let mut root_store = rustls::RootCertStore::empty();
    let server_cert_pem = fs::read_to_string(&server_cert_path).expect("Read server cert");
    for cert in CertificateDer::pem_reader_iter(&mut io::BufReader::new(server_cert_pem.as_bytes()))
    {
        root_store
            .add(cert.expect("Parse cert"))
            .expect("Add cert to root store");
    }

    let client_cert_pem =
        fs::read_to_string(&untrusted_client_cert_path).expect("Read client cert");
    let client_key_pem = fs::read_to_string(&untrusted_client_key_path).expect("Read client key");

    let client_certs: Vec<_> =
        CertificateDer::pem_reader_iter(&mut io::BufReader::new(client_cert_pem.as_bytes()))
            .collect::<Result<_, _>>()
            .expect("Parse client certs");
    let client_key =
        PrivateKeyDer::from_pem_reader(&mut io::BufReader::new(client_key_pem.as_bytes()))
            .expect("Parse client key");

    let client_config = rustls::ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_client_auth_cert(client_certs, client_key)
        .expect("Failed to build client config");

    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
    let stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("Failed to connect");
    let domain = rustls::pki_types::ServerName::try_from("localhost").expect("Parse domain");

    // The TLS handshake might appear to succeed from the client side initially,
    // but the server will reject it. We need to try I/O to see the rejection.
    let handshake_or_io_failed = match connector.connect(domain, stream).await {
        Err(_) => true, // Handshake failed immediately
        Ok(mut tls_stream) => {
            // Try to write and read - this will fail if server rejected us
            let write_result = tls_stream.write_all(b"test").await;
            if write_result.is_err() {
                true
            } else {
                let mut buf = [0u8; 1];
                let read_result = tls_stream.read(&mut buf).await;
                // Connection should be closed/reset by server
                matches!(read_result, Err(_) | Ok(0))
            }
        }
    };

    let server_rejected = !server_task.await.expect("Server task panicked");
    assert!(
        server_rejected,
        "Server should reject untrusted client cert"
    );
    assert!(
        handshake_or_io_failed,
        "Client should detect connection failure"
    );
}

#[tokio::test]
async fn test_build_server_config_corrupted_pem() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let path = temp_dir.path();

    let server_cert = generate_cert("localhost", Some("localhost"), false);
    let cert_path = path.join("server.crt");
    let key_path = path.join("server.key");
    fs::write(&cert_path, &server_cert.cert_pem).expect("Write server cert");

    fs::write(&key_path, "NOT A VALID KEY").expect("Write corrupted key");

    let config = TlsServerConfig {
        config: TlsConfig {
            cert_file: Some(cert_path),
            key_file: Some(key_path),
            cert_pem: None,
            key_pem: None,
            strict_identity_validation: false,
            reload_interval: None,
        },
        client_ca_file: None,
        client_ca_pem: None,
        include_system_ca_certs_pool: None,
        watch_client_ca: false,
        handshake_timeout: None,
    };

    let result = build_reloadable_server_config(&config).await;
    assert!(result.is_err(), "Should fail with corrupted key");
}

/// Test mTLS CA certificate hot-reload.
///
/// This test verifies that:
/// 1. Server starts trusting client1's cert (using client1 cert as CA)
/// 2. Client1 connects successfully
/// 3. CA file is hot-reloaded to trust client2's cert instead
/// 4. After reload, client2 is accepted
/// 5. Client1 is rejected after the CA change (no longer trusted)
///
/// Note: For simplicity, this test uses self-signed client certificates where each
/// certificate acts as its own CA. In a real PKI setup, you would have a CA that signs
/// multiple client certificates. The reload behavior is the same - what matters is that
/// the server's trusted CA file changes and verification succeeds/fails accordingly.
#[tokio::test]
async fn test_mtls_ca_hot_reload() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let path = temp_dir.path();

    // Generate two self-signed client certs (each acts as its own CA for simplicity)
    let client1 = generate_cert("Client 1", None, false);
    let client1_cert_path = path.join("client1.crt");
    let client1_key_path = path.join("client1.key");
    fs::write(&client1_cert_path, &client1.cert_pem).expect("Write client1 cert");
    fs::write(&client1_key_path, &client1.key_pem).expect("Write client1 key");

    let client2 = generate_cert("Client 2", None, false);
    let client2_cert_path = path.join("client2.crt");
    let client2_key_path = path.join("client2.key");
    fs::write(&client2_cert_path, &client2.cert_pem).expect("Write client2 cert");
    fs::write(&client2_key_path, &client2.key_pem).expect("Write client2 key");

    // Server cert
    let server_cert = generate_cert("localhost", Some("localhost"), false);
    let server_cert_path = path.join("server.crt");
    let server_key_path = path.join("server.key");
    fs::write(&server_cert_path, &server_cert.cert_pem).expect("Write server cert");
    fs::write(&server_key_path, &server_cert.key_pem).expect("Write server key");

    // Active CA file - start by trusting client1's cert
    let active_ca_path = path.join("active_ca.crt");
    let _ = fs::copy(&client1_cert_path, &active_ca_path).expect("Copy client1 cert as initial CA");

    // Configure server with file watching enabled
    let config = TlsServerConfig {
        config: TlsConfig {
            cert_file: Some(server_cert_path.clone()),
            key_file: Some(server_key_path),
            cert_pem: None,
            key_pem: None,
            strict_identity_validation: false,
            reload_interval: None,
        },
        client_ca_file: Some(active_ca_path.clone()),
        client_ca_pem: None,
        include_system_ca_certs_pool: None,
        watch_client_ca: true, // Enable file watching for hot-reload
        handshake_timeout: None,
    };

    let server_config = build_reloadable_server_config(&config)
        .await
        .expect("Failed to build server config");
    let tls_acceptor = Arc::new(tokio_rustls::TlsAcceptor::from(server_config));

    // Helper to create client config that trusts the server
    let server_cert_path_clone = server_cert_path.clone();
    let create_client_config =
        move |client_cert_path: &std::path::Path, client_key_path: &std::path::Path| {
            let mut root_store = rustls::RootCertStore::empty();
            let server_cert_pem =
                fs::read_to_string(&server_cert_path_clone).expect("Read server cert");
            for cert in CertificateDer::pem_slice_iter(server_cert_pem.as_bytes()) {
                root_store.add(cert.expect("Parse cert")).expect("Add cert");
            }

            let client_cert_pem = fs::read_to_string(client_cert_path).expect("Read client cert");
            let client_certs: Vec<_> = CertificateDer::pem_slice_iter(client_cert_pem.as_bytes())
                .map(|c| c.expect("Parse client cert"))
                .collect();

            let client_key_pem = fs::read_to_string(client_key_path).expect("Read client key");
            let client_key =
                PrivateKeyDer::from_pem_slice(client_key_pem.as_bytes()).expect("Parse client key");

            Arc::new(
                rustls::ClientConfig::builder()
                    .with_root_certificates(root_store)
                    .with_client_auth_cert(client_certs, client_key)
                    .expect("Build client config"),
            )
        };

    // Test 1: Client1 should be ACCEPTED (server trusts client1's cert)
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get addr");

        let acceptor_clone = Arc::clone(&tls_acceptor);
        let server_handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("Accept");
            acceptor_clone.accept(stream).await.is_ok()
        });

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let client_config = create_client_config(&client1_cert_path, &client1_key_path);
        let connector = tokio_rustls::TlsConnector::from(client_config);
        let stream = tokio::net::TcpStream::connect(addr).await.expect("Connect");
        let server_name: rustls::pki_types::ServerName<'_> =
            "localhost".try_into().expect("Invalid DNS name");
        let result = connector.connect(server_name, stream).await;

        let server_accepted = server_handle.await.expect("Server task");
        assert!(
            result.is_ok() && server_accepted,
            "Client1 should be accepted (trusted by initial CA)"
        );
    }

    // Test 2: Client2 should be REJECTED (not yet trusted)
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get addr");

        let acceptor_clone = Arc::clone(&tls_acceptor);
        let server_handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("Accept");
            acceptor_clone.accept(stream).await.is_ok()
        });

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let client_config = create_client_config(&client2_cert_path, &client2_key_path);
        let connector = tokio_rustls::TlsConnector::from(client_config);
        let stream = tokio::net::TcpStream::connect(addr).await.expect("Connect");
        let server_name: rustls::pki_types::ServerName<'_> =
            "localhost".try_into().expect("Invalid DNS name");
        let result = connector.connect(server_name, stream).await;

        let server_accepted = server_handle.await.expect("Server task");
        assert!(
            result.is_err() || !server_accepted,
            "Client2 should be rejected (not trusted by current CA)"
        );
    }

    // Hot-reload: Switch CA from client1's cert to client2's cert
    // Use atomic rename to ensure proper file modification event
    let client2_pem = fs::read_to_string(&client2_cert_path).expect("Read client2 cert");

    // Give the watcher a moment and ensure any pending events are processed
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let temp_ca_path = path.join("active_ca.tmp");
    fs::write(&temp_ca_path, &client2_pem).expect("Write temp CA");
    fs::rename(&temp_ca_path, &active_ca_path).expect("Hot-reload CA to client2 (atomic rename)");

    // Wait for file watcher to detect change and reload
    // kqueue/inotify should trigger quickly, but give it time
    tokio::time::sleep(std::time::Duration::from_millis(2000)).await;

    // Test 3: After hot-reload, Client2 should now be ACCEPTED
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get addr");

        let acceptor_clone = Arc::clone(&tls_acceptor);
        let server_handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("Accept");
            match acceptor_clone.accept(stream).await {
                Ok(_) => true,
                Err(e) => {
                    println!("DEBUG: Server accept error (Test 3): {}", e);
                    false
                }
            }
        });

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let client_config = create_client_config(&client2_cert_path, &client2_key_path);
        let connector = tokio_rustls::TlsConnector::from(client_config);
        let stream = tokio::net::TcpStream::connect(addr).await.expect("Connect");
        let server_name: rustls::pki_types::ServerName<'_> =
            "localhost".try_into().expect("Invalid DNS name");
        let result = connector.connect(server_name, stream).await;

        let server_accepted = server_handle.await.expect("Server task");
        if result.is_err() || !server_accepted {
            println!(
                "DEBUG: Client2 connection failed. Result: {:?}, Server accepted: {}",
                result, server_accepted
            );
        }
        assert!(
            result.is_ok() && server_accepted,
            "Client2 should be accepted after CA hot-reload"
        );
    }

    // Test 4: After hot-reload, Client1 should now be REJECTED
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get addr");

        let acceptor_clone = Arc::clone(&tls_acceptor);
        let server_handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("Accept");
            acceptor_clone.accept(stream).await.is_ok()
        });

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let client_config = create_client_config(&client1_cert_path, &client1_key_path);
        let connector = tokio_rustls::TlsConnector::from(client_config);
        let stream = tokio::net::TcpStream::connect(addr).await.expect("Connect");
        let server_name: rustls::pki_types::ServerName<'_> =
            "localhost".try_into().expect("Invalid DNS name");
        let result = connector.connect(server_name, stream).await;

        let server_accepted = server_handle.await.expect("Server task");
        assert!(
            result.is_err() || !server_accepted,
            "Client1 should be rejected after CA hot-reload (no longer trusted)"
        );
    }

    otel_info!(
        "mtls_test.ca_hot_reload_completed",
        message = "mTLS CA hot-reload test completed successfully"
    );
}

/// Test that server keeps accepting clients when CA file is replaced with invalid/corrupted content.
///
/// This mirrors the Go collector's `TestLoadTLSServerConfigFailingReload` test.
/// When a CA file becomes corrupted during operation, the server should:
/// 1. Log an error
/// 2. Keep using the previous valid CA (graceful degradation)
/// 3. Continue accepting clients that were previously trusted
#[tokio::test]
async fn test_mtls_ca_reload_with_corrupted_file() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let path = temp_dir.path();

    // Generate client cert
    let client_cert = generate_cert("Test Client", None, false);
    let client_cert_path = path.join("client.crt");
    let client_key_path = path.join("client.key");
    fs::write(&client_cert_path, &client_cert.cert_pem).expect("Write client cert");
    fs::write(&client_key_path, &client_cert.key_pem).expect("Write client key");

    // Server cert
    let server_cert = generate_cert("localhost", Some("localhost"), false);
    let server_cert_path = path.join("server.crt");
    let server_key_path = path.join("server.key");
    fs::write(&server_cert_path, &server_cert.cert_pem).expect("Write server cert");
    fs::write(&server_key_path, &server_cert.key_pem).expect("Write server key");

    // Active CA file - start by trusting client's cert
    let active_ca_path = path.join("active_ca.crt");
    fs::write(&active_ca_path, &client_cert.cert_pem).expect("Write initial CA");

    // Configure server with file watching enabled
    let config = TlsServerConfig {
        config: TlsConfig {
            cert_file: Some(server_cert_path.clone()),
            key_file: Some(server_key_path),
            cert_pem: None,
            key_pem: None,
            strict_identity_validation: false,
            reload_interval: None,
        },
        client_ca_file: Some(active_ca_path.clone()),
        client_ca_pem: None,
        include_system_ca_certs_pool: None,
        watch_client_ca: true,
        handshake_timeout: None,
    };

    let server_config = build_reloadable_server_config(&config)
        .await
        .expect("Failed to build server config");
    let tls_acceptor = Arc::new(tokio_rustls::TlsAcceptor::from(server_config));

    // Helper to create client config
    let server_pem = server_cert.cert_pem.clone();
    let create_client_config = move || {
        let mut root_store = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(server_pem.as_bytes()) {
            root_store.add(cert.expect("Parse cert")).expect("Add cert");
        }

        let client_certs: Vec<_> = CertificateDer::pem_slice_iter(client_cert.cert_pem.as_bytes())
            .map(|c| c.expect("Parse client cert"))
            .collect();

        let client_key = PrivateKeyDer::from_pem_slice(client_cert.key_pem.as_bytes())
            .expect("Parse client key");

        Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(root_store)
                .with_client_auth_cert(client_certs, client_key)
                .expect("Build client config"),
        )
    };

    // Test 1: Client should be accepted initially
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get addr");

        let acceptor_clone = Arc::clone(&tls_acceptor);
        let server_handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("Accept");
            acceptor_clone.accept(stream).await.is_ok()
        });

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let client_config = create_client_config();
        let connector = tokio_rustls::TlsConnector::from(client_config);
        let stream = tokio::net::TcpStream::connect(addr).await.expect("Connect");
        let server_name: rustls::pki_types::ServerName<'_> =
            "localhost".try_into().expect("Invalid DNS name");
        let result = connector.connect(server_name, stream).await;

        let server_accepted = server_handle.await.expect("Server task");
        assert!(
            result.is_ok() && server_accepted,
            "Client should be accepted initially"
        );
    }

    // Corrupt the CA file with invalid PEM content
    fs::write(&active_ca_path, "not a valid PEM certificate").expect("Corrupt CA file");

    // Wait for file watcher to detect change and attempt reload
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    // Test 2: Client should STILL be accepted (server keeps previous valid CA)
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get addr");

        let acceptor_clone = Arc::clone(&tls_acceptor);
        let server_handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("Accept");
            acceptor_clone.accept(stream).await.is_ok()
        });

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let client_config = create_client_config();
        let connector = tokio_rustls::TlsConnector::from(client_config);
        let stream = tokio::net::TcpStream::connect(addr).await.expect("Connect");
        let server_name: rustls::pki_types::ServerName<'_> =
            "localhost".try_into().expect("Invalid DNS name");
        let result = connector.connect(server_name, stream).await;

        let server_accepted = server_handle.await.expect("Server task");
        assert!(
            result.is_ok() && server_accepted,
            "Client should still be accepted after corrupted CA reload (graceful degradation)"
        );
    }
}

/// Test that server keeps working when CA file is deleted during operation.
///
/// This mirrors the Go collector's `TestLoadTLSServerConfigFailing` test.
/// The server should continue using the last known good CA.
#[tokio::test]
async fn test_mtls_ca_reload_file_deleted() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let path = temp_dir.path();

    // Generate client cert
    let client_cert = generate_cert("Test Client", None, false);
    let client_cert_path = path.join("client.crt");
    let client_key_path = path.join("client.key");
    fs::write(&client_cert_path, &client_cert.cert_pem).expect("Write client cert");
    fs::write(&client_key_path, &client_cert.key_pem).expect("Write client key");

    // Server cert
    let server_cert = generate_cert("localhost", Some("localhost"), false);
    let server_cert_path = path.join("server.crt");
    let server_key_path = path.join("server.key");
    fs::write(&server_cert_path, &server_cert.cert_pem).expect("Write server cert");
    fs::write(&server_key_path, &server_cert.key_pem).expect("Write server key");

    // Active CA file
    let active_ca_path = path.join("active_ca.crt");
    fs::write(&active_ca_path, &client_cert.cert_pem).expect("Write initial CA");

    let config = TlsServerConfig {
        config: TlsConfig {
            cert_file: Some(server_cert_path.clone()),
            key_file: Some(server_key_path),
            cert_pem: None,
            key_pem: None,
            strict_identity_validation: false,
            reload_interval: None,
        },
        client_ca_file: Some(active_ca_path.clone()),
        client_ca_pem: None,
        include_system_ca_certs_pool: None,
        watch_client_ca: true,
        handshake_timeout: None,
    };

    let server_config = build_reloadable_server_config(&config)
        .await
        .expect("Failed to build server config");
    let tls_acceptor = Arc::new(tokio_rustls::TlsAcceptor::from(server_config));

    // Helper to create client config
    let server_pem = server_cert.cert_pem.clone();
    let create_client_config = move || {
        let mut root_store = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(server_pem.as_bytes()) {
            root_store.add(cert.expect("Parse cert")).expect("Add cert");
        }

        let client_certs: Vec<_> = CertificateDer::pem_slice_iter(client_cert.cert_pem.as_bytes())
            .map(|c| c.expect("Parse client cert"))
            .collect();

        let client_key = PrivateKeyDer::from_pem_slice(client_cert.key_pem.as_bytes())
            .expect("Parse client key");

        Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(root_store)
                .with_client_auth_cert(client_certs, client_key)
                .expect("Build client config"),
        )
    };

    // Test 1: Client should be accepted initially
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get addr");

        let acceptor_clone = Arc::clone(&tls_acceptor);
        let server_handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("Accept");
            acceptor_clone.accept(stream).await.is_ok()
        });

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let client_config = create_client_config();
        let connector = tokio_rustls::TlsConnector::from(client_config);
        let stream = tokio::net::TcpStream::connect(addr).await.expect("Connect");
        let server_name: rustls::pki_types::ServerName<'_> =
            "localhost".try_into().expect("Invalid DNS name");
        let result = connector.connect(server_name, stream).await;

        let server_accepted = server_handle.await.expect("Server task");
        assert!(
            result.is_ok() && server_accepted,
            "Client should be accepted initially"
        );
    }

    // Delete the CA file
    fs::remove_file(&active_ca_path).expect("Delete CA file");

    // Wait a bit for any watcher events
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    // Test 2: Client should STILL be accepted (server keeps last known good CA)
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind");
        let addr = listener.local_addr().expect("Failed to get addr");

        let acceptor_clone = Arc::clone(&tls_acceptor);
        let server_handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("Accept");
            acceptor_clone.accept(stream).await.is_ok()
        });

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let client_config = create_client_config();
        let connector = tokio_rustls::TlsConnector::from(client_config);
        let stream = tokio::net::TcpStream::connect(addr).await.expect("Connect");
        let server_name: rustls::pki_types::ServerName<'_> =
            "localhost".try_into().expect("Invalid DNS name");
        let result = connector.connect(server_name, stream).await;

        let server_accepted = server_handle.await.expect("Server task");
        assert!(
            result.is_ok() && server_accepted,
            "Client should still be accepted after CA file deleted (keeps last known good)"
        );
    }
}
