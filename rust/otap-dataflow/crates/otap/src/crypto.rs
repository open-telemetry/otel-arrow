// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Cryptographic provider initialization for rustls.
//!
//! This module centralizes the installation of the process-wide rustls
//! [`CryptoProvider`](rustls::crypto::CryptoProvider) based on compile-time
//! feature flags.  Exactly one of the `crypto-*` features must be enabled:
//!
//! | Feature          | Backend          | Use-case                           |
//! |------------------|------------------|------------------------------------|
//! | `crypto-ring`    | `ring`           | Default, backward-compatible       |
//! | `crypto-aws-lc`  | `aws-lc-rs`      | AWS environments, broader algos    |
//! | `crypto-openssl` | `rustls-openssl` | Regulated / FIPS environments      |
//! | `crypto-symcrypt`| `rustls-symcrypt`| Microsoft/SymCrypt-aligned backend |

use std::sync::Arc;

/// Returns the rustls [`CryptoProvider`](rustls::crypto::CryptoProvider)
/// selected by the process.
///
/// If a provider is already installed, this returns that exact provider.
/// Otherwise, it constructs the provider selected by the compile-time
/// `crypto-*` features using the same priority as [`install_crypto_provider`].
///
/// # Panics
///
/// Panics if no `crypto-*` feature is enabled.
#[must_use]
pub fn selected_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    if let Some(provider) = rustls::crypto::CryptoProvider::get_default() {
        return Arc::clone(provider);
    }

    cfg_select! {
        feature = "crypto-ring" => {
            // ring remains a supported compatibility provider without post-quantum key exchange.
            #[allow(deprecated)]
            Arc::new(rustls::crypto::ring::default_provider())
        }

        feature = "crypto-aws-lc" => {
            Arc::new(rustls::crypto::aws_lc_rs::default_provider())
        }

        feature = "crypto-openssl" => {
            Arc::new(rustls_openssl::default_provider())
        }

        feature = "crypto-symcrypt" => {
            rustls_symcrypt::default_symcrypt_provider_arc()
        }

        _ => {
            panic!(
                "no crypto-* feature enabled; enable exactly one of: \
                 crypto-ring, crypto-aws-lc, crypto-openssl, crypto-symcrypt"
            )
        }
    }
}

/// Installs the selected rustls `CryptoProvider` as the process-wide default.
///
/// The provider is chosen at compile time via feature flags.
/// This function must be called **once**, early in `main()`, before any TLS
/// connections are established (including via `reqwest`, `tonic`, etc.).
///
/// TLS support is always compiled in, but a crypto provider is only required
/// when the process actually uses TLS/HTTPS paths. Plaintext-only pipelines can
/// run without a `crypto-*` feature. Any HTTPS exporter, TLS receiver, or
/// HTTPS proxy configuration requires one of: `crypto-ring`,
/// `crypto-aws-lc`, or `crypto-openssl`.
///
/// # Errors
///
/// Returns `Err` if a provider was already installed (non-fatal in most cases).
/// Returns `Ok(())` if installation succeeds or if no crypto feature is enabled.
pub fn install_crypto_provider() -> Result<(), String> {
    cfg_select! {
        // If you're using rustls, you must install a rustls CryptoProvider.
        feature = "crypto-ring" => {
            selected_crypto_provider()
                .as_ref()
                .clone()
                .install_default()
                .map_err(|_| "crypto provider already installed (ring)".to_string())?;
        }

        feature = "crypto-aws-lc" => {
            selected_crypto_provider()
                .as_ref()
                .clone()
                .install_default()
                .map_err(|_| "crypto provider already installed (aws-lc-rs)".to_string())?;
        }

        feature = "crypto-openssl" => {
            selected_crypto_provider()
                .as_ref()
                .clone()
                .install_default()
                .map_err(|_| "crypto provider already installed (openssl)".to_string())?;
        }

        feature = "crypto-symcrypt" => {
            selected_crypto_provider()
                .as_ref()
                .clone()
                .install_default()
                .map_err(|_| {
                    "crypto provider is already installed (crypto-symcrypt)".to_string()
                })?;
        }

        _ => {
            otel_arrow_dfe_telemetry::otel_warn!(
            "crypto.no_provider",
            message = "no crypto-* feature enabled: TLS operations will fail at runtime. \
                       Enable exactly one of: crypto-ring, crypto-aws-lc, crypto-openssl, \
                       crypto-symcrypt"
            );
        }
    }
    Ok(())
}

/// Returns `true` if a process-wide rustls [`CryptoProvider`] is installed.
///
/// Use this to fail fast with a clear, actionable error before constructing a
/// rustls-backed client (e.g. the Geneva exporter). Without a provider, TLS
/// handshakes would otherwise fail deep inside a dependency with an opaque
/// message. A provider is installed by [`install_crypto_provider`] at startup
/// when exactly one `crypto-*` feature is enabled.
///
/// [`CryptoProvider`]: rustls::crypto::CryptoProvider
#[must_use]
pub fn is_crypto_provider_installed() -> bool {
    rustls::crypto::CryptoProvider::get_default().is_some()
}

/// Installs the crypto provider idempotently (intended for test setup).
///
/// Uses [`std::sync::Once`] so it is safe to call from every test -- the actual
/// installation happens at most once per process.
pub fn ensure_crypto_provider() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        #[cfg(any(
            feature = "crypto-ring",
            feature = "crypto-aws-lc",
            feature = "crypto-symcrypt",
            feature = "crypto-openssl"
        ))]
        {
            let _ = install_crypto_provider();
        }

        // `rustls::crypto::ring` only exists when the rustls `ring` feature is
        // enabled. With no `crypto-*` feature selected, the only thing that
        // turns it on is `test-utils`, so the ring fallback must be gated to
        // match, otherwise a plain lib check (e.g. a dependent crate built
        // without any crypto feature) fails with E0433.
        #[cfg(all(
            feature = "test-utils",
            not(any(
                feature = "crypto-ring",
                feature = "crypto-aws-lc",
                feature = "crypto-symcrypt",
                feature = "crypto-openssl"
            ))
        ))]
        {
            // ring remains a supported compatibility provider without post-quantum key exchange.
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
    });
}
