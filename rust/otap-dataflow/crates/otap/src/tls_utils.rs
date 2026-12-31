// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use arc_swap::ArcSwap;
use base64::prelude::*;
use futures::{Stream, StreamExt};
use notify::{Event, RecursiveMode, Watcher};
use otel_arrow_dfe_config::tls::TlsClientConfig;
use otel_arrow_dfe_config::tls::TlsServerConfig;
use otel_arrow_dfe_telemetry::{otel_debug, otel_error, otel_info, otel_warn};
use parking_lot::Mutex;
use rustls::RootCertStore;
use rustls::pki_types::CertificateDer;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{ClientHello, ResolvesServerCert, WantsServerCert, WebPkiClientVerifier};
use rustls::sign::{CertifiedKey, SigningKey};
use rustls::{
    ConfigBuilder, DigitallySignedStruct, DistinguishedName, Error as RustlsError,
    InconsistentKeys, ServerConfig, SignatureScheme, WantsVerifier,
};
use rustls_native_certs::load_native_certs;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{PrivateKeyDer, SubjectPublicKeyInfoDer, UnixTime};
use sha2::{Digest, Sha256};
use std::fmt;
use std::io;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::OnceCell;
use tonic::transport::{Certificate, ClientTlsConfig};
use tonic::transport::{Identity, ServerTlsConfig};
use x509_parser::prelude::{FromDer, X509Certificate};
use x509_parser::x509::X509Version;

/// Maximum allowed size for TLS certificate and key files (4MB).
/// This limit is chosen to be generous enough for typical certificate chains (which are usually < 10KB)
/// while preventing potential OOM issues from loading extremely large files.
const MAX_TLS_FILE_SIZE: u64 = 4 * 1024 * 1024; // 4MB

/// Maximum number of concurrent TLS handshakes per receiver instance.
///
/// This is a conservative default that balances concurrency with resource usage:
/// - Allows concurrent handshakes to prevent slow clients from blocking others
/// - Limits memory overhead for pending handshake state
/// - May need adjustment based on actual workload characteristics
const MAX_CONCURRENT_HANDSHAKES: usize = 64;

/// Default interval between certificate reload checks (5 minutes).
/// This is used when no explicit reload_interval is configured.
const DEFAULT_RELOAD_INTERVAL_SECS: u64 = 300;

/// Minimum interval between CA certificate reloads to prevent rapid successive reloads.
/// Changes arriving within this window after a reload are deferred until it ends.
const CA_RELOAD_DEBOUNCE: Duration = Duration::from_secs(1);

/// Initial delay before retrying a failed CA reload; doubles up to `CA_RELOAD_RETRY_MAX`.
const CA_RELOAD_RETRY_MIN: Duration = Duration::from_secs(1);

/// Maximum delay between CA reload retries.
const CA_RELOAD_RETRY_MAX: Duration = Duration::from_secs(60);

/// Delay before reading the CA file after receiving a filesystem event.
/// This allows atomic rename operations to fully complete before we read the CA file.
/// On macOS, kqueue events can arrive before the rename operation is visible to stat().
const FS_EVENT_SETTLE_DELAY_MS: u64 = 50;

/// Converts native system certificates to PEM format.
///
/// Takes a `CertificateResult` from `rustls_native_certs::load_native_certs()` and
/// converts each certificate to PEM format with 64-character line wrapping.
/// Any errors encountered during loading are logged as warnings.
fn convert_native_certs_to_pem(cert_res: &rustls_native_certs::CertificateResult) -> Vec<u8> {
    let mut pem_data = Vec::new();

    for error in &cert_res.errors {
        otel_warn!("tls.native_cert.load_error", error = ?error);
    }

    for cert in &cert_res.certs {
        let base64_cert = BASE64_STANDARD.encode(cert.as_ref());
        // BASE64_STANDARD produces only ASCII, so working with chars is safe.
        // Wrap at 64 characters per line for PEM format.
        let wrapped: String = base64_cert
            .chars()
            .collect::<Vec<_>>()
            .chunks(64)
            .map(|chunk| chunk.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        let pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            wrapped
        );
        pem_data.extend_from_slice(pem.as_bytes());
    }

    pem_data
}

/// Loads TLS configuration for a server.
///
/// Returns `Ok(None)` when no cert/key material is provided, indicating TLS is disabled.
pub async fn load_server_tls_config(
    config: &TlsServerConfig,
) -> Result<Option<ServerTlsConfig>, io::Error> {
    // If neither cert nor key is provided, we assume TLS is disabled.
    // However, if one is provided, the other must be too.
    let (cert, key) = match (
        &config.config.cert_file,
        &config.config.key_file,
        &config.config.cert_pem,
        &config.config.key_pem,
    ) {
        (Some(cert_file), Some(key_file), _, _) => {
            let cert = read_file_with_limit_async(cert_file).await.map_err(|e| {
                otel_error!("tls.cert_file.read_error", cert_file = ?cert_file, error = ?e, message = "Failed to read cert file", );
                e
            })?;
            let key = read_file_with_limit_async(key_file).await.map_err(|e| {
                otel_error!("tls.key_file.read_error", key_file = ?key_file, error = ?e, message = "Failed to read key file");
                e
            })?;
            (cert, key)
        }
        (None, None, Some(cert_pem), Some(key_pem)) => {
            (cert_pem.as_bytes().to_vec(), key_pem.as_bytes().to_vec())
        }
        (None, None, None, None) => {
            return Ok(None);
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "TLS configuration error: both certificate and key must be provided. \
                     Found cert_file={:?}, key_file={:?}, cert_pem={:?}, key_pem={:?}",
                    config.config.cert_file.is_some(),
                    config.config.key_file.is_some(),
                    config.config.cert_pem.is_some(),
                    config.config.key_pem.is_some()
                ),
            ));
        }
    };

    if config.config.strict_identity_validation {
        let _certified_key = parse_server_identity(
            &cert,
            &key,
            "server certificate",
            true,
            IdentityLoad::Startup,
        )?;
    } else {
        // Default mode only warns here and leaves PEM errors to tonic, as before strict
        // validation existed.
        let _checked =
            collect_pem_certificate_chain(&cert, "server certificate", IdentityRole::Server, false);
    }
    let identity = Identity::from_pem(cert, key);
    let tls_builder = ServerTlsConfig::new().identity(identity);

    // Note: Client CA/mTLS support is handled by build_reloadable_server_config instead.

    Ok(Some(tls_builder))
}

/// Client certificate + matching private key captured as raw PEM bytes.
///
/// Holding the exact bytes that were read (rather than re-deriving them from
/// paths later) lets a single validated snapshot be reused to build the
/// transport, which is a prerequisite for consistent hot-reload generations.
#[derive(Clone)]
pub(crate) struct ClientIdentityMaterial {
    /// PEM-encoded client certificate chain.
    pub(crate) cert_pem: Vec<u8>,
    /// PEM-encoded private key matching `cert_pem`.
    pub(crate) key_pem: Vec<u8>,
}

// Keep private key material out of diagnostic output.
impl fmt::Debug for ClientIdentityMaterial {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClientIdentityMaterial")
            .field("cert_pem", &self.cert_pem)
            .field("key_pem", &"[REDACTED]")
            .finish()
    }
}

/// A validated, immutable snapshot of client TLS material.
///
/// This captures the bytes and policy needed to build a client transport
/// (tonic `ClientTlsConfig` today, other backends later) without re-reading any
/// files. Loading, validation, and transport construction are separated so a
/// reload loop can read + validate one generation and build the transport from
/// exactly those bytes.
#[derive(Clone, Debug)]
pub struct LoadedClientTlsMaterial {
    /// Optional SNI / certificate-verification domain override.
    pub(crate) server_name: Option<String>,
    /// Whether the platform trust store is included as trust anchors.
    pub(crate) include_system_ca: bool,
    /// Whether local identity dates and usage must pass preflight validation.
    strict_identity_validation: bool,
    /// Custom CA bundles, in configuration order (`ca_file` then `ca_pem`).
    pub(crate) ca_pems: Vec<Vec<u8>>,
    /// Client identity for mTLS, when configured.
    pub(crate) client_identity: Option<ClientIdentityMaterial>,
}

#[derive(Debug)]
struct CapturedCaBundle {
    field: &'static str,
    pem: Vec<u8>,
}

/// A bounded snapshot of client TLS sources that has not yet been validated.
///
/// Reload polling compares this snapshot with the last validated generation
/// before doing certificate parsing or private-key work.
#[derive(Debug)]
pub(crate) struct CapturedClientTlsMaterial {
    server_name: Option<String>,
    include_system_ca: bool,
    strict_identity_validation: bool,
    ca_pems: Vec<CapturedCaBundle>,
    client_identity: Option<ClientIdentityMaterial>,
}

impl CapturedClientTlsMaterial {
    /// Returns whether the captured bytes and policy match a validated snapshot.
    pub(crate) fn matches(&self, loaded: &LoadedClientTlsMaterial) -> bool {
        self.server_name == loaded.server_name
            && self.include_system_ca == loaded.include_system_ca
            && self.strict_identity_validation == loaded.strict_identity_validation
            && self
                .ca_pems
                .iter()
                .map(|bundle| bundle.pem.as_slice())
                .eq(loaded.ca_pems.iter().map(Vec::as_slice))
            && client_identities_equal(&self.client_identity, &loaded.client_identity)
    }

    /// Validates this captured snapshot and promotes it to publishable material.
    pub(crate) fn validate(self) -> Result<LoadedClientTlsMaterial, io::Error> {
        let mut ca_pems = Vec::with_capacity(self.ca_pems.len());
        for bundle in self.ca_pems {
            validate_ca_bundle(&bundle.pem, bundle.field)?;
            ca_pems.push(bundle.pem);
        }

        if let Some(identity) = &self.client_identity {
            validate_client_keys_match(
                &identity.cert_pem,
                &identity.key_pem,
                self.strict_identity_validation,
            )?;
        }

        Ok(LoadedClientTlsMaterial {
            server_name: self.server_name,
            include_system_ca: self.include_system_ca,
            strict_identity_validation: self.strict_identity_validation,
            ca_pems,
            client_identity: self.client_identity,
        })
    }
}

fn client_identities_equal(
    captured: &Option<ClientIdentityMaterial>,
    loaded: &Option<ClientIdentityMaterial>,
) -> bool {
    match (captured, loaded) {
        (None, None) => true,
        (Some(captured), Some(loaded)) => {
            captured.cert_pem == loaded.cert_pem && captured.key_pem == loaded.key_pem
        }
        _ => false,
    }
}

#[derive(Debug)]
struct ClientTlsFilePaths {
    ca: Option<PathBuf>,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
}

impl ClientTlsFilePaths {
    /// Captures one Kubernetes AtomicWriter generation for each projected
    /// volume represented by configured files. Non-projected paths are left
    /// unchanged.
    async fn resolve(config: &TlsClientConfig) -> Result<Self, io::Error> {
        let mut paths = Self {
            ca: config.ca_file.clone(),
            cert: config.config.cert_file.clone(),
            key: config.config.key_file.clone(),
        };

        let mut projected_generations = Vec::new();
        for path in [&mut paths.ca, &mut paths.cert, &mut paths.key]
            .into_iter()
            .flatten()
        {
            *path = pin_projected_path(path, &mut projected_generations).await?;
        }
        Ok(paths)
    }
}

async fn pin_projected_path(
    configured_path: &Path,
    projected_generations: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<PathBuf, io::Error> {
    let Some(root) = projected_volume_root(configured_path).await? else {
        return Ok(
            pin_to_captured_generation(configured_path, projected_generations)
                .await
                .unwrap_or_else(|| configured_path.to_path_buf()),
        );
    };
    let relative = safe_relative_path(configured_path, &root).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "projected TLS path {:?} is not safely contained by {:?}",
                configured_path, root
            ),
        )
    })?;
    let root_key = canonicalize_volume_root(&root).await?;

    let generation_dir = if let Some((_, generation)) = projected_generations
        .iter()
        .find(|(projected_root, _)| projected_root == &root_key)
    {
        generation.clone()
    } else {
        let generation = tokio::fs::canonicalize(root_key.join("..data")).await?;
        projected_generations.push((root_key, generation.clone()));
        generation
    };
    Ok(generation_dir.join(relative))
}

/// Resolves a path below a projected volume whose generation was already captured.
///
/// On Windows, Kubernetes' AtomicWriter briefly removes `..data` while publishing a new
/// generation, so a later path in the same volume may no longer look projected. Reusing
/// the captured generation keeps all files of one identity from the same generation.
async fn pin_to_captured_generation(
    configured_path: &Path,
    projected_generations: &[(PathBuf, PathBuf)],
) -> Option<PathBuf> {
    if projected_generations.is_empty() {
        return None;
    }
    for ancestor in configured_path.ancestors().skip(1) {
        let Ok(ancestor_key) = canonicalize_volume_root(ancestor).await else {
            continue;
        };
        if let Some((_, generation)) = projected_generations
            .iter()
            .find(|(projected_root, _)| projected_root == &ancestor_key)
        {
            return safe_relative_path(configured_path, ancestor)
                .map(|relative| generation.join(relative));
        }
    }
    None
}

/// Canonicalizes a projected-volume root. A bare relative path such as `tls.crt` has
/// the empty path as its root, which means the current directory.
async fn canonicalize_volume_root(root: &Path) -> Result<PathBuf, io::Error> {
    if root.as_os_str().is_empty() {
        tokio::fs::canonicalize(".").await
    } else {
        tokio::fs::canonicalize(root).await
    }
}

/// Finds the projected-volume root whose top-level entry points through
/// `..data`, including when `path` names a regular file below that entry.
async fn projected_volume_root(path: &Path) -> Result<Option<PathBuf>, io::Error> {
    use std::path::Component;

    for root in path.ancestors().skip(1) {
        let data_link = root.join("..data");
        let metadata = match tokio::fs::symlink_metadata(&data_link).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.file_type().is_symlink() {
            continue;
        }

        let Some(relative) = safe_relative_path(path, root) else {
            continue;
        };
        let Some(Component::Normal(top_level)) = relative.components().next() else {
            continue;
        };
        let top_level_link = root.join(top_level);
        let metadata = match tokio::fs::symlink_metadata(&top_level_link).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.file_type().is_symlink() {
            continue;
        }

        let target = tokio::fs::read_link(top_level_link).await?;
        let mut target_components = target.components();
        if matches!(
            (target_components.next(), target_components.next()),
            (
                Some(Component::Normal(data)),
                Some(Component::Normal(target_top_level))
            ) if data == "..data" && target_top_level == top_level
        ) && target_components.next().is_none()
        {
            return Ok(Some(root.to_path_buf()));
        }
    }

    Ok(None)
}

fn safe_relative_path(path: &Path, root: &Path) -> Option<PathBuf> {
    let relative = path.strip_prefix(root).ok()?.to_path_buf();
    (!relative.as_os_str().is_empty()
        && relative
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_))))
    .then_some(relative)
}

/// Loads TLS configuration for a client.
///
/// This is used by **exporters** and other components that initiate TLS connections.
///
/// Returns `Ok(None)` when TLS settings are empty and the endpoint URI is not `https://`.
///
/// This is a thin wrapper that reads and validates one generation of client TLS
/// material via [`load_client_tls_material`] and then builds a tonic
/// [`ClientTlsConfig`] from exactly those bytes via [`build_tonic_client_tls`].
pub(crate) async fn load_client_tls_config(
    config: Option<&TlsClientConfig>,
    endpoint_uri: &str,
) -> Result<Option<ClientTlsConfig>, io::Error> {
    match load_client_tls_material(config, endpoint_uri).await? {
        Some(material) => Ok(Some(build_tonic_client_tls(&material).await?)),
        None => Ok(None),
    }
}

/// Reads and validates one generation of client TLS material from configuration.
///
/// Files are read exactly once here; the returned snapshot owns the resulting
/// bytes so a transport can be built from them without touching the filesystem
/// again. Configured custom CA bundles must contain at least one valid
/// certificate. Returns `Ok(None)` when the connection should not use a
/// configured TLS block (plaintext `http://` with no config, or `insecure` with
/// no custom CA), letting the endpoint scheme decide.
pub(crate) async fn load_client_tls_material(
    config: Option<&TlsClientConfig>,
    endpoint_uri: &str,
) -> Result<Option<LoadedClientTlsMaterial>, io::Error> {
    capture_client_tls_material(config, endpoint_uri)
        .await?
        .map(CapturedClientTlsMaterial::validate)
        .transpose()
}

/// Captures one bounded generation of client TLS sources without parsing it.
///
/// This lets reload polling compare raw bytes with the last validated
/// generation before paying certificate parsing and private-key costs.
pub(crate) async fn capture_client_tls_material(
    config: Option<&TlsClientConfig>,
    endpoint_uri: &str,
) -> Result<Option<CapturedClientTlsMaterial>, io::Error> {
    let wants_tls = endpoint_uri.starts_with("https://");

    let Some(config) = config else {
        // Go collector behavior: absence of a TLS block means "use scheme defaults".
        // - https:// => TLS enabled with default trust anchors
        // - http://  => plaintext
        if !wants_tls {
            return Ok(None);
        }

        return Ok(Some(CapturedClientTlsMaterial {
            server_name: None,
            include_system_ca: true,
            strict_identity_validation: false,
            ca_pems: Vec::new(),
            client_identity: None,
        }));
    };

    let insecure = config.insecure.unwrap_or(false);
    let custom_ca_configured = config.ca_file.is_some()
        || config
            .ca_pem
            .as_ref()
            .is_some_and(|pem| !pem.trim().is_empty());

    // Align with Go configtls.ClientConfig.LoadTLSConfig:
    // when insecure=true and no custom CA is configured, return None and let the
    // endpoint scheme decide whether the connection is plaintext or TLS.
    if insecure && !custom_ca_configured {
        return Ok(None);
    }

    if let Some(true) = config.insecure_skip_verify {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "TLS configuration error: insecure_skip_verify=true is not supported by the current Rust OTLP client implementation (tonic/rustls). \
             Remove insecure_skip_verify or set it to false.\n\n\
             TODO: Implement this only with an explicit, clearly-labeled dangerous verifier override.",
        ));
    }

    let client_cert_configured = config.config.cert_file.is_some()
        || config
            .config
            .cert_pem
            .as_ref()
            .is_some_and(|pem| !pem.trim().is_empty());
    let client_key_configured = config.config.key_file.is_some()
        || config
            .config
            .key_pem
            .as_ref()
            .is_some_and(|pem| !pem.trim().is_empty());

    // Note: Providing a TLS config block forces TLS regardless of scheme.

    // Validate trust anchors are configured.
    let include_system = config.include_system_ca_certs_pool.unwrap_or(true);
    if !include_system && !custom_ca_configured {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "TLS configuration error: no trust anchors configured. \
             Either provide ca_file/ca_pem or set include_system_ca_certs_pool to true (or omit it).",
        ));
    }

    let file_paths = ClientTlsFilePaths::resolve(config).await?;

    // Custom CA bundles, captured in configuration order (ca_file then ca_pem)
    // to match tonic's append semantics for `ca_certificate`.
    let mut ca_pems = Vec::new();
    if let Some(ca_file) = &file_paths.ca {
        let ca_pem = read_file_with_limit_async(ca_file).await.map_err(|e| {
            otel_error!("tls.ca_file.read_error", ca_file = ?ca_file, error = ?e, message = "Failed to read CA file");
            e
        })?;
        ca_pems.push(CapturedCaBundle {
            field: "ca_file",
            pem: ca_pem,
        });
    }
    if let Some(ca_pem) = &config.ca_pem {
        if ca_pem.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TLS configuration error: ca_pem is set but empty or contains only whitespace",
            ));
        }
        ca_pems.push(CapturedCaBundle {
            field: "ca_pem",
            pem: ca_pem.as_bytes().to_vec(),
        });
    }

    // Client identity (mTLS).
    let client_identity = if client_cert_configured || client_key_configured {
        if !(client_cert_configured && client_key_configured) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TLS configuration error: both client certificate and key must be provided for mTLS",
            ));
        }

        let cert_pem = if let Some(cert_path) = &file_paths.cert {
            read_file_with_limit_async(cert_path).await.map_err(|e| {
                otel_error!("tls.client_cert_file.read_error", cert_path = ?cert_path, error = %e, message = "Failed to read client cert file");
                e
            })?
        } else {
            // Presence validated above: cert is configured via cert_pem.
            config
                .config
                .cert_pem
                .as_deref()
                .unwrap_or_default()
                .as_bytes()
                .to_vec()
        };

        let key_pem = if let Some(key_path) = &file_paths.key {
            read_file_with_limit_async(key_path).await.map_err(|e| {
                otel_error!("tls.client_key_file.read_error", key_path = ?key_path, error = ?e, message = "Failed to read client key file");
                e
            })?
        } else {
            // Presence validated above: key is configured via key_pem.
            config
                .config
                .key_pem
                .as_deref()
                .unwrap_or_default()
                .as_bytes()
                .to_vec()
        };

        Some(ClientIdentityMaterial { cert_pem, key_pem })
    } else {
        None
    };

    Ok(Some(CapturedClientTlsMaterial {
        server_name: config.server_name.clone(),
        include_system_ca: include_system,
        strict_identity_validation: config.config.strict_identity_validation,
        ca_pems,
        client_identity,
    }))
}

fn validate_ca_bundle(ca_pem: &[u8], field: &str) -> Result<(), io::Error> {
    let mut roots = RootCertStore::empty();
    let count = add_pem_certificates_to_root_store(&mut roots, ca_pem, field)?;
    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("TLS configuration error: {field} contains no CA certificates"),
        ));
    }
    Ok(())
}

fn add_pem_certificates_to_root_store(
    roots: &mut RootCertStore,
    ca_pem: &[u8],
    field: &str,
) -> Result<usize, io::Error> {
    let mut count = 0;
    for cert in CertificateDer::pem_slice_iter(ca_pem) {
        let cert = cert.map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("TLS configuration error: failed to parse {field}: {error}"),
            )
        })?;
        roots.add(cert).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("TLS configuration error: invalid certificate in {field}: {error}"),
            )
        })?;
        count += 1;
    }
    Ok(count)
}

/// Builds a tonic [`ClientTlsConfig`] from a validated material snapshot.
///
/// Consumes only the captured bytes in `material`; it does not read any files.
/// Builder-call order (domain, system anchors, custom CAs, identity) mirrors the
/// previous inline implementation to preserve behavior.
pub(crate) async fn build_tonic_client_tls(
    material: &LoadedClientTlsMaterial,
) -> Result<ClientTlsConfig, io::Error> {
    let mut tls = ClientTlsConfig::new();

    if let Some(domain) = &material.server_name {
        tls = tls.domain_name(domain.clone());
    }

    tls = add_system_trust_anchors_if_enabled(tls, material.include_system_ca).await?;

    for ca in &material.ca_pems {
        tls = tls.ca_certificate(Certificate::from_pem(ca.as_slice()));
    }

    if let Some(identity) = &material.client_identity {
        tls = tls.identity(Identity::from_pem(
            identity.cert_pem.as_slice(),
            identity.key_pem.as_slice(),
        ));
    }

    Ok(tls)
}

/// Builds a [`rustls::ClientConfig`] from a validated material snapshot.
///
/// This is the rustls counterpart to [`build_tonic_client_tls`], intended for
/// HTTP clients (hyper, reqwest) and other transports that accept a raw
/// `ClientConfig` rather than tonic's transport-level wrapper.
///
/// Returns `Ok(None)` when TLS settings are empty and the endpoint URI does not
/// use `https://`, meaning the connection should remain plaintext.
///
/// # Server name override
///
/// The returned `Option<String>` is the `server_name` from the TLS config,
/// if set. Unlike tonic's `ClientTlsConfig` (which carries domain info
/// internally), `rustls::ClientConfig` does not carry SNI configuration --
/// callers must apply it at the connector level (e.g. via
/// `hyper_rustls::FixedServerNameResolver`). Ignoring this value will cause
/// certificate verification to use the hostname from the endpoint URL instead.
pub async fn build_rustls_client_config(
    config: Option<&TlsClientConfig>,
    endpoint_uri: &str,
) -> Result<Option<(rustls::ClientConfig, Option<String>)>, io::Error> {
    let Some(material) = load_client_tls_material(config, endpoint_uri).await? else {
        return Ok(None);
    };
    let server_name = material.server_name.clone();
    let client_config = build_rustls_client_config_from_material(&material).await?;
    Ok(Some((client_config, server_name)))
}

/// Builds a [`rustls::ClientConfig`] from already-loaded client TLS material.
///
/// Consumes only the captured bytes in `material`; it does not read any files.
pub(crate) async fn build_rustls_client_config_from_material(
    material: &LoadedClientTlsMaterial,
) -> Result<rustls::ClientConfig, io::Error> {
    let mut root_store = RootCertStore::empty();

    if material.include_system_ca {
        add_system_trust_anchors_to_root_cert_store(&mut root_store).await?;
    }

    for ca_pem in &material.ca_pems {
        let _ = add_pem_certificates_to_root_store(&mut root_store, ca_pem, "ca_file/ca_pem")?;
    }

    let builder = rustls::ClientConfig::builder().with_root_certificates(root_store);

    let client_config = if let Some(identity) = &material.client_identity {
        let cert_chain = CertificateDer::pem_slice_iter(&identity.cert_pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("failed to parse client certificate PEM: {e}"),
                )
            })?;

        let key_der = PrivateKeyDer::from_pem_slice(&identity.key_pem).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to parse client private key PEM: {e}"),
            )
        })?;

        builder
            .with_client_auth_cert(cert_chain, key_der)
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("failed to build mTLS client config: {e}"),
                )
            })?
    } else {
        builder.with_no_client_auth()
    };

    Ok(client_config)
}

