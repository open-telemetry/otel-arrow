// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Lightweight kubelet `/pods` JSON poller, log-path parser, and single-threaded pod metadata cache.

use super::config::{Config, ExtractConfig, sanitize_endpoint_for_log};
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_engine::entity_context::inherit_node_context;
use otel_arrow_dfe_otap::tls_utils::{read_file_with_limit_async, read_file_with_limit_sync};
use regex::Regex;
use reqwest::{Certificate, Url, redirect};
use serde::Deserialize;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

/// Hard cap on kubelet `/pods` HTTP response bodies (32 MiB) to bound memory use.
pub(super) const MAX_KUBELET_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Regex for `/var/log/pods/<namespace>_<pod_name>_<pod_uid>/<container_name>/<restart>.log*`
/// (including Windows backslash separators).
static VAR_LOG_PODS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:[/\\]|^)pods[/\\]([^/\\_]+)_([^/\\_]+)_([^/\\]+)[/\\]([^/\\]+)[/\\][^/\\]+$")
        .expect("static pods path regex must compile")
});

/// Regex for `/var/log/containers/<pod_name>_<namespace>_<container_name>-<container_id>.log*`
/// (including Windows backslash separators).
static VAR_LOG_CONTAINERS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:[/\\]|^)containers[/\\]([^/\\_]+)_([^/\\_]+)_([^/\\.]+)-([0-9a-fA-F]+)\.log(?:\..+)?$",
    )
    .expect("static containers path regex must compile")
});

/// Pod and container identity parsed from a kubelet or containerd log file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LogPathIdentity {
    /// Kubernetes namespace name.
    pub(super) namespace: String,
    /// Kubernetes pod name.
    pub(super) pod_name: String,
    /// Kubernetes container name.
    pub(super) container_name: String,
}

/// Parses `(namespace, pod_name, container_name)` from standard Kubernetes container log paths.
///
/// Supports both containerd/CRI symlink paths (`/var/log/containers/<pod>_<ns>_<container>-<cid>.log`)
/// and kubelet pod log paths (`/var/log/pods/<ns>_<pod>_<uid>/<container>/<n>.log`).
#[must_use]
pub(super) fn parse_k8s_log_path(path: &str) -> Option<LogPathIdentity> {
    if let Some(caps) = VAR_LOG_CONTAINERS_RE.captures(path) {
        return Some(LogPathIdentity {
            pod_name: caps.get(1)?.as_str().to_string(),
            namespace: caps.get(2)?.as_str().to_string(),
            container_name: caps.get(3)?.as_str().to_string(),
        });
    }
    if let Some(caps) = VAR_LOG_PODS_RE.captures(path) {
        return Some(LogPathIdentity {
            namespace: caps.get(1)?.as_str().to_string(),
            pod_name: caps.get(2)?.as_str().to_string(),
            container_name: caps.get(4)?.as_str().to_string(),
        });
    }
    None
}

/// Workload controller owning a pod, extracted from `metadata.ownerReferences`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WorkloadOwner {
    /// Pod owned by a ReplicaSet, optionally with an inferred Deployment name.
    ReplicaSet {
        /// ReplicaSet name.
        name: String,
        /// Deployment name inferred by stripping the pod-template-hash suffix when present.
        deployment_name: Option<String>,
    },
    /// Pod owned directly by a Deployment.
    Deployment(String),
    /// Pod owned by a StatefulSet.
    StatefulSet(String),
    /// Pod owned by a DaemonSet.
    DaemonSet(String),
    /// Pod owned by a Job.
    Job(String),
    /// Pod owned by a ReplicationController.
    ReplicationController(String),
}

/// Compact metadata extracted for one pod from a kubelet `/pods` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PodMetadata {
    /// Pod UID (`metadata.uid`).
    pub(super) uid: String,
    /// Node name (`spec.nodeName`).
    pub(super) node_name: Option<String>,
    /// Primary workload controller owner (`metadata.ownerReferences`).
    pub(super) owner: Option<WorkloadOwner>,
    /// Pod labels (`metadata.labels`).
    pub(super) labels: BTreeMap<String, String>,
}

