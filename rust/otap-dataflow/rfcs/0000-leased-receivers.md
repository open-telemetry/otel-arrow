---
Proposal Name: leased-receivers
Start Date: 2026-12-11
RFC PR: open-telemetry/otel-arrow#5116
Tracking Issue: open-telemetry/otel-arrow#5113; related issues open-telemetry/otel-arrow#3918, open-telemetry/otel-arrow#4001
---

# RFC 0000: Distributed Leased Receivers

## Summary

Multiple `otap-dataflow` replicas running identical pipeline configurations need
cross-process coordination so pull and polling receivers do not duplicate source
reads or corrupt checkpoints. This RFC introduces a provider-neutral
`LeaseProvider` extension capability, a Kubernetes `coordination.k8s.io/v1`
`Lease` backend (`urn:otel:extension:kubernetes_lease`), fenced ACK-driven
checkpoint installation, and membership-aware soft load balancing. Each leased
source has at most one active owner across replicas, fails closed on local
monotonic validity deadlines, and hands off gracefully during scale-out or pod
failover while preserving core-local PData execution.

```mermaid
flowchart TB
    subgraph R1["Collector replica A"]
        E1["kubernetes_lease extension<br/>LeaseProvider + membership heartbeat"]
        N1["Database receiver (ACTIVE)<br/>LeaseGuard + fenced CheckpointStore"]
        E1 <-->|Capability binding| N1
        N1 -->|OTAP PData| D1["Local processors / exporters"]
        D1 -.->|Ack / Nack| N1
    end
    subgraph R2["Collector replica B"]
        E2["kubernetes_lease extension<br/>LeaseProvider + membership heartbeat"]
        N2["Database receiver (STANDBY)<br/>Awaiting lease or rebalance"]
        E2 <-->|Capability binding| N2
    end
    K8S["Coordination backend (Kubernetes Lease API)<br/>Authoritative source Leases + advisory heartbeat Leases"]
    FS["Shared durable CheckpointStore<br/>Revisioned atomic no-replace + fencing token"]
    DB["External database source"]

    E1 <-->|Acquire / renew / release| K8S
    E2 <-->|Heartbeat / contend| K8S
    N1 -->|Read-only poll| DB
    N1 <-->|Load / fenced install| FS
```

Source leases are the sole authority for polling, emission, and checkpoint
commits. Advisory membership heartbeats guide load distribution without ever
granting ownership.

## Motivation

Push receivers sit cleanly behind a network load balancer across stateless
Collector pods. Pull and polling receivers -- starting with the [database
polling receivers][db-polling-rfc] (`oracle`, `postgresql`, `sql_server`,
`mysql`) -- must instead divide external sources among replicas.

### Polling background

In `otap-dataflow`, `otap-df-scraper` is the shared database-neutral runtime
behind the vendor SQL receivers. Rather than `OFFSET` paging, incremental
queries use **keyset pagination**, asking for ordered rows strictly after the
last downstream-acknowledged cursor persisted in `CheckpointStore`. Because many
events can share one timestamp, cursors pair `(timestamp, tie_breaker)` -- for
example, if a page ends at `(10:00:00Z, id=101)` while `(10:00:00Z, id=102)`
also exists, `ts > 10:00:00Z` would skip `102` and `ts >= 10:00:00Z` would
replay `101`, whereas `(ts, id) > (10:00:00Z, 101)` resumes exact progress at
`102`.

Today, `otap-df-scraper` guards checkpoint namespaces with `SourceLease`: a
process-local `HashSet` plus an OS advisory file lock (`flock`). That guard:

- fails pipeline startup on standby instances instead of waiting for failover;
- cannot coordinate pods without shared POSIX advisory file locking;
- provides no bounded TTL expiry when a remote replica hangs or loses network;
- cannot rebalance multiple configured sources across a scaling replica set.

Meanwhile, [`WorkCoordinator`][rfc-0009] coordinates instances of a node across
CPU cores **within a single OS process**, explicitly leaving cross-process
ownership out of scope. Deploying two pods with `WorkCoordinator` alone creates
two independent coordinators that duplicate every poll. `otap-dataflow` needs a
cross-replica ownership and fencing layer that works standalone for single-core
source pipelines today and composes cleanly above `WorkCoordinator` for
multi-core pods tomorrow.

## Guide-level explanation

Pipeline authors declare a lease backend once under `extensions` and bind it on
participating receivers under `capabilities`:

```yaml
extensions:
  receiver_leases:
    type: urn:otel:extension:kubernetes_lease
    config:
      namespace: otel-arrow
      name_prefix: otap-receiver
      lease_duration: 30s
      renew_interval: 10s
      retry_interval: 2s
      api_timeout: 5s
      balancing:
        enabled: true
        pool_id: receiver-leases
        headroom_percent: 10
        minimum_headroom: 1
        heartbeat_interval: 5s
        membership_timeout: 20s
        stability_window: 30s
        release_interval: 10s
        handoff_timeout: 30s

nodes:
  oracle-audit:
    type: urn:otel:receiver:oracle
    capabilities:
      lease_provider: receiver_leases
    config:
      source_id: oracle-audit
  oracle-authn:
    type: urn:otel:receiver:oracle
    capabilities:
      lease_provider: receiver_leases
    config:
      source_id: oracle-authn
  # ... additional configured receiver nodes / source partitions bound to receiver_leases
```

Receivers without a `lease_provider` binding retain their existing single-node
`SourceLease` behavior unchanged.

A **source** is one configured query or source partition (`source_id`), not an
entire database server and not a replica copy of a node. Pool size `m` counts
the distinct canonical `LeaseKey`s bound to `receiver_leases` (for example, `m =
2` above); deploying the same YAML on 3 pods or multiple cores does **not**
increase `m` -- all replicas register the same keys and compete for them. (With
`m = 1` source across 3 pods, 1 pod is `Active` and 2 stay in `Standby`.)

### Responsibilities and terms

- **Canonical `LeaseKey`** identifies one logical source across replicas from
  `(pipeline_group, pipeline, receiver_node, source_id)`, excluding pod UID,
  PID, core ID, and filesystem mount path.
- **Source Lease** is the authoritative lock for one `LeaseKey`. Only its holder
  may poll, emit batches, or commit checkpoints.
- **`FencingToken`** identifies one exact ownership generation and stays
  constant across renewals of that generation. Takeover produces a new token.
- **`LeaseGuard`** tracks local monotonic validity (`valid_until`) and exposes
  `Active`, `Relinquishing`, and `Lost` lifecycle transitions.
- **Membership heartbeat Lease** advertises one live replica in a balancing
  pool. Heartbeats inform soft load targets (`retention_target` and
  `acquisition_target`) and never authorize source work.
- **Standby readiness**: a replica able to heartbeat and contend for leases
  reports ready to the engine controller even while owning zero active sources,
  so standby pods pass Kubernetes readiness probes.

### Lifecycle at a glance

```mermaid
stateDiagram-v2
    [*] --> Standby: Register LeaseKey + local guard
    Standby --> Active: Acquire source Lease + load checkpoint
    Active --> Active: Poll -> Emit -> Ack -> Fenced checkpoint
    Active --> Relinquishing: Soft-balance handoff requested
    Relinquishing --> Standby: In-flight Ack/Nack settled + exact release
    Active --> Lost: Local monotonic validity cutoff or foreign fencing token
    Relinquishing --> Lost: Handoff deadline or lease validity expires
    Lost --> Standby: Cancel/join active query + discard uncommitted state
```

When a third replica joins a 2-pod cluster configured with `m = 8` distinct
receiver sources bound to `receiver_leases` (`4 / 4`), membership stabilizes
after `stability_window`. Over-target pods relinquish one low-affinity source
every `release_interval`, renewing its lease while in-flight batches settle
before releasing ownership so the cluster converges to `3 / 3 / 2` without
duplicate reads or stalled pipelines.

## Reference-level explanation

### Capability contract and canonical identity

`otap-df-engine` defines a provider-neutral `lease_provider` capability under
`crates/engine/src/capability/`. Neither `otap-df-scraper` nor receiver nodes
depend on Kubernetes crates or types.

| Type | Role |
| --- | --- |
| `LeaseKey` | Canonical source identity `(group_id, pipeline_id, node_id, source_id)` validated against empty segments and secret material. |
| `FencingToken` | Opaque generation digest (`SHA-256` of backend generation tuple), stable across renewals of one acquisition. |
| `LeaseRegistration` | Build-time registration contributing `LeaseKey` to the pool's deduplicated `RegisteredLeaseKeys` set (`m`). |
| `LeaseGuard` | Owned handle exposing `fencing_token()`, `state()`, `effective_deadline()`, `changed()` notifications, and explicit async `release()`. |
| `LeaseState` | `Active { valid_until }`, `Relinquishing { valid_until, handoff_deadline }`, or `Lost { reason }`. |

One physical source partition must map to one canonical `LeaseKey` across
concurrently deployed configurations. Checkpoint compatibility fingerprints
already reject incompatible SQL or watermark changes on the same `source_id`.

### Monotonic validity and clock-skew-safe expiry