/// Validates that a client certificate and private key form a matching pair.
///
/// The check first uses rustls's direct public-key comparison. For providers
/// whose signing keys do not expose their public half, it signs a fixed probe
/// message and verifies that signature against the leaf certificate's public
/// key.
///
/// Certificate parsing errors are rejected. When no crypto provider is
/// installed or the key cannot produce a verifiable signature, only the
/// cert/key match check is skipped.
/// With `strict_identity_validation`, also checks local leaf dates and usage,
/// requires a confirmed match, and requires exactly one private key in `key_pem`.
pub(crate) fn validate_client_keys_match(
    cert_pem: &[u8],
    key_pem: &[u8],
    strict_identity_validation: bool,
) -> Result<(), io::Error> {
    use std::io::BufReader;

    let certs = collect_pem_certificate_chain(
        cert_pem,
        "client certificate",
        IdentityRole::Client,
        strict_identity_validation,
    )?;
    validate_client_certificate_chain(&certs)?;
    let key = PrivateKeyDer::from_pem_reader(&mut BufReader::new(key_pem))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    // This check reads the first key, but reqwest uses the last one in a bundle.
    if strict_identity_validation && PrivateKeyDer::pem_slice_iter(key_pem).nth(1).is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "TLS configuration error: client private key PEM contains more than one private key",
        ));
    }

    // Without a default provider we cannot load a signing key. Skip: the
    // transport layer installs a provider before it performs a handshake.
    let Some(provider) = rustls::crypto::CryptoProvider::get_default() else {
        if strict_identity_validation {
            return Err(unconfirmed_key_match_error(
                "client",
                "no rustls crypto provider is installed",
            ));
        }
        otel_debug!(
            "tls.client_keys_match.skipped",
            message = "no rustls crypto provider installed; skipping client cert/key match check"
        );
        return Ok(());
    };

    // Load the private key through the active provider.
    let signing_key = provider
        .key_provider
        .load_private_key(key)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let certified_key = CertifiedKey::new(certs, signing_key);
    validate_certified_key_match(
        &certified_key,
        provider,
        IdentityRole::Client,
        IdentityValidation::from_strict(strict_identity_validation),
    )
}

/// Bounds the default-mode client identity fingerprints remembered per process. A pair that
/// drops out of this least-recently-used set is checked, and reported, again.
const MAX_CHECKED_CLIENT_IDENTITIES: usize = 256;

/// Checks a client identity for transports that previously loaded it without local validation.
///
/// With `strict_identity_validation`, any certificate, usage, or key-match failure is
/// returned. Otherwise a failure is only logged as a warning, although the TLS library may
/// still reject the pair later, for example a key that does not match.
/// Default mode reports each distinct certificate/key pair once while it stays among the
/// [`MAX_CHECKED_CLIENT_IDENTITIES`] most recently used pairs, so builders that run per
/// connection do not repeat the work or the warning.
pub fn check_local_client_identity(
    cert_pem: &[u8],
    key_pem: &[u8],
    strict_identity_validation: bool,
) -> Result<(), io::Error> {
    if strict_identity_validation {
        return validate_client_keys_match(cert_pem, key_pem, true);
    }
    if let Some(error) = unreported_client_identity_problem(cert_pem, key_pem) {
        otel_warn!(
            "tls.client_identity.validation_failed",
            error = ?error,
            message = "TLS client certificate/key pair failed local validation; continuing because strict_identity_validation is disabled, but TLS setup or handshakes may still fail"
        );
    }
    Ok(())
}

/// Returns why strict validation would reject a client identity, unless the same pair was
/// already checked among the most recently used pairs.
fn unreported_client_identity_problem(cert_pem: &[u8], key_pem: &[u8]) -> Option<io::Error> {
    static CHECKED: std::sync::Mutex<Vec<[u8; 32]>> = std::sync::Mutex::new(Vec::new());
    let mut hasher = Sha256::new();
    hasher.update((cert_pem.len() as u64).to_le_bytes());
    hasher.update(cert_pem);
    hasher.update(key_pem);
    let fingerprint: [u8; 32] = hasher.finalize().into();
    {
        let mut checked = CHECKED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(position) = checked.iter().position(|seen| *seen == fingerprint) {
            // Pairs still in use move to the most recent end, so they are not evicted.
            let seen = checked.remove(position);
            checked.push(seen);
            return None;
        }
        if checked.len() == MAX_CHECKED_CLIENT_IDENTITIES {
            let _oldest = checked.remove(0);
        }
        checked.push(fingerprint);
    }

    // Run the strict checks so the warning covers date and usage failures too.
    validate_client_keys_match(cert_pem, key_pem, true).err()
}

/// Checks that the leaf certificate and signing key match.
///
/// `validation` decides whether legacy X.509 v1/v2 leaves are still checked against their
/// independently parsed public key, and whether a check that cannot reach a result is an
/// error (see [`IdentityValidation`]).
fn validate_certified_key_match(
    certified_key: &CertifiedKey,
    provider: &rustls::crypto::CryptoProvider,
    role: IdentityRole,
    validation: IdentityValidation,
) -> Result<(), io::Error> {
    let context = role.name();
    let leaf = certified_key
        .cert
        .first()
        .expect("collect_pem_certificate_chain rejects empty chains");
    match certified_key.keys_match() {
        Ok(()) => return Ok(()),
        Err(RustlsError::InconsistentKeys(InconsistentKeys::KeyMismatch)) => {
            return Err(key_mismatch_error(context));
        }
        Err(RustlsError::InconsistentKeys(InconsistentKeys::Unknown)) => {}
        Err(error) => {
            let Some(leaf_spki) =
                legacy_leaf_public_key(leaf, validation.tolerates_legacy_leaf(role))
            else {
                return Err(io::Error::new(io::ErrorKind::InvalidData, error));
            };
            if certified_key
                .key
                .public_key()
                .is_some_and(|key_spki| key_spki.as_ref() == leaf_spki.as_ref())
            {
                return Ok(());
            }
            // Differently encoded but equivalent keys are resolved by the signature probe.
        }
    }

    validate_key_with_probe(leaf, certified_key.key.as_ref(), provider, role, validation)
}

/// Returns the public key of an X.509 v1/v2 leaf when legacy leaves are tolerated.
fn legacy_leaf_public_key<'a>(
    leaf: &'a CertificateDer<'_>,
    tolerate_legacy_leaf: bool,
) -> Option<SubjectPublicKeyInfoDer<'a>> {
    if !tolerate_legacy_leaf {
        return None;
    }
    match X509Certificate::from_der(leaf.as_ref()) {
        Ok((remaining, certificate))
            if remaining.is_empty() && certificate.version() != X509Version::V3 =>
        {
            Some(SubjectPublicKeyInfoDer::from(
                certificate.tbs_certificate.subject_pki.raw,
            ))
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdentityRole {
    Client,
    Server,
}

impl IdentityRole {
    fn name(self) -> &'static str {
        match self {
            IdentityRole::Client => "client",
            IdentityRole::Server => "server",
        }
    }
}

/// How strictly a local TLS identity is validated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdentityValidation {
    /// Keeps the acceptance from before strict validation existed: key-match checks that
    /// cannot reach a result are skipped, and servers keep legacy X.509 v1/v2 leaves.
    Default,
    /// `strict_identity_validation`: a key match must be confirmed.
    Strict,
}

impl IdentityValidation {
    fn from_strict(strict_identity_validation: bool) -> Self {
        if strict_identity_validation {
            Self::Strict
        } else {
            Self::Default
        }
    }

    /// Servers accepted legacy X.509 v1/v2 leaves before key matching was added.
    fn tolerates_legacy_leaf(self, role: IdentityRole) -> bool {
        self == Self::Default && role == IdentityRole::Server
    }

    fn requires_confirmed_match(self) -> bool {
        self == Self::Strict
    }
}

fn validate_identity_leaf(
    leaf: &CertificateDer<'_>,
    role: IdentityRole,
    now: UnixTime,
) -> Result<(), io::Error> {
    let context = role.name();
    let invalid = |reason| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("TLS {context} identity certificate {reason}"),
        )
    };
    let (remaining, certificate) = X509Certificate::from_der(leaf.as_ref())
        .map_err(|error| invalid(format!("has invalid DER: {error}")))?;
    if !remaining.is_empty() {
        return Err(invalid("has trailing DER bytes".to_string()));
    }
    if certificate.version() != X509Version::V3 {
        return Err(invalid(
            "uses legacy X.509 v1/v2 format; strict identity validation requires X.509 v3"
                .to_string(),
        ));
    }

    let now = i64::try_from(now.as_secs())
        .map_err(|_| invalid("cannot be validated against the system clock".to_string()))?;
    let validity = certificate.validity();
    if validity.not_before > validity.not_after {
        return Err(invalid("has an inverted validity period".to_string()));
    }
    if now < validity.not_before.timestamp() {
        return Err(invalid("is not yet valid".to_string()));
    }
    if now > validity.not_after.timestamp() {
        return Err(invalid("has expired".to_string()));
    }
    // Parse both usage extensions first, so duplicate or malformed ones are reported as
    // such before their flags are trusted.
    let key_usage = certificate
        .key_usage()
        .map_err(|error| invalid(format!("has invalid key usage: {error}")))?;
    let extended_key_usage = certificate
        .extended_key_usage()
        .map_err(|error| invalid(format!("has invalid extended key usage: {error}")))?;
    if let Some(extension) = incomplete_usage_extension(&certificate) {
        return Err(invalid(format!("has invalid {extension}: trailing bytes")));
    }

    // Rustls identities sign TLS handshakes; absent usage extensions stay unrestricted.
    if let Some(usage) = key_usage
        && !usage.value.digital_signature()
    {
        return Err(invalid(
            "key usage does not permit digital signatures".to_string(),
        ));
    }
    if let Some(usage) = extended_key_usage {
        let permitted = match role {
            IdentityRole::Client => usage.value.client_auth,
            IdentityRole::Server => usage.value.server_auth,
        };
        // Match WebPKI: a present EKU must include the particular authentication role.
        if !permitted {
            return Err(invalid(format!(
                "extended key usage does not permit TLS {context} authentication"
            )));
        }
    }
    Ok(())
}

/// Returns the name of a key usage or extended key usage extension whose value has
/// trailing bytes. x509-parser ignores them, so its usage flags cannot be trusted.
fn incomplete_usage_extension(certificate: &X509Certificate<'_>) -> Option<&'static str> {
    use x509_parser::asn1_rs::Oid;
    use x509_parser::der_parser::der::parse_der_bitstring;
    use x509_parser::oid_registry::{OID_X509_EXT_EXTENDED_KEY_USAGE, OID_X509_EXT_KEY_USAGE};

    certificate.extensions().iter().find_map(|extension| {
        let (name, complete) = if extension.oid == OID_X509_EXT_KEY_USAGE {
            let parsed = parse_der_bitstring(extension.value);
            (
                "key usage",
                matches!(parsed, Ok((rest, _)) if rest.is_empty()),
            )
        } else if extension.oid == OID_X509_EXT_EXTENDED_KEY_USAGE {
            let parsed = <Vec<Oid<'_>>>::from_der(extension.value);
            (
                "extended key usage",
                matches!(parsed, Ok((rest, _)) if rest.is_empty()),
            )
        } else {
            return None;
        };
        (!complete).then_some(name)
    })
}

fn collect_pem_certificate_chain(
    cert_pem: &[u8],
    description: &str,
    role: IdentityRole,
    strict_identity_validation: bool,
) -> Result<Vec<CertificateDer<'static>>, io::Error> {
    let certs = CertificateDer::pem_reader_iter(&mut io::BufReader::new(cert_pem))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to parse {description} PEM: {error}"),
            )
        })?;

    let Some(leaf) = certs.first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("no certificates found in {description}"),
        ));
    };
    match validate_identity_leaf(leaf, role, UnixTime::now()) {
        Err(error) if strict_identity_validation => return Err(error),
        Err(error) => otel_warn!(
            "tls.identity.strict_validation_failed",
            error = ?error,
            message = "Local certificate failed strict validation, continuing with default validation"
        ),
        Ok(()) => {}
    }

    Ok(certs)
}

fn validate_client_certificate_chain(certs: &[CertificateDer<'static>]) -> Result<(), io::Error> {
    for cert in certs {
        let _trust_anchor = webpki::anchor_from_trusted_cert(cert).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid DER certificate in client certificate: {error}"),
            )
        })?;
    }

    Ok(())
}

enum ProbeVerifier<'a> {
    EndEntity(Box<webpki::EndEntityCert<'a>>),
    RawPublicKey(webpki::RawPublicKeyEntity<'a>),
}

fn validate_key_with_probe(
    leaf: &CertificateDer<'_>,
    signing_key: &dyn SigningKey,
    provider: &rustls::crypto::CryptoProvider,
    role: IdentityRole,
    validation: IdentityValidation,
) -> Result<(), io::Error> {
    let context = role.name();
    let require_confirmed_match = validation.requires_confirmed_match();
    let algorithms = &provider.signature_verification_algorithms;
    let Some(signer) = signing_key.choose_scheme(&algorithms.supported_schemes()) else {
        if require_confirmed_match {
            return Err(unconfirmed_key_match_error(
                context,
                "the private key has no verifiable signature scheme",
            ));
        }
        otel_debug!(
            "tls.keys_match.skipped",
            context,
            message =
                "private key has no verifiable signature scheme; skipping cert/key match check"
        );
        return Ok(());
    };
    let scheme = signer.scheme();
    const PROBE: &[u8] = b"otel-arrow-dfe client certificate/key consistency probe";
    let signature = signer
        .sign(PROBE)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let legacy_spki;
    let verifier = match webpki::EndEntityCert::try_from(leaf) {
        Ok(cert) => ProbeVerifier::EndEntity(Box::new(cert)),
        Err(error) => {
            legacy_spki = legacy_leaf_public_key(leaf, validation.tolerates_legacy_leaf(role));
            let raw_key = legacy_spki
                .as_ref()
                .and_then(|spki| webpki::RawPublicKeyEntity::try_from(spki).ok());
            let Some(raw_key) = raw_key else {
                if require_confirmed_match {
                    return Err(unconfirmed_key_match_error(
                        context,
                        "the certificate could not be parsed for the check",
                    ));
                }
                otel_debug!(
                    "tls.keys_match.skipped",
                    context,
                    error = ?error,
                    message = "WebPKI could not parse certificate; skipping match check"
                );
                return Ok(());
            };
            ProbeVerifier::RawPublicKey(raw_key)
        }
    };
    let matching_algorithms = algorithms
        .mapping
        .iter()
        .filter(|(mapped_scheme, _)| *mapped_scheme == scheme)
        .flat_map(|(_, algs)| algs.iter());
    let mut attempted_verification = false;
    for algorithm in matching_algorithms {
        attempted_verification = true;
        let verified = match &verifier {
            ProbeVerifier::EndEntity(cert) => cert.verify_signature(*algorithm, PROBE, &signature),
            ProbeVerifier::RawPublicKey(key) => key.verify_signature(*algorithm, PROBE, &signature),
        };
        if verified.is_ok() {
            return Ok(());
        }
    }

    if !attempted_verification {
        if require_confirmed_match {
            return Err(unconfirmed_key_match_error(
                context,
                "the crypto provider cannot verify the probe signature",
            ));
        }
        otel_debug!(
            "tls.keys_match.skipped",
            context,
            message = "provider has no verification algorithm for the probe; skipping cert/key match check"
        );
        return Ok(());
    }

    Err(key_mismatch_error(context))
}

/// Strict identity validation requires a confirmed match, so an inconclusive check is an error.
fn unconfirmed_key_match_error(context: &str, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "TLS configuration error: cannot confirm that the {context} certificate and private key match: {reason}"
        ),
    )
}

fn key_mismatch_error(context: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("TLS configuration error: {context} certificate and private key do not match"),
    )
}

async fn add_system_trust_anchors_if_enabled(
    tls: ClientTlsConfig,
    include_system: bool,
) -> Result<ClientTlsConfig, io::Error> {
    if !include_system {
        return Ok(tls);
    }

    let mut store = RootCertStore::empty();
    add_system_trust_anchors_to_root_cert_store(&mut store).await?;
    Ok(tls.trust_anchors(store.roots))
}

/// Loads the platform's native CA certificates into the provided [`RootCertStore`].
///
/// Certificates are cached process-wide on first load; subsequent calls reuse
/// the cached set. Unparseable system certificates are silently skipped
/// (best-effort).
pub async fn add_system_trust_anchors_to_root_cert_store(
    store: &mut RootCertStore,
) -> Result<(), io::Error> {
    let roots = load_system_certificates_der().await?;

    // Best-effort: accept that some system certs might not parse.
    let (added, ignored) = store.add_parsable_certificates(roots);
    otel_debug!(
        "tls.native_cert.loaded",
        added = added,
        ignored = ignored,
        message = "Loaded system CA certificates"
    );

    Ok(())
}

/// Loads the same cached native certificates used by the root-store helper.
///
/// Use this for TLS libraries that accept DER but not an injected root store.
/// Native loading runs on the calling runtime's blocking pool. Its allocations
/// are platform-controlled, not bounded by the TLS file limit. Callers must
/// validate the returned certificates and reject an empty usable trust set.
pub async fn load_system_certificates_der() -> Result<Vec<CertificateDer<'static>>, io::Error> {
    static SYSTEM_ROOTS: OnceCell<Vec<CertificateDer<'static>>> = OnceCell::const_new();

    let roots = SYSTEM_ROOTS
        .get_or_try_init(|| async {
            // Loading native certificates involves blocking I/O (e.g. reading from disk or
            // querying the OS keychain). We must offload this to a blocking thread to avoid
            // stalling the async runtime.
            tokio::task::spawn_blocking(|| {
                let native = load_native_certs();
                if !native.errors.is_empty() {
                    otel_warn!(
                        "tls.native_cert.load_errors",
                        count = native.errors.len(),
                        first = ?native.errors.first(),
                        message = "Errors while loading native certificates",
                    );
                }
                native.certs
            })
            .await
            .map_err(io::Error::other)
        })
        .await?
        .clone();

    Ok(roots)
}

/// Creates a TLS stream from a TCP listener stream and a TLS acceptor.
///
/// This function handles the TLS handshake for each incoming connection.
/// TLS handshake failures are logged and filtered out (non-fatal).
/// Transport-level listener errors are propagated to terminate the server.
///
/// # Concurrency
///
/// TLS handshakes are performed concurrently (up to `MAX_CONCURRENT_HANDSHAKES`) to prevent
/// slow or malicious clients from blocking other connections. This is important because
/// TLS handshakes involve network round-trips and can take significant time.
///
/// When the maximum concurrent handshakes limit is reached, backpressure is applied:
/// new connections wait in the OS TCP accept queue until a handshake slot becomes available.
/// This prevents unbounded resource consumption while maintaining high throughput.
pub fn create_tls_stream<S, T>(
    listener_stream: S,
    tls_acceptor: tokio_rustls::TlsAcceptor,
    handshake_timeout: Option<Duration>,
) -> impl Stream<Item = Result<tokio_rustls::server::TlsStream<T>, io::Error>>
where
    S: Stream<Item = Result<T, io::Error>> + Send + 'static,
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    listener_stream
        .map(move |conn_res| {
            let acceptor = tls_acceptor.clone();
            async move {
                match conn_res {
                    Ok(conn) => {
                        // Try TLS handshake
                        let handshake_future = acceptor.accept(conn);
                        let timeout_duration = handshake_timeout.unwrap_or(Duration::from_secs(10));

                        match tokio::time::timeout(timeout_duration, handshake_future).await {
                            Ok(Ok(stream)) => Some(Ok::<_, io::Error>(stream)),
                            Ok(Err(e)) => {
                                // TLS handshake failed - log and continue
                                otel_warn!("tls.handshake.failed", error = ?e, message = "TLS handshake failed");
                                None
                            }
                            Err(_) => {
                                otel_warn!("tls.handshake.timeout", message = "TLS handshake timed out");
                                None
                            }
                        }
                    }
                    Err(e) => {
                        // Transport-level listener error - propagate to terminate server
                        Some(Err(e))
                    }
                }
            }
        })
        // Allow concurrent handshakes to prevent slow/malicious clients from blocking others
        .buffer_unordered(MAX_CONCURRENT_HANDSHAKES)
        // Filter out failed handshakes (None values)
        .filter_map(|res| async move { res })
}

/// A certificate resolver that lazily reloads TLS certificates with throttled file modification time (mtime) checks.
///
/// # Performance characteristics
///
/// - Mtime checks for the certificate and key files are throttled by a configurable interval (`check_interval_secs`)
///   to minimize filesystem operations. This means the filesystem is not polled on every handshake, but only after
///   the specified interval has elapsed since the last check.
/// - If a file change is detected during a TLS handshake (i.e., the mtime has changed since the last check),
///   the certificate and key are reloaded asynchronously. This ensures that new certificates are picked up without
///   requiring a server restart, while avoiding excessive filesystem access.
/// - Reloads happen in the context of TLS handshakes. Certificate updates are applied to subsequent connections after
///   the async reload completes, which typically happens within a short time after file modification is detected.
#[derive(Debug)]
pub struct LazyReloadableCertResolver {
    /// Current certificate
    cert_key: Arc<ArcSwap<CertifiedKey>>,

    /// File paths
    cert_path: PathBuf,
    key_path: PathBuf,

    /// Local identity validation policy, shared by initial load and reloads.
    strict_identity_validation: bool,

    /// Last accepted file modification times, retaining native timestamp precision.
    mtimes: Arc<Mutex<(SystemTime, SystemTime)>>,

    /// Last time we checked mtime (unix timestamp in seconds)
    last_check_time: AtomicU64,

    /// Minimum interval between mtime checks (seconds)
    check_interval_secs: u64,

    /// Reload lock (Arc for sharing with async reload tasks)
    is_reloading: Arc<AtomicBool>,
}

impl LazyReloadableCertResolver {
    /// Creates a new LazyReloadableCertResolver
    ///
    /// Reads the configured paths directly. [`build_reloadable_server_config`] instead
    /// reads the initial certificate and key from one Kubernetes projected-volume generation.
    pub fn new(
        cert_path: PathBuf,
        key_path: PathBuf,
        check_interval: Option<Duration>,
        strict_identity_validation: bool,
    ) -> Result<Self, io::Error> {
        let cert_key = load_certified_key_sync(&cert_path, &key_path, strict_identity_validation)?;
        let cert_mtime = get_mtime(&cert_path)?;
        let key_mtime = get_mtime(&key_path)?;
        Ok(Self::with_initial_identity(
            cert_path,
            key_path,
            check_interval,
            strict_identity_validation,
            cert_key,
            (cert_mtime, key_mtime),
        ))
    }

    /// Creates a resolver whose initial certificate and key come from one projected generation.
    async fn new_pinned(
        cert_path: PathBuf,
        key_path: PathBuf,
        check_interval: Option<Duration>,
        strict_identity_validation: bool,
    ) -> Result<Self, io::Error> {
        let (cert_key, mtimes) = load_certified_key_async(
            &cert_path,
            &key_path,
            strict_identity_validation,
            IdentityLoad::Startup,
        )
        .await?;
        Ok(Self::with_initial_identity(
            cert_path,
            key_path,
            check_interval,
            strict_identity_validation,
            cert_key,
            mtimes,
        ))
    }