impl PodMetadata {
    /// Materializes configured OpenTelemetry semantic-convention resource attributes for this pod.
    #[must_use]
    pub(super) fn to_resource_attributes(&self, extract: &ExtractConfig) -> Vec<(String, String)> {
        let mut attrs = Vec::new();

        if extract.pod_uid && !self.uid.is_empty() {
            attrs.push(("k8s.pod.uid".to_string(), self.uid.clone()));
        }

        if extract.node_name
            && let Some(node_name) = &self.node_name
            && !node_name.is_empty()
        {
            attrs.push(("k8s.node.name".to_string(), node_name.clone()));
        }

        if extract.owner_references
            && let Some(owner) = &self.owner
        {
            match owner {
                WorkloadOwner::ReplicaSet {
                    name,
                    deployment_name,
                } => {
                    attrs.push(("k8s.replicaset.name".to_string(), name.clone()));
                    if let Some(deploy) = deployment_name {
                        attrs.push(("k8s.deployment.name".to_string(), deploy.clone()));
                    }
                }
                WorkloadOwner::Deployment(name) => {
                    attrs.push(("k8s.deployment.name".to_string(), name.clone()));
                }
                WorkloadOwner::StatefulSet(name) => {
                    attrs.push(("k8s.statefulset.name".to_string(), name.clone()));
                }
                WorkloadOwner::DaemonSet(name) => {
                    attrs.push(("k8s.daemonset.name".to_string(), name.clone()));
                }
                WorkloadOwner::Job(name) => {
                    attrs.push(("k8s.job.name".to_string(), name.clone()));
                }
                WorkloadOwner::ReplicationController(name) => {
                    attrs.push(("k8s.replicationcontroller.name".to_string(), name.clone()));
                }
            }
        }

        if extract.labels.is_enabled() {
            let builtin_count = attrs.len();
            for (key, value) in &self.labels {
                if extract.labels.should_extract(key) {
                    let attr_key = format!("{}{}", extract.labels.prefix, key);
                    if !attrs[..builtin_count].iter().any(|(k, _)| k == &attr_key) {
                        attrs.push((attr_key, value.clone()));
                    }
                }
            }
        }

        attrs
    }
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct PodList {
    // Kubernetes Go `PodList` serializes `"items": null` on empty nodes.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    items: Vec<Pod>,
}

#[derive(Debug, Deserialize)]
struct Pod {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    metadata: PodObjectMeta,
    #[serde(default)]
    spec: Option<PodSpec>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PodObjectMeta {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    namespace: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    uid: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    labels: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    owner_references: Vec<OwnerReference>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PodSpec {
    #[serde(default)]
    node_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OwnerReference {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    kind: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default)]
    controller: Option<bool>,
}

/// Parses a kubelet `/pods` JSON `PodList` response into a compact map keyed by
/// `(namespace, pod_name)`.
pub(super) fn parse_pod_list(
    body: &[u8],
) -> Result<HashMap<(String, String), PodMetadata>, String> {
    let pod_list: PodList = serde_json::from_slice(body)
        .map_err(|e| format!("failed to parse kubelet /pods JSON: {e}"))?;

    let mut pods = HashMap::with_capacity(pod_list.items.len());
    for pod in pod_list.items {
        if pod.metadata.namespace.is_empty() || pod.metadata.name.is_empty() {
            continue;
        }

        let node_name = pod.spec.and_then(|s| s.node_name).filter(|n| !n.is_empty());
        let owner = resolve_owner(&pod.metadata.owner_references, &pod.metadata.labels);

        let _ = pods.insert(
            (pod.metadata.namespace, pod.metadata.name),
            PodMetadata {
                uid: pod.metadata.uid,
                node_name,
                owner,
                labels: pod.metadata.labels,
            },
        );
    }

    Ok(pods)
}

fn resolve_owner(
    refs: &[OwnerReference],
    labels: &BTreeMap<String, String>,
) -> Option<WorkloadOwner> {
    // Prefer the controller ownerReference when present; otherwise fall back to the first
    // recognized workload controller kind so preceding custom CRDs do not mask it.
    if let Some(controller) = refs
        .iter()
        .find(|r| r.controller == Some(true) && !r.name.is_empty())
    {
        return owner_from_ref(controller, labels);
    }
    refs.iter()
        .filter(|r| !r.name.is_empty())
        .find_map(|r| owner_from_ref(r, labels))
}

fn owner_from_ref(
    owner: &OwnerReference,
    labels: &BTreeMap<String, String>,
) -> Option<WorkloadOwner> {
    match owner.kind.as_str() {
        "ReplicaSet" => Some(WorkloadOwner::ReplicaSet {
            deployment_name: infer_deployment_from_replicaset(&owner.name, labels),
            name: owner.name.clone(),
        }),
        "Deployment" => Some(WorkloadOwner::Deployment(owner.name.clone())),
        "StatefulSet" => Some(WorkloadOwner::StatefulSet(owner.name.clone())),
        "DaemonSet" => Some(WorkloadOwner::DaemonSet(owner.name.clone())),
        "Job" => Some(WorkloadOwner::Job(owner.name.clone())),
        "ReplicationController" => Some(WorkloadOwner::ReplicationController(owner.name.clone())),
        _ => None,
    }
}

/// Infers a Deployment name from a ReplicaSet name (`<deployment>-<pod-template-hash>`).
///
/// Uses the pod's `pod-template-hash` label when present for exact matching, falling back to
/// stripping a 5..=10 character lowercase alphanumeric hash suffix containing at least one digit
/// so standalone ReplicaSets like `api-server` or `web-canary` do not produce false positives.
fn infer_deployment_from_replicaset(
    replicaset_name: &str,
    labels: &BTreeMap<String, String>,
) -> Option<String> {
    if let Some(hash) = labels.get("pod-template-hash") {
        if hash.is_empty() {
            return None;
        }
        let prefix = replicaset_name.strip_suffix(hash)?.strip_suffix('-')?;
        return (!prefix.is_empty()).then(|| prefix.to_string());
    }

    let (prefix, suffix) = replicaset_name.rsplit_once('-')?;
    if !prefix.is_empty()
        && (5..=10).contains(&suffix.len())
        && suffix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && suffix.bytes().any(|b| b.is_ascii_digit())
    {
        Some(prefix.to_string())
    } else {
        None
    }
}

/// Pre-materialized pod attribute snapshot shared between the background poller and hot path.
///
/// Indexed as `namespace -> pod_name -> [(attr_key, attr_value)]` so hot-path lookups take
/// borrowed `&str` slices with zero heap allocations.
#[derive(Debug, Default)]
pub(super) struct PodCacheSnapshot {
    pods: HashMap<String, HashMap<String, Vec<(String, String)>>>,
}

impl PodCacheSnapshot {
    /// Looks up pre-materialized resource attributes for `(namespace, pod_name)`.
    #[must_use]
    pub(super) fn get(&self, namespace: &str, pod_name: &str) -> Option<&[(String, String)]> {
        self.pods
            .get(namespace)
            .and_then(|ns_pods| ns_pods.get(pod_name))
            .map(Vec::as_slice)
    }
}

/// Core-local counters updated by the kubelet poller and drained during telemetry collection.
#[derive(Debug, Default)]
pub(super) struct PollerStats {
    refresh_successes: Cell<u64>,
    refresh_failures: Cell<u64>,
    unreachable_logged: Cell<bool>,
    token_warn_logged: Cell<bool>,
}

impl PollerStats {
    /// Drains accumulated `(refresh_successes, refresh_failures)` deltas since the last call.
    pub(super) fn take_deltas(&self) -> (u64, u64) {
        (
            self.refresh_successes.replace(0),
            self.refresh_failures.replace(0),
        )
    }
}

/// Core-local in-memory pod metadata cache backed by an immutable `Rc<PodCacheSnapshot>`.
#[derive(Clone)]
pub(super) struct PodCache {
    snapshot: Rc<RefCell<Rc<PodCacheSnapshot>>>,
    stats: Rc<PollerStats>,
    #[cfg(test)]
    refresh_seq: Rc<watch::Sender<u64>>,
}

impl PodCache {
    /// Creates an empty pod cache.
    #[must_use]
    pub(super) fn new() -> Self {
        #[cfg(test)]
        let (refresh_seq, _) = watch::channel(0u64);
        Self {
            snapshot: Rc::new(RefCell::new(Rc::new(PodCacheSnapshot::default()))),
            stats: Rc::new(PollerStats::default()),
            #[cfg(test)]
            refresh_seq: Rc::new(refresh_seq),
        }
    }