Wall-clock skew across nodes must never allow two active owners. Both holders
and contenders measure elapsed intervals strictly on `std::time::Instant`:

1. **Holder cutoff**: before starting an acquisition or renewal request, the
   provider records `op_start = Instant::now()`. On success, local validity is
   `valid_until = op_start + lease_duration` (never `response_time +
   lease_duration`). Slow API responses shrink remaining local validity rather
   than extending it.
2. **Timing invariant**: configuration validation enforces
   `renew_interval + 3 * api_timeout < lease_duration` (for example,
   `10s + 3 * 5s < 30s`), budgeting sequential `GET` + conditional `UPDATE`
   retries plus a fail-closed stop margin.
3. **Effective deadline**: during graceful handoff,
   `effective_deadline = min(lease_valid_until, handoff_deadline)`. Renewals
   keep extending `lease_valid_until` while draining without reverting
   `Relinquishing` back to `Active`.
4. **Contender takeover**: a standby contender never subtracts holder
   `renewTime` from its own wall clock. Instead, it observes a Lease's
   `resourceVersion` at local `Instant` `t0` and attempts conditional takeover
   only after that exact `resourceVersion` remains unchanged for the advertised
   `leaseDurationSeconds`.

### Kubernetes Lease backend

`otap-df-contrib-extensions` adds feature-gated
`urn:otel:extension:kubernetes_lease` using `coordination.k8s.io/v1` `Lease`
objects in a single namespace with minimal RBAC (`get`, `list`, `create`,
`update` -- no `delete` required).

| Lease class | Naming and metadata | Concurrency rule |
| --- | --- | --- |
| Source Lease | `<name_prefix>-<slug>-<sha256_64>`; random per-process holder ID | `resourceVersion` CAS; `FencingToken = SHA256(uid, leaseTransitions, holderIdentity, acquireTime)` |
| Heartbeat Lease | Pool-labeled per-process Lease (`pool_id` hash, no source names) | Periodic renewal (`heartbeat_interval`); unchanged `resourceVersion` expires locally after `membership_timeout` |

Renewals and voluntary releases verify the full generation tuple before
updating, preventing a delayed old owner from renewing or releasing a lease
already acquired by a successor. To survive committed Kubernetes mutations whose
HTTP responses were lost in transit, per-key cancellation-safe mutexes record an
in-flight claim before `create`/`update` and reconcile ambiguous transport
errors against the exact pending holder generation before retrying.

HTTP `400`/`401`/`403`/`422` responses fail terminally as configuration or RBAC
errors; timeouts, transport errors, and `5xx` responses retry until
`effective_deadline` and then transition the guard to `Lost`.

### Membership-aware soft load balancing

Each extension instance tracks `m` registered `LeaseKey`s and `n` live pool
members from periodic heartbeat Lease snapshots (`STARTING` ->
`HEARTBEAT_CONFIRMED` -> `SNAPSHOT_CONFIRMED` -> `READY`). Targets are computed
locally without a central leader:

```text
average            = m / max(n, 1)
retention_target   = ceil(average)
percentage_target  = ceil(average * (1 + headroom_percent / 100))
acquisition_target = min(m, max(retention_target + minimum_headroom, percentage_target))
```

- **Acquisition gate**: standby receivers contend only while
  `owned + in_flight < acquisition_target`, retrying with randomized jitter up
  to `retry_interval`. Headroom lets surviving pods absorb orphaned sources
  immediately after a crash before membership converges.
- **Gradual relinquishment**: once membership stays unchanged for
  `stability_window`, a pod with `owned > retention_target` transitions at most
  one deterministically scored low-affinity guard to `Relinquishing` every
  `release_interval` and applies a per-epoch cooldown so it does not immediately
  re-claim the released source.
- **Stale membership fallback**: if heartbeat listing fails past freshness
  bounds, balancing acquisition gates and shedding pause while active source
  leases continue renewing normally.

### Receiver execution and fenced checkpoints

`DatabaseReceiver` in `otap-df-scraper` integrates `LeaseGuard` around its
existing single-page-in-flight ACK loop:

1. Acquire process-local `SourceLease` (preserving intra-process safety) and
   enter `Standby` while remaining responsive to engine `NodeControlMsg`.
2. Acquire distributed `LeaseGuard`, load the latest checkpoint from shared
   `CheckpointStore`, validate `config_fingerprint`, and open the query session.
3. Check `guard.is_valid()` before starting a poll, before emitting a batch
   (tagged with an ownership-isolated batch ID), and upon receiving downstream
   `Ack`/`Nack`.