    fn with_initial_identity(
        cert_path: PathBuf,
        key_path: PathBuf,
        check_interval: Option<Duration>,
        strict_identity_validation: bool,
        cert_key: CertifiedKey,
        mtimes: (SystemTime, SystemTime),
    ) -> Self {
        let now = current_timestamp();

        Self {
            cert_key: Arc::new(ArcSwap::from_pointee(cert_key)),
            cert_path,
            key_path,
            strict_identity_validation,
            mtimes: Arc::new(Mutex::new(mtimes)),
            last_check_time: AtomicU64::new(now),
            check_interval_secs: check_interval
                .map(|d| d.as_secs())
                .unwrap_or(DEFAULT_RELOAD_INTERVAL_SECS), // Default: 5 minutes
            is_reloading: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Check if enough time has passed, then check mtime and reload if needed.
    pub fn check_and_reload_if_interval_expired(&self) -> bool {
        let now = current_timestamp();
        let last_check = self.last_check_time.load(Ordering::Relaxed);

        // Fast path: interval not expired yet
        if now.saturating_sub(last_check) < self.check_interval_secs {
            return false; // Skip mtime check entirely
        }

        // Interval expired - try to win the check race (leader election)
        if self
            .last_check_time
            .compare_exchange(last_check, now, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Another thread won - they'll handle the check.
            // Re-check the fast path: if the winner updated last_check_time, interval should be unexpired.
            let updated_last_check = self.last_check_time.load(Ordering::Relaxed);
            if now.saturating_sub(updated_last_check) < self.check_interval_secs {
                return false;
            }
            // If still expired, we can retry once (rare), or just return false to avoid spinning.
            // For simplicity, just return false here; a loop could be added for more aggressive detection.
            return false;
        }

        // We won - check mtimes
        let current_cert_mtime = match get_mtime(&self.cert_path) {
            Ok(m) => m,
            Err(e) => {
                otel_warn!("tls.cert.mtime_check_failed", error = ?e, message = "Failed to check cert mtime");
                return false;
            }
        };

        let current_key_mtime = match get_mtime(&self.key_path) {
            Ok(m) => m,
            Err(e) => {
                otel_warn!("tls.key.mtime_check_failed", error = ?e, message = "Failed to check key mtime");
                return false;
            }
        };

        // Compare with cached mtimes
        let (last_cert_mtime, last_key_mtime) = *self.mtimes.lock();

        if current_cert_mtime == last_cert_mtime && current_key_mtime == last_key_mtime {
            return false; // No change
        }

        // Files changed! Spawn async reload task
        if self
            .is_reloading
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return false; // Another thread already reloading
        }

        // Clone what we need for the async task
        let cert_path = self.cert_path.clone();
        let key_path = self.key_path.clone();
        let cert_key = Arc::clone(&self.cert_key);
        let mtimes = Arc::clone(&self.mtimes);
        let is_reloading = Arc::clone(&self.is_reloading);
        let strict_identity_validation = self.strict_identity_validation;

        // Spawn async reload - doesn't block the current handshake
        // Fire-and-forget: we intentionally don't await the task.
        // Using drop() to explicitly ignore the JoinHandle and satisfy clippy::let_underscore_future.
        drop(tokio::spawn(async move {
            match load_certified_key_async(
                &cert_path,
                &key_path,
                strict_identity_validation,
                IdentityLoad::Reload,
            )
            .await
            {
                Ok((new_cert, loaded_mtimes)) => {
                    cert_key.store(Arc::new(new_cert));
                    *mtimes.lock() = loaded_mtimes;
                    otel_info!(
                        "tls.cert_reloaded",
                        cert = ?cert_path,
                        key = ?key_path,
                        message = "TLS certificate reloaded asynchronously",
                    );
                }
                Err(e) => {
                    otel_error!(
                        "tls.cert_reload_failed",
                        error = ?e,
                        message = "Failed to reload cert asynchronously (keeping current)",
                    );
                }
            }
            is_reloading.store(false, Ordering::Release);
        }));

        // Return immediately - current handshake uses existing (valid) cert
        false
    }

    /// Returns the currently loaded certified key
    pub fn current_cert_key(&self) -> Arc<CertifiedKey> {
        self.cert_key.load_full()
    }
}

impl ResolvesServerCert for LazyReloadableCertResolver {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        // Lazy check: only if interval expired (no overhead on most requests)
        let _ = self.check_and_reload_if_interval_expired();

        // Return current cert (wait-free)
        Some(self.cert_key.load_full())
    }
}

/// SHA-256 digest of CA PEM bytes, used to detect content changes.
type CaFingerprint = [u8; 32];

/// Fingerprints CA PEM content. Content, not file metadata, decides whether a reload is
/// needed: inode reuse and coarse timestamps can hide a replacement on some platforms.
fn ca_fingerprint(ca_pem: &[u8]) -> CaFingerprint {
    Sha256::digest(ca_pem).into()
}

/// Reload state owned by the CA watcher's worker thread.
///
/// The notify callback only signals the worker, which rechecks the configured path
/// (following current symlinks) and schedules its own retries. Blocking I/O here
/// runs on that dedicated thread, never on the pipeline runtime; handshakes only
/// load the published verifier.
struct CaWatcherState {
    /// The verifier to update on reload (shared with ReloadableClientCaVerifier).
    inner: Arc<ArcSwap<Arc<dyn ClientCertVerifier>>>,
    /// Configured CA path, re-resolved on every check.
    reload_path: PathBuf,
    /// Whether to include system CAs
    include_system_cas: bool,
    /// Fingerprint of the PEM bytes the current verifier was built from.
    last_fingerprint: CaFingerprint,
    /// When the last successful reload happened (for debouncing).
    last_reload: Option<Instant>,
    /// When the next check is due without a new signal (debounce end or retry).
    retry_at: Option<Instant>,
    /// Fingerprint that last failed to load (`None` inside means the path was unreadable).
    failed_candidate: Option<Option<CaFingerprint>>,
    /// Delay before the next retry after a failed reload.
    retry_delay: Duration,
}

impl CaWatcherState {
    fn new(
        inner: Arc<ArcSwap<Arc<dyn ClientCertVerifier>>>,
        reload_path: PathBuf,
        include_system_cas: bool,
        initial_fingerprint: CaFingerprint,
    ) -> Self {
        Self {
            inner,
            reload_path,
            include_system_cas,
            last_fingerprint: initial_fingerprint,
            last_reload: None,
            retry_at: None,
            failed_candidate: None,
            retry_delay: CA_RELOAD_RETRY_MIN,
        }
    }

    /// Worker loop: wait for a change signal or a due retry, then check.
    /// Every wait returns as soon as the watcher (and its signal sender) is dropped.
    fn run(mut self, signals: mpsc::Receiver<()>) {
        loop {
            let received = match self.retry_at {
                None => signals.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(at) => signals.recv_timeout(at.saturating_duration_since(Instant::now())),
            };
            if let Err(RecvTimeoutError::Disconnected) = received {
                return;
            }

            // Let atomic renames settle; on macOS, kqueue events can precede stat() visibility.
            let settle_until = Instant::now() + Duration::from_millis(FS_EVENT_SETTLE_DELAY_MS);
            if !Self::absorb_signals_until(&signals, settle_until) {
                return;
            }
            self.check();
        }
    }

    /// Drains signals until `deadline`. Returns false if the watcher was dropped.
    fn absorb_signals_until(signals: &mpsc::Receiver<()>, deadline: Instant) -> bool {
        loop {
            match signals.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(()) => continue,
                Err(RecvTimeoutError::Timeout) => return true,
                Err(RecvTimeoutError::Disconnected) => return false,
            }
        }
    }

    /// Reloads if the configured file changed, updating `retry_at` when a follow-up is needed.
    fn check(&mut self) {
        // The verifier is built from these same bytes, so the recorded fingerprint always
        // matches the loaded CA even if the file changes again after this read.
        let read = read_file_with_limit_sync(&self.reload_path).map(|ca_pem| {
            let fingerprint = ca_fingerprint(&ca_pem);
            (ca_pem, fingerprint)
        });
        let fingerprint = read.as_ref().ok().map(|(_, fingerprint)| *fingerprint);

        if fingerprint == Some(self.last_fingerprint) {
            self.clear_retry();
            return;
        }

        // A candidate that already failed waits for its scheduled retry, but never past the deadline.
        if self.failed_candidate == Some(fingerprint)
            && self.retry_at.is_some_and(|at| Instant::now() < at)
        {
            return;
        }

        if let Some(last) = self.last_reload {
            let ready_at = last + CA_RELOAD_DEBOUNCE;
            if Instant::now() < ready_at {
                otel_debug!(
                    "tls.file_watcher.debounce",
                    message = "Deferring CA reload until the debounce window ends"
                );
                self.retry_at = Some(ready_at);
                return;
            }
        }

        let (ca_pem, fingerprint) = match read {
            Ok(candidate) => candidate,
            Err(e) => {
                if e.kind() == io::ErrorKind::NotFound {
                    otel_debug!("tls.file_watcher.read_error", error = ?e, message = "CA file not found, will retry");
                } else {
                    otel_error!(
                        "tls.file_watcher.reload_failed",
                        error = ?e,
                        message = "Failed to read CA certificates (keeping previous, will retry)",
                    );
                }
                self.schedule_retry(None);
                return;
            }
        };

        otel_info!(
            "tls.file_watcher.reload_start",
            path = ?self.reload_path,
            size_bytes = ca_pem.len(),
            message = "CA certificate file changed, reloading"
        );

        match build_webpki_verifier(&ca_pem, self.include_system_cas) {
            Ok(new_verifier) => {
                self.inner.store(Arc::new(new_verifier));
                self.last_fingerprint = fingerprint;
                self.last_reload = Some(Instant::now());
                self.clear_retry();
                otel_info!(
                    "tls.file_watcher.reload_success",
                    message = "Successfully reloaded client CA certificates"
                );
            }
            Err(e) => {
                otel_error!(
                    "tls.file_watcher.reload_failed",
                    error = ?e,
                    message = "Failed to reload CA certificates (keeping previous, will retry)",
                );
                self.schedule_retry(Some(fingerprint));
            }
        }
    }

    fn schedule_retry(&mut self, candidate: Option<CaFingerprint>) {
        self.failed_candidate = Some(candidate);
        self.retry_at = Some(Instant::now() + self.retry_delay);
        self.retry_delay = (self.retry_delay * 2).min(CA_RELOAD_RETRY_MAX);
    }

    fn clear_retry(&mut self) {
        self.retry_at = None;
        self.failed_candidate = None;
        self.retry_delay = CA_RELOAD_RETRY_MIN;
    }
}

/// A dynamically reloadable client certificate verifier for mTLS.
///
/// This verifier supports zero-downtime hot-reload of client CA certificates through
/// file system watching. When the CA certificate file is modified, the verifier
/// automatically reloads the CA store without interrupting existing connections.
///
/// # Performance
///
/// The TLS handshake hot path is wait-free - just an atomic pointer load with no
/// filesystem access or blocking. Reload operations happen in a separate watcher
/// thread and don't impact concurrent connections.
///
/// # Industry Standard Approach
///
/// This implementation follows the patterns used by Envoy, Linkerd, and other
/// production service meshes:
///
/// 1. **File System Watching**: Uses OS-native file notifications (inotify on Linux,
///    kqueue on macOS, FSEvents on macOS) for immediate detection of certificate changes.
///
/// 2. **Atomic Swap**: Uses `ArcSwap` for lock-free, wait-free reads during TLS handshakes.
///    New connections get the updated CA store; existing connections are unaffected.
///
/// 3. **Debouncing**: Multiple rapid file changes are coalesced to avoid excessive reloads.
///
/// 4. **Graceful Degradation**: If reload fails, the previous valid CA store is retained.
///
/// # Usage
///
/// ```ignore
/// let verifier = ReloadableClientCaVerifier::new_with_file_watch(
///     ca_file_path,
///     include_system_cas,
/// )?;
/// ```
pub struct ReloadableClientCaVerifier {
    /// The current client certificate verifier (atomically swappable).
    ///
    /// Architecture: Arc<ArcSwap<Arc<dyn ClientCertVerifier>>>
    ///
    /// Why three layers of Arc?
    /// 1. **Outer Arc**: Shared ownership between the verifier and watcher callback.
    ///    Multiple threads need access to the same ArcSwap (hot path + reload path).
    ///
    /// 2. **ArcSwap**: Atomic pointer swap for lock-free reads during TLS handshakes.
    ///    Allows updating the verifier without blocking concurrent connections.
    ///
    /// 3. **Inner Arc**: rustls requires ClientCertVerifier to be in an Arc for trait
    ///    object lifetime management. The WebPkiClientVerifier we swap is Arc<dyn ...>.
    ///
    /// Performance: Hot path is just `inner.load()` - a single atomic pointer load.
    inner: Arc<ArcSwap<Arc<dyn ClientCertVerifier>>>,

    /// Path to the CA file being watched (if file-based)
    ca_file_path: Option<PathBuf>,

    /// Whether to include system CA certificates
    include_system_cas: bool,

    /// Static CA PEM data (if not file-based)
    static_ca_pem: Option<Vec<u8>>,

    /// File watcher handle (kept alive to continue watching)
    /// Using Box<dyn Watcher> to support both RecommendedWatcher and PollWatcher
    #[allow(dead_code)]
    watcher: Option<Box<dyn Watcher + Send + Sync>>,
}

impl fmt::Debug for ReloadableClientCaVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReloadableClientCaVerifier")
            .field("ca_file_path", &self.ca_file_path)
            .field("include_system_cas", &self.include_system_cas)
            .field("has_static_ca", &self.static_ca_pem.is_some())
            .field("watching", &self.watcher.is_some())
            .finish()
    }
}

impl ReloadableClientCaVerifier {
    /// Creates a new reloadable client CA verifier with file system watching.
    ///
    /// This is the recommended method for production mTLS deployments where
    /// CA certificates may be rotated frequently (e.g., short-lived certificates
    /// from SPIFFE/SPIRE or cert-manager).
    ///
    /// # Arguments
    ///
    /// * `ca_file_path` - Path to the PEM-encoded CA certificate file
    /// * `include_system_cas` - Whether to include system root CA certificates
    ///
    /// # Returns
    ///
    /// Returns the verifier wrapped in an `Arc` for thread-safe sharing.
    pub fn new_with_file_watch(
        ca_file_path: PathBuf,
        include_system_cas: bool,
    ) -> Result<Arc<Self>, io::Error> {
        let ca_pem = read_file_with_limit_sync(&ca_file_path)?;
        // Fingerprint the loaded bytes so the worker's initial check detects a change racing the load.
        let initial_fingerprint = ca_fingerprint(&ca_pem);
        otel_debug!(
            "tls.ca.initial_load",
            size_bytes = ca_pem.len(),
            message = "Initial CA PEM size"
        );
        let verifier = build_webpki_verifier(&ca_pem, include_system_cas)?;

        let inner = Arc::new(ArcSwap::from_pointee(verifier));
        let watcher = Self::setup_file_watcher(
            &ca_file_path,
            Arc::clone(&inner),
            include_system_cas,
            initial_fingerprint,
        )?;

        Ok(Arc::new(Self {
            inner,
            ca_file_path: Some(ca_file_path),
            include_system_cas,
            static_ca_pem: None,
            watcher: Some(watcher),
        }))
    }

    /// Creates a verifier from in-memory PEM data (no file watching).
    ///
    /// Use this when CA certificates are provided via configuration strings
    /// rather than files. This verifier will not support hot-reload.
    pub fn new_from_pem(ca_pem: Vec<u8>, include_system_cas: bool) -> Result<Arc<Self>, io::Error> {
        let verifier = build_webpki_verifier(&ca_pem, include_system_cas)?;

        Ok(Arc::new(Self {
            inner: Arc::new(ArcSwap::from_pointee(verifier)),
            ca_file_path: None,
            include_system_cas,
            static_ca_pem: Some(ca_pem),
            watcher: None,
        }))
    }

    /// Creates a verifier with interval-based polling (fallback for systems without file watching).
    ///
    /// This is less efficient than file watching but works on all platforms and file systems.
    pub fn new_with_polling(
        ca_file_path: PathBuf,
        include_system_cas: bool,
        poll_interval: Duration,
    ) -> Result<Arc<Self>, io::Error> {
        // Initial load
        let ca_pem = read_file_with_limit_sync(&ca_file_path)?;
        let verifier = build_webpki_verifier(&ca_pem, include_system_cas)?;

        let inner = Arc::new(ArcSwap::from_pointee(verifier));
        let inner_for_poll = Arc::clone(&inner);
        let ca_path_for_poll = ca_file_path.clone();

        // Set up polling watcher
        let watcher = Self::setup_polling_watcher(
            &ca_file_path,
            inner_for_poll,
            ca_path_for_poll,
            include_system_cas,
            poll_interval,
        )?;

        Ok(Arc::new(Self {
            inner,
            ca_file_path: Some(ca_file_path),
            include_system_cas,
            static_ca_pem: None,
            watcher: Some(watcher),
        }))
    }

    /// Sets up a file system watcher using OS-native notifications.
    fn setup_file_watcher(
        ca_file_path: &Path,
        inner: Arc<ArcSwap<Arc<dyn ClientCertVerifier>>>,
        include_system_cas: bool,
        initial_fingerprint: CaFingerprint,
    ) -> Result<Box<dyn Watcher + Send + Sync>, io::Error> {
        let state = CaWatcherState::new(
            inner,
            ca_file_path.to_path_buf(),
            include_system_cas,
            initial_fingerprint,
        );

        // Capacity 1 coalesces bursts of events into a single pending check.
        let (signal_tx, signal_rx) = mpsc::sync_channel::<()>(1);
        let initial_check = signal_tx.clone();
        let _ = std::thread::Builder::new()
            .name("tls-client-ca-reload".to_string())
            .spawn(move || state.run(signal_rx))?;

        let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            match res {
                Ok(event) if matches!(event.kind, notify::EventKind::Access(_)) => return,
                Ok(event) => {
                    otel_debug!("tls.file_watcher.event", event = ?event, message = "File watcher event");
                }
                Err(e) => {
                    otel_warn!("tls.file_watcher.error", error = ?e, message = "File watcher error");
                }
            }
            let _ = signal_tx.try_send(());
        })
        .map_err(io::Error::other)?;

        // Watch the parent directory instead of the file itself. This is necessary because:
        // 1. Atomic file replacements (mv tmp ca.crt) create a new inode - watching the old
        //    file would lose track when it's replaced.
        // 2. Kubernetes ConfigMaps/Secrets swap a `..data` symlink and never touch `ca.crt`,
        //    so the events name sibling entries rather than the CA file.
        // 3. Many editors (vim, etc.) use atomic save patterns that replace the file.
        // Any event is treated as a hint; the worker decides by re-resolving the configured path.
        let parent_dir = ca_file_path.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "CA file has no parent directory",
            )
        })?;
        let parent_dir =
            std::fs::canonicalize(parent_dir).unwrap_or_else(|_| parent_dir.to_path_buf());

        watcher
            .watch(&parent_dir, RecursiveMode::NonRecursive)
            .map_err(io::Error::other)?;

        // Catches a CA change between the initial load and watch registration, which emits no event.
        let _ = initial_check.try_send(());

        otel_info!(
            "tls.file_watcher.setup",
            ca_file = ?ca_file_path,
            watching_parent = ?parent_dir,
            message = "File watcher set up for CA certificates"
        );

        Ok(Box::new(watcher))
    }

    /// Sets up a polling-based watcher for environments where native watching isn't reliable.
    fn setup_polling_watcher(
        ca_file_path: &Path,
        inner: Arc<ArcSwap<Arc<dyn ClientCertVerifier>>>,
        ca_path: PathBuf,
        include_system_cas: bool,
        poll_interval: Duration,
    ) -> Result<Box<dyn Watcher + Send + Sync>, io::Error> {
        let is_reloading = Arc::new(AtomicBool::new(false));

        let config = notify::Config::default().with_poll_interval(poll_interval);

        let mut watcher = notify::PollWatcher::new(
            move |res: Result<Event, notify::Error>| match res {
                Ok(event) => {
                    if !matches!(
                        event.kind,
                        notify::EventKind::Modify(_) | notify::EventKind::Create(_)
                    ) {
                        return;
                    }

                    if is_reloading
                        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                        .is_err()
                    {
                        return;
                    }

                    otel_info!(
                        "tls.poll_watcher.event",
                        ca_path = ?ca_path,
                        message = "CA certificate file changed (polling), reloading"
                    );

                    match reload_ca_verifier(&ca_path, include_system_cas) {
                        Ok(new_verifier) => {
                            inner.store(Arc::new(new_verifier));
                            otel_info!("tls.poll_watcher.reload_success", message = "Successfully reloaded client CA certificates");
                        }
                        Err(e) => {
                            otel_error!(
                                "tls.poll_watcher.reload_failed",
                                error = ?e,
                                message = "Failed to reload CA certificates (keeping previous)"
                            );
                        }
                    }

                    is_reloading.store(false, Ordering::Release);
                }
                Err(e) => {
                    otel_warn!("tls.poll_watcher.error", error = ?e, message = "Poll watcher error");
                }
            },
            config,
        )
        .map_err(io::Error::other)?;

        watcher
            .watch(ca_file_path, RecursiveMode::NonRecursive)
            .map_err(io::Error::other)?;

        otel_info!(
            "tls.poll_watcher.setup",
            ca_file = ?ca_file_path,
            interval = ?poll_interval,
            message = "Poll watcher set up for CA certificates",
        );

        Ok(Box::new(watcher))
    }

    /// Returns the current verifier for debugging/testing purposes.
    #[allow(dead_code)]
    #[must_use]
    pub fn current_verifier(&self) -> Arc<Arc<dyn ClientCertVerifier>> {
        self.inner.load_full()
    }
}

/// Implements the ClientCertVerifier trait by delegating to the inner verifier.
///
/// This trait is from rustls's `danger` module, which requires careful handling
/// to ensure security. Safety is ensured by delegating all verification to a
/// properly constructed `WebPkiClientVerifier` which performs full certificate
/// chain validation.
impl ClientCertVerifier for ReloadableClientCaVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        // Root hints are CA Distinguished Names sent in CertificateRequest to help
        // clients choose which certificate to send (e.g., if client has multiple certs).
        //
        // Problem: This method requires returning a &'static slice, but our CA verifier
        // can change at any time due to hot-reload. We can't safely return a reference
        // to the current CA's DNs because they might be swapped out mid-handshake.
        //
        // Solution: Return empty slice. Clients will send their certificate anyway (they
        // just won't have the hint about which CA we trust). This is TLS-spec compliant
        // and what Envoy does for dynamic CAs.
        //
        // Impact: Clients with multiple certificates might send the wrong one first,
        // causing a retry. In practice, most clients have only one cert, so no issue.
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        // Load current verifier (wait-free, atomic)
        let verifier = self.inner.load();
        verifier.verify_client_cert(end_entity, intermediates, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let verifier = self.inner.load();
        verifier.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let verifier = self.inner.load();
        verifier.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        let verifier = self.inner.load();
        verifier.supported_verify_schemes()
    }

    fn client_auth_mandatory(&self) -> bool {
        let verifier = self.inner.load();
        verifier.client_auth_mandatory()
    }
}

/// Builds a WebPkiClientVerifier from PEM-encoded CA certificates.
fn build_webpki_verifier(
    ca_pem: &[u8],
    include_system_cas: bool,
) -> Result<Arc<dyn ClientCertVerifier>, io::Error> {
    let mut roots = RootCertStore::empty();

    // Add system CAs if requested
    if include_system_cas {
        let system_certs = load_native_certs();
        for error in &system_certs.errors {
            otel_warn!("tls.native_cert.load_error", error = ?error);
        }
        for cert in system_certs.certs {
            if let Err(e) = roots.add(cert) {
                otel_warn!("tls.native_cert.add_error", error = ?e);
            }
        }
    }

    // Add user-provided CAs
    let count = add_pem_certificates_to_root_store(&mut roots, ca_pem, "client CA bundle")?;

    if roots.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "No CA certificates loaded",
        ));
    }

    otel_debug!(
        "tls.ca.verifier_built",
        count = count,
        message = "Built verifier with CA certificates"
    );

    WebPkiClientVerifier::builder(roots.into())
        .build()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Reloads the CA verifier from a file path.
fn reload_ca_verifier(
    ca_path: &Path,
    include_system_cas: bool,
) -> Result<Arc<dyn ClientCertVerifier>, io::Error> {
    let ca_pem = read_file_with_limit_sync(ca_path)?;
    otel_debug!(
        "tls.ca.reloaded",
        size_bytes = ca_pem.len(),
        message = "Reloaded CA PEM"
    );
    build_webpki_verifier(&ca_pem, include_system_cas)
}

fn current_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn get_mtime(path: &Path) -> Result<SystemTime, io::Error> {
    std::fs::metadata(path)?.modified()
}

/// Parses a certified key from PEM-encoded certificate and key bytes.
fn parse_certified_key(
    cert_pem: &[u8],
    key_pem: &[u8],
    cert_path_debug: &Path,
    strict_identity_validation: bool,
    load: IdentityLoad,
) -> Result<CertifiedKey, io::Error> {
    parse_server_identity(
        cert_pem,
        key_pem,
        &format!("certificate file {cert_path_debug:?}"),
        strict_identity_validation,
        load,
    )
}

/// Parses and checks a server identity; `description` names the certificate source in errors.
fn parse_server_identity(
    cert_pem: &[u8],
    key_pem: &[u8],
    description: &str,
    strict_identity_validation: bool,
    load: IdentityLoad,
) -> Result<CertifiedKey, io::Error> {
    use std::io::BufReader;

    let certs = collect_pem_certificate_chain(
        cert_pem,
        description,
        IdentityRole::Server,
        strict_identity_validation,
    )?;

    let key = PrivateKeyDer::from_pem_reader(&mut BufReader::new(key_pem))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let provider = rustls::crypto::CryptoProvider::get_default().ok_or_else(|| {
        io::Error::other(
            "no rustls CryptoProvider installed \u{2014} call install_crypto_provider() first",
        )
    })?;
    let signing_key = provider
        .key_provider
        .load_private_key(key.clone_key())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let certified_key = CertifiedKey::new(certs, signing_key);
    if let Err(error) = validate_certified_key_match(
        &certified_key,
        provider,
        IdentityRole::Server,
        IdentityValidation::from_strict(strict_identity_validation),
    ) {
        // Default mode keeps the original acceptance, except that a reload never replaces
        // the active identity with a pair proven not to match (`key_mismatch_error`).
        let proven_mismatch = error.kind() == io::ErrorKind::InvalidInput;
        if strict_identity_validation || (proven_mismatch && load == IdentityLoad::Reload) {
            return Err(error);
        }
        otel_warn!(
            "tls.server_keys_match.failed",
            error = ?error,
            message = "Accepting a TLS server certificate/key pair that failed the match check because strict_identity_validation is disabled; handshakes may fail"
        );
    }
    Ok(certified_key)
}

/// Whether a server identity is loaded at startup or replaces an active identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdentityLoad {
    Startup,
    Reload,
}