    /// Returns a cloned handle to the current immutable cache snapshot without blocking network I/O.
    #[must_use]
    pub(super) fn snapshot(&self) -> Rc<PodCacheSnapshot> {
        Rc::clone(&self.snapshot.borrow())
    }

    /// Replaces the cached pod metadata snapshot.
    pub(super) fn replace(&self, next: PodCacheSnapshot) {
        *self.snapshot.borrow_mut() = Rc::new(next);
    }

    /// Returns the shared poller telemetry counters.
    #[must_use]
    pub(super) fn stats(&self) -> &Rc<PollerStats> {
        &self.stats
    }

    /// Subscribes to completed refresh sequence numbers (incremented after cache and stats update).
    #[cfg(test)]
    pub(super) fn subscribe_refreshes(&self) -> watch::Receiver<u64> {
        self.refresh_seq.subscribe()
    }

    #[cfg(test)]
    fn notify_refresh_completed(&self) {
        self.refresh_seq.send_modify(|seq| *seq += 1);
    }
}

impl Default for PodCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Builds the `reqwest::Client` configured for kubelet `/pods` polling.
pub(super) fn build_http_client(config: &Config) -> Result<reqwest::Client, ConfigError> {
    if !otel_arrow_dfe_otap::crypto::is_crypto_provider_installed() {
        return Err(ConfigError::InvalidUserConfig {
            error: "k8sattributes processor requires a rustls CryptoProvider, but none is \
                    installed. Build with exactly one of the crypto-* features (crypto-ring, \
                    crypto-aws-lc, crypto-openssl, crypto-symcrypt) and ensure \
                    otel_arrow_dfe_otap::crypto::install_crypto_provider() runs at startup."
                .to_string(),
        });
    }

    // Bypass ambient HTTP_PROXY/HTTPS_PROXY and disallow redirects so node-local kubelet
    // requests and projected bearer tokens can never be forwarded off-node.
    let mut builder = reqwest::Client::builder()
        .use_rustls_tls()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .connect_timeout(config.request_timeout)
        .timeout(config.request_timeout);

    if config.insecure_skip_verify {
        otel_warn!("k8sattributes_processor.insecure_tls_enabled");
        builder = builder.danger_accept_invalid_certs(true);
    }

    if let Some(ca_file) = &config.ca_file {
        let ca_pem =
            read_file_with_limit_sync(Path::new(ca_file)).map_err(|e| ConfigError::InvalidUserConfig {
                error: format!("failed to read ca_file '{ca_file}': {e}"),
            })?;
        let certs =
            Certificate::from_pem_bundle(&ca_pem).map_err(|e| ConfigError::InvalidUserConfig {
                error: format!("failed to parse PEM certificate bundle in ca_file '{ca_file}': {e}"),
            })?;
        if certs.is_empty() {
            return Err(ConfigError::InvalidUserConfig {
                error: format!("ca_file '{ca_file}' does not contain any PEM certificates"),
            });
        }
        builder = builder.tls_certs_merge(certs);
    }

    builder.build().map_err(|e| ConfigError::InvalidUserConfig {
        error: format!("failed to construct kubelet HTTP client: {e}"),
    })
}

/// Background kubelet `/pods` poller state.
pub(super) struct KubeletPoller {
    client: reqwest::Client,
    endpoint: Url,
    log_endpoint: String,
    token_file: Option<String>,
    refresh_interval: Duration,
    extract: ExtractConfig,
    cache: PodCache,
}

impl KubeletPoller {
    /// Creates a new kubelet poller sharing `cache`.
    #[must_use]
    pub(super) fn new(
        client: reqwest::Client,
        endpoint: Url,
        token_file: Option<String>,
        refresh_interval: Duration,
        extract: ExtractConfig,
        cache: PodCache,
    ) -> Self {
        let log_endpoint = sanitize_endpoint_for_log(&endpoint);
        Self {
            client,
            endpoint,
            log_endpoint,
            token_file,
            refresh_interval,
            extract,
            cache,
        }
    }

