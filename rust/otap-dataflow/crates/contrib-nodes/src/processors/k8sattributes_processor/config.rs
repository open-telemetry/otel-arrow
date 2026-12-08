// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Configuration for the Kubernetes Attributes Processor (`k8sattributes`).

use otel_arrow_dfe_config::error::Error as ConfigError;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::time::Duration;

/// Default environment variable consulted for the node IP when `kubelet_endpoint` is omitted.
pub const DEFAULT_HOST_IP_ENV: &str = "HOST_IP";

/// Default kubelet HTTPS port used when building an endpoint from `HOST_IP`.
pub const DEFAULT_KUBELET_PORT: u16 = 10250;

/// Default Kubernetes projected service-account bearer token path.
pub const DEFAULT_TOKEN_FILE: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";

/// Default metadata cache refresh interval (30s, matching GKE `Kube_Meta_Cache_TTL`).
pub const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// Default HTTP request timeout when polling kubelet `/pods`.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Default attribute key inspected when resolving pod identity from container log paths.
pub const DEFAULT_FILE_PATH_ATTRIBUTE: &str = "log.file.path";

/// Default attribute prefix applied to extracted pod labels.
pub const DEFAULT_LABEL_PREFIX: &str = "k8s.pod.label.";

/// Configuration for the kubelet-backed Kubernetes Attributes Processor.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Optional kubelet `/pods` HTTP(S) endpoint URL.
    ///
    /// Supports engine-level `${env:VAR}` substitution in YAML configs (for example
    /// `https://${env:HOST_IP}:10250/pods`). When omitted, defaults to
    /// `https://<HOST_IP>:10250/pods` using the `HOST_IP` environment variable (automatically
    /// bracketing IPv6 literals).
    #[serde(default)]
    pub kubelet_endpoint: Option<String>,

    /// Optional path to a bearer token file sent as `Authorization: Bearer <token>`.
    /// Re-read on each refresh so projected Kubernetes service-account tokens rotate seamlessly.
    /// Set explicitly to `null` to disable bearer authentication.
    #[serde(default = "default_token_file")]
    pub token_file: Option<String>,

    /// Optional PEM CA bundle file used to verify the kubelet TLS certificate.
    #[serde(default)]
    pub ca_file: Option<String>,

    /// Disable TLS server certificate verification when connecting to kubelet.
    /// Useful when kubelet serves a self-signed certificate without a mounted CA bundle.
    #[serde(default)]
    pub insecure_skip_verify: bool,

    /// Interval between background kubelet `/pods` cache refreshes.
    #[serde(default = "default_refresh_interval", with = "humantime_serde")]
    pub refresh_interval: Duration,

    /// Per-request timeout for kubelet `/pods` HTTP calls.
    #[serde(default = "default_request_timeout", with = "humantime_serde")]
    pub request_timeout: Duration,

    /// Rules controlling how incoming telemetry is associated with a Kubernetes pod.
    #[serde(default)]
    pub pod_association: PodAssociationConfig,

    /// Metadata fields extracted from cached pods into resource attributes.
    #[serde(default)]
    pub extract: ExtractConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            kubelet_endpoint: None,
            token_file: default_token_file(),
            ca_file: None,
            insecure_skip_verify: false,
            refresh_interval: default_refresh_interval(),
            request_timeout: default_request_timeout(),
            pod_association: PodAssociationConfig::default(),
            extract: ExtractConfig::default(),
        }
    }
}

/// Strategy used to associate incoming telemetry with a `(namespace, pod_name)` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PodAssociationSource {
    /// Read `k8s.namespace.name` and `k8s.pod.name` from existing resource attributes.
    ResourceAttributes,
    /// Parse `(namespace, pod_name, container_name)` from a containerd/kubelet log file path.
    LogFilePath,
}

/// Configuration for associating telemetry records with cached Kubernetes pods.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PodAssociationConfig {
    /// Ordered list of association sources evaluated until one matches.
    #[serde(default = "default_association_sources")]
    pub sources: Vec<PodAssociationSource>,

    /// Attribute key holding the container log file path (checked on log attributes, then
    /// resource attributes). Defaults to `"log.file.path"`.
    #[serde(default = "default_file_path_attribute")]
    pub file_path_attribute: String,
}