/// Async load for startup and background reloads - doesn't block handshakes.
///
/// Returns the identity with the modification times of the files it was read from,
/// so a rotation between the change check and this read is detected on the next check.
async fn load_certified_key_async(
    cert_path: &Path,
    key_path: &Path,
    strict_identity_validation: bool,
    load: IdentityLoad,
) -> Result<(CertifiedKey, (SystemTime, SystemTime)), io::Error> {
    let (pinned_cert, mtimes, cert_pem, key_pem) =
        read_pinned_server_identity(cert_path, key_path).await?;
    Ok((
        parse_certified_key(
            &cert_pem,
            &key_pem,
            &pinned_cert,
            strict_identity_validation,
            load,
        )?,
        mtimes,
    ))
}

async fn resolve_server_identity_paths(
    cert_path: &Path,
    key_path: &Path,
) -> Result<(PathBuf, PathBuf), io::Error> {
    let mut projected_generations = Vec::new();
    let cert_path = pin_projected_path(cert_path, &mut projected_generations).await?;
    let key_path = pin_projected_path(key_path, &mut projected_generations).await?;
    Ok((cert_path, key_path))
}

/// Reads a server identity from one projected-volume generation.
///
/// Kubernetes removes the previous generation right after publishing a new one, so a
/// read that races the swap is retried against the new generation.
async fn read_pinned_server_identity(
    cert_path: &Path,
    key_path: &Path,
) -> Result<(PathBuf, (SystemTime, SystemTime), Vec<u8>, Vec<u8>), io::Error> {
    read_pinned_server_identity_with_after_certificate_read(cert_path, key_path, || {}).await
}

async fn read_pinned_server_identity_with_after_certificate_read<F>(
    cert_path: &Path,
    key_path: &Path,
    mut after_certificate_read: F,
) -> Result<(PathBuf, (SystemTime, SystemTime), Vec<u8>, Vec<u8>), io::Error>
where
    F: FnMut(),
{
    const ATTEMPTS: usize = 3;
    let mut attempt = 1;
    loop {
        let result = async {
            let (cert, key) = resolve_server_identity_paths(cert_path, key_path).await?;
            // Record modification times before reading, so a later replacement triggers a reload.
            let mtimes = (get_mtime(&cert)?, get_mtime(&key)?);
            let cert_pem = read_file_with_limit_async(&cert).await?;
            after_certificate_read();
            let key_pem = read_file_with_limit_async(&key).await?;
            Ok::<_, io::Error>((cert, mtimes, cert_pem, key_pem))
        }
        .await;
        match result {
            Err(error) if error.kind() == io::ErrorKind::NotFound && attempt < ATTEMPTS => {
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// Sync version for initial load in constructor
fn load_certified_key_sync(
    cert_path: &Path,
    key_path: &Path,
    strict_identity_validation: bool,
) -> Result<CertifiedKey, io::Error> {
    let cert_pem = read_file_with_limit_sync(cert_path)?;
    let key_pem = read_file_with_limit_sync(key_path)?;

    parse_certified_key(
        &cert_pem,
        &key_pem,
        cert_path,
        strict_identity_validation,
        IdentityLoad::Startup,
    )
}

/// Builds a reloadable server config from the given configuration.
///
/// This function creates a TLS server configuration with support for:
///
/// 1. **Server Certificate Hot-Reload**: Using `LazyReloadableCertResolver` for
///    automatic reloading of server cert/key when files change.
///
/// 2. **Client CA Certificate Hot-Reload (mTLS)**: Using `ReloadableClientCaVerifier`
///    for zero-downtime reload of client CA certificates. This is particularly useful
///    for environments with frequently rotating certificates (SPIFFE/SPIRE, cert-manager).
///
/// # Hot-Reload Behavior
///
/// - **Server certificates**: Checked on a configurable interval (`reload_interval`).
/// - **Client CA certificates**: Reloaded immediately when file changes are detected
///   via file system notifications (when `watch_client_ca` is enabled), or on the
///   same interval as server certificates (when `watch_client_ca` is disabled).
///
/// # Arguments
///
/// * `config` - TLS server configuration containing paths or PEM data for certificates
///
/// # Returns
///
/// An `Arc<ServerConfig>` ready for use with `TlsAcceptor`.
pub async fn build_reloadable_server_config(
    config: &TlsServerConfig,
) -> Result<Arc<ServerConfig>, io::Error> {
    let check_interval = config.config.reload_interval;

    let builder = ServerConfig::builder();

    // Determine client auth configuration
    let builder = build_client_auth(config, builder).await?;

    // Cert resolver
    let mut server_config = if let (Some(cert_path), Some(key_path)) =
        (&config.config.cert_file, &config.config.key_file)
    {
        // File-based: use lazy reloader
        let cert_resolver = Arc::new(
            LazyReloadableCertResolver::new_pinned(
                cert_path.clone(),
                key_path.clone(),
                check_interval,
                config.config.strict_identity_validation,
            )
            .await?,
        );
        builder.with_cert_resolver(cert_resolver)
    } else if let (Some(cert_pem), Some(key_pem)) =
        (&config.config.cert_pem, &config.config.key_pem)
    {
        // PEM-based: static
        if config.config.strict_identity_validation {
            // `with_single_cert` accepts a pair whose provider cannot compare public keys, so
            // strict mode installs the identity it has already validated.
            let certified_key = parse_server_identity(
                cert_pem.as_bytes(),
                key_pem.as_bytes(),
                "server certificate",
                true,
                IdentityLoad::Startup,
            )?;
            builder.with_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(
                certified_key,
            )))
        } else {
            let certs = collect_pem_certificate_chain(
                cert_pem.as_bytes(),
                "server certificate",
                IdentityRole::Server,
                false,
            )?;

            let key = PrivateKeyDer::from_pem_reader(&mut io::BufReader::new(key_pem.as_bytes()))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

            builder
                .with_single_cert(certs, key)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        }
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "TLS requires either cert_file/key_file or cert_pem/key_pem",
        ));
    };

    server_config.alpn_protocols = vec![b"h2".to_vec()];

    Ok(Arc::new(server_config))
}

/// Builds the client authentication (mTLS) configuration.
///
/// This function handles three modes of client CA certificate management:
///
/// 1. **File-based with file watching** (`watch_client_ca: true`):
///    Uses OS-native file notifications for immediate reload when CA files change.
///    Best for environments with frequent certificate rotation.
///
/// 2. **File-based with interval polling** (`watch_client_ca: false`, `client_ca_file` set):
///    Falls back to interval-based checking (using `reload_interval`).
///    More compatible with all file systems but less responsive.
///
/// 3. **PEM-based static** (`client_ca_pem` set):
///    CA certificates provided inline; no hot-reload supported.
async fn build_client_auth(
    config: &TlsServerConfig,
    builder: ConfigBuilder<ServerConfig, WantsVerifier>,
) -> Result<ConfigBuilder<ServerConfig, WantsServerCert>, io::Error> {
    let include_system_cas = config.include_system_ca_certs_pool.unwrap_or(false);
    let watch_enabled = config.watch_client_ca;
    let check_interval = config
        .config
        .reload_interval
        .unwrap_or(Duration::from_secs(DEFAULT_RELOAD_INTERVAL_SECS));

    // Check if we have any CA configuration
    let has_ca_file = config.client_ca_file.is_some();
    let has_ca_pem = config.client_ca_pem.is_some();

    if !has_ca_file && !has_ca_pem && !include_system_cas {
        // No client auth configured
        otel_debug!(
            "tls.mtls.disabled",
            message = "No client CA configured, disabling client authentication"
        );
        return Ok(builder.with_no_client_auth());
    }

    // Build the appropriate verifier based on configuration
    if let Some(ca_file) = &config.client_ca_file {
        // File-based CA configuration
        let verifier = if watch_enabled {
            otel_info!(
                "tls.file_watcher.setup",
                ca_file = ?ca_file,
                message = "Configuring mTLS with file watching for CA certificates"
            );
            ReloadableClientCaVerifier::new_with_file_watch(ca_file.clone(), include_system_cas)?
        } else {
            otel_info!(
                "tls.poll_watcher.setup",
                ca_file = ?ca_file,
                interval = ?check_interval,
                message = "Configuring mTLS with polling for CA certificates"
            );
            ReloadableClientCaVerifier::new_with_polling(
                ca_file.clone(),
                include_system_cas,
                check_interval,
            )?
        };

        Ok(builder.with_client_cert_verifier(verifier))
    } else if let Some(ca_pem) = &config.client_ca_pem {
        // PEM-based (static) CA configuration
        otel_info!(
            "tls.mtls.configure_static_pem",
            message = "Configuring mTLS with static PEM CA certificates"
        );

        // For PEM-based, we need to combine with system CAs if requested
        let mut combined_pem = Vec::new();

        if include_system_cas {
            let cert_res = tokio::task::spawn_blocking(load_native_certs)
                .await
                .map_err(io::Error::other)?;
            combined_pem.extend_from_slice(&convert_native_certs_to_pem(&cert_res));
        }

        combined_pem.extend_from_slice(ca_pem.as_bytes());

        // Pass false because system CAs are already included in combined_pem above
        let verifier = ReloadableClientCaVerifier::new_from_pem(combined_pem, false)?;
        Ok(builder.with_client_cert_verifier(verifier))
    } else if include_system_cas {
        // Only system CAs (no user-provided CA)
        otel_info!(
            "tls.mtls.configure_system_cas",
            message = "Configuring mTLS with system CA certificates only"
        );

        let cert_res = tokio::task::spawn_blocking(load_native_certs)
            .await
            .map_err(io::Error::other)?;
        let system_pem = convert_native_certs_to_pem(&cert_res);

        if system_pem.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "include_system_ca_certs_pool is true, but no CA certificates were loaded. \
                 Cannot enable mTLS without CA certificates.",
            ));
        }

        // Pass false because system CAs are already in system_pem
        let verifier = ReloadableClientCaVerifier::new_from_pem(system_pem, false)?;
        Ok(builder.with_client_cert_verifier(verifier))
    } else {
        // This shouldn't happen given the guard at the top, but handle it
        Ok(builder.with_no_client_auth())
    }
}

/// Builds a TLS acceptor from optional TLS configuration.
///
/// Returns `Ok(None)` if `tls_config` is `None` (TLS disabled).
/// Returns `Ok(Some(TlsAcceptor))` if TLS is successfully configured.
/// Returns `Err` if TLS configuration fails.
pub async fn build_tls_acceptor(
    tls_config: Option<&TlsServerConfig>,
) -> Result<Option<tokio_rustls::TlsAcceptor>, io::Error> {
    match tls_config {
        Some(config) => {
            let server_config = build_reloadable_server_config(config).await?;
            Ok(Some(tokio_rustls::TlsAcceptor::from(server_config)))
        }
        None => Ok(None),
    }
}

/// Performs a TLS handshake on a single accepted TCP connection.
///
/// This is the single-connection counterpart to [`create_tls_stream`], suitable
/// for receivers that accept connections individually (e.g., Syslog over TCP)
/// rather than processing a stream of connections (e.g., gRPC servers).
///
/// # Arguments
///
/// * `stream` - The accepted TCP stream to wrap with TLS
/// * `acceptor` - The TLS acceptor configured with server certificates
/// * `handshake_timeout` - Maximum time allowed for the TLS handshake
///
/// # Returns
///
/// * `Ok(TlsStream)` on successful handshake
/// * `Err` with `ErrorKind::TimedOut` if handshake exceeds timeout
/// * `Err` on protocol/certificate errors
///
/// # Example
///
/// ```ignore
/// let tls_stream = accept_tls_connection(
///     tcp_stream,
///     &tls_acceptor,
///     Duration::from_secs(10),
/// ).await?;
/// let reader = BufReader::new(tls_stream);
/// ```
pub async fn accept_tls_connection<T>(
    stream: T,
    acceptor: &tokio_rustls::TlsAcceptor,
    handshake_timeout: Duration,
) -> Result<tokio_rustls::server::TlsStream<T>, io::Error>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    match tokio::time::timeout(handshake_timeout, acceptor.accept(stream)).await {
        Ok(Ok(tls_stream)) => Ok(tls_stream),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("TLS handshake timed out after {:?}", handshake_timeout),
        )),
    }
}

/// Reads a regular file, rejecting anything larger than `MAX_TLS_FILE_SIZE` (4MB).
///
/// Shared by every component that loads certificate, key, or credential
/// material from disk, so a misconfigured or hostile path cannot OOM or block
/// the collector on a special file such as a Unix FIFO.
pub async fn read_file_with_limit_async(path: &Path) -> Result<Vec<u8>, io::Error> {
    use tokio::io::AsyncReadExt;

    let mut options = tokio::fs::OpenOptions::new();
    let _ = options.read(true);
    #[cfg(unix)]
    {
        // Follow symlinks (e.g. projected-volume `..data` swaps) without
        // blocking in open(2) if `path` names a FIFO with no writer.
        let _ = options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).await?;
    let metadata = file.metadata().await?;
    if !metadata.is_file() {
        return Err(not_regular_file_error(path));
    }
    if metadata.len() > MAX_TLS_FILE_SIZE {
        return Err(file_too_large_error(path, Some(metadata.len())));
    }

    let mut contents = Vec::with_capacity(metadata.len() as usize);
    let _bytes_read = file
        .take(MAX_TLS_FILE_SIZE + 1)
        .read_to_end(&mut contents)
        .await?;
    if contents.len() as u64 > MAX_TLS_FILE_SIZE {
        return Err(file_too_large_error(path, None));
    }
    Ok(contents)
}

/// Blocking counterpart to [`read_file_with_limit_async`], for callers that
/// load PEM material outside an async context.
pub fn read_file_with_limit_sync(path: &Path) -> Result<Vec<u8>, io::Error> {
    let mut options = std::fs::OpenOptions::new();
    let _ = options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(not_regular_file_error(path));
    }
    if metadata.len() > MAX_TLS_FILE_SIZE {
        return Err(file_too_large_error(path, Some(metadata.len())));
    }

    let mut contents = Vec::with_capacity(metadata.len() as usize);
    let _bytes_read = file
        .take(MAX_TLS_FILE_SIZE + 1)
        .read_to_end(&mut contents)?;
    if contents.len() as u64 > MAX_TLS_FILE_SIZE {
        return Err(file_too_large_error(path, None));
    }
    Ok(contents)
}

fn not_regular_file_error(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("File {:?} is not a regular file.", path),
    )
}