    /// Spawns the periodic background refresh task on the pipeline's `LocalRuntime` while
    /// inheriting the current node telemetry context.
    #[must_use]
    pub(super) fn spawn(self) -> (watch::Sender<bool>, JoinHandle<()>) {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let handle = tokio::task::spawn_local(inherit_node_context(async move {
            // Perform an initial fetch immediately, interrupting promptly on shutdown.
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown_rx) => return,
                _ = self.refresh_once() => {}
            }

            let mut interval = tokio::time::interval(self.refresh_interval);
            interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
            // Consume the immediate first tick since we already ran the initial fetch above.
            let _ = interval.tick().await;

            loop {
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown_rx) => break,
                    _ = interval.tick() => {
                        tokio::select! {
                            biased;
                            _ = wait_for_shutdown(&mut shutdown_rx) => break,
                            _ = self.refresh_once() => {}
                        }
                    }
                }
            }
        }));
        (shutdown_tx, handle)
    }

    /// Performs a single `/pods` HTTP fetch and updates the local cache on success.
    pub(super) async fn refresh_once(&self) -> bool {
        let succeeded = match self.fetch_snapshot().await {
            Ok(snapshot) => {
                self.cache.replace(snapshot);
                self.cache
                    .stats
                    .refresh_successes
                    .set(self.cache.stats.refresh_successes.get().saturating_add(1));
                if self.cache.stats.unreachable_logged.replace(false) {
                    otel_info!(
                        "k8sattributes_processor.kubelet_recovered",
                        endpoint = self.log_endpoint.as_str()
                    );
                }
                true
            }
            Err(error) => {
                self.cache
                    .stats
                    .refresh_failures
                    .set(self.cache.stats.refresh_failures.get().saturating_add(1));
                if !self.cache.stats.unreachable_logged.replace(true) {
                    otel_warn!(
                        "k8sattributes_processor.kubelet_unreachable",
                        endpoint = self.log_endpoint.as_str(),
                        error = error.as_str()
                    );
                }
                false
            }
        };
        #[cfg(test)]
        self.cache.notify_refresh_completed();
        succeeded
    }

    async fn fetch_snapshot(&self) -> Result<PodCacheSnapshot, String> {
        let mut req = self.client.get(self.endpoint.clone());

        if let Some(token_file) = &self.token_file {
            match read_token_file(token_file).await {
                Ok(token) => {
                    req = req.bearer_auth(token);
                    self.cache.stats.token_warn_logged.set(false);
                }
                Err(err) => {
                    if !self.cache.stats.token_warn_logged.replace(true) {
                        otel_warn!(
                            "k8sattributes_processor.token_read_failed",
                            path = token_file.as_str(),
                            error = err.as_str()
                        );
                    }
                    // Fail closed when token authentication is configured so we never issue
                    // unauthenticated requests or mask a broken token mount.
                    return Err(format!("failed to load kubelet token '{token_file}': {err}"));
                }
            }
        }

        let resp = req
            .send()
            .await
            .map_err(|e| format!("kubelet HTTP request failed: {e}"))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(format!("kubelet returned HTTP status {status}"));
        }

        let body = read_bounded_body(resp, MAX_KUBELET_RESPONSE_BYTES).await?;

        let parsed = parse_pod_list(&body)?;
        let mut pods: HashMap<String, HashMap<String, Vec<(String, String)>>> = HashMap::new();
        for ((namespace, pod_name), meta) in parsed {
            let attrs = meta.to_resource_attributes(&self.extract);
            let _ = pods.entry(namespace).or_default().insert(pod_name, attrs);
        }

        Ok(PodCacheSnapshot { pods })
    }
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&stop| stop).await;
}

