// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Configuration for the Kubernetes Attributes Processor (`k8sattributes`).

use otel_arrow_dfe_config::error::Error as ConfigError;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Default kubelet `/pods` endpoint template using the Downward API `HOST_IP` variable.
pub const DEFAULT_KUBELET_ENDPOINT: &str = "https://${HOST_IP}:10250/pods";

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
    /// Kubelet `/pods` HTTP(S) endpoint URL. Supports `${ENV_VAR}` placeholders
    /// (for example `https://${HOST_IP}:10250/pods`).
    #[serde(default = "default_kubelet_endpoint")]
    pub kubelet_endpoint: String,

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
            kubelet_endpoint: default_kubelet_endpoint(),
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

fn default_kubelet_endpoint() -> String {
    DEFAULT_KUBELET_ENDPOINT.to_string()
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
        let endpoint = self.kubelet_endpoint.trim();
        if endpoint.is_empty() {
            return Err(ConfigError::InvalidUserConfig {
                error: "kubelet_endpoint cannot be empty".to_string(),
            });
        }
        if !endpoint.starts_with("http://") && !endpoint.starts_with("https://") {
            return Err(ConfigError::InvalidUserConfig {
                error: format!(
                    "kubelet_endpoint must start with 'http://' or 'https://', got '{endpoint}'"
                ),
            });
        }
        validate_env_placeholders(endpoint)?;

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
        if let Some(ca_file) = &self.ca_file
            && ca_file.trim().is_empty()
        {
            return Err(ConfigError::InvalidUserConfig {
                error: "ca_file cannot be empty when specified".to_string(),
            });
        }

        Ok(())
    }

    /// Expands `${VAR}` placeholders in `kubelet_endpoint` using process environment variables.
    pub fn resolve_kubelet_endpoint(&self) -> Result<String, ConfigError> {
        expand_env_vars(self.kubelet_endpoint.trim(), |name| std::env::var(name))
    }
}

fn validate_env_placeholders(input: &str) -> Result<(), ConfigError> {
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find('}') else {
            return Err(ConfigError::InvalidUserConfig {
                error: format!("unclosed environment variable placeholder in '{input}'"),
            });
        };
        let var_name = &after_open[..end];
        if var_name.is_empty()
            || !var_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(ConfigError::InvalidUserConfig {
                error: format!(
                    "invalid environment variable placeholder '${{{var_name}}}' in '{input}'"
                ),
            });
        }
        rest = &after_open[end + 1..];
    }
    Ok(())
}

fn expand_env_vars<F>(input: &str, lookup: F) -> Result<String, ConfigError>
where
    F: Fn(&str) -> Result<String, std::env::VarError>,
{
    validate_env_placeholders(input)?;
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let end = after_open
            .find('}')
            .expect("placeholder syntax validated above");
        let var_name = &after_open[..end];
        let val = lookup(var_name).map_err(|_| ConfigError::InvalidUserConfig {
            error: format!(
                "environment variable '{var_name}' referenced by kubelet_endpoint is not set"
            ),
        })?;
        if val.trim().is_empty() {
            return Err(ConfigError::InvalidUserConfig {
                error: format!(
                    "environment variable '{var_name}' referenced by kubelet_endpoint is empty"
                ),
            });
        }
        out.push_str(val.trim());
        rest = &after_open[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_default_config_is_valid() {
        let cfg = Config::default();
        assert_eq!(cfg.kubelet_endpoint, DEFAULT_KUBELET_ENDPOINT);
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
        assert_eq!(cfg.kubelet_endpoint, "http://127.0.0.1:10255/pods");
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

    #[test]
    fn test_rejects_unknown_fields_and_invalid_values() {
        let unknown: Result<Config, _> = serde_json::from_value(json!({"bogus": true}));
        assert!(unknown.is_err());

        let mut cfg = Config {
            kubelet_endpoint: "ftp://127.0.0.1/pods".to_string(),
            ..Config::default()
        };
        assert!(cfg.validate().is_err());

        cfg.kubelet_endpoint = "https://${HOST_IP:10250/pods".to_string();
        assert!(cfg.validate().is_err());

        cfg.kubelet_endpoint = "https://127.0.0.1:10250/pods".to_string();
        cfg.refresh_interval = Duration::ZERO;
        assert!(cfg.validate().is_err());

        cfg.refresh_interval = Duration::from_secs(10);
        cfg.pod_association.sources.clear();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_expand_env_vars() {
        let resolved = expand_env_vars("https://${HOST_IP}:10250/pods", |key| {
            if key == "HOST_IP" {
                Ok("10.0.0.5".to_string())
            } else {
                Err(std::env::VarError::NotPresent)
            }
        })
        .expect("expands HOST_IP");
        assert_eq!(resolved, "https://10.0.0.5:10250/pods");

        let missing = expand_env_vars("https://${HOST_IP}:10250/pods", |_| {
            Err(std::env::VarError::NotPresent)
        });
        assert!(missing.is_err());
    }
}