4. Extend `CheckpointStore` (schema v2, backward-readable from v1) to persist
   `fencing_token: Option<FencingToken>` alongside monotonic `revision`,
   `source_id`, `config_fingerprint`, `cursor`, and `checksum`.
5. Install revision `N + 1` via same-directory temp write, `fsync`, and **atomic
   no-replace** linking (`hard_link` / `renameat2(RENAME_NOREPLACE)` / Windows
   non-replacing rename semantics) rather than blind overwrite `rename`.
6. If revision `N + 1` already exists with a foreign `FencingToken`, treat the
   conflict as immediate ownership loss (`Lost`), discard in-memory state,
   cancel/join the worker thread within `WORKER_STOP_TIMEOUT`, and return to
   `Standby`. If the worker misses its stop deadline, trigger existing process
   containment rather than releasing the guard early.

### Relationship to `WorkCoordinator` (RFC 0009)

`LeaseProvider` and [`WorkCoordinator`][rfc-0009] (initial implementation in
[#4664][pr-4664], motivated by [#4001][source-epic]) solve orthogonal axes of
the coordination problem and are designed to compose rather than compete:

| Dimension | `WorkCoordinator` (RFC 0009 / #4664) | Leased Receivers (this RFC) |
| --- | --- | --- |
| Coordination boundary | Intra-process across thread-per-core instances of one node | Cross-process across independent Collector pods / VMs |
| Configuration model | Node-declared internal service (`CoordinatorDeclarationsFn`) | Explicit `extensions:` instance bound via `capabilities:` (`lease_provider`) |
| Assignment style | Centralized push/offer from one local host thread (`replace_catalog`) | Decentralized pull/claim with TTL expiry and advisory soft balancing |
| Failure isolation (Basic) | Any participant failure or hung release stops the logical pipeline | Lease loss cancels one source and returns it to `Standby`; pod stays healthy |
| Progress fencing | Planned `FencedProgress` / `ProgressWriter` (not yet in #4664) | Generation `FencingToken` + atomic no-replace `CheckpointStore` v2 |

**Where `WorkCoordinator` helps:**
With `LeaseProvider` alone, each leased database source in OTAP's
thread-per-core runtime requires a single-core source pipeline (`core_count: 1`)
because replicating the receiver across `C` cores in one pod causes `C - 1`
instances to hit the process-local guard or contend against their own pod. Once
paired with `WorkCoordinator`, **one replica-level `WorkCoordinator` host** can
acquire pod-level `LeaseGuard`s from `LeaseProvider` (maintaining one heartbeat
and renewal loop per pod) and fan leased sources out across local per-core
`WorkParticipant`s:

```mermaid
flowchart TB
    K8S["External LeaseProvider (Tier 1: cross-replica)"]
    subgraph Pod["One multi-core Collector replica"]
        WC["Node WorkCoordinator<br/>Acquires pod-level LeaseGuards -> populates local catalog"]
        C0["Core 0 WorkParticipant<br/>Polls Source A"]
        C1["Core 1 WorkParticipant<br/>Polls Source B"]
        WC -->|Local Grant (subordinate to FencingToken)| C0
        WC -->|Local Grant (subordinate to FencingToken)| C1
    end
    K8S <-->|FencingToken + LeaseGuard| WC
```

This realizes the unified authorization chain described in [#4001][source-epic]:
external `FencingToken` -> local `AssignmentGrant` term -> `CheckpointStore`
revision.

**How `WorkCoordinator` needs to be extended for two-tier composition:**

1. **Capability and `StateDirectory` binding for coordinator hosts**: in #4664,
   `CoordinatorDeclarationsFn` (`fn(&NodeUserConfig)`) and host startup have no
   access to pipeline `capabilities` (`lease_provider`) or `StateDirectory`.
   Coordinator hosts need typed read access to bound shared extension
   capabilities so a host can drive `LeaseProvider`.
2. **Per-grant invalidation and monotonic deadlines on `AdmissionTicket`**: in
   #4664, `Revoke` stops new admissions while `AdmissionTicket::is_valid()` only
   flips on whole-domain failure, stopping the entire logical pipeline. External
   lease expiry (`Lost`) requires invalidating **only** the expired grant's
   tickets and enforcing `effective_deadline` per grant while sibling grants and
   standby participants keep running (`Cooperative` profile).
3. **Catalog retirement notifications / epoch refresh**: re-acquiring a
   relinquished `WorkId` under a new `FencingToken` updates its grant metadata.
   `CoordinatorRuntime` needs an explicit retirement-complete event (or fenced
   metadata refresh) rather than blind polling after `replace_catalog` removal.
4. **Subordinate external fencing in `AssignmentBackend` / `ProgressWriter`**:
   `Fleet` currently hardcodes `InMemoryBackend`; `FencedProgress` should carry
   an optional upstream `FencingToken` through grant activation and checkpoint
   commits so stale-pod writes are rejected even if local core state is intact.

### Telemetry and diagnostics

Metrics use bounded low-cardinality attributes (never `source_id`, `LeaseKey`,
pod UID, or SQL text): registered source count, live member count, membership
epoch and staleness, retention/acquisition targets, owned/in-flight/standby/
relinquishing counts, lease acquisitions/contentions/renewals/losses, handoff
durations, and fenced checkpoint conflicts.

## Drawbacks

- Control-plane traffic scales with `O(replicas)` heartbeats and `O(leased
  sources)` renewals; large fleets (hundreds of sources) require tuned intervals
  or future Kubernetes `watch` optimization.
- Kubernetes `Lease` ownership and filesystem `CheckpointStore` writes do not
  form a single cross-system ACID transaction; safety relies on conservative
  monotonic validity margins plus atomic no-replace revision conflicts until
  lease-native transactional checkpoint backends are used.
- Shared durable checkpoint storage (for example, RWX persistent volumes or a
  shared store backend) is required across pods for zero-gap cursor continuity
  on failover.

## Rationale and alternatives

| Approach | Tradeoff |
| --- | --- |
| `LeaseProvider` extension capability + per-source Lease (proposed) | Decouples receivers from Kubernetes, reuses YAML `extensions:` across nodes, fails closed on clock-skew-safe monotonic cutoffs, and composes cleanly above `WorkCoordinator`. |
| Extend `WorkCoordinator` directly into a cross-pod raft/consensus service | Couples intra-core scheduling to distributed cluster membership and duplicates Kubernetes/cloud coordination primitives inside the Collector. |
| StatefulSet static ordinal sharding | Requires distinct per-pod configs or external templating; pod failure leaves shards unpolled until replacement pod reschedules on healthy storage. |
| Advisory filesystem `flock` (`SourceLease` alone) | Fails on object stores and network filesystems with weak lock recovery; provides no soft balancing or bounded TTL takeover on hung nodes. |

## Prior art

- [Database polling receivers RFC #3918][db-polling-rfc] and shared `scraper`
  runtime (`CheckpointStore`, `SourceLease`, `DatabaseReceiver`).
- [Source coordination epic #4001][source-epic] and [RFC 0009:
  `WorkCoordinator`][rfc-0009] ([#4664][pr-4664]).
- Kubernetes `client-go` `leaderelection` (optimistic `resourceVersion`
  cas-loop and local monotonic elapsed-observation expiry) and existing
  [`k8s_service_account_token_auth`][k8s-auth-ext] extension patterns.
- OpenTelemetry Collector Target Allocator (centralized scrape distribution vs.
  decentralized lease contention with soft-balancing targets).

## Unresolved questions

- Finalize whether `CheckpointStore` v2 retains transparent v1 read-upgrade
  support or makes a clean schema cut before database receivers stabilize.
- Specify the deterministic low-affinity scoring function (for example,
  rendezvous hash rank `(pool_epoch, holder_id, lease_key)`) used to pick which
  source to relinquish when `owned > retention_target`.
- Confirm the minimum atomic no-replace filesystem/storage qualification matrix
  (local POSIX, NFSv4, SMB/Windows, cloud file mounts) and fallback behavior.
- Decide whether `LeaseProvider` should be engine- or group-scoped in addition
  to pipeline-scoped once higher-scoped extensions land ([#4001][source-epic]).

## Future possibilities

- **Azure Blob and database-backed `LeaseProvider` extensions**: support VMSS
  and non-Kubernetes deployments using Azure Blob leases (`ETag` + lease IDs) or
  relational lease tables behind the same `lease_provider` capability.
- **Weighted soft balancing**: replace unit receiver counts with smoothed query
  duration/row-rate weights to mitigate hot-source skew.
- **Kubernetes `watch` + relist**: replace periodic heartbeat `list` polling at
  high replica counts.
- **Two-phase Plan-and-Execute range polling**: reuse `LeaseProvider` for
  planner leader election and per-range task execution leases so multiple pods
  and cores can poll a single high-volume database source in parallel.

[db-polling-rfc]: https://github.com/open-telemetry/otel-arrow/issues/3918
[source-epic]: https://github.com/open-telemetry/otel-arrow/issues/4001
[rfc-0009]: ./0009-work-coordinator.md
[pr-4664]: https://github.com/open-telemetry/otel-arrow/pull/4664
[k8s-auth-ext]: ../crates/contrib-extensions/src/k8s_service_account_token_auth/mod.rs