impl Default for PodAssociationConfig {
    fn default() -> Self {
        Self {
            sources: default_association_sources(),
            file_path_attribute: default_file_path_attribute(),
        }
    }
}

/// Controls which pod metadata fields are copied onto resource attributes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractConfig {
    /// Emit `k8s.pod.uid`.
    #[serde(default = "default_true")]
    pub pod_uid: bool,

    /// Emit `k8s.node.name`.
    #[serde(default = "default_true")]
    pub node_name: bool,

    /// Emit workload owner attributes (`k8s.deployment.name`, `k8s.replicaset.name`,
    /// `k8s.statefulset.name`, `k8s.daemonset.name`, `k8s.job.name`,
    /// `k8s.replicationcontroller.name`).
    #[serde(default = "default_true")]
    pub owner_references: bool,

    /// Pod label extraction settings.
    #[serde(default)]
    pub labels: LabelsConfig,
}

impl Default for ExtractConfig {
    fn default() -> Self {
        Self {
            pod_uid: true,
            node_name: true,
            owner_references: true,
            labels: LabelsConfig::default(),
        }
    }
}

/// Controls which Kubernetes pod labels are exported as resource attributes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabelsConfig {
    /// Prefix prepended to each extracted label key (default: `"k8s.pod.label."`).
    #[serde(default = "default_label_prefix")]
    pub prefix: String,

    /// When `true`, extract every label present on the pod.
    #[serde(default)]
    pub all: bool,

    /// Explicit allowlist of label keys to extract (ignored when `all` is `true`).
    #[serde(default)]
    pub allowlist: Vec<String>,
}

impl Default for LabelsConfig {
    fn default() -> Self {
        Self {
            prefix: default_label_prefix(),
            all: false,
            allowlist: Vec::new(),
        }
    }
}

impl LabelsConfig {
    /// Returns `true` if a pod label with the given key should be extracted.
    #[must_use]
    pub fn should_extract(&self, key: &str) -> bool {
        self.all || self.allowlist.iter().any(|allowed| allowed == key)
    }

    /// Returns `true` if any pod labels are configured for extraction.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.all || !self.allowlist.is_empty()
    }
}

fn default_token_file() -> Option<String> {
    Some(DEFAULT_TOKEN_FILE.to_string())
}

const fn default_refresh_interval() -> Duration {
    DEFAULT_REFRESH_INTERVAL
}

const fn default_request_timeout() -> Duration {
    DEFAULT_REQUEST_TIMEOUT
}

fn default_association_sources() -> Vec<PodAssociationSource> {
    vec![
        PodAssociationSource::ResourceAttributes,
        PodAssociationSource::LogFilePath,
    ]
}

fn default_file_path_attribute() -> String {
    DEFAULT_FILE_PATH_ATTRIBUTE.to_string()
}

fn default_label_prefix() -> String {
    DEFAULT_LABEL_PREFIX.to_string()
}

const fn default_true() -> bool {
    true
}

