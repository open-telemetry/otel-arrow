# Kubernetes Attributes Processor (`k8sattributes`)

## Metadata

- Type: `processor:k8sattributes` (`urn:otel:processor:k8sattributes`)
- Feature gate: `k8sattributes`
- Stability: Experimental

## Overview

The Kubernetes Attributes Processor enriches incoming telemetry (logs, metrics,
and traces) with Kubernetes pod metadata polled from the node-local kubelet
`/pods` HTTP(S) endpoint. Polling the node-local kubelet avoids cluster-wide
Kubernetes API server watch load (matching GKE's `Use_Kubelet: On` model) and
keeps hot-path batch enrichment strictly in-memory with zero network I/O.

When a pod is not yet in the cache or kubelet is temporarily unreachable,
telemetry passes through unmodified without dropping data.

## Configuration

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `kubelet_endpoint` | string \| null | `null` (`https://<HOST_IP>:10250/pods`) | Kubelet `/pods` URL. Supports engine `${env:VAR}` substitution; when omitted, reads `HOST_IP` (bracketing IPv6). |
| `token_file` | string \| null | `"/var/run/secrets/kubernetes.io/serviceaccount/token"` | Bearer token file re-read on each refresh (supports projected token rotation). Set to `null` to disable. |
| `ca_file` | string \| null | `null` | Optional PEM CA bundle used to verify kubelet's TLS certificate. |
| `insecure_skip_verify` | bool | `false` | Skip kubelet TLS certificate verification (useful for self-signed kubelet certs). |
| `refresh_interval` | duration | `"30s"` | Interval between background kubelet `/pods` cache refreshes. |
| `request_timeout` | duration | `"5s"` | Timeout for each kubelet `/pods` HTTP request. |
| `pod_association.sources` | list | `["resource_attributes", "log_file_path"]` | Ordered pod association strategies (`resource_attributes` or `log_file_path`). |
| `pod_association.file_path_attribute` | string | `"log.file.path"` | Attribute key parsed for `/var/log/containers/...` or `/var/log/pods/...` paths. |
| `extract.pod_uid` | bool | `true` | Emit `k8s.pod.uid`. |
| `extract.node_name` | bool | `true` | Emit `k8s.node.name`. |
| `extract.owner_references` | bool | `true` | Emit `k8s.deployment.name`, `k8s.replicaset.name`, `k8s.statefulset.name`, `k8s.daemonset.name`, `k8s.job.name`, and `k8s.replicationcontroller.name`. |
| `extract.labels.prefix` | string | `"k8s.pod.label."` | Attribute key prefix for extracted pod labels. |
| `extract.labels.all` | bool | `false` | Extract every pod label when `true`. |
| `extract.labels.allowlist` | list | `[]` | Explicit pod label keys to extract when `all` is `false`. |

## Examples

### GKE DaemonSet with Node-Local Kubelet

Inject `HOST_IP` via the Kubernetes Downward API (`status.hostIP`) and pair
`k8sattributes` with `filelog` to enrich container logs:

```yaml
nodes:
  filelog:
    type: receiver:filelog
    config:
      include:
        - /var/log/containers/*.log

  k8sattributes:
    type: processor:k8sattributes
    config:
      kubelet_endpoint: "https://${env:HOST_IP}:10250/pods"
      token_file: "/var/run/secrets/kubernetes.io/serviceaccount/token"
      insecure_skip_verify: true
      refresh_interval: "30s"
      pod_association:
        sources:
          - log_file_path
          - resource_attributes
      extract:
        pod_uid: true
        node_name: true
        owner_references: true
        labels:
          prefix: "k8s.pod.label."
          allowlist:
            - app
            - env
```

## Telemetry

Metric set `processor.k8sattributes`:

- `cache.hits` (`{resource}`) - Resource pod lookups satisfied from the
  in-memory cache.
- `cache.misses` (`{resource}`) - Resource pod lookups that missed the
  in-memory cache.
- `refresh.successes` (`{refresh}`) - Successful background kubelet `/pods`
  refreshes.
- `refresh.failures` (`{refresh}`) - Failed background kubelet `/pods`
  refreshes.

## Limits

- Only pods scheduled on the node serving `kubelet_endpoint` are present in the
  cache; telemetry originating from other nodes passes through unenriched.
- Multi-pod `filelog` batches split `resource.id` per distinct pod up to the
  OTAP `u16` resource ID limit (65,535 distinct resources per batch).

## Related Docs

- [Contrib Nodes Catalog](../../../README.md)
- [Configuration Guide](../../../../../docs/configuration.md)