async fn read_token_file(path: &str) -> Result<String, String> {
    let bytes = read_file_with_limit_async(Path::new(path))
        .await
        .map_err(|e| e.to_string())?;
    let raw = String::from_utf8(bytes).map_err(|e| format!("token file is not valid UTF-8: {e}"))?;
    let token = raw.trim();
    if token.is_empty() {
        return Err("token file is empty".to_string());
    }
    Ok(token.to_string())
}

async fn read_bounded_body(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(format!(
            "kubelet response Content-Length {len} exceeds maximum allowed {max_bytes} bytes"
        ));
    }

    let initial_cap = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(max_bytes));
    let mut body = Vec::with_capacity(initial_cap);

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("failed to read kubelet response body: {e}"))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "kubelet response body exceeds maximum allowed {max_bytes} bytes"
            ));
        }
        body.extend_from_slice(&chunk);
    }

    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processors::k8sattributes_processor::config::LabelsConfig;

    #[test]
    fn test_parse_var_log_containers_path() {
        let path = "/var/log/containers/frontend-7d4b8c9f5b-abcde_prod-ns_my-sidecar-app-0123456789abcdef0123456789abcdef.log";
        let id = parse_k8s_log_path(path).expect("should match container log path");
        assert_eq!(id.namespace, "prod-ns");
        assert_eq!(id.pod_name, "frontend-7d4b8c9f5b-abcde");
        assert_eq!(id.container_name, "my-sidecar-app");

        let rotated = "/var/log/containers/web-0_default_nginx-deadbeef01.log.20261208-120000";
        let id = parse_k8s_log_path(rotated).expect("should match rotated container log path");
        assert_eq!(id.namespace, "default");
        assert_eq!(id.pod_name, "web-0");
        assert_eq!(id.container_name, "nginx");
    }

    #[test]
    fn test_parse_var_log_pods_path() {
        let path = "/var/log/pods/kube-system_coredns-5dd5756b68-7kx2p_12345678-1234-1234-1234-123456789abc/coredns/0.log";
        let id = parse_k8s_log_path(path).expect("should match pod log path");
        assert_eq!(id.namespace, "kube-system");
        assert_eq!(id.pod_name, "coredns-5dd5756b68-7kx2p");
        assert_eq!(id.container_name, "coredns");
    }

    #[test]
    fn test_parse_non_k8s_path_returns_none() {
        assert!(parse_k8s_log_path("/var/log/syslog").is_none());
        assert!(parse_k8s_log_path("/tmp/app.log").is_none());
    }

    #[test]
    fn test_parse_pod_list_owners_and_labels() {
        let json = br#"{
            "kind": "PodList",
            "apiVersion": "v1",
            "items": [
                {
                    "metadata": {
                        "name": "payments-7d4b8c9f5b-xyz12",
                        "namespace": "checkout",
                        "uid": "uid-deploy-1",
                        "labels": {
                            "app": "payments",
                            "env": "prod",
                            "pod-template-hash": "7d4b8c9f5b"
                        },
                        "ownerReferences": [
                            {
                                "kind": "ReplicaSet",
                                "name": "payments-7d4b8c9f5b",
                                "controller": true
                            }
                        ]
                    },
                    "spec": {
                        "nodeName": "gke-cluster-pool-1-node-a"
                    }
                },
                {
                    "metadata": {
                        "name": "postgres-0",
                        "namespace": "db",
                        "uid": "uid-sts-1",
                        "ownerReferences": [
                            {
                                "kind": "StatefulSet",
                                "name": "postgres",
                                "controller": true
                            }
                        ]
                    },
                    "spec": {
                        "nodeName": "gke-cluster-pool-1-node-b"
                    }
                },
                {
                    "metadata": {
                        "name": "fluentbit-abc12",
                        "namespace": "kube-system",
                        "uid": "uid-ds-1",
                        "ownerReferences": [
                            {
                                "kind": "DaemonSet",
                                "name": "fluentbit",
                                "controller": true
                            }
                        ]
                    },
                    "spec": {
                        "nodeName": "gke-cluster-pool-1-node-a"
                    }
                },
                {
                    "metadata": {
                        "name": "",
                        "namespace": "invalid"
                    }
                }
            ]
        }"#;

        let pods = parse_pod_list(json).expect("valid pod list");
        assert_eq!(pods.len(), 3);

        let deploy_pod = pods
            .get(&(
                "checkout".to_string(),
                "payments-7d4b8c9f5b-xyz12".to_string(),
            ))
            .expect("payments pod");
        assert_eq!(deploy_pod.uid, "uid-deploy-1");
        assert_eq!(
            deploy_pod.node_name.as_deref(),
            Some("gke-cluster-pool-1-node-a")
        );
        assert_eq!(
            deploy_pod.owner,
            Some(WorkloadOwner::ReplicaSet {
                name: "payments-7d4b8c9f5b".to_string(),
                deployment_name: Some("payments".to_string()),
            })
        );

        let extract = ExtractConfig {
            pod_uid: true,
            node_name: true,
            owner_references: true,
            labels: LabelsConfig {
                prefix: "k8s.pod.label.".to_string(),
                all: false,
                allowlist: vec!["app".to_string(), "env".to_string()],
            },
        };
        let attrs = deploy_pod.to_resource_attributes(&extract);
        assert!(attrs.contains(&("k8s.pod.uid".to_string(), "uid-deploy-1".to_string())));
        assert!(attrs.contains(&(
            "k8s.node.name".to_string(),
            "gke-cluster-pool-1-node-a".to_string()
        )));
        assert!(attrs.contains(&(
            "k8s.replicaset.name".to_string(),
            "payments-7d4b8c9f5b".to_string()
        )));
        assert!(attrs.contains(&("k8s.deployment.name".to_string(), "payments".to_string())));
        assert!(attrs.contains(&("k8s.pod.label.app".to_string(), "payments".to_string())));
        assert!(attrs.contains(&("k8s.pod.label.env".to_string(), "prod".to_string())));
        assert!(!attrs.iter().any(|(k, _)| k.contains("pod-template-hash")));

        let sts_pod = pods
            .get(&("db".to_string(), "postgres-0".to_string()))
            .expect("statefulset pod");
        assert_eq!(
            sts_pod.owner,
            Some(WorkloadOwner::StatefulSet("postgres".to_string()))
        );

        let ds_pod = pods
            .get(&("kube-system".to_string(), "fluentbit-abc12".to_string()))
            .expect("daemonset pod");
        assert_eq!(
            ds_pod.owner,
            Some(WorkloadOwner::DaemonSet("fluentbit".to_string()))
        );
    }
}