impl Config {
    /// Validates static configuration invariants without requiring runtime environment variables.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if let Some(endpoint) = &self.kubelet_endpoint {
            let _ = validate_kubelet_url(endpoint)?;
        }

        if self.refresh_interval.is_zero() {
            return Err(ConfigError::InvalidUserConfig {
                error: "refresh_interval must be greater than zero".to_string(),
            });
        }
        if self.request_timeout.is_zero() {
            return Err(ConfigError::InvalidUserConfig {
                error: "request_timeout must be greater than zero".to_string(),
            });
        }
        if self.pod_association.sources.is_empty() {
            return Err(ConfigError::InvalidUserConfig {
                error: "pod_association.sources cannot be empty".to_string(),
            });
        }
        if self.pod_association.file_path_attribute.trim().is_empty() {
            return Err(ConfigError::InvalidUserConfig {
                error: "pod_association.file_path_attribute cannot be empty".to_string(),
            });
        }
        if self.extract.labels.is_enabled() && self.extract.labels.prefix.is_empty() {
            return Err(ConfigError::InvalidUserConfig {
                error: "extract.labels.prefix cannot be empty when label extraction is enabled"
                    .to_string(),
            });
        }
        if let Some(token_file) = &self.token_file
            && token_file.trim().is_empty()
        {
            return Err(ConfigError::InvalidUserConfig {
                error: "token_file cannot be empty when specified (set to null to disable)"
                    .to_string(),
            });
        }
        if let Some(ca_file) = &self.ca_file
            && ca_file.trim().is_empty()
        {
            return Err(ConfigError::InvalidUserConfig {
                error: "ca_file cannot be empty when specified".to_string(),
            });
        }
        if self.insecure_skip_verify && self.ca_file.is_some() {
            return Err(ConfigError::InvalidUserConfig {
                error: "cannot set both insecure_skip_verify and ca_file".to_string(),
            });
        }

        Ok(())
    }

    /// Resolves and validates the kubelet `/pods` URL, falling back to `HOST_IP` when omitted.
    pub(super) fn resolve_kubelet_endpoint(&self) -> Result<Url, ConfigError> {
        self.resolve_kubelet_endpoint_with(|name| std::env::var(name))
    }

    fn resolve_kubelet_endpoint_with<F>(&self, lookup: F) -> Result<Url, ConfigError>
    where
        F: Fn(&str) -> Result<String, std::env::VarError>,
    {
        if let Some(endpoint) = &self.kubelet_endpoint {
            return validate_kubelet_url(endpoint);
        }

        let raw_host = lookup(DEFAULT_HOST_IP_ENV).map_err(|_| ConfigError::InvalidUserConfig {
            error: format!(
                "kubelet_endpoint is not set and environment variable '{DEFAULT_HOST_IP_ENV}' is not set"
            ),
        })?;
        let host = raw_host.trim();
        if host.is_empty() {
            return Err(ConfigError::InvalidUserConfig {
                error: format!(
                    "environment variable '{DEFAULT_HOST_IP_ENV}' used for default kubelet_endpoint is empty"
                ),
            });
        }
        // Reject authority/path/query/fragment delimiters so an untrusted env value cannot
        // redirect requests or leak bearer tokens to another host.
        if host
            .chars()
            .any(|c| matches!(c, '@' | '/' | '?' | '#' | '\\') || c.is_whitespace())
        {
            return Err(ConfigError::InvalidUserConfig {
                error: format!(
                    "environment variable '{DEFAULT_HOST_IP_ENV}' contains invalid host characters"
                ),
            });
        }

        let formatted_host = match host.parse::<IpAddr>() {
            Ok(IpAddr::V6(v6)) => format!("[{v6}]"),
            _ => host.to_string(),
        };
        validate_kubelet_url(&format!(
            "https://{formatted_host}:{DEFAULT_KUBELET_PORT}/pods"
        ))
    }
}

/// Validates a kubelet endpoint URL: `http`/`https`, non-empty host, and no embedded credentials.
pub(super) fn validate_kubelet_url(raw: &str) -> Result<Url, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::InvalidUserConfig {
            error: "kubelet_endpoint cannot be empty".to_string(),
        });
    }
    let url = Url::parse(trimmed).map_err(|e| ConfigError::InvalidUserConfig {
        error: format!("invalid kubelet_endpoint URL '{trimmed}': {e}"),
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ConfigError::InvalidUserConfig {
            error: format!(
                "kubelet_endpoint must use 'http' or 'https' scheme, got '{}'",
                url.scheme()
            ),
        });
    }
    if url.host_str().is_none() {
        return Err(ConfigError::InvalidUserConfig {
            error: format!("kubelet_endpoint URL '{trimmed}' must include a host"),
        });
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ConfigError::InvalidUserConfig {
            error: "kubelet_endpoint must not embed userinfo credentials".to_string(),
        });
    }
    Ok(url)
}