fn file_too_large_error(path: &Path, size: Option<u64>) -> io::Error {
    let detail = size.map_or_else(
        || "more than the allowed limit".to_string(),
        |size| format!("{size} bytes"),
    );
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "File {:?} is too large ({detail}). Max allowed is {} bytes.",
            path, MAX_TLS_FILE_SIZE
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_config::tls::TlsConfig;
    use otel_arrow_dfe_test_tls_certs as tls_certs;
    use std::fs;
    use tempfile::TempDir;

    /// Generate a self-signed certificate using shared rcgen helpers.
    fn generate_cert(dir: &Path, name: &str, cn: &str) {
        let cert = tls_certs::generate_self_signed_cert(cn, Some(cn), true);
        cert.write_to_dir(dir, name);
    }

    /// Generate an end-entity (leaf) certificate signed by a CA using rcgen.
    ///
    /// This creates a proper PKI hierarchy:
    /// - CA certificate (`CA:TRUE`) -> can be added to root stores as trust anchor
    /// - End-entity certificate (`CA:FALSE`) -> presented during TLS handshake
    ///
    /// This avoids two issues:
    /// 1. `CaUsedAsEndEntity` error when using CA certs as server/client certs
    /// 2. `ExtensionValueInvalid` error on macOS when adding non-CA certs to root stores
    ///
    /// # Arguments
    /// * `dir` - Directory to write certificate files
    /// * `ca_name` - Base name for CA cert file (creates `{ca_name}.crt`)
    /// * `cert_name` - Base name for end-entity cert files
    /// * `cn` - Common Name for the end-entity cert (also used as SAN for hostname verification)
    fn generate_ca_signed_cert(dir: &Path, ca_name: &str, cert_name: &str, cn: &str) {
        let _ = tls_certs::write_ca_and_leaf_to_dir(
            dir,
            ca_name,
            &format!("{cn}CA"),
            cert_name,
            cn,
            Some(cn),
            None,
        );
    }

    fn set_pair_mtime(cert_path: &Path, key_path: &Path, modified: SystemTime) {
        for path in [cert_path, key_path] {
            fs::File::options()
                .write(true)
                .open(path)
                .expect("Open TLS file to set its modification time")
                .set_modified(modified)
                .expect("Set TLS file modification time");
            assert_eq!(
                fs::metadata(path)
                    .expect("Read TLS file metadata")
                    .modified()
                    .expect("Read TLS file modification time"),
                modified
            );
        }
    }

    #[cfg(unix)]
    fn replace_projected_generation(root: &Path, target: &str) {
        use std::os::unix::fs::symlink;

        let replacement = root.join("..data_tmp");
        symlink(target, &replacement).expect("Prepare replacement generation");
        fs::rename(replacement, root.join("..data")).expect("Swap projected generation");
    }

    async fn wait_for_certificate_reload(resolver: &LazyReloadableCertResolver) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while resolver.is_reloading.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Certificate reload should finish and release its reload lock");
    }

    fn identity_from_params(params: rcgen::CertificateParams) -> tls_certs::GeneratedCert {
        let key = rcgen::KeyPair::generate().expect("Generate identity key");
        let cert = params
            .self_signed(&key)
            .expect("Generate identity certificate");
        tls_certs::GeneratedCert {
            cert_pem: cert.pem(),
            key_pem: key.serialize_pem(),
        }
    }

    fn invalid_identity_cases() -> Vec<(&'static str, tls_certs::GeneratedCert)> {
        [
            "expired",
            "not-yet-valid",
            "wrong-key-usage",
            "wrong-extended-key-usage",
        ]
        .into_iter()
        .map(|case| {
            let mut params =
                rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("Identity SAN");
            match case {
                "expired" => {
                    params.not_before = rcgen::date_time_ymd(1999, 1, 1);
                    params.not_after = rcgen::date_time_ymd(2000, 1, 1);
                }
                "not-yet-valid" => {
                    params.not_before = rcgen::date_time_ymd(2099, 1, 1);
                    params.not_after = rcgen::date_time_ymd(2100, 1, 1);
                }
                "wrong-key-usage" => {
                    params.key_usages = vec![rcgen::KeyUsagePurpose::KeyEncipherment];
                }
                "wrong-extended-key-usage" => {
                    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::CodeSigning];
                }
                _ => unreachable!(),
            }
            (case, identity_from_params(params))
        })
        .collect()
    }

    /// Scenario: the same identity is considered before, within and after its validity window.
    /// Guarantees: inclusive boundaries and future-dated recovery do not require new certificate bytes.
    #[test]
    fn local_identity_validation_checks_time_boundaries() {
        let start = 1_700_000_000;
        let end = start + 3_600;
        let mut params = rcgen::CertificateParams::new(Vec::new()).expect("Identity parameters");
        params.not_before = time::OffsetDateTime::from_unix_timestamp(start).expect("Not before");
        params.not_after = time::OffsetDateTime::from_unix_timestamp(end).expect("Not after");
        let identity = identity_from_params(params);
        let leaf =
            CertificateDer::from_pem_slice(identity.cert_pem.as_bytes()).expect("Identity DER");
        for role in [IdentityRole::Client, IdentityRole::Server] {
            for (seconds, expected_error) in [
                (start - 1, Some("not yet valid")),
                (start, None),
                (end, None),
                (end + 1, Some("expired")),
            ] {
                let now = UnixTime::since_unix_epoch(Duration::from_secs(
                    u64::try_from(seconds).expect("Positive test timestamp"),
                ));
                let result = validate_identity_leaf(&leaf, role, now);
                match expected_error {
                    Some(message) => assert!(
                        result
                            .expect_err("Invalid time must fail")
                            .to_string()
                            .contains(message)
                    ),
                    None => result.expect("Certificate must be valid at its inclusive boundaries"),
                }
            }
        }
    }

    /// Scenario: identities constrain key usage, EKU, both, or neither.
    /// Guarantees: present restrictions permit TLS signing and the intended authentication role.
    #[test]
    fn local_identity_validation_checks_role_usage() {
        use rcgen::ExtendedKeyUsagePurpose::{Any, ClientAuth, CodeSigning, ServerAuth};
        use rcgen::KeyUsagePurpose::{DigitalSignature, KeyEncipherment};

        for (key_usage, extended_usage, client_ok, server_ok) in [
            (vec![], vec![], true, true),
            (vec![DigitalSignature], vec![], true, true),
            (vec![], vec![ClientAuth, ServerAuth], true, true),
            (vec![DigitalSignature], vec![ClientAuth], true, false),
            (vec![DigitalSignature], vec![ServerAuth], false, true),
            (
                vec![DigitalSignature],
                vec![ClientAuth, ServerAuth],
                true,
                true,
            ),
            (
                vec![KeyEncipherment],
                vec![ClientAuth, ServerAuth],
                false,
                false,
            ),
            (vec![DigitalSignature], vec![CodeSigning], false, false),
            (vec![DigitalSignature], vec![Any], false, false),
        ] {
            let mut params =
                rcgen::CertificateParams::new(Vec::new()).expect("Identity parameters");
            params.key_usages = key_usage;
            params.extended_key_usages = extended_usage;
            let identity = identity_from_params(params);
            let leaf =
                CertificateDer::from_pem_slice(identity.cert_pem.as_bytes()).expect("Identity DER");
            for (role, expected) in [
                (IdentityRole::Client, client_ok),
                (IdentityRole::Server, server_ok),
            ] {
                assert_eq!(
                    validate_identity_leaf(&leaf, role, UnixTime::now()).is_ok(),
                    expected,
                    "{role:?} usage check returned the wrong result"
                );
            }
        }
    }

    /// Scenario: a leaf has malformed/duplicate usage extensions or trailing DER bytes.
    /// Guarantees: a failed usage parse cannot be treated as an unrestricted identity.
    #[test]
    fn local_identity_validation_rejects_malformed_usage() {
        for (oid, content, duplicate) in [
            (vec![2, 5, 29, 15], vec![0x05, 0x00], false),
            (vec![2, 5, 29, 37], vec![0x05, 0x00], false),
            (vec![2, 5, 29, 37], vec![0x30, 0x00], false),
            (vec![2, 5, 29, 15], vec![0x03, 0x02, 0x07, 0x80], true),
            (
                vec![2, 5, 29, 37],
                vec![
                    0x30, 0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01,
                ],
                true,
            ),
            (
                vec![2, 5, 29, 15],
                vec![0x03, 0x02, 0x07, 0x80, 0x00],
                false,
            ),
            (
                vec![2, 5, 29, 37],
                vec![
                    0x30, 0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01, 0x00,
                ],
                false,
            ),
        ] {
            let mut params =
                rcgen::CertificateParams::new(Vec::new()).expect("Identity parameters");
            if duplicate {
                params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
                params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
            }
            params
                .custom_extensions
                .push(rcgen::CustomExtension::from_oid_content(&oid, content));
            let identity = identity_from_params(params);
            let leaf =
                CertificateDer::from_pem_slice(identity.cert_pem.as_bytes()).expect("Identity DER");
            assert!(validate_identity_leaf(&leaf, IdentityRole::Server, UnixTime::now()).is_err());
        }

        // The same usage values without trailing bytes are accepted.
        for (oid, content) in [
            (vec![2, 5, 29, 15], vec![0x03, 0x02, 0x07, 0x80]),
            (
                vec![2, 5, 29, 37],
                vec![
                    0x30, 0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01,
                ],
            ),
        ] {
            let mut params =
                rcgen::CertificateParams::new(Vec::new()).expect("Identity parameters");
            params
                .custom_extensions
                .push(rcgen::CustomExtension::from_oid_content(&oid, content));
            let identity = identity_from_params(params);
            let leaf =
                CertificateDer::from_pem_slice(identity.cert_pem.as_bytes()).expect("Identity DER");
            validate_identity_leaf(&leaf, IdentityRole::Server, UnixTime::now())
                .expect("Complete usage values are accepted");
        }

        let identity = tls_certs::generate_self_signed_cert("localhost", Some("localhost"), false);
        let mut der = CertificateDer::from_pem_slice(identity.cert_pem.as_bytes())
            .expect("Identity DER")
            .to_vec();
        der.push(0);
        assert!(
            validate_identity_leaf(
                &CertificateDer::from(der),
                IdentityRole::Client,
                UnixTime::now()
            )
            .is_err()
        );
    }

    /// Scenario: nonconforming local leaves are supplied inline or through files at startup.
    /// Guarantees: legacy acceptance is preserved unless strict validation is explicitly enabled.
    #[tokio::test]
    async fn local_identity_validation_requires_opt_in_at_startup() {
        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Identity directory");
        let cert_path = directory.path().join("identity.crt");
        let key_path = directory.path().join("identity.key");
        for (case, identity) in invalid_identity_cases() {
            identity.write_to_dir(directory.path(), "identity");
            for mut config in [
                TlsConfig {
                    cert_pem: Some(identity.cert_pem.clone()),
                    key_pem: Some(identity.key_pem.clone()),
                    ..TlsConfig::default()
                },
                TlsConfig {
                    cert_file: Some(cert_path.clone()),
                    key_file: Some(key_path.clone()),
                    ..TlsConfig::default()
                },
            ] {
                for strict in [false, true] {
                    config.strict_identity_validation = strict;
                    let client = TlsClientConfig {
                        config: config.clone(),
                        ..TlsClientConfig::default()
                    };
                    let server = TlsServerConfig {
                        config: config.clone(),
                        ..TlsServerConfig::default()
                    };
                    assert_eq!(
                        load_client_tls_material(Some(&client), "https://localhost:4317")
                            .await
                            .is_err(),
                        strict,
                        "Client {case}, strict={strict}"
                    );
                    let mut http: crate::http::settings::HttpClientSettings =
                        serde_json::from_value(serde_json::json!({})).expect("HTTP settings");
                    http.tls = Some(client);
                    assert_eq!(
                        http.client_builder().await.is_err(),
                        strict,
                        "HTTP client {case}, strict={strict}"
                    );
                    assert_eq!(
                        load_server_tls_config(&server).await.is_err(),
                        strict,
                        "Tonic server {case}, strict={strict}"
                    );
                    assert_eq!(
                        build_reloadable_server_config(&server).await.is_err(),
                        strict,
                        "Rustls server {case}, strict={strict}"
                    );
                }
            }
        }
    }

    async fn assert_identity_handshake(
        client: &TlsClientConfig,
        server: &TlsServerConfig,
        expect_client_identity: bool,
    ) {
        let server = build_reloadable_server_config(server)
            .await
            .expect("Load server identity");
        let (mut client, _) = build_rustls_client_config(Some(client), "https://localhost")
            .await
            .expect("Load client identity")
            .expect("TLS enabled");
        client.alpn_protocols = vec![b"h2".to_vec()];
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
        let acceptor = tokio_rustls::TlsAcceptor::from(server);
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (client, server) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(
                connector.connect(
                    rustls_pki_types::ServerName::try_from("localhost").expect("Server name"),
                    client_io,
                ),
                acceptor.accept(server_io),
            )
        })
        .await
        .expect("TLS handshake completes");
        let mut client = client.expect("Client handshake");
        let mut server = server.expect("Server handshake");
        assert_eq!(
            server.get_ref().1.peer_certificates().is_some(),
            expect_client_identity
        );
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        client.write_all(b"ok").await.expect("Write over TLS");
        let mut received = [0; 2];
        let _ = tokio::time::timeout(Duration::from_secs(30), server.read_exact(&mut received))
            .await
            .expect("TLS application data arrives")
            .expect("Read over TLS");
        assert_eq!(&received, b"ok");
    }

    fn identity_sources(
        directory: &Path,
        name: &str,
        identity: &tls_certs::GeneratedCert,
    ) -> [TlsConfig; 2] {
        identity.write_to_dir(directory, name);
        [
            TlsConfig {
                cert_pem: Some(identity.cert_pem.clone()),
                key_pem: Some(identity.key_pem.clone()),
                ..TlsConfig::default()
            },
            TlsConfig {
                cert_file: Some(directory.join(format!("{name}.crt"))),
                key_file: Some(directory.join(format!("{name}.key"))),
                reload_interval: None,
                ..TlsConfig::default()
            },
        ]
    }

    /// Scenario: a peer does not request the configured expired or wrong-role client identity.
    /// Guarantees: default inline/file settings still connect and transfer data without client auth.
    #[tokio::test]
    async fn local_identity_validation_preserves_unused_client_handshake() {
        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Identity directory");
        let ca = tls_certs::generate_ca("server CA");
        let identity = ca.issue_leaf(
            "localhost",
            Some("localhost"),
            Some(rcgen::ExtendedKeyUsagePurpose::ServerAuth),
        );
        let server = TlsServerConfig {
            config: TlsConfig {
                cert_pem: Some(identity.cert_pem),
                key_pem: Some(identity.key_pem),
                ..TlsConfig::default()
            },
            include_system_ca_certs_pool: Some(false),
            ..TlsServerConfig::default()
        };
        for (case, identity) in invalid_identity_cases() {
            if !matches!(case, "expired" | "wrong-extended-key-usage") {
                continue;
            }
            for config in identity_sources(directory.path(), "client", &identity) {
                let client = TlsClientConfig {
                    config,
                    ca_pem: Some(ca.cert_pem.clone()),
                    include_system_ca_certs_pool: Some(false),
                    ..TlsClientConfig::default()
                };
                assert_identity_handshake(&client, &server, false).await;
            }
        }
    }

    /// Scenario: matching mTLS identities restrict KU to keyEncipherment, or opt in with signing KU.
    /// Guarantees: default inline/file mTLS remains compatible; conforming strict identities work.
    #[tokio::test]
    async fn local_identity_validation_preserves_key_usage_handshake() {
        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Identity directory");
        let mut ca_params = rcgen::CertificateParams::new(Vec::new()).expect("CA parameters");
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
        let ca_key = rcgen::KeyPair::generate().expect("CA key");
        let ca = ca_params.self_signed(&ca_key).expect("CA certificate");
        let issuer = rcgen::Issuer::new(ca_params, ca_key);
        for (usage, strict) in [
            (rcgen::KeyUsagePurpose::KeyEncipherment, false),
            (rcgen::KeyUsagePurpose::DigitalSignature, true),
        ] {
            let mut params =
                rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("Identity SAN");
            params.key_usages = vec![usage];
            params.extended_key_usages = vec![
                rcgen::ExtendedKeyUsagePurpose::ClientAuth,
                rcgen::ExtendedKeyUsagePurpose::ServerAuth,
            ];
            let key = rcgen::KeyPair::generate().expect("Identity key");
            let cert = params.signed_by(&key, &issuer).expect("Signed identity");
            let identity = tls_certs::GeneratedCert {
                cert_pem: cert.pem(),
                key_pem: key.serialize_pem(),
            };
            for mut config in identity_sources(directory.path(), "identity", &identity) {
                config.strict_identity_validation = strict;
                let server = TlsServerConfig {
                    config: config.clone(),
                    client_ca_pem: Some(ca.pem()),
                    include_system_ca_certs_pool: Some(false),
                    ..TlsServerConfig::default()
                };
                let client = TlsClientConfig {
                    config,
                    ca_pem: Some(ca.pem()),
                    include_system_ca_certs_pool: Some(false),
                    ..TlsClientConfig::default()
                };
                assert_identity_handshake(&client, &server, true).await;
            }
        }
    }

    /// Scenario: matching replacements have invalid dates or usage, then a valid pair is supplied.
    /// Guarantees: rejected candidates retain the identity/mtimes and retry without another file change.
    #[tokio::test]
    async fn local_identity_validation_retains_server_identity_and_recovers() {
        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Identity directory");
        let accepted = tls_certs::generate_self_signed_cert("localhost", Some("localhost"), false);
        accepted.write_to_dir(directory.path(), "identity");
        let cert_path = directory.path().join("identity.crt");
        let key_path = directory.path().join("identity.key");
        let accepted_mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        set_pair_mtime(&cert_path, &key_path, accepted_mtime);
        let resolver = LazyReloadableCertResolver::new(
            cert_path.clone(),
            key_path.clone(),
            Some(Duration::ZERO),
            true,
        )
        .expect("Load valid identity");
        let accepted = resolver.current_cert_key();
        for (index, (case, identity)) in invalid_identity_cases().into_iter().enumerate() {
            identity.write_to_dir(directory.path(), "identity");
            set_pair_mtime(
                &cert_path,
                &key_path,
                accepted_mtime + Duration::from_secs(index as u64 + 1),
            );
            for _ in 0..2 {
                let _ = resolver.check_and_reload_if_interval_expired();
                assert!(
                    resolver.is_reloading.load(Ordering::Acquire),
                    "Candidate {case} was not retried"
                );
                wait_for_certificate_reload(&resolver).await;
                assert!(
                    Arc::ptr_eq(&accepted, &resolver.current_cert_key()),
                    "Activated {case}"
                );
                assert_eq!(*resolver.mtimes.lock(), (accepted_mtime, accepted_mtime));
            }
        }
        let replacement =
            tls_certs::generate_self_signed_cert("replacement", Some("replacement"), false);
        replacement.write_to_dir(directory.path(), "identity");
        set_pair_mtime(
            &cert_path,
            &key_path,
            accepted_mtime + Duration::from_secs(10),
        );
        let _ = resolver.check_and_reload_if_interval_expired();
        wait_for_certificate_reload(&resolver).await;
        assert_ne!(accepted.cert, resolver.current_cert_key().cert);
    }

    /// Scenario: a default-policy server rotates to matching certificates with invalid dates/usage.
    /// Guarantees: reload does not silently opt existing deployments into strict local validation.
    #[tokio::test]
    async fn local_identity_validation_default_preserves_server_reload() {
        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Identity directory");
        let initial = tls_certs::generate_self_signed_cert("localhost", Some("localhost"), false);
        initial.write_to_dir(directory.path(), "identity");
        let cert_path = directory.path().join("identity.crt");
        let key_path = directory.path().join("identity.key");
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        set_pair_mtime(&cert_path, &key_path, modified);
        let resolver = LazyReloadableCertResolver::new(
            cert_path.clone(),
            key_path.clone(),
            Some(Duration::ZERO),
            false,
        )
        .expect("Load initial identity");
        for (index, (case, identity)) in invalid_identity_cases().into_iter().enumerate() {
            identity.write_to_dir(directory.path(), "identity");
            let modified = modified + Duration::from_secs(index as u64 + 1);
            set_pair_mtime(&cert_path, &key_path, modified);
            let _ = resolver.check_and_reload_if_interval_expired();
            wait_for_certificate_reload(&resolver).await;
            assert_eq!(
                resolver.current_cert_key().cert[0],
                CertificateDer::from_pem_slice(identity.cert_pem.as_bytes())
                    .expect("Candidate DER"),
                "Default policy did not activate {case}"
            );
            assert_eq!(*resolver.mtimes.lock(), (modified, modified));
        }
    }

    /// Scenario: a currently valid leaf is bundled with an expired certificate.
    /// Guarantees: local leaf checks do not silently introduce a new chain/trust date policy.
    #[test]
    fn local_identity_validation_checks_only_the_leaf() {
        crate::crypto::ensure_crypto_provider();
        let leaf = tls_certs::generate_self_signed_cert("localhost", Some("localhost"), false);
        let expired = invalid_identity_cases().remove(0).1;
        let chain = format!("{}{}", leaf.cert_pem, expired.cert_pem);
        validate_client_keys_match(chain.as_bytes(), leaf.key_pem.as_bytes(), true)
            .expect("Client chain date policy must remain unchanged");
        let _certified_key = parse_certified_key(
            chain.as_bytes(),
            leaf.key_pem.as_bytes(),
            Path::new("identity.crt"),
            true,
            IdentityLoad::Startup,
        )
        .expect("Server chain date policy must remain unchanged");
    }

    /// Scenario: a file-backed server loads matching and mismatched X.509 v1 identities.
    /// Guarantees: default mode keeps matching legacy identities, starts with a mismatched
    /// pair as before, and rejects a mismatched reload; strict mode rejects legacy identities.
    #[test]
    fn legacy_x509_identity_match_follows_strict_policy() {
        crate::crypto::ensure_crypto_provider();
        let legacy = tls_certs::generate_self_signed_x509_v1_cert("localhost");
        let der = CertificateDer::from_pem_slice(legacy.cert_pem.as_bytes()).expect("Legacy DER");
        let (_, parsed) = X509Certificate::from_der(der.as_ref()).expect("Parse legacy DER");
        assert_eq!(parsed.version(), X509Version::V1);
        assert!(matches!(
            webpki::EndEntityCert::try_from(&der),
            Err(webpki::Error::UnsupportedCertVersion)
        ));

        let path = Path::new("identity.crt");
        for load in [IdentityLoad::Startup, IdentityLoad::Reload] {
            let _certified_key = parse_certified_key(
                legacy.cert_pem.as_bytes(),
                legacy.key_pem.as_bytes(),
                path,
                false,
                load,
            )
            .expect("Default policy must keep a matching legacy server identity");
        }
        let other = tls_certs::generate_self_signed_x509_v1_cert("other");
        let _certified_key = parse_certified_key(
            legacy.cert_pem.as_bytes(),
            other.key_pem.as_bytes(),
            path,
            false,
            IdentityLoad::Startup,
        )
        .expect("Default startup must keep accepting a mismatched pair");
        let error = parse_certified_key(
            legacy.cert_pem.as_bytes(),
            other.key_pem.as_bytes(),
            path,
            false,
            IdentityLoad::Reload,
        )
        .expect_err("A mismatched legacy server reload must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

        let strict_errors = [
            parse_certified_key(
                legacy.cert_pem.as_bytes(),
                legacy.key_pem.as_bytes(),
                path,
                true,
                IdentityLoad::Startup,
            )
            .err(),
            validate_client_keys_match(legacy.cert_pem.as_bytes(), legacy.key_pem.as_bytes(), true)
                .err(),
        ];
        for error in strict_errors {
            let error = error.expect("Strict policy must reject a legacy identity");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("X.509 v3"), "{error}");
        }
    }

    /// Scenario: a default-policy server rotates to a legacy X.509 v1 identity, then to a
    /// legacy certificate with the wrong key; a strict resolver starts with the legacy pair.
    /// Guarantees: matching legacy rotation activates, mismatched rotation keeps the prior
    /// identity, and strict startup rejects the legacy identity.
    #[tokio::test]
    async fn legacy_x509_server_identity_reload_follows_strict_policy() {
        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Identity directory");
        let initial = tls_certs::generate_self_signed_cert("localhost", Some("localhost"), false);
        initial.write_to_dir(directory.path(), "identity");
        let cert_path = directory.path().join("identity.crt");
        let key_path = directory.path().join("identity.key");
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        set_pair_mtime(&cert_path, &key_path, modified);
        let resolver = LazyReloadableCertResolver::new(
            cert_path.clone(),
            key_path.clone(),
            Some(Duration::ZERO),
            false,
        )
        .expect("Load initial identity");

        let legacy = tls_certs::generate_self_signed_x509_v1_cert("localhost");
        legacy.write_to_dir(directory.path(), "identity");
        let accepted_mtime = modified + Duration::from_secs(1);
        set_pair_mtime(&cert_path, &key_path, accepted_mtime);
        let _ = resolver.check_and_reload_if_interval_expired();
        wait_for_certificate_reload(&resolver).await;
        let accepted = resolver.current_cert_key();
        assert_eq!(
            accepted.cert[0],
            CertificateDer::from_pem_slice(legacy.cert_pem.as_bytes()).expect("Legacy DER")
        );

        let mismatched = tls_certs::GeneratedCert {
            cert_pem: tls_certs::generate_self_signed_x509_v1_cert("other").cert_pem,
            key_pem: legacy.key_pem.clone(),
        };
        mismatched.write_to_dir(directory.path(), "identity");
        set_pair_mtime(
            &cert_path,
            &key_path,
            accepted_mtime + Duration::from_secs(1),
        );
        let _ = resolver.check_and_reload_if_interval_expired();
        wait_for_certificate_reload(&resolver).await;
        assert!(Arc::ptr_eq(&accepted, &resolver.current_cert_key()));
        assert_eq!(*resolver.mtimes.lock(), (accepted_mtime, accepted_mtime));

        legacy.write_to_dir(directory.path(), "identity");
        assert!(
            LazyReloadableCertResolver::new(cert_path, key_path, Some(Duration::ZERO), true)
                .is_err()
        );
    }

    #[derive(Debug)]
    struct LegacyServerIdentityVerifier(rustls::crypto::WebPkiSupportedAlgorithms);

    impl rustls::client::danger::ServerCertVerifier for LegacyServerIdentityVerifier {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &rustls_pki_types::ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, RustlsError> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, RustlsError> {
            Err(RustlsError::General(
                "test client offers only TLS 1.3".into(),
            ))
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, RustlsError> {
            let (_, certificate) = X509Certificate::from_der(cert.as_ref())
                .map_err(|error| RustlsError::General(error.to_string()))?;
            let spki = SubjectPublicKeyInfoDer::from(certificate.tbs_certificate.subject_pki.raw);
            rustls::crypto::verify_tls13_signature_with_raw_key(message, &spki, dss, &self.0)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.supported_schemes()
        }
    }

    /// Scenario: a default-policy file-backed server presents an X.509 v1 identity to a
    /// peer that accepts legacy certificates and verifies the handshake signature.
    /// Guarantees: the legacy server identity still completes a TLS handshake and carries data.
    #[tokio::test]
    async fn legacy_x509_server_identity_preserves_default_handshake() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Identity directory");
        let legacy = tls_certs::generate_self_signed_x509_v1_cert("localhost");
        legacy.write_to_dir(directory.path(), "identity");
        let server = build_reloadable_server_config(&TlsServerConfig {
            config: TlsConfig {
                cert_file: Some(directory.path().join("identity.crt")),
                key_file: Some(directory.path().join("identity.key")),
                reload_interval: None,
                ..TlsConfig::default()
            },
            include_system_ca_certs_pool: Some(false),
            ..TlsServerConfig::default()
        })
        .await
        .expect("Default policy must load a legacy server identity");

        let provider = rustls::crypto::CryptoProvider::get_default()
            .expect("crypto provider must be installed");
        let client =
            rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(LegacyServerIdentityVerifier(
                    provider.signature_verification_algorithms,
                )))
                .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
        let acceptor = tokio_rustls::TlsAcceptor::from(server);
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (client, server) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(
                connector.connect(
                    rustls_pki_types::ServerName::try_from("localhost").expect("Server name"),
                    client_io,
                ),
                acceptor.accept(server_io),
            )
        })
        .await
        .expect("TLS handshake completes");
        let mut client = client.expect("Client handshake");
        let mut server = server.expect("Server handshake");
        assert_eq!(
            client
                .get_ref()
                .1
                .peer_certificates()
                .expect("Server certificate")[0],
            CertificateDer::from_pem_slice(legacy.cert_pem.as_bytes()).expect("Legacy DER")
        );
        client.write_all(b"ok").await.expect("Write over TLS");
        let mut received = [0; 2];
        let _ = tokio::time::timeout(Duration::from_secs(30), server.read_exact(&mut received))
            .await
            .expect("TLS application data arrives")
            .expect("Read over TLS");
        assert_eq!(&received, b"ok");
    }

    /// Scenario: replace a valid server identity within the same timestamp second.
    /// Guarantees: the resolver observes subsecond changes and installs the new pair.
    #[tokio::test]
    async fn test_lazy_reload_resolver() {
        crate::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();
        let cert_path = path.join("server.crt");
        let key_path = path.join("server.key");

        // 1. Generate initial cert
        generate_cert(path, "cert1", "localhost");
        let _ = fs::copy(path.join("cert1.crt"), &cert_path).expect("Copy cert1.crt");
        let _ = fs::copy(path.join("cert1.key"), &key_path).expect("Copy cert1.key");
        let timestamp_second = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        set_pair_mtime(
            &cert_path,
            &key_path,
            timestamp_second + Duration::from_millis(100),
        );

        let resolver = LazyReloadableCertResolver::new(
            cert_path.clone(),
            key_path.clone(),
            Some(Duration::ZERO),
            false,
        )
        .expect("Failed to create resolver");

        let initial_cert = resolver.current_cert_key();
        assert!(!initial_cert.cert.is_empty());

        generate_cert(path, "cert2", "otherhost");
        let _ = fs::copy(path.join("cert2.crt"), &cert_path).expect("Copy cert2.crt");
        let _ = fs::copy(path.join("cert2.key"), &key_path).expect("Copy cert2.key");
        set_pair_mtime(
            &cert_path,
            &key_path,
            timestamp_second + Duration::from_millis(900),
        );

        let reloaded = resolver.check_and_reload_if_interval_expired();
        assert!(!reloaded, "Async reload returns false immediately");
        wait_for_certificate_reload(&resolver).await;
        assert_ne!(initial_cert.cert, resolver.current_cert_key().cert);

        let reloaded_again = resolver.check_and_reload_if_interval_expired();
        assert!(!reloaded_again, "Async reload returns false immediately");
        assert!(
            !resolver.is_reloading.load(Ordering::Acquire),
            "Unchanged files should not start another reload"
        );
    }

    /// Scenario: start a file-backed server with a certificate and unrelated key.
    /// Guarantees: default mode starts as before strict validation existed, while strict
    /// mode rejects the mismatched identity before serving it.
    #[test]
    fn test_lazy_reload_resolver_initial_mismatch_follows_strict_policy() {
        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Create TLS fixture directory");
        let certificate = tls_certs::generate_self_signed_cert("server-a", Some("server-a"), false);
        let other = tls_certs::generate_self_signed_cert("server-b", Some("server-b"), false);
        let cert_path = directory.path().join("server.crt");
        let key_path = directory.path().join("server.key");
        fs::write(&cert_path, certificate.cert_pem).expect("Write server certificate");
        fs::write(&key_path, other.key_pem).expect("Write unrelated private key");

        let _resolver =
            LazyReloadableCertResolver::new(cert_path.clone(), key_path.clone(), None, false)
                .expect("Default startup must keep accepting a mismatched pair");
        let error = LazyReloadableCertResolver::new(cert_path, key_path, None, true)
            .expect_err("Strict startup must reject a mismatched pair");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(
            error
                .to_string()
                .contains("server certificate and private key do not match")
        );
    }

    /// Scenario: inline and file-backed server identities pair a certificate with an unrelated key.
    /// Guarantees: strict mode rejects the pair on both the tonic and rustls server paths, even
    /// when rustls itself would not compare the keys; default tonic loading is unchanged.
    #[tokio::test]
    async fn strict_server_identity_rejects_mismatched_pair_on_every_path() {
        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Create TLS fixture directory");
        let certificate = tls_certs::generate_self_signed_cert("server-c", Some("server-c"), false);
        let other = tls_certs::generate_self_signed_cert("server-d", Some("server-d"), false);
        let cert_path = directory.path().join("server.crt");
        let key_path = directory.path().join("server.key");
        fs::write(&cert_path, &certificate.cert_pem).expect("Write server certificate");
        fs::write(&key_path, &other.key_pem).expect("Write unrelated private key");
        let inline = TlsConfig {
            cert_pem: Some(certificate.cert_pem.clone()),
            key_pem: Some(other.key_pem.clone()),
            ..TlsConfig::default()
        };
        let files = TlsConfig {
            cert_file: Some(cert_path),
            key_file: Some(key_path),
            ..TlsConfig::default()
        };

        for config in [inline.clone(), files] {
            let server = TlsServerConfig {
                config: TlsConfig {
                    strict_identity_validation: true,
                    ..config
                },
                ..TlsServerConfig::default()
            };
            for (path, result) in [
                ("tonic", load_server_tls_config(&server).await.err()),
                (
                    "rustls",
                    build_reloadable_server_config(&server).await.err(),
                ),
            ] {
                let error = result.expect("Strict mode must reject a mismatched pair");
                assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{path}: {error}");
            }
        }

        let server = TlsServerConfig {
            config: inline,
            ..TlsServerConfig::default()
        };
        assert!(load_server_tls_config(&server).await.is_ok());
    }

    /// Scenario: a server starts from a projected Secret that later changes generation.
    /// Guarantees: startup reads one generation and records its file times, and the next
    /// reload activates the replacement generation.
    #[cfg(unix)]
    #[tokio::test]
    async fn lazy_reload_resolver_pins_projected_generation_at_startup() {
        use std::os::unix::fs::symlink;

        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Create projected Secret directory");
        let root = directory.path();
        let first = root.join("..first");
        let second = root.join("..second");
        for generation in [&first, &second] {
            fs::create_dir_all(generation.join("identity")).expect("Create Secret generation");
            let identity =
                tls_certs::generate_self_signed_cert("localhost", Some("localhost"), false);
            identity.write_to_dir(&generation.join("identity"), "server");
        }
        let modified = SystemTime::now() + Duration::from_secs(60);
        set_pair_mtime(
            &second.join("identity/server.crt"),
            &second.join("identity/server.key"),
            modified,
        );
        symlink("..first", root.join("..data")).expect("Publish first generation");
        symlink("..data/identity", root.join("identity")).expect("Project identity directory");

        let resolver = LazyReloadableCertResolver::new_pinned(
            root.join("identity/server.crt"),
            root.join("identity/server.key"),
            Some(Duration::ZERO),
            true,
        )
        .await
        .expect("Load projected server identity");
        let first_cert = first.join("identity/server.crt");
        let first_key = first.join("identity/server.key");
        let original =
            load_certified_key_sync(&first_cert, &first_key, false).expect("Read first generation");
        assert_eq!(resolver.current_cert_key().cert, original.cert);
        assert_eq!(
            *resolver.mtimes.lock(),
            (
                get_mtime(&first_cert).expect("First certificate time"),
                get_mtime(&first_key).expect("First key time")
            )
        );

        symlink("..second", root.join("..data_tmp")).expect("Prepare replacement generation");
        fs::rename(root.join("..data_tmp"), root.join("..data"))
            .expect("Swap projected generation");
        let _ = resolver.check_and_reload_if_interval_expired();
        wait_for_certificate_reload(&resolver).await;
        let replacement = load_certified_key_sync(
            &second.join("identity/server.crt"),
            &second.join("identity/server.key"),
            false,
        )
        .expect("Read second generation");
        assert_eq!(resolver.current_cert_key().cert, replacement.cert);
        assert_eq!(*resolver.mtimes.lock(), (modified, modified));
    }

    /// Scenario: the projected Secret changes again after a reload is scheduled but before
    /// the reload reads it.
    /// Guarantees: the resolver records the file times of the generation it installed.
    #[cfg(unix)]
    #[tokio::test]
    async fn lazy_reload_records_times_of_the_generation_it_reads() {
        use std::os::unix::fs::symlink;

        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Create projected Secret directory");
        let root = directory.path();
        let generations = ["..first", "..second", "..third"].map(|name| root.join(name));
        for (index, generation) in generations.iter().enumerate() {
            let identity_dir = generation.join("identity");
            fs::create_dir_all(&identity_dir).expect("Create Secret generation");
            tls_certs::generate_self_signed_cert("localhost", Some("localhost"), false)
                .write_to_dir(&identity_dir, "server");
            let modified = SystemTime::now() + Duration::from_secs(60 * (index as u64 + 1));
            set_pair_mtime(
                &identity_dir.join("server.crt"),
                &identity_dir.join("server.key"),
                modified,
            );
        }
        symlink("..first", root.join("..data")).expect("Publish first generation");
        symlink("..data/identity", root.join("identity")).expect("Project identity directory");
        let resolver = LazyReloadableCertResolver::new_pinned(
            root.join("identity/server.crt"),
            root.join("identity/server.key"),
            Some(Duration::ZERO),
            false,
        )
        .await
        .expect("Load projected server identity");

        replace_projected_generation(root, "..second");
        // The test runtime is single-threaded, so the reload task runs only once the test yields.
        let _ = resolver.check_and_reload_if_interval_expired();
        replace_projected_generation(root, "..third");
        wait_for_certificate_reload(&resolver).await;

        let third_cert = generations[2].join("identity/server.crt");
        let third_key = generations[2].join("identity/server.key");
        let third =
            load_certified_key_sync(&third_cert, &third_key, false).expect("Read third generation");
        assert_eq!(resolver.current_cert_key().cert, third.cert);
        assert_eq!(
            *resolver.mtimes.lock(),
            (
                get_mtime(&third_cert).expect("Third certificate time"),
                get_mtime(&third_key).expect("Third key time")
            )
        );
    }

    /// Scenario: replace a server key before its matching certificate, then correct it.
    /// Guarantees: a failed reload retains the accepted pair and later recovers.
    #[tokio::test]
    async fn test_lazy_reload_resolver_retains_mismatched_update() {
        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Create TLS fixture directory");
        let certificate = tls_certs::generate_self_signed_cert("server-a", Some("server-a"), false);
        let replacement = tls_certs::generate_self_signed_cert("server-b", Some("server-b"), false);
        let cert_path = directory.path().join("server.crt");
        let key_path = directory.path().join("server.key");
        certificate.write_to_dir(directory.path(), "server");
        let timestamp_second = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        set_pair_mtime(
            &cert_path,
            &key_path,
            timestamp_second + Duration::from_millis(100),
        );
        let resolver = LazyReloadableCertResolver::new(
            cert_path.clone(),
            key_path.clone(),
            Some(Duration::ZERO),
            false,
        )
        .expect("Load initial matching server pair");
        let accepted = resolver.current_cert_key();

        fs::write(&key_path, &replacement.key_pem).expect("Write replacement key first");
        set_pair_mtime(
            &cert_path,
            &key_path,
            timestamp_second + Duration::from_secs(1),
        );
        let _ = resolver.check_and_reload_if_interval_expired();
        wait_for_certificate_reload(&resolver).await;
        assert!(
            Arc::ptr_eq(&accepted, &resolver.current_cert_key()),
            "Mismatched candidate must not replace the accepted identity"
        );

        fs::write(&cert_path, &replacement.cert_pem).expect("Complete replacement pair");
        set_pair_mtime(
            &cert_path,
            &key_path,
            timestamp_second + Duration::from_secs(2),
        );
        let _ = resolver.check_and_reload_if_interval_expired();
        wait_for_certificate_reload(&resolver).await;
        assert_ne!(accepted.cert, resolver.current_cert_key().cert);
    }

    /// Scenario: a projected Secret changes generation after server paths are captured.
    /// Guarantees: a capture keeps one identity generation and the next reload uses the new one.
    #[cfg(unix)]
    #[tokio::test]
    async fn server_identity_paths_pin_projected_generation_across_swap() {
        use std::os::unix::fs::symlink;

        crate::crypto::ensure_crypto_provider();
        let directory = TempDir::new().expect("Create projected Secret directory");
        let root = directory.path();
        let first = root.join("..first");
        let second = root.join("..second");
        for generation in [&first, &second] {
            fs::create_dir_all(generation.join("identity")).expect("Create Secret generation");
            let identity =
                tls_certs::generate_self_signed_cert("localhost", Some("localhost"), false);
            identity.write_to_dir(&generation.join("identity"), "server");
        }
        symlink("..first", root.join("..data")).expect("Publish first generation");
        symlink("..data/identity", root.join("identity")).expect("Project identity directory");
        let cert_path = root.join("identity/server.crt");
        let key_path = root.join("identity/server.key");
        let (captured_cert, captured_key) = resolve_server_identity_paths(&cert_path, &key_path)
            .await
            .expect("Capture server identity paths");

        symlink("..second", root.join("..data_tmp")).expect("Prepare replacement generation");
        fs::rename(root.join("..data_tmp"), root.join("..data"))
            .expect("Swap projected generation");
        let cert_pem = read_file_with_limit_async(&captured_cert)
            .await
            .expect("Read captured certificate");
        let key_pem = read_file_with_limit_async(&captured_key)
            .await
            .expect("Read captured key");
        let captured = parse_certified_key(
            &cert_pem,
            &key_pem,
            &captured_cert,
            false,
            IdentityLoad::Reload,
        )
        .expect("Captured identity remains coherent");
        let original = load_certified_key_sync(
            &first.join("identity/server.crt"),
            &first.join("identity/server.key"),
            false,
        )
        .expect("Read original identity");
        assert_eq!(captured.cert, original.cert);
        let (replacement, _) =
            load_certified_key_async(&cert_path, &key_path, false, IdentityLoad::Reload)
                .await
                .expect("Read replacement identity");
        assert_ne!(replacement.cert, captured.cert);
    }

    /// Scenario: a bare relative TLS path whose projected-volume root is the empty path.
    /// Guarantees: the empty root resolves to the current directory instead of failing.
    #[tokio::test]
    async fn empty_projected_volume_root_resolves_to_current_directory() {
        let canonical = canonicalize_volume_root(Path::new(""))
            .await
            .expect("Canonicalize empty volume root");

        assert_eq!(
            canonical,
            fs::canonicalize(".").expect("Canonicalize current directory")
        );
    }

    /// Scenario: certificate and key paths reach one volume through different root spellings.
    /// Guarantees: a swap between path resolutions cannot mix projected generations.
    #[cfg(unix)]
    #[tokio::test]
    async fn projected_identity_paths_share_generation_across_root_aliases() {
        use std::os::unix::fs::symlink;

        let directory = TempDir::new().expect("Create projected Secret directory");
        // Pinned paths are canonical; temp dirs can sit behind symlinks (macOS `/var`).
        let base = fs::canonicalize(directory.path()).expect("Canonicalize temp directory");
        let root = base.join("volume");
        let alias = base.join("volume-alias");
        fs::create_dir_all(&root).expect("Create projected volume root");
        let first = root.join("..first");
        let second = root.join("..second");
        for generation in [&first, &second] {
            fs::create_dir_all(generation.join("identity")).expect("Create Secret generation");
        }
        symlink("..first", root.join("..data")).expect("Publish first generation");
        symlink("..data/identity", root.join("identity")).expect("Project identity directory");
        symlink(&root, &alias).expect("Create root alias");

        let mut projected_generations = Vec::new();
        let captured_cert = pin_projected_path(
            &root.join("identity/server.crt"),
            &mut projected_generations,
        )
        .await
        .expect("Capture certificate generation");

        replace_projected_generation(&root, "..second");

        let captured_key = pin_projected_path(
            &alias.join("identity/server.key"),
            &mut projected_generations,
        )
        .await
        .expect("Capture key generation through alias");

        assert_eq!(captured_cert, first.join("identity/server.crt"));
        assert_eq!(captured_key, first.join("identity/server.key"));
        assert_eq!(projected_generations.len(), 1);
    }

    /// Scenario: Kubernetes on Windows removes `..data` while publishing a new generation.
    /// Guarantees: a later path in an already captured volume keeps the captured generation,
    /// and paths outside that volume are left unchanged.
    #[cfg(unix)]
    #[tokio::test]
    async fn projected_path_reuses_captured_generation_while_data_link_is_missing() {
        use std::os::unix::fs::symlink;

        let directory = TempDir::new().expect("Create projected Secret directory");
        let base = fs::canonicalize(directory.path()).expect("Canonicalize temp directory");
        let root = base.join("volume");
        let first = root.join("..first");
        fs::create_dir_all(first.join("identity")).expect("Create Secret generation");
        symlink("..first", root.join("..data")).expect("Publish first generation");
        symlink("..data/identity", root.join("identity")).expect("Project identity directory");

        let mut projected_generations = Vec::new();
        let captured_cert = pin_projected_path(
            &root.join("identity/server.crt"),
            &mut projected_generations,
        )
        .await
        .expect("Capture certificate generation");

        fs::remove_file(root.join("..data")).expect("Remove generation link as on Windows");

        let captured_key = pin_projected_path(
            &root.join("identity/server.key"),
            &mut projected_generations,
        )
        .await
        .expect("Capture key generation without ..data");
        let unrelated = base.join("other/server.key");
        let unrelated_path = pin_projected_path(&unrelated, &mut projected_generations)
            .await
            .expect("Resolve path outside the projected volume");

        assert_eq!(captured_cert, first.join("identity/server.crt"));
        assert_eq!(captured_key, first.join("identity/server.key"));
        assert_eq!(unrelated_path, unrelated);
    }

    /// Scenario: Kubernetes removes a generation after startup reads its certificate.
    /// Guarantees: startup retries with replacement bytes and records their modification times.
    #[cfg(unix)]
    #[tokio::test]
    async fn startup_retries_cleanup_race_with_fresh_generation_and_mtimes() {
        use std::os::unix::fs::symlink;

        let directory = TempDir::new().expect("Create projected Secret directory");
        // Pinned paths are canonical; temp dirs can sit behind symlinks (macOS `/var`).
        let root = &fs::canonicalize(directory.path()).expect("Canonicalize temp directory");
        let first = root.join("..first");
        let second = root.join("..second");
        for generation in [&first, &second] {
            fs::create_dir_all(generation.join("identity")).expect("Create Secret generation");
            let identity =
                tls_certs::generate_self_signed_cert("localhost", Some("localhost"), false);
            identity.write_to_dir(&generation.join("identity"), "server");
        }
        let modified = SystemTime::now() + Duration::from_secs(60);
        let second_cert = second.join("identity/server.crt");
        let second_key = second.join("identity/server.key");
        set_pair_mtime(&second_cert, &second_key, modified);
        symlink("..first", root.join("..data")).expect("Publish first generation");
        symlink("..data/identity", root.join("identity")).expect("Project identity directory");

        let mut swapped = false;
        let (captured_cert, mtimes, cert_pem, key_pem) =
            read_pinned_server_identity_with_after_certificate_read(
                &root.join("identity/server.crt"),
                &root.join("identity/server.key"),
                || {
                    if !swapped {
                        replace_projected_generation(root, "..second");
                        fs::remove_dir_all(&first).expect("Remove old Secret generation");
                        swapped = true;
                    }
                },
            )
            .await
            .expect("Retry startup with the replacement generation");

        assert!(swapped, "The first captured generation should be removed");
        assert_eq!(captured_cert, second_cert);
        assert_eq!(mtimes, (modified, modified));
        assert_eq!(
            cert_pem,
            fs::read(&second_cert).expect("Read replacement certificate")
        );
        assert_eq!(
            key_pem,
            fs::read(&second_key).expect("Read replacement key")
        );
    }

    /// Scenario: Kubernetes removes each generation after startup reads its certificate.
    /// Guarantees: startup stops after three attempts and returns the final missing-file error.
    #[cfg(unix)]
    #[tokio::test]
    async fn startup_cleanup_race_stops_after_three_attempts() {
        use std::os::unix::fs::symlink;

        let directory = TempDir::new().expect("Create projected Secret directory");
        let root = directory.path();
        let generation_names = ["..first", "..second", "..third", "..fourth"];
        for name in generation_names {
            let identity = root.join(name).join("identity");
            fs::create_dir_all(&identity).expect("Create Secret generation");
            fs::write(identity.join("server.crt"), b"certificate").expect("Write certificate");
            fs::write(identity.join("server.key"), b"private key").expect("Write private key");
        }
        symlink(generation_names[0], root.join("..data")).expect("Publish first generation");
        symlink("..data/identity", root.join("identity")).expect("Project identity directory");

        let mut attempts = 0;
        let error = read_pinned_server_identity_with_after_certificate_read(
            &root.join("identity/server.crt"),
            &root.join("identity/server.key"),
            || {
                let captured_generation = generation_names[attempts];
                attempts += 1;
                replace_projected_generation(root, generation_names[attempts]);
                fs::remove_dir_all(root.join(captured_generation))
                    .expect("Remove captured Secret generation");
            },
        )
        .await
        .expect_err("Exhausted startup retries should return an error");

        assert_eq!(attempts, 3);
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(
            fs::read_link(root.join("..data")).expect("Read current Secret generation"),
            PathBuf::from("..fourth")
        );
    }

    #[tokio::test]
    async fn test_load_server_tls_config_missing_key() {
        let config = TlsServerConfig {
            config: TlsConfig {
                cert_pem: Some("fake cert".to_string()),
                key_pem: None,
                cert_file: None,
                key_file: None,
                strict_identity_validation: false,
                reload_interval: None,
            },
            client_ca_file: None,
            client_ca_pem: None,
            include_system_ca_certs_pool: None,
            watch_client_ca: false,
            handshake_timeout: None,
        };

        let result = load_server_tls_config(&config).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("TLS configuration error"));
    }

    #[tokio::test]
    async fn test_load_server_tls_config_missing_cert() {
        let config = TlsServerConfig {
            config: TlsConfig {
                cert_pem: None,
                key_pem: Some("fake key".to_string()),
                cert_file: None,
                key_file: None,
                strict_identity_validation: false,
                reload_interval: None,
            },
            client_ca_file: None,
            client_ca_pem: None,
            include_system_ca_certs_pool: None,
            watch_client_ca: false,
            handshake_timeout: None,
        };

        let result = load_server_tls_config(&config).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_load_server_tls_config_success_pem() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();
        generate_cert(path, "server", "localhost");

        let cert_pem = fs::read_to_string(path.join("server.crt")).expect("Failed to read cert");
        let key_pem = fs::read_to_string(path.join("server.key")).expect("Failed to read key");

        let config = TlsServerConfig {
            config: TlsConfig {
                cert_pem: Some(cert_pem),
                key_pem: Some(key_pem),
                cert_file: None,
                key_file: None,
                strict_identity_validation: false,
                reload_interval: None,
            },
            client_ca_file: None,
            client_ca_pem: None,
            include_system_ca_certs_pool: None,
            watch_client_ca: false,
            handshake_timeout: None,
        };

        let result = load_server_tls_config(&config).await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_load_server_tls_config_success_file() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();
        generate_cert(path, "server", "localhost");

        let cert_path = path.join("server.crt");
        let key_path = path.join("server.key");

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

        let result = load_server_tls_config(&config).await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_reloadable_client_ca_verifier_file_watch() {
        crate::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();
        let ca_path = path.join("ca.crt");

        // 1. Generate initial CA cert
        generate_cert(path, "ca1", "TestCA1");
        let _ = fs::copy(path.join("ca1.crt"), &ca_path).expect("Copy ca1.crt");

        // 2. Create verifier with file watching
        let verifier = ReloadableClientCaVerifier::new_with_file_watch(ca_path.clone(), false)
            .expect("Failed to create verifier");

        // Verify it was created successfully
        assert!(verifier.client_auth_mandatory());

        // 3. Wait a bit for the watcher to be set up
        tokio::time::sleep(Duration::from_millis(100)).await;

        // 4. Update CA file (ensure file system detects change)
        tokio::time::sleep(Duration::from_millis(1100)).await; // Ensure mtime changes

        generate_cert(path, "ca2", "TestCA2");
        let _ = fs::copy(path.join("ca2.crt"), &ca_path).expect("Copy ca2.crt");

        // 5. Wait for file watcher to trigger reload
        tokio::time::sleep(Duration::from_millis(500)).await;

        // The verifier should still work (we can't easily verify the CA changed,
        // but we can verify no errors occurred during reload)
        assert!(verifier.client_auth_mandatory());
    }

    #[tokio::test]
    async fn test_reloadable_client_ca_verifier_from_pem() {
        crate::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        // Generate a CA cert
        generate_cert(path, "ca", "TestCA");
        let ca_pem = fs::read(path.join("ca.crt")).expect("Failed to read CA cert");

        // Create verifier from PEM
        let verifier = ReloadableClientCaVerifier::new_from_pem(ca_pem, false)
            .expect("Failed to create verifier");

        // Verify it was created successfully
        assert!(verifier.client_auth_mandatory());
    }

    #[tokio::test]
    async fn test_build_reloadable_server_config_with_mtls() {
        crate::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        // Generate server cert and CA cert
        generate_cert(path, "server", "localhost");
        generate_cert(path, "ca", "TestCA");

        let config = TlsServerConfig {
            config: TlsConfig {
                cert_file: Some(path.join("server.crt")),
                key_file: Some(path.join("server.key")),
                cert_pem: None,
                key_pem: None,
                strict_identity_validation: false,
                reload_interval: Some(Duration::from_secs(1)),
            },
            client_ca_file: Some(path.join("ca.crt")),
            client_ca_pem: None,
            include_system_ca_certs_pool: None,
            watch_client_ca: true,
            handshake_timeout: None,
        };

        let result = build_reloadable_server_config(&config).await;
        assert!(result.is_ok());

        let _server_config = result.unwrap();
        // Verify mTLS config was created successfully
        // Note: ServerConfig doesn't expose client_auth_mandatory directly,
        // but if we got here without error, mTLS is configured.
    }

    /// Test accept_tls_connection with server-side TLS only (no client cert required).
    ///
    /// This test verifies the full TLS handshake flow:
    /// 1. Server creates TLS acceptor with CA-signed cert
    /// 2. Client connects and trusts the CA
    /// 3. TLS handshake completes successfully
    /// 4. Data can be exchanged over the encrypted connection
    #[tokio::test]
    async fn test_accept_tls_connection_server_only() {
        crate::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        // Generate CA and CA-signed server certificate
        // CA cert goes in client's trust store, server cert is presented during TLS
        generate_ca_signed_cert(path, "ca", "server", "localhost");

        // Build server TLS config (no client auth)
        let server_config = TlsServerConfig {
            config: TlsConfig {
                cert_file: Some(path.join("server.crt")),
                key_file: Some(path.join("server.key")),
                cert_pem: None,
                key_pem: None,
                strict_identity_validation: false,
                reload_interval: None,
            },
            client_ca_file: None,
            client_ca_pem: None,
            include_system_ca_certs_pool: None,
            watch_client_ca: false,
            handshake_timeout: Some(Duration::from_secs(10)),
        };

        // Build TLS acceptor (same pattern as syslog_cef_receiver)
        let tls_acceptor = build_tls_acceptor(Some(&server_config))
            .await
            .expect("Failed to build TLS acceptor")
            .expect("TLS acceptor should be Some");

        // Bind TCP listener
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind TCP listener");
        let server_addr = listener.local_addr().expect("Failed to get server address");

        // Build client TLS config that trusts the CA (not the server cert directly)
        let ca_cert_pem = fs::read(path.join("ca.crt")).expect("Failed to read CA cert");
        let mut root_store = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&ca_cert_pem) {
            let cert = cert.expect("Failed to parse CA cert");
            root_store
                .add(cert)
                .expect("Failed to add cert to root store");
        }

        let client_config = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let client_connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));

        // Spawn server task
        let server_handle = tokio::spawn(async move {
            let (stream, _peer_addr) = listener
                .accept()
                .await
                .expect("Failed to accept connection");

            // Perform TLS handshake using accept_tls_connection
            let tls_stream = accept_tls_connection(stream, &tls_acceptor, Duration::from_secs(5))
                .await
                .expect("TLS handshake failed");

            // Write test data
            use tokio::io::AsyncWriteExt;
            let mut tls_stream = tls_stream;
            tls_stream
                .write_all(b"Hello from TLS server!\n")
                .await
                .expect("Failed to write");
            tls_stream.flush().await.expect("Failed to flush");
        });

        // Client connects and performs TLS handshake
        let client_handle = tokio::spawn(async move {
            let stream = tokio::net::TcpStream::connect(server_addr)
                .await
                .expect("Failed to connect to server");

            let server_name =
                rustls_pki_types::ServerName::try_from("localhost").expect("Invalid server name");

            let mut tls_stream = client_connector
                .connect(server_name, stream)
                .await
                .expect("Client TLS handshake failed");

            // Read response
            use tokio::io::AsyncBufReadExt;
            let mut reader = tokio::io::BufReader::new(&mut tls_stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await.expect("Failed to read");
            assert_eq!(line, "Hello from TLS server!\n");
        });

        // Wait for both tasks
        let (server_result, client_result) = tokio::join!(server_handle, client_handle);
        server_result.expect("Server task panicked");
        client_result.expect("Client task panicked");
    }

    /// Test accept_tls_connection with mTLS (mutual TLS - both server and client certs).
    ///
    /// This test verifies mutual authentication:
    /// 1. Server requires client certificate signed by a trusted CA
    /// 2. Client trusts server's CA and presents its own certificate
    /// 3. Both sides authenticate each other
    /// 4. TLS handshake completes successfully
    #[tokio::test]
    async fn test_accept_tls_connection_mtls() {
        crate::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        // Generate CA-signed server and client certs
        // Using separate CAs for server and client to properly test mTLS
        generate_ca_signed_cert(path, "server_ca", "server", "localhost");
        generate_ca_signed_cert(path, "client_ca", "client", "TestClient");

        // Build server TLS config with client CA (mTLS)
        let server_config = TlsServerConfig {
            config: TlsConfig {
                cert_file: Some(path.join("server.crt")),
                key_file: Some(path.join("server.key")),
                cert_pem: None,
                key_pem: None,
                strict_identity_validation: false,
                reload_interval: None,
            },
            // Server trusts client CA
            client_ca_file: Some(path.join("client_ca.crt")),
            client_ca_pem: None,
            include_system_ca_certs_pool: None,
            watch_client_ca: false,
            handshake_timeout: Some(Duration::from_secs(10)),
        };

        // Build TLS acceptor (same pattern as syslog_cef_receiver)
        let tls_acceptor = build_tls_acceptor(Some(&server_config))
            .await
            .expect("Failed to build TLS acceptor")
            .expect("TLS acceptor should be Some");

        // Bind TCP listener
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind TCP listener");
        let server_addr = listener.local_addr().expect("Failed to get server address");

        // Build client TLS config - client trusts server CA
        let server_ca_pem = fs::read(path.join("server_ca.crt")).expect("Failed to read server CA");
        let mut root_store = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&server_ca_pem) {
            let cert = cert.expect("Failed to parse server CA cert");
            root_store
                .add(cert)
                .expect("Failed to add cert to root store");
        }

        // Load client cert and key
        let client_cert_pem =
            fs::read(path.join("client.crt")).expect("Failed to read client cert");
        let client_key_pem = fs::read(path.join("client.key")).expect("Failed to read client key");

        let client_certs: Vec<_> = CertificateDer::pem_slice_iter(&client_cert_pem)
            .collect::<Result<_, _>>()
            .expect("Failed to parse client certs");
        let client_key =
            PrivateKeyDer::from_pem_slice(&client_key_pem).expect("Failed to parse client key");

        let client_config = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_client_auth_cert(client_certs, client_key)
            .expect("Failed to configure client auth");
        let client_connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));

        // Spawn server task
        let server_handle = tokio::spawn(async move {
            let (stream, _peer_addr) = listener
                .accept()
                .await
                .expect("Failed to accept connection");

            // Perform TLS handshake using accept_tls_connection
            let tls_stream = accept_tls_connection(stream, &tls_acceptor, Duration::from_secs(5))
                .await
                .expect("mTLS handshake failed");

            // Write test data
            use tokio::io::AsyncWriteExt;
            let mut tls_stream = tls_stream;
            tls_stream
                .write_all(b"Hello from mTLS server!\n")
                .await
                .expect("Failed to write");
            tls_stream.flush().await.expect("Failed to flush");
        });

        // Client connects with client certificate
        let client_handle = tokio::spawn(async move {
            let stream = tokio::net::TcpStream::connect(server_addr)
                .await
                .expect("Failed to connect to server");

            let server_name =
                rustls_pki_types::ServerName::try_from("localhost").expect("Invalid server name");

            let mut tls_stream = client_connector
                .connect(server_name, stream)
                .await
                .expect("Client mTLS handshake failed");

            // Read response
            use tokio::io::AsyncBufReadExt;
            let mut reader = tokio::io::BufReader::new(&mut tls_stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await.expect("Failed to read");
            assert_eq!(line, "Hello from mTLS server!\n");
        });

        // Wait for both tasks
        let (server_result, client_result) = tokio::join!(server_handle, client_handle);
        server_result.expect("Server task panicked");
        client_result.expect("Client task panicked");
    }

    /// Test accept_tls_connection timeout when client doesn't complete handshake.
    #[tokio::test]
    async fn test_accept_tls_connection_timeout() {
        crate::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        // Generate CA-signed server cert (same pattern as other tests)
        generate_ca_signed_cert(path, "ca", "server", "localhost");

        let server_config = TlsServerConfig {
            config: TlsConfig {
                cert_file: Some(path.join("server.crt")),
                key_file: Some(path.join("server.key")),
                cert_pem: None,
                key_pem: None,
                strict_identity_validation: false,
                reload_interval: None,
            },
            client_ca_file: None,
            client_ca_pem: None,
            include_system_ca_certs_pool: None,
            watch_client_ca: false,
            handshake_timeout: Some(Duration::from_millis(100)),
        };

        let tls_acceptor = build_tls_acceptor(Some(&server_config))
            .await
            .expect("Failed to build TLS acceptor")
            .expect("TLS acceptor should be Some");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind TCP listener");
        let server_addr = listener.local_addr().expect("Failed to get server address");

        // Spawn server task that expects timeout
        let server_handle = tokio::spawn(async move {
            let (stream, _peer_addr) = listener
                .accept()
                .await
                .expect("Failed to accept connection");

            // Use a very short timeout
            let result =
                accept_tls_connection(stream, &tls_acceptor, Duration::from_millis(100)).await;

            // Should timeout because client never sends TLS handshake
            assert!(result.is_err());
            let err = result.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        });

        // Client connects but never sends TLS handshake data
        let client_handle = tokio::spawn(async move {
            let _stream = tokio::net::TcpStream::connect(server_addr)
                .await
                .expect("Failed to connect to server");

            // Just hold the connection open without doing TLS handshake
            tokio::time::sleep(Duration::from_millis(500)).await;
        });

        // Wait for both tasks
        let (server_result, client_result) = tokio::join!(server_handle, client_handle);
        server_result.expect("Server task panicked");
        client_result.expect("Client task panicked");
    }

    /// Test that client rejects server certificate from untrusted CA.
    ///
    /// This verifies that TLS properly enforces certificate validation:
    /// - Server presents a certificate signed by CA-A
    /// - Client only trusts CA-B
    /// - Handshake should fail
    #[tokio::test]
    async fn test_accept_tls_connection_untrusted_server() {
        crate::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        // Generate server cert signed by one CA
        generate_ca_signed_cert(path, "server_ca", "server", "localhost");
        // Generate a different CA that client will trust (but server doesn't use)
        generate_ca_signed_cert(path, "other_ca", "other", "other");

        let server_config = TlsServerConfig {
            config: TlsConfig {
                cert_file: Some(path.join("server.crt")),
                key_file: Some(path.join("server.key")),
                cert_pem: None,
                key_pem: None,
                strict_identity_validation: false,
                reload_interval: None,
            },
            client_ca_file: None,
            client_ca_pem: None,
            include_system_ca_certs_pool: None,
            watch_client_ca: false,
            handshake_timeout: Some(Duration::from_secs(10)),
        };

        let tls_acceptor = build_tls_acceptor(Some(&server_config))
            .await
            .expect("Failed to build TLS acceptor")
            .expect("TLS acceptor should be Some");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind TCP listener");
        let server_addr = listener.local_addr().expect("Failed to get server address");

        // Client trusts a DIFFERENT CA (other_ca), not the server's CA (server_ca)
        let other_ca_pem = fs::read(path.join("other_ca.crt")).expect("Failed to read other CA");
        let mut root_store = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&other_ca_pem) {
            let cert = cert.expect("Failed to parse CA cert");
            root_store
                .add(cert)
                .expect("Failed to add cert to root store");
        }

        let client_config = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let client_connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));

        // Spawn server task
        let server_handle = tokio::spawn(async move {
            let (stream, _peer_addr) = listener
                .accept()
                .await
                .expect("Failed to accept connection");

            // Server handshake may fail or succeed from server's perspective,
            // but we expect an error on one side
            let _ = accept_tls_connection(stream, &tls_acceptor, Duration::from_secs(5)).await;
        });

        // Client connects - should fail because it doesn't trust server's CA
        let client_handle = tokio::spawn(async move {
            let stream = tokio::net::TcpStream::connect(server_addr)
                .await
                .expect("Failed to connect to server");

            let server_name =
                rustls_pki_types::ServerName::try_from("localhost").expect("Invalid server name");

            let result = client_connector.connect(server_name, stream).await;

            // Client should reject the server's certificate
            assert!(
                result.is_err(),
                "Client should reject untrusted server certificate"
            );
        });

        let (server_result, client_result) = tokio::join!(server_handle, client_handle);
        server_result.expect("Server task panicked");
        client_result.expect("Client task panicked");
    }

    /// Test that server rejects client certificate from untrusted CA in mTLS.
    ///
    /// This verifies that mTLS properly enforces client certificate validation:
    /// - Server expects client certs signed by CA-A
    /// - Client presents a certificate signed by CA-B
    /// - Handshake should fail
    #[tokio::test]
    async fn test_accept_tls_connection_untrusted_client() {
        crate::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        // Generate server cert
        generate_ca_signed_cert(path, "server_ca", "server", "localhost");
        // Generate client cert signed by one CA
        generate_ca_signed_cert(path, "client_ca", "client", "TestClient");
        // Generate a different CA that server will trust (but client doesn't use)
        generate_ca_signed_cert(path, "trusted_client_ca", "trusted_client", "TrustedClient");

        // Server trusts trusted_client_ca, but client will present cert from client_ca
        let server_config = TlsServerConfig {
            config: TlsConfig {
                cert_file: Some(path.join("server.crt")),
                key_file: Some(path.join("server.key")),
                cert_pem: None,
                key_pem: None,
                strict_identity_validation: false,
                reload_interval: None,
            },
            // Server trusts a DIFFERENT CA than what client uses
            client_ca_file: Some(path.join("trusted_client_ca.crt")),
            client_ca_pem: None,
            include_system_ca_certs_pool: None,
            watch_client_ca: false,
            handshake_timeout: Some(Duration::from_secs(10)),
        };

        let tls_acceptor = build_tls_acceptor(Some(&server_config))
            .await
            .expect("Failed to build TLS acceptor")
            .expect("TLS acceptor should be Some");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind TCP listener");
        let server_addr = listener.local_addr().expect("Failed to get server address");

        // Client trusts server's CA
        let server_ca_pem = fs::read(path.join("server_ca.crt")).expect("Failed to read server CA");
        let mut root_store = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&server_ca_pem) {
            let cert = cert.expect("Failed to parse server CA cert");
            root_store
                .add(cert)
                .expect("Failed to add cert to root store");
        }

        // Client uses cert from client_ca (which server doesn't trust)
        let client_cert_pem =
            fs::read(path.join("client.crt")).expect("Failed to read client cert");
        let client_key_pem = fs::read(path.join("client.key")).expect("Failed to read client key");

        let client_certs: Vec<_> = CertificateDer::pem_slice_iter(&client_cert_pem)
            .collect::<Result<_, _>>()
            .expect("Failed to parse client certs");
        let client_key =
            PrivateKeyDer::from_pem_slice(&client_key_pem).expect("Failed to parse client key");

        let client_config = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_client_auth_cert(client_certs, client_key)
            .expect("Failed to configure client auth");
        let client_connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));

        // Spawn server task - should reject client cert
        let server_handle = tokio::spawn(async move {
            let (stream, _peer_addr) = listener
                .accept()
                .await
                .expect("Failed to accept connection");

            let result = accept_tls_connection(stream, &tls_acceptor, Duration::from_secs(5)).await;

            // Server should reject the client's certificate
            assert!(
                result.is_err(),
                "Server should reject untrusted client certificate"
            );
        });

        // Client connects with untrusted cert
        let client_handle = tokio::spawn(async move {
            let stream = tokio::net::TcpStream::connect(server_addr)
                .await
                .expect("Failed to connect to server");

            let server_name =
                rustls_pki_types::ServerName::try_from("localhost").expect("Invalid server name");

            // Handshake may fail on client side too when server rejects
            let _ = client_connector.connect(server_name, stream).await;
        });

        let (server_result, client_result) = tokio::join!(server_handle, client_handle);
        server_result.expect("Server task panicked");
        client_result.expect("Client task panicked");
    }

    /// Test that client rejects server certificate with hostname mismatch.
    ///
    /// This verifies hostname verification:
    /// - Server cert has SAN for "wronghost"
    /// - Client connects expecting "localhost"
    /// - Handshake should fail due to hostname mismatch
    #[tokio::test]
    async fn test_accept_tls_connection_hostname_mismatch() {
        crate::crypto::ensure_crypto_provider();

        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let path = temp_dir.path();

        // Generate server cert with SAN for "wronghost", not "localhost"
        generate_ca_signed_cert(path, "ca", "server", "wronghost");

        let server_config = TlsServerConfig {
            config: TlsConfig {
                cert_file: Some(path.join("server.crt")),
                key_file: Some(path.join("server.key")),
                cert_pem: None,
                key_pem: None,
                strict_identity_validation: false,
                reload_interval: None,
            },
            client_ca_file: None,
            client_ca_pem: None,
            include_system_ca_certs_pool: None,
            watch_client_ca: false,
            handshake_timeout: Some(Duration::from_secs(10)),
        };

        let tls_acceptor = build_tls_acceptor(Some(&server_config))
            .await
            .expect("Failed to build TLS acceptor")
            .expect("TLS acceptor should be Some");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind TCP listener");
        let server_addr = listener.local_addr().expect("Failed to get server address");

        // Client trusts the CA
        let ca_pem = fs::read(path.join("ca.crt")).expect("Failed to read CA cert");
        let mut root_store = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&ca_pem) {
            let cert = cert.expect("Failed to parse CA cert");
            root_store
                .add(cert)
                .expect("Failed to add cert to root store");
        }

        let client_config = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let client_connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));

        // Spawn server task
        let server_handle = tokio::spawn(async move {
            let (stream, _peer_addr) = listener
                .accept()
                .await
                .expect("Failed to accept connection");

            // Server handshake may succeed, but client will reject
            let _ = accept_tls_connection(stream, &tls_acceptor, Duration::from_secs(5)).await;
        });

        // Client connects expecting "localhost" but server cert has "wronghost"
        let client_handle = tokio::spawn(async move {
            let stream = tokio::net::TcpStream::connect(server_addr)
                .await
                .expect("Failed to connect to server");

            // Client expects "localhost" but cert has SAN for "wronghost"
            let server_name =
                rustls_pki_types::ServerName::try_from("localhost").expect("Invalid server name");

            let result = client_connector.connect(server_name, stream).await;

            // Client should reject due to hostname mismatch
            assert!(
                result.is_err(),
                "Client should reject certificate with hostname mismatch"
            );
        });

        let (server_result, client_result) = tokio::join!(server_handle, client_handle);
        server_result.expect("Server task panicked");
        client_result.expect("Client task panicked");
    }

    /// Scenario: validate a client certificate paired with its own private key.
    /// Guarantees: a cert and the key that produced it are accepted as a matching
    /// pair, so valid mTLS material is never rejected by the added check.
    #[test]
    fn validate_client_keys_match_accepts_matching_pair() {
        crate::crypto::ensure_crypto_provider();
        let leaf = tls_certs::generate_self_signed_cert("client", Some("client"), false);
        validate_client_keys_match(leaf.cert_pem.as_bytes(), leaf.key_pem.as_bytes(), false)
            .expect("matching cert/key pair must validate");
    }

    /// Scenario: validate a client certificate against an unrelated private key.
    /// Guarantees: a cert and a key from different key pairs are rejected, so a
    /// swapped or partially rotated key cannot be installed as mTLS material.
    #[test]
    fn validate_client_keys_match_rejects_mismatched_pair() {
        crate::crypto::ensure_crypto_provider();
        let cert = tls_certs::generate_self_signed_cert("client-a", Some("client-a"), false);
        let other = tls_certs::generate_self_signed_cert("client-b", Some("client-b"), false);
        let err =
            validate_client_keys_match(cert.cert_pem.as_bytes(), other.key_pem.as_bytes(), false)
                .expect_err("mismatched cert/key pair must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    /// Scenario: a directly loaded client identity pairs a certificate with an unrelated key.
    /// Guarantees: default mode keeps accepting it on every check, while strict mode rejects it.
    #[test]
    fn check_local_client_identity_rejects_mismatch_only_when_strict() {
        crate::crypto::ensure_crypto_provider();
        let cert = tls_certs::generate_self_signed_cert("client-c", Some("client-c"), false);
        let other = tls_certs::generate_self_signed_cert("client-d", Some("client-d"), false);
        for _ in 0..2 {
            check_local_client_identity(cert.cert_pem.as_bytes(), other.key_pem.as_bytes(), false)
                .expect("Default mode must accept a mismatched pair");
        }
        let error =
            check_local_client_identity(cert.cert_pem.as_bytes(), other.key_pem.as_bytes(), true)
                .expect_err("Strict mode must reject a mismatched pair");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    /// Scenario: default mode checks a matching client identity whose certificate has expired.
    /// Guarantees: the warning covers date failures, not only key mismatches, and is reported
    /// once for the pair.
    #[test]
    fn default_client_identity_check_reports_date_failures_once() {
        crate::crypto::ensure_crypto_provider();
        let (_, expired) = invalid_identity_cases()
            .into_iter()
            .find(|(case, _)| *case == "expired")
            .expect("Expired identity case");
        let (cert, key) = (expired.cert_pem.as_bytes(), expired.key_pem.as_bytes());

        let problem = unreported_client_identity_problem(cert, key)
            .expect("An expired identity must be reported in default mode");
        assert!(problem.to_string().contains("expired"), "{problem}");
        assert!(unreported_client_identity_problem(cert, key).is_none());
        check_local_client_identity(cert, key, false)
            .expect("Default mode must accept the expired identity");
    }

    /// Scenario: more client identities than the old 32-entry limit are used in a cycle.
    /// Guarantees: each pair is reported once, not again on every reconnect.
    #[test]
    fn default_client_identity_check_does_not_repeat_cycling_pairs() {
        crate::crypto::ensure_crypto_provider();
        let identities: Vec<_> = (0..41)
            .map(|index| {
                let name = format!("cycling-client-{index}");
                tls_certs::generate_self_signed_cert(&name, Some(&name), false)
            })
            .collect();
        // Each certificate is paired with the next identity's key, so every pair fails.
        let pairs: Vec<_> = identities
            .windows(2)
            .map(|pair| (pair[0].cert_pem.as_bytes(), pair[1].key_pem.as_bytes()))
            .collect();

        for (cert, key) in &pairs {
            assert!(unreported_client_identity_problem(cert, key).is_some());
        }
        for (cert, key) in &pairs {
            assert!(
                unreported_client_identity_problem(cert, key).is_none(),
                "A pair in use must not be reported again"
            );
        }
    }

    /// Scenario: probe a matching cert/key pair whose unknown critical extension
    /// WebPKI cannot parse.
    /// Guarantees: an inconclusive WebPKI parse does not reject client TLS
    /// material that the configured transport provider may support, unless strict
    /// identity validation requires a confirmed match.
    #[test]
    fn validate_key_with_probe_accepts_inconclusive_webpki_parse() {
        use std::io::BufReader;

        crate::crypto::ensure_crypto_provider();
        let leaf = tls_certs::generate_self_signed_cert_with_unknown_critical_extension("client");
        let cert = CertificateDer::pem_reader_iter(&mut BufReader::new(leaf.cert_pem.as_bytes()))
            .next()
            .expect("certificate PEM must contain a certificate")
            .expect("certificate PEM must parse");
        assert!(
            webpki::EndEntityCert::try_from(&cert).is_err(),
            "test certificate must exercise WebPKI's unsupported-extension path"
        );

        let provider = rustls::crypto::CryptoProvider::get_default()
            .expect("crypto provider must be installed");
        let key = PrivateKeyDer::from_pem_reader(&mut BufReader::new(leaf.key_pem.as_bytes()))
            .expect("private key PEM must parse");
        let signing_key = provider
            .key_provider
            .load_private_key(key)
            .expect("private key must load");

        for role in [IdentityRole::Client, IdentityRole::Server] {
            validate_key_with_probe(
                &cert,
                signing_key.as_ref(),
                provider,
                role,
                IdentityValidation::Default,
            )
            .expect("inconclusive WebPKI parsing must preserve prior behavior");
        }
        let error = validate_key_with_probe(
            &cert,
            signing_key.as_ref(),
            provider,
            IdentityRole::Client,
            IdentityValidation::Strict,
        )
        .expect_err("strict validation must not accept an inconclusive check");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    /// Scenario: the signature probe checks X.509 v1 leaves with matching and mismatched keys,
    /// as it does for providers whose signing keys do not expose a public key.
    /// Guarantees: a tolerated legacy leaf still rejects a mismatched key, and an untolerated
    /// legacy leaf keeps the prior inconclusive-parse behavior.
    #[test]
    fn validate_key_with_probe_checks_tolerated_legacy_leaf() {
        crate::crypto::ensure_crypto_provider();
        let provider = rustls::crypto::CryptoProvider::get_default()
            .expect("crypto provider must be installed");
        let load_key = |identity: &tls_certs::GeneratedCert| {
            let key = PrivateKeyDer::from_pem_slice(identity.key_pem.as_bytes())
                .expect("private key PEM must parse");
            provider
                .key_provider
                .load_private_key(key)
                .expect("private key must load")
        };
        let legacy = tls_certs::generate_self_signed_x509_v1_cert("server");
        let other = tls_certs::generate_self_signed_x509_v1_cert("other");
        let cert = CertificateDer::from_pem_slice(legacy.cert_pem.as_bytes()).expect("Legacy DER");
        let (matching, mismatched) = (load_key(&legacy), load_key(&other));

        let (server, client, default) = (
            IdentityRole::Server,
            IdentityRole::Client,
            IdentityValidation::Default,
        );
        validate_key_with_probe(&cert, matching.as_ref(), provider, server, default)
            .expect("A matching legacy key must be accepted");
        let error = validate_key_with_probe(&cert, mismatched.as_ref(), provider, server, default)
            .expect_err("A mismatched legacy key must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        validate_key_with_probe(&cert, mismatched.as_ref(), provider, client, default)
            .expect("An untolerated legacy leaf must keep the inconclusive-parse behavior");
    }

    /// Scenario: a client key PEM holds the matching key followed by another private key.
    /// Guarantees: default mode keeps using the first key, and strict validation rejects the
    /// bundle, because reqwest would use the last key rather than the one that was checked.
    #[test]
    fn strict_client_validation_rejects_multiple_private_keys() {
        crate::crypto::ensure_crypto_provider();
        let identity = tls_certs::generate_self_signed_cert("client", Some("client"), false);
        let other = tls_certs::generate_self_signed_cert("other", Some("other"), false);
        let bundle = format!("{}{}", identity.key_pem, other.key_pem);

        validate_client_keys_match(identity.cert_pem.as_bytes(), bundle.as_bytes(), false)
            .expect("Default mode checks the first key, which matches");
        let error =
            validate_client_keys_match(identity.cert_pem.as_bytes(), bundle.as_bytes(), true)
                .expect_err("Strict validation must reject more than one private key");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        validate_client_keys_match(
            identity.cert_pem.as_bytes(),
            identity.key_pem.as_bytes(),
            true,
        )
        .expect("Strict validation accepts a single matching key");
    }

    /// Scenario: load client TLS material whose cert and key do not match.
    /// Guarantees: the mismatch is caught at load time (before any transport is
    /// built), so a misconfigured mTLS identity fails fast rather than at connect.
    #[tokio::test]
    async fn load_client_tls_material_rejects_mismatched_identity() {
        crate::crypto::ensure_crypto_provider();
        let cert = tls_certs::generate_self_signed_cert("client-a", Some("client-a"), false);
        let other = tls_certs::generate_self_signed_cert("client-b", Some("client-b"), false);

        let cfg = TlsClientConfig {
            config: TlsConfig {
                cert_file: None,
                cert_pem: Some(cert.cert_pem),
                key_file: None,
                key_pem: Some(other.key_pem),
                strict_identity_validation: false,
                reload_interval: None,
            },
            ca_file: None,
            ca_pem: None,
            include_system_ca_certs_pool: Some(true),
            server_name: None,
            insecure: None,
            insecure_skip_verify: None,
        };

        let err = load_client_tls_material(Some(&cfg), "https://localhost:4317")
            .await
            .expect_err("mismatched client identity must be rejected at load time");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    /// Scenario: load client TLS material for a valid mTLS identity from PEM.
    /// Guarantees: the captured snapshot holds exactly the configured cert and
    /// key bytes, so a transport can later be built from the same generation.
    #[tokio::test]
    async fn load_client_tls_material_captures_matching_identity() {
        crate::crypto::ensure_crypto_provider();
        let leaf = tls_certs::generate_self_signed_cert("client", Some("client"), false);
        let ca = tls_certs::generate_self_signed_cert("ca", Some("ca"), true);

        let cfg = TlsClientConfig {
            config: TlsConfig {
                cert_file: None,
                cert_pem: Some(leaf.cert_pem.clone()),
                key_file: None,
                key_pem: Some(leaf.key_pem.clone()),
                strict_identity_validation: false,
                reload_interval: None,
            },
            ca_file: None,
            ca_pem: Some(ca.cert_pem.clone()),
            // Avoid touching the platform trust store so the test is hermetic.
            include_system_ca_certs_pool: Some(false),
            server_name: Some("example.com".to_string()),
            insecure: None,
            insecure_skip_verify: None,
        };

        let material = load_client_tls_material(Some(&cfg), "https://example.com:4317")
            .await
            .expect("valid material must load")
            .expect("material must be present when TLS is configured");

        assert_eq!(material.server_name.as_deref(), Some("example.com"));
        assert!(!material.include_system_ca);
        assert_eq!(material.ca_pems, vec![ca.cert_pem.into_bytes()]);
        let identity = material
            .client_identity
            .expect("client identity must be captured");
        assert_eq!(identity.cert_pem, leaf.cert_pem.into_bytes());
        assert_eq!(identity.key_pem, leaf.key_pem.into_bytes());
    }

    /// Scenario: load client TLS material from an empty or malformed custom CA
    /// bundle.
    /// Guarantees: unusable trust material is rejected before it can become a
    /// validated generation.
    #[tokio::test]
    async fn load_client_tls_material_rejects_invalid_ca_bundles() {
        let dir = TempDir::new().expect("temp dir");
        let empty_ca = dir.path().join("empty-ca.pem");
        fs::write(&empty_ca, []).expect("write empty CA file");

        let file_config = TlsClientConfig {
            config: TlsConfig::default(),
            ca_file: Some(empty_ca),
            ca_pem: None,
            include_system_ca_certs_pool: Some(false),
            server_name: None,
            insecure: None,
            insecure_skip_verify: None,
        };
        let error = load_client_tls_material(Some(&file_config), "https://localhost:4317")
            .await
            .expect_err("empty CA file must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

        let inline_config = TlsClientConfig {
            config: TlsConfig::default(),
            ca_file: None,
            ca_pem: Some(
                "-----BEGIN CERTIFICATE-----\nnot-valid-base64\n-----END CERTIFICATE-----"
                    .to_string(),
            ),
            include_system_ca_certs_pool: Some(false),
            server_name: None,
            insecure: None,
            insecure_skip_verify: None,
        };
        let error = load_client_tls_material(Some(&inline_config), "https://localhost:4317")
            .await
            .expect_err("malformed inline CA must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    /// Scenario: Kubernetes swaps a projected volume's `..data` symlink after
    /// the loader resolves the volume but before it reads any TLS files.
    /// Guarantees: every captured file path remains pinned to one timestamped
    /// directory, so a reload attempt cannot mix CA, certificate, and key
    /// generations.
    #[cfg(unix)]
    #[tokio::test]
    async fn projected_volume_paths_pin_one_generation_across_swap() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        let v1 = root.join("..2026_09_17_08_06_30.1");
        let v2 = root.join("..2026_09_18_08_06_30.2");
        fs::create_dir(&v1).expect("create v1");
        fs::create_dir(&v2).expect("create v2");
        for name in ["ca.crt", "tls.crt", "tls.key"] {
            fs::write(v1.join(name), format!("v1-{name}")).expect("write v1 material");
            fs::write(v2.join(name), format!("v2-{name}")).expect("write v2 material");
            symlink(Path::new("..data").join(name), root.join(name))
                .expect("create projected leaf symlink");
        }
        symlink(&v1, root.join("..data")).expect("point ..data at v1");
        let canonical_v1 = fs::canonicalize(&v1).expect("canonicalize v1");

        let config = TlsClientConfig {
            config: TlsConfig {
                cert_file: Some(root.join("tls.crt")),
                cert_pem: None,
                key_file: Some(root.join("tls.key")),
                key_pem: None,
                strict_identity_validation: false,
                reload_interval: Some(Duration::from_secs(1)),
            },
            ca_file: Some(root.join("ca.crt")),
            ca_pem: None,
            include_system_ca_certs_pool: Some(false),
            server_name: None,
            insecure: None,
            insecure_skip_verify: None,
        };

        let paths = ClientTlsFilePaths::resolve(&config)
            .await
            .expect("resolve projected generation");
        let replacement = root.join("..data_tmp");
        symlink(&v2, &replacement).expect("point temporary link at v2");
        fs::rename(replacement, root.join("..data")).expect("swap ..data");

        for (path, expected) in [
            (paths.ca.as_deref(), "v1-ca.crt"),
            (paths.cert.as_deref(), "v1-tls.crt"),
            (paths.key.as_deref(), "v1-tls.key"),
        ] {
            let path = path.expect("configured projected path");
            assert!(path.starts_with(&canonical_v1));
            assert_eq!(
                fs::read_to_string(path).expect("read captured path"),
                expected
            );
        }
    }

    /// Scenario: CA and identity files use nested paths whose top-level
    /// directories point through one Kubernetes projected volume's `..data`.
    /// Guarantees: resolving the common volume root once pins every nested file
    /// to one generation across a subsequent `..data` swap.
    #[cfg(unix)]
    #[tokio::test]
    async fn projected_volume_paths_pin_nested_files_across_swap() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        let v1 = root.join("..2026_09_17_08_06_30.1");
        let v2 = root.join("..2026_09_18_08_06_30.2");
        for (generation, prefix) in [(&v1, "v1"), (&v2, "v2")] {
            fs::create_dir_all(generation.join("identity")).expect("create identity dir");
            fs::create_dir_all(generation.join("trust")).expect("create trust dir");
            fs::write(
                generation.join("identity/tls.crt"),
                format!("{prefix}-tls.crt"),
            )
            .expect("write certificate");
            fs::write(
                generation.join("identity/tls.key"),
                format!("{prefix}-tls.key"),
            )
            .expect("write key");
            fs::write(generation.join("trust/ca.crt"), format!("{prefix}-ca.crt"))
                .expect("write CA");
        }
        symlink(&v1, root.join("..data")).expect("point ..data at v1");
        symlink("..data/identity", root.join("identity")).expect("project identity directory");
        symlink("..data/trust", root.join("trust")).expect("project trust directory");
        let canonical_v1 = fs::canonicalize(&v1).expect("canonicalize v1");

        let config = TlsClientConfig {
            config: TlsConfig {
                cert_file: Some(root.join("identity/tls.crt")),
                cert_pem: None,
                key_file: Some(root.join("identity/tls.key")),
                key_pem: None,
                strict_identity_validation: false,
                reload_interval: Some(Duration::from_secs(1)),
            },
            ca_file: Some(root.join("trust/ca.crt")),
            ca_pem: None,
            include_system_ca_certs_pool: Some(false),
            server_name: None,
            insecure: None,
            insecure_skip_verify: None,
        };

        let paths = ClientTlsFilePaths::resolve(&config)
            .await
            .expect("resolve nested projected generation");
        let replacement = root.join("..data_tmp");
        symlink(&v2, &replacement).expect("point temporary link at v2");
        fs::rename(replacement, root.join("..data")).expect("swap ..data");

        for (path, expected) in [
            (paths.ca.as_deref(), "v1-ca.crt"),
            (paths.cert.as_deref(), "v1-tls.crt"),
            (paths.key.as_deref(), "v1-tls.key"),
        ] {
            let path = path.expect("configured projected path");
            assert!(path.starts_with(&canonical_v1));
            assert_eq!(
                fs::read_to_string(path).expect("read captured path"),
                expected
            );
        }
    }

    /// Scenario: client certificate and key paths share a projected volume
    /// while the CA path is a regular file.
    /// Guarantees: the projected identity is pinned to one generation and the
    /// unrelated CA path remains unchanged.
    #[cfg(unix)]
    #[tokio::test]
    async fn projected_volume_paths_pin_group_with_unrelated_path() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().expect("temp dir");
        let root = dir.path().join("identity");
        fs::create_dir(&root).expect("create projected root");
        let v1 = root.join("..2026_09_17_08_06_30.1");
        let v2 = root.join("..2026_09_18_08_06_30.2");
        fs::create_dir(&v1).expect("create v1");
        fs::create_dir(&v2).expect("create v2");
        for name in ["tls.crt", "tls.key"] {
            fs::write(v1.join(name), format!("v1-{name}")).expect("write v1 material");
            fs::write(v2.join(name), format!("v2-{name}")).expect("write v2 material");
            symlink(Path::new("..data").join(name), root.join(name))
                .expect("create projected leaf symlink");
        }
        symlink(&v1, root.join("..data")).expect("point ..data at v1");

        let ca_path = dir.path().join("ca.crt");
        fs::write(&ca_path, "regular-ca").expect("write regular CA");
        let config = TlsClientConfig {
            config: TlsConfig {
                cert_file: Some(root.join("tls.crt")),
                cert_pem: None,
                key_file: Some(root.join("tls.key")),
                key_pem: None,
                strict_identity_validation: false,
                reload_interval: Some(Duration::from_secs(1)),
            },
            ca_file: Some(ca_path.clone()),
            ca_pem: None,
            include_system_ca_certs_pool: Some(false),
            server_name: None,
            insecure: None,
            insecure_skip_verify: None,
        };

        let paths = ClientTlsFilePaths::resolve(&config)
            .await
            .expect("resolve projected identity");
        let replacement = root.join("..data_tmp");
        symlink(&v2, &replacement).expect("point temporary link at v2");
        fs::rename(replacement, root.join("..data")).expect("swap ..data");

        assert_eq!(paths.ca.as_deref(), Some(ca_path.as_path()));
        for (path, expected) in [
            (paths.cert.as_deref(), "v1-tls.crt"),
            (paths.key.as_deref(), "v1-tls.key"),
        ] {
            assert_eq!(
                fs::read_to_string(path.expect("configured projected path"))
                    .expect("read captured path"),
                expected
            );
        }
    }

    /// Scenario: CA and identity files come from two independently rotated
    /// Kubernetes projected volumes.
    /// Guarantees: each projected group resolves its own `..data` target once,
    /// so neither group can mix generations during one capture.
    #[cfg(unix)]
    #[tokio::test]
    async fn projected_volume_paths_pin_independent_groups() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().expect("temp dir");
        let identity_root = dir.path().join("identity");
        let trust_root = dir.path().join("trust");
        fs::create_dir(&identity_root).expect("create identity root");
        fs::create_dir(&trust_root).expect("create trust root");

        for (root, names) in [
            (&identity_root, ["tls.crt", "tls.key"].as_slice()),
            (&trust_root, ["ca.crt"].as_slice()),
        ] {
            let v1 = root.join("..2026_09_17_08_06_30.1");
            let v2 = root.join("..2026_09_18_08_06_30.2");
            fs::create_dir(&v1).expect("create v1");
            fs::create_dir(&v2).expect("create v2");
            for name in names {
                fs::write(v1.join(name), format!("v1-{name}")).expect("write v1 material");
                fs::write(v2.join(name), format!("v2-{name}")).expect("write v2 material");
                symlink(Path::new("..data").join(name), root.join(name))
                    .expect("create projected leaf symlink");
            }
            symlink(&v1, root.join("..data")).expect("point ..data at v1");
        }

        let config = TlsClientConfig {
            config: TlsConfig {
                cert_file: Some(identity_root.join("tls.crt")),
                cert_pem: None,
                key_file: Some(identity_root.join("tls.key")),
                key_pem: None,
                strict_identity_validation: false,
                reload_interval: Some(Duration::from_secs(1)),
            },
            ca_file: Some(trust_root.join("ca.crt")),
            ca_pem: None,
            include_system_ca_certs_pool: Some(false),
            server_name: None,
            insecure: None,
            insecure_skip_verify: None,
        };

        let paths = ClientTlsFilePaths::resolve(&config)
            .await
            .expect("resolve projected groups");
        for root in [&identity_root, &trust_root] {
            let v2 = root.join("..2026_09_18_08_06_30.2");
            let replacement = root.join("..data_tmp");
            symlink(&v2, &replacement).expect("point temporary link at v2");
            fs::rename(replacement, root.join("..data")).expect("swap ..data");
        }

        for (path, expected) in [
            (paths.ca.as_deref(), "v1-ca.crt"),
            (paths.cert.as_deref(), "v1-tls.crt"),
            (paths.key.as_deref(), "v1-tls.key"),
        ] {
            assert_eq!(
                fs::read_to_string(path.expect("configured projected path"))
                    .expect("read captured path"),
                expected
            );
        }
    }

    /// Scenario: DER consumers and RootCertStore consumers load the cached platform trust.
    /// Guarantees: Both public helpers expose the same native certificates and usable anchors.
    #[tokio::test]
    async fn native_der_matches_shared_trust_store() {
        let native = load_system_certificates_der().await.expect("native DER");
        let cached = load_system_certificates_der().await.expect("cached DER");
        assert_eq!(native, cached);
        let mut expected = RootCertStore::empty();
        let _ = expected.add_parsable_certificates(native);
        let mut actual = RootCertStore::empty();
        add_system_trust_anchors_to_root_cert_store(&mut actual)
            .await
            .expect("native root store");
        assert_eq!(actual.roots, expected.roots);
    }

    /// Scenario: read a sparse TLS file larger than the configured maximum.
    /// Guarantees: the opened file is read through a hard cap and oversized
    /// material is rejected rather than returned to a caller.
    #[tokio::test]
    async fn async_file_read_rejects_oversized_material() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("oversized.pem");
        let file = fs::File::create(&path).expect("create oversized file");
        file.set_len(MAX_TLS_FILE_SIZE + 1)
            .expect("size oversized file");

        let error = read_file_with_limit_async(&path)
            .await
            .expect_err("oversized file must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("is too large"));
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    async fn run_isolated_test_child(test_name: &str, child_env: &str) {
        let output_dir = TempDir::new().expect("child output temp dir");
        let stdout_path = output_dir.path().join("stdout.log");
        let stderr_path = output_dir.path().join("stderr.log");
        let stdout_file = fs::File::create(&stdout_path).expect("create child stdout file");
        let stderr_file = fs::File::create(&stderr_path).expect("create child stderr file");

        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", test_name])
            .env(child_env, "1")
            .stdout(std::process::Stdio::from(stdout_file))
            .stderr(std::process::Stdio::from(stderr_file))
            .spawn()
            .expect("spawn isolated test child");

        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll isolated test child") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let stdout = fs::read_to_string(&stdout_path).unwrap_or_default();
                let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
                panic!("isolated test child blocked past 5s deadline:\n{stdout}\n{stderr}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        let stdout = fs::read_to_string(&stdout_path).expect("read child stdout");
        let stderr = fs::read_to_string(&stderr_path).expect("read child stderr");
        assert!(status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("running 1 test"), "{stdout}\n{stderr}");
        assert!(
            stdout.contains("test result: ok. 1 passed; 0 failed;"),
            "{stdout}\n{stderr}"
        );
    }

    /// Scenario: read a Unix FIFO with no writer and a symlink pointing to a regular PEM file
    /// in an isolated child process.
    /// Guarantees: opening a FIFO fails closed without blocking on a writer (bounded by a
    /// parent-enforced 5-second wall-clock deadline that kills and reaps the child), while
    /// symlinks to regular TLS files remain readable.
    #[cfg(unix)]
    #[tokio::test]
    async fn file_read_rejects_fifo_and_allows_symlink_to_regular_file() {
        const CHILD: &str = "OTAP_TLS_FIFO_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let dir = TempDir::new().expect("temp dir");
            let fifo_path = dir.path().join("ca.fifo");
            nix::unistd::mkfifo(
                &fifo_path,
                nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
            )
            .expect("create FIFO");

            let async_fifo_err = read_file_with_limit_async(&fifo_path)
                .await
                .expect_err("FIFO must be rejected");
            assert_eq!(async_fifo_err.kind(), io::ErrorKind::InvalidInput);

            let sync_fifo_err =
                read_file_with_limit_sync(&fifo_path).expect_err("sync FIFO must be rejected");
            assert_eq!(sync_fifo_err.kind(), io::ErrorKind::InvalidInput);

            let pem_bytes = tls_certs::generate_ca("Symlink CA").cert_pem.into_bytes();
            let target_path = dir.path().join("ca-real.pem");
            fs::write(&target_path, &pem_bytes).expect("write regular PEM");
            let link_path = dir.path().join("ca-link.pem");
            std::os::unix::fs::symlink(&target_path, &link_path).expect("create symlink");

            let read_async = read_file_with_limit_async(&link_path)
                .await
                .expect("symlink to regular file must succeed");
            assert_eq!(read_async, pem_bytes);
            let read_sync = read_file_with_limit_sync(&link_path)
                .expect("sync symlink to regular file must succeed");
            assert_eq!(read_sync, pem_bytes);
            return;
        }

        run_isolated_test_child(
            "tls_utils::tests::file_read_rejects_fifo_and_allows_symlink_to_regular_file",
            CHILD,
        )
        .await;
    }

    /// Scenario: format captured client identity material directly and through
    /// its enclosing TLS material snapshot.
    /// Guarantees: Debug output identifies the redacted key field without
    /// exposing the private key bytes in either representation.
    #[test]
    fn client_identity_material_debug_redacts_private_key() {
        let key_pem = b"private-key-sentinel".to_vec();
        let rendered_key_bytes = format!("{key_pem:?}");
        let identity = ClientIdentityMaterial {
            cert_pem: b"certificate".to_vec(),
            key_pem,
        };

        let identity_debug = format!("{identity:?}");
        assert!(!identity_debug.contains(&rendered_key_bytes));
        assert!(identity_debug.contains("key_pem: \"[REDACTED]\""));

        let material_debug = format!(
            "{:?}",
            LoadedClientTlsMaterial {
                server_name: None,
                include_system_ca: false,
                strict_identity_validation: false,
                ca_pems: Vec::new(),
                client_identity: Some(identity),
            }
        );
        assert!(!material_debug.contains(&rendered_key_bytes));
        assert!(material_debug.contains("key_pem: \"[REDACTED]\""));
    }

    fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        done()
    }

    /// Scenario: the watcher is dropped while the worker waits out a long backoff.
    /// Guarantees: disconnecting the signal channel stops the worker well before the pending
    /// retry, and the worker releases its handle to the verifier state.
    #[test]
    fn ca_watcher_worker_exits_promptly_when_dropped_during_backoff() {
        crate::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let ca_path = temp_dir.path().join("ca.crt");
        fs::write(&ca_path, "not a certificate\n").expect("Write invalid CA");

        let ca_pem = tls_certs::generate_ca("Test CA").cert_pem;
        let initial =
            build_webpki_verifier(ca_pem.as_bytes(), false).expect("Build initial verifier");
        let inner = Arc::new(ArcSwap::from_pointee(initial));
        let mut state = CaWatcherState::new(
            Arc::clone(&inner),
            ca_path,
            false,
            ca_fingerprint(ca_pem.as_bytes()),
        );
        state.retry_delay = CA_RELOAD_RETRY_MAX;

        let (signal_tx, signal_rx) = mpsc::sync_channel::<()>(1);
        let worker = std::thread::spawn(move || state.run(signal_rx));
        signal_tx.send(()).expect("Signal worker");

        // The failed reload schedules a retry CA_RELOAD_RETRY_MAX away.
        std::thread::sleep(Duration::from_millis(300));
        assert!(!worker.is_finished(), "worker should be waiting in backoff");

        drop(signal_tx);
        assert!(
            wait_until(Duration::from_secs(2), || worker.is_finished()),
            "worker did not exit while waiting in backoff"
        );
        worker.join().expect("Worker panicked");
        assert_eq!(Arc::strong_count(&inner), 1);
    }

    /// Scenario: the verifier (and its watcher) is dropped after a failed reload.
    /// Guarantees: dropping the verifier shuts down the watcher and its worker, releasing the
    /// shared verifier state.
    #[test]
    fn ca_watcher_worker_releases_state_when_verifier_dropped() {
        crate::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let ca_path = temp_dir.path().join("ca.crt");
        fs::write(&ca_path, tls_certs::generate_ca("Test CA").cert_pem).expect("Write CA");

        let verifier = ReloadableClientCaVerifier::new_with_file_watch(ca_path.clone(), false)
            .expect("Create verifier");
        let inner = Arc::downgrade(&verifier.inner);

        let tmp_path = temp_dir.path().join("ca.crt.tmp");
        fs::write(&tmp_path, "not a certificate\n").expect("Write invalid CA");
        fs::rename(&tmp_path, &ca_path).expect("Replace CA");
        std::thread::sleep(Duration::from_millis(300));

        drop(verifier);
        assert!(
            wait_until(Duration::from_secs(5), || inner.upgrade().is_none()),
            "worker still holds verifier state after the watcher was dropped"
        );
    }

    /// Scenario: the CA file is replaced after the initial load but before the watcher is
    /// registered, so no filesystem event is ever delivered for the change.
    /// Guarantees: the worker's initial check reloads the replaced file without another event.
    #[test]
    fn ca_watcher_reloads_change_made_before_watch_registration() {
        crate::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let ca_path = temp_dir.path().join("ca.crt");
        fs::write(&ca_path, tls_certs::generate_ca("Test CA 1").cert_pem).expect("Write CA 1");

        let ca1_pem = fs::read(&ca_path).expect("Read CA 1");
        let initial = build_webpki_verifier(&ca1_pem, false).expect("Build initial verifier");
        let inner = Arc::new(ArcSwap::from_pointee(initial));
        let loaded = inner.load_full();

        let tmp_path = temp_dir.path().join("ca.crt.tmp");
        fs::write(&tmp_path, tls_certs::generate_ca("Test CA 2").cert_pem).expect("Write CA 2");
        fs::rename(&tmp_path, &ca_path).expect("Replace CA");

        let _watcher = ReloadableClientCaVerifier::setup_file_watcher(
            &ca_path,
            Arc::clone(&inner),
            false,
            ca_fingerprint(&ca1_pem),
        )
        .expect("Set up watcher");

        assert!(
            wait_until(Duration::from_secs(5), || !Arc::ptr_eq(
                &inner.load_full(),
                &loaded
            )),
            "change made before watch registration was not reloaded"
        );
    }

    /// Scenario: the CA file is rewritten in place with a different CA and its last-write
    /// time is restored to the previous value, as when a rotation lands within the same
    /// filesystem timestamp tick (observed on Windows).
    /// Guarantees: the watcher detects the change from file contents and publishes a
    /// verifier for the new CA; an unchanged file is not reloaded.
    #[test]
    fn ca_watcher_reloads_content_change_with_unchanged_mtime() {
        crate::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let ca_path = temp_dir.path().join("ca.crt");
        let ca1_pem = tls_certs::generate_ca("Test CA 1").cert_pem;
        fs::write(&ca_path, &ca1_pem).expect("Write CA 1");
        let mtime = fs::metadata(&ca_path)
            .and_then(|m| m.modified())
            .expect("Read CA 1 mtime");

        let initial =
            build_webpki_verifier(ca1_pem.as_bytes(), false).expect("Build initial verifier");
        let inner = Arc::new(ArcSwap::from_pointee(initial));
        let loaded = inner.load_full();
        let mut state = CaWatcherState::new(
            Arc::clone(&inner),
            ca_path.clone(),
            false,
            ca_fingerprint(ca1_pem.as_bytes()),
        );

        state.check();
        assert!(
            Arc::ptr_eq(&inner.load_full(), &loaded),
            "unchanged file was reloaded"
        );
        assert!(state.retry_at.is_none());

        let ca2_pem = tls_certs::generate_ca("Test CA 2").cert_pem;
        fs::write(&ca_path, &ca2_pem).expect("Write CA 2");
        fs::File::options()
            .write(true)
            .open(&ca_path)
            .and_then(|f| f.set_modified(mtime))
            .expect("Restore CA mtime");
        assert_eq!(
            fs::metadata(&ca_path)
                .and_then(|m| m.modified())
                .expect("Read CA 2 mtime"),
            mtime
        );

        state.check();
        assert!(
            !Arc::ptr_eq(&inner.load_full(), &loaded),
            "content change with unchanged mtime was not reloaded"
        );
        assert_eq!(state.last_fingerprint, ca_fingerprint(ca2_pem.as_bytes()));
        assert!(state.retry_at.is_none());
    }

    /// Scenario: a reload fails and the file stays unchanged, then checks run before and after
    /// the scheduled retry is due, as when file events keep arriving.
    /// Guarantees: the failed file is not retried before its deadline, a due retry is never
    /// skipped, and the previous CA stays in use while retries fail.
    #[test]
    fn ca_watcher_runs_due_retry_even_when_events_trigger_the_check() {
        crate::crypto::ensure_crypto_provider();
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let ca_path = temp_dir.path().join("ca.crt");
        fs::write(&ca_path, "not a certificate\n").expect("Write invalid CA");

        let ca1_pem = tls_certs::generate_ca("Test CA 1").cert_pem;
        let initial =
            build_webpki_verifier(ca1_pem.as_bytes(), false).expect("Build initial verifier");
        let inner = Arc::new(ArcSwap::from_pointee(initial));
        let loaded = inner.load_full();
        let mut state = CaWatcherState::new(
            Arc::clone(&inner),
            ca_path,
            false,
            ca_fingerprint(ca1_pem.as_bytes()),
        );

        state.check();
        let scheduled = state
            .retry_at
            .expect("failed reload should schedule a retry");
        assert_eq!(state.retry_delay, CA_RELOAD_RETRY_MIN * 2);

        // The file is never modified, so its content fingerprint stays that of the failed
        // candidate.
        state.check();
        assert_eq!(
            state.retry_at,
            Some(scheduled),
            "failed file was retried before its deadline"
        );
        assert_eq!(state.retry_delay, CA_RELOAD_RETRY_MIN * 2);

        let due = Instant::now();
        state.retry_at = Some(due);
        state.check();
        assert_eq!(
            state.retry_delay,
            CA_RELOAD_RETRY_MIN * 4,
            "due retry was skipped"
        );
        assert!(state.retry_at.is_some_and(|at| at > due));
        assert!(Arc::ptr_eq(&inner.load_full(), &loaded));
    }

    // -- build_rustls_client_config_from_material tests --

    /// Scenario: build a rustls ClientConfig from material that contains only a
    /// custom CA bundle (no client identity, no system trust store).
    /// Guarantees: the function succeeds and produces a usable ClientConfig when
    /// the CA PEM is valid and no client auth is requested.
    #[tokio::test]
    async fn build_config_from_material_with_custom_ca_only() {
        crate::crypto::ensure_crypto_provider();
        let ca = tls_certs::generate_ca("Test CA");

        let material = LoadedClientTlsMaterial {
            server_name: None,
            include_system_ca: false,
            strict_identity_validation: false,
            ca_pems: vec![ca.cert_pem.into_bytes()],
            client_identity: None,
        };

        let result = build_rustls_client_config_from_material(&material).await;
        assert!(
            result.is_ok(),
            "custom-CA-only material must produce a valid ClientConfig: {result:?}",
        );
    }

    /// Scenario: build a rustls ClientConfig from material that includes a valid
    /// mTLS identity (client certificate + matching private key) alongside a
    /// custom CA.
    /// Guarantees: the function succeeds and the resulting ClientConfig carries
    /// client authentication material.
    #[tokio::test]
    async fn build_config_from_material_with_mtls_identity() {
        crate::crypto::ensure_crypto_provider();
        let ca = tls_certs::generate_ca("Test CA");
        let leaf = ca.issue_leaf(
            "client",
            Some("client"),
            Some(tls_certs::ExtendedKeyUsage::ClientAuth),
        );

        let material = LoadedClientTlsMaterial {
            server_name: None,
            include_system_ca: false,
            strict_identity_validation: false,
            ca_pems: vec![ca.cert_pem.into_bytes()],
            client_identity: Some(ClientIdentityMaterial {
                cert_pem: leaf.cert_pem.into_bytes(),
                key_pem: leaf.key_pem.into_bytes(),
            }),
        };

        let result = build_rustls_client_config_from_material(&material).await;
        assert!(
            result.is_ok(),
            "valid mTLS material must produce a ClientConfig: {result:?}",
        );
    }

    /// Scenario: build a rustls ClientConfig from material whose client
    /// certificate PEM is not valid.
    /// Guarantees: the function returns an error with `InvalidData` kind so the
    /// caller can distinguish parse failures from I/O errors.
    #[tokio::test]
    async fn build_config_from_material_rejects_invalid_client_cert() {
        crate::crypto::ensure_crypto_provider();
        let ca = tls_certs::generate_ca("Test CA");

        let material = LoadedClientTlsMaterial {
            server_name: None,
            include_system_ca: false,
            strict_identity_validation: false,
            ca_pems: vec![ca.cert_pem.into_bytes()],
            client_identity: Some(ClientIdentityMaterial {
                cert_pem: b"-----BEGIN CERTIFICATE-----\nnot-valid\n-----END CERTIFICATE-----\n"
                    .to_vec(),
                key_pem: b"bogus-key".to_vec(),
            }),
        };

        let err = build_rustls_client_config_from_material(&material)
            .await
            .expect_err("invalid client cert PEM must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    /// Scenario: build a rustls ClientConfig from minimal material with no
    /// custom CAs, no system trust store, and no client identity.
    /// Guarantees: the function succeeds without panicking even when the root
    /// store is empty and no client auth is configured.
    #[tokio::test]
    async fn build_config_from_material_with_empty_material() {
        crate::crypto::ensure_crypto_provider();

        let material = LoadedClientTlsMaterial {
            server_name: None,
            include_system_ca: false,
            strict_identity_validation: false,
            ca_pems: vec![],
            client_identity: None,
        };

        let result = build_rustls_client_config_from_material(&material).await;
        assert!(
            result.is_ok(),
            "empty material must still produce a ClientConfig: {result:?}",
        );
    }
}