/// Returns a log-safe representation of a kubelet URL without query string or fragment.
pub(super) fn sanitize_endpoint_for_log(url: &Url) -> String {
    let mut sanitized = url.clone();
    let _ = sanitized.set_username("");
    let _ = sanitized.set_password(None);
    sanitized.set_query(None);
    sanitized.set_fragment(None);
    sanitized.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Scenario: Constructing the default `k8sattributes` processor configuration.
    /// Guarantees: Default field values match documented defaults and pass static validation.
    #[test]
    fn test_default_config_is_valid() {
        let cfg = Config::default();
        assert!(cfg.kubelet_endpoint.is_none());
        assert_eq!(cfg.token_file.as_deref(), Some(DEFAULT_TOKEN_FILE));
        assert_eq!(cfg.refresh_interval, Duration::from_secs(30));
        assert_eq!(cfg.request_timeout, Duration::from_secs(5));
        assert!(!cfg.insecure_skip_verify);
        assert!(cfg.extract.pod_uid);
        assert!(cfg.extract.node_name);
        assert!(cfg.extract.owner_references);
        assert!(!cfg.extract.labels.is_enabled());
        assert!(cfg.validate().is_ok());
    }

    /// Scenario: Deserializing a fully customized `k8sattributes` JSON configuration.
    /// Guarantees: Custom durations, association sources, and label allowlists deserialize cleanly.
    #[test]
    fn test_deserialize_custom_config() {
        let raw = json!({
            "kubelet_endpoint": "http://127.0.0.1:10255/pods",
            "token_file": null,
            "insecure_skip_verify": true,
            "refresh_interval": "15s",
            "request_timeout": "2s",
            "pod_association": {
                "sources": ["log_file_path"],
                "file_path_attribute": "log.file.path"
            },
            "extract": {
                "pod_uid": true,
                "node_name": false,
                "owner_references": true,
                "labels": {
                    "prefix": "pod.label.",
                    "allowlist": ["app", "env"]
                }
            }
        });
        let cfg: Config = serde_json::from_value(raw).expect("valid json");
        assert!(cfg.validate().is_ok());
        assert_eq!(
            cfg.kubelet_endpoint.as_deref(),
            Some("http://127.0.0.1:10255/pods")
        );
        assert!(cfg.token_file.is_none());
        assert!(cfg.insecure_skip_verify);
        assert_eq!(cfg.refresh_interval, Duration::from_secs(15));
        assert_eq!(cfg.request_timeout, Duration::from_secs(2));
        assert_eq!(
            cfg.pod_association.sources,
            vec![PodAssociationSource::LogFilePath]
        );
        assert!(!cfg.extract.node_name);
        assert!(cfg.extract.labels.should_extract("app"));
        assert!(!cfg.extract.labels.should_extract("other"));
    }

    /// Scenario: Validating invalid `Config` fields and unknown nested JSON keys.
    /// Guarantees: Static validation and `deny_unknown_fields` reject every invalid combination.
    #[test]
    fn test_rejects_unknown_fields_and_invalid_values() {
        for raw in [
            json!({"bogus": true}),
            json!({"pod_association": {"bogus": true}}),
            json!({"extract": {"bogus": true}}),
            json!({"extract": {"labels": {"bogus": true}}}),
        ] {
            let parsed: Result<Config, _> = serde_json::from_value(raw);
            assert!(parsed.is_err());
        }

        let cases: Vec<(&str, Config)> = vec![
            (
                "empty endpoint",
                Config {
                    kubelet_endpoint: Some("   ".to_string()),
                    ..Config::default()
                },
            ),
            (
                "unsupported scheme",
                Config {
                    kubelet_endpoint: Some("ftp://127.0.0.1/pods".to_string()),
                    ..Config::default()
                },
            ),
            (
                "embedded userinfo",
                Config {
                    kubelet_endpoint: Some("https://user:pass@127.0.0.1:10250/pods".to_string()),
                    ..Config::default()
                },
            ),
            (
                "zero refresh interval",
                Config {
                    refresh_interval: Duration::ZERO,
                    ..Config::default()
                },
            ),
            (
                "zero request timeout",
                Config {
                    request_timeout: Duration::ZERO,
                    ..Config::default()
                },
            ),
            (
                "empty association sources",
                Config {
                    pod_association: PodAssociationConfig {
                        sources: Vec::new(),
                        ..PodAssociationConfig::default()
                    },
                    ..Config::default()
                },
            ),
            (
                "empty file_path_attribute",
                Config {
                    pod_association: PodAssociationConfig {
                        file_path_attribute: "   ".to_string(),
                        ..PodAssociationConfig::default()
                    },
                    ..Config::default()
                },
            ),
            (
                "empty label prefix when all enabled",
                Config {
                    extract: ExtractConfig {
                        labels: LabelsConfig {
                            prefix: String::new(),
                            all: true,
                            allowlist: Vec::new(),
                        },
                        ..ExtractConfig::default()
                    },
                    ..Config::default()
                },
            ),
            (
                "empty label prefix when allowlist enabled",
                Config {
                    extract: ExtractConfig {
                        labels: LabelsConfig {
                            prefix: String::new(),
                            all: false,
                            allowlist: vec!["app".to_string()],
                        },
                        ..ExtractConfig::default()
                    },
                    ..Config::default()
                },
            ),
            (
                "empty token_file",
                Config {
                    token_file: Some("  ".to_string()),
                    ..Config::default()
                },
            ),
            (
                "empty ca_file",
                Config {
                    ca_file: Some("  ".to_string()),
                    ..Config::default()
                },
            ),
            (
                "both insecure_skip_verify and ca_file",
                Config {
                    ca_file: Some("/etc/ssl/ca.pem".to_string()),
                    insecure_skip_verify: true,
                    ..Config::default()
                },
            ),
        ];

        for (label, cfg) in cases {
            assert!(
                cfg.validate().is_err(),
                "expected validation failure for case: {label}"
            );
        }

        // Empty label prefix is permitted when label extraction is disabled.
        let disabled_labels = Config {
            extract: ExtractConfig {
                labels: LabelsConfig {
                    prefix: String::new(),
                    all: false,
                    allowlist: Vec::new(),
                },
                ..ExtractConfig::default()
            },
            ..Config::default()
        };
        assert!(disabled_labels.validate().is_ok());
    }

    /// Scenario: Resolving the default kubelet endpoint from `HOST_IP` and sanitizing URLs for logs.
    /// Guarantees: IPv4 resolves directly, IPv6 is bracketed, injection/empty/missing `HOST_IP`
    /// fails, and query/fragment portions are stripped before logging.
    #[test]
    fn test_resolve_default_endpoint_from_host_ip() {
        let cfg = Config::default();

        let ipv4 = cfg
            .resolve_kubelet_endpoint_with(|key| {
                if key == DEFAULT_HOST_IP_ENV {
                    Ok(" 10.0.0.5\n".to_string())
                } else {
                    Err(std::env::VarError::NotPresent)
                }
            })
            .expect("resolves IPv4 HOST_IP");
        assert_eq!(ipv4.as_str(), "https://10.0.0.5:10250/pods");

        let ipv6 = cfg
            .resolve_kubelet_endpoint_with(|_| Ok("fd00::1".to_string()))
            .expect("brackets IPv6 HOST_IP");
        assert_eq!(ipv6.as_str(), "https://[fd00::1]:10250/pods");

        assert!(
            cfg.resolve_kubelet_endpoint_with(|_| Ok("   ".to_string()))
                .is_err()
        );
        assert!(
            cfg.resolve_kubelet_endpoint_with(|_| Ok("x@attacker.example/pods#".to_string()))
                .is_err()
        );
        assert!(
            cfg.resolve_kubelet_endpoint_with(|_| Err(std::env::VarError::NotPresent))
                .is_err()
        );

        let url = validate_kubelet_url("https://10.0.0.5:10250/pods?token=secret#frag")
            .expect("valid url");
        assert_eq!(
            sanitize_endpoint_for_log(&url),
            "https://10.0.0.5:10250/pods"
        );
    }
}
