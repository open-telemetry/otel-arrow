---
Proposal Name: plan-and-execute-polling
Start Date: 2026-12-11
RFC PR: open-telemetry/otel-arrow#0000
Tracking Issue: open-telemetry/otel-arrow#5117; related issues open-telemetry/otel-arrow#5113, open-telemetry/otel-arrow#3918, open-telemetry/otel-arrow#4001
---

# RFC 0000: Time-Sliced Plan-and-Execute Database Polling

## Summary

Single-owner database polling serializes ingestion of a high-volume ordered
table onto one active poller, limiting throughput when catch-up backlogs or peak
insert rates exceed one query stream. This RFC introduces an opt-in, two-phase
**Plan-and-Execute** polling mode in `otap-df-scraper`. An elected planner
freezes a bounded composite-watermark window
`(lower_exclusive, upper_inclusive]` and publishes an immutable manifest of
non-overlapping timestamp-range tasks to a CAS-fenced `PlanStore`. Multiple
executors -- across Collector replicas and/or local CPU cores -- independently
lease tasks, keyset-page their assigned sub-ranges with ACK-gated task
checkpoints, and advance the global source cursor atomically only after all
tasks in the plan complete.

```mermaid
flowchart TB
    DB["Ordered database source<br/>CompositeCursor = (timestamp, tie_breaker)"]
    PL["Elected Planner (1 per source)<br/>Holds source planner Lease"]
    PS["Durable CAS PlanStore<br/>Source cursor + immutable PollPlan + task states"]
    subgraph ExecFleet["Executors (across replicas and/or local WorkCoordinator cores)"]
        E0["Executor 0<br/>Task 0 Lease: (C_low, T1)"]
        E1["Executor 1<br/>Task 1 Lease: [T1, T2)"]
        E2["Executor 2<br/>Task 2 Lease: [T2, C_high]"]
    end

    PL -->|1. Capture upper cursor| DB
    PL -->|2. CAS-publish PollPlan| PS
    PS <-->|3. Claim task + fenced task checkpoints| E0
    PS <-->|3. Claim task + fenced task checkpoints| E1
    PS <-->|3. Claim task + fenced task checkpoints| E2
    E0 & E1 & E2 -->|4. Keyset page -> OTAP PData -> Ack| DB
    PS -->|5. All tasks complete -> fenced global commit to C_high| PL
```

Planning defines **what** bounded work exists; execution leases and local
coordinators determine **who** runs each task. The initial split strategy uses
deterministic even timestamp intervals (`even_timestamp_v1`), while keeping the
`SplitPlanner` trait pluggable for histogram or quantile splitters later.

## Motivation

### Polling background

In `otap-dataflow`, `otap-df-scraper` is the shared database-neutral runtime
behind the vendor SQL receivers (`oracle`, `postgresql`, `sql_server`, `mysql`).
Incremental queries use **keyset pagination** -- querying ordered rows strictly
after the last downstream-acknowledged cursor rather than brittle row `OFFSET`s.
Because multiple rows often share one timestamp, deterministic resumption uses a
composite `(timestamp, tie_breaker)` cursor: if a page ends at
`(10:00:00Z, id=101)` while `(10:00:00Z, id=102)` shares that timestamp, a
timestamp-only filter `ts > 10:00:00Z` skips `102` and `ts >= 10:00:00Z`
duplicates `101`, whereas `(ts > 10:00:00Z) OR (ts = 10:00:00Z AND id > 101)`
resumes cleanly at `102`.

The [database polling runtime][db-polling-rfc] (`otap-df-scraper`) and the
[companion Distributed Leased Receivers RFC][leased-rfc] provide safe
active/passive ownership where one source equals one active poller. That is
sufficient for moderate tables and static pre-partitioned queries, but hits hard
limits on large audit, security, or operational tables:

- **Single-stream bottleneck**: multi-hour maintenance backlogs or bursty write
  volumes cannot scale horizontally across Collector pods or vertically across
  local CPU cores without manual operator SQL partitioning (`MOD`, static shard
  columns) that often breaks index locality on time-ordered tables.
- **Unsafe ad hoc parallelism**: running concurrent pollers without a frozen
  upper bound and tie-breaker-aware boundary predicates either duplicates rows
  at timestamp boundaries or advances a global watermark past unfinished slower
  ranges, causing silent data loss on crash.

Separating watermark window freezing (**Plan**) from parallel range paging
(**Execute**) unlocks elastic multi-replica and multi-core throughput while
preserving at-least-once, ACK-before-checkpoint guarantees.

## Guide-level explanation

Operators opt into two-phase polling on any composite-watermark database
receiver by enabling `planning` alongside `lease_provider`:

```yaml
nodes:
  oracle-audit:
    type: urn:otel:receiver:oracle
    capabilities:
      lease_provider: receiver_leases
    config:
      source_id: oracle-audit
      planning:
        enabled: true
        interval: 30s
        minimum_tasks: 4
        maximum_tasks: 64
        tasks_per_executor: 2
        upper_bound_lag: 30s
        strategy:
          type: even_timestamp
        plan_store:
          directory: ${engine.state_dir}/oracle-plans
      query:
        statement: ...
        interval: 5s
        max_rows_per_poll: 10000
        max_batch_bytes: 10 MiB
        timeout: 2m
      watermark:
        mode: composite
        timestamp: event_ingested_at
        tie_breaker: audit_seq_id
```

When `planning.enabled` is `false` (the default), the receiver runs the standard
single-owner polling loop.

### Core concepts

- **`CompositeCursor`**: lexicographically ordered `(timestamp, tie_breaker)`
  pair identifying an exact deterministic position in the source stream.
- **Planner Lease**: source-scoped lease (`source_id + planner` role) electing
  one planner across the fleet. It authorizes publishing and committing plans in
  `PlanStore`, **never** polling data rows.
- **`PollPlan`**: immutable, revisioned manifest freezing `(lower_exclusive,
  upper_inclusive]` and `1..=maximum_tasks` non-overlapping `PollTask` ranges.
  At most one active plan exists per logical source at a time.
- **Task Lease**: execution lease (`source_id + plan_id + task_id`) granting one
  executor exclusive authority to poll and checkpoint a single `PollTask`.
- **Three-level progress**:
  1. **Page ACK**: downstream `Ack` authorizes advancing a task's cursor.
  2. **Task checkpoint**: fenced CAS update in `PlanStore` records per-task
     progress and terminal `Complete` status so crashes replay at most one page.
  3. **Global plan commit**: once *every* task in `PollPlan` is `Complete`, the
     planner atomically advances the source cursor to `upper_inclusive`.

```mermaid
sequenceDiagram
    participant P as Planner (Planner Lease)
    participant S as PlanStore (CAS + Fencing)
    participant DB as Source Database
    participant X as Executor (Task Lease)
    participant D as Downstream OTAP Pipeline

    P->>S: Load committed source cursor C_low
    P->>DB: Query max eligible cursor C_high (with upper_bound_lag)
    P->>S: CAS create_plan(C_low, C_high, tasks, planner_token)
    X->>S: Load active PollPlan + task state
    loop Keyset pages within task bounds
        X->>DB: Fetch bounded page > task_cursor within task range
        X->>D: Emit OTAP batch (isolated batch_id)
        D-->>X: Final Ack
        X->>S: CAS update_task_checkpoint(task_cursor, task_token)
    end
    X->>S: CAS complete_task(final_stats, task_token)
    P->>S: Observe all tasks Complete -> CAS commit_plan(C_high, planner_token)
```

## Reference-level explanation

### Phase 1: Window capture and `SplitPlanner`

Under an active planner `LeaseGuard`, the planner reads `SourceState` from
`PlanStore`. If no active plan exists, it queries the source adapter for the
greatest eligible `CompositeCursor` strictly above `committed_cursor`, applying
optional `upper_bound_lag` to avoid racing uncommitted late transactions:

```sql
SELECT watermark_ts, tie_breaker
FROM (<validated source query>)
WHERE (watermark_ts > :committed_ts
   OR (watermark_ts = :committed_ts AND tie_breaker > :committed_tie))
  AND watermark_ts <= :max_eligible_ts
ORDER BY watermark_ts DESC, tie_breaker DESC
FETCH FIRST 1 ROW ONLY
```

If no row matches, no plan is created until the next `planning.interval`.
Otherwise, the planner computes target fan-out from live executor membership:

```text
desired_tasks = clamp(
    max(minimum_tasks, live_executor_count * tasks_per_executor),
    1,
    maximum_tasks,
)
```

`even_timestamp_v1` converts lower timestamp `L` and upper timestamp `U` to
integer source ticks (`span = U - L`) and computes interior boundaries
`B[i] = L + floor((span * i) / N)`, deduplicating identical timestamps so
**zero-width tasks are never emitted** and **all rows sharing an identical
timestamp stay inside the same task** (`span == 0` yields `1` task). Once
published to `PlanStore`, task boundaries are immutable until committed or
explicitly reset.

### Exact SQL boundary and paging predicates

Timestamp boundaries partition tasks cleanly without comparing tie-breakers on
interior cuts, while composite cursors govern exact global endpoints and
within-task keyset resumption:

| Task position | Range lower predicate | Range upper predicate | Resumed page predicate |
| --- | --- | --- | --- |
| First task (`i = 0`, `N > 1`) | `(ts > :c_low_ts OR (ts = :c_low_ts AND tie > :c_low_tie))` | `ts < :end_ts` | `(ts > :ckpt_ts OR (ts = :ckpt_ts AND tie > :ckpt_tie))` |
| Middle task (`0 < i < N - 1`) | `ts >= :start_ts` | `ts < :end_ts` | `(ts > :ckpt_ts OR (ts = :ckpt_ts AND tie > :ckpt_tie))` |
| Final task (`i = N - 1`, `N > 1`) | `ts >= :start_ts` | `(ts < :c_high_ts OR (ts = :c_high_ts AND tie <= :c_high_tie))` | `(ts > :ckpt_ts OR (ts = :ckpt_ts AND tie > :ckpt_tie))` |
| Single task (`N = 1`) | Exclusive `C_low` composite predicate | Inclusive `C_high` composite predicate | Exclusive `ckpt` composite predicate |

Every page query orders by `ORDER BY watermark_ts ASC, tie_breaker ASC` with
bounded `FETCH FIRST :max_rows ROWS ONLY`. Together these predicates guarantee
**zero gaps** and **zero overlaps** across `(lower_exclusive, upper_inclusive]`.

### `PlanStore` schema, state machines, and fencing

`LeaseProvider` handles ephemeral coordination; `PlanStore` owns durable plan
and cursor state. Both traits live in `otap-df-scraper`:

```rust
pub struct PollPlan {
    pub source_id: String,
    pub plan_id: PlanId,
    pub revision: u64,
    pub lower_exclusive: CompositeCursor,
    pub upper_inclusive: CompositeCursor,
    pub strategy: SplitStrategy,
    pub tasks: Vec<PollTask>,
    pub config_fingerprint: String,
    pub planner_token: FencingToken,
}

pub struct PollTask {
    pub task_id: TaskId,
    pub start_timestamp_inclusive: Timestamp,
    pub end_timestamp_exclusive: Option<Timestamp>,
    pub plan_upper_inclusive: CompositeCursor,
}
```

The initial filesystem `PlanStore` uses bounded slug+digest directories under
`StateDirectory`:

```text
<plan-root>/<bounded-source-id>/
  source-state.<rev>.json
  plans/<plan-id>/
    manifest.json
    tasks/<task-id>/state.<rev>.json
```

All documents are versioned, checksummed, and installed via atomic no-replace
writes:

- **Plan states**: `Planned -> Executing -> Committing -> Committed` (plus
  terminal `Superseded` / `Failed` under explicit operator reset).
- **Task states**: `Pending -> Leased -> Running -> Complete` (with recovery
  edges `Running -> Relinquishing -> Pending`,
  `Running -> Retryable -> Pending`, and `Running -> Failed`).
- **Dual-role fencing**: `create_plan` and `commit_plan` validate the expected
  plan/source revision and `planner_token`; `update_task_checkpoint` and
  `complete_task` validate the expected task revision and the executor's
  `task_token`. A planner token cannot mutate task checkpoints, and an executor
  token cannot advance the global source cursor.

### Phase 2 & 3: Task execution, soft balancing, and global commit

Executors discover the active `PollPlan` from `PlanStore` and contend for
incomplete tasks using the same membership-aware soft balancing rules as Leased
Receivers (`retention_target = ceil(p / n)` across `p` tasks and `n` live
executors). Oversharding (`tasks_per_executor = 2` by default) gives faster
executors additional tasks when another replica runs a denser time slice,
mitigating `even_timestamp_v1` skew without changing task boundaries mid-plan.

When all tasks reach `Complete`, the active planner verifies every task record's
checksum and completion state, CAS-transitions the plan to `Committing`,
atomically installs `source-state.<rev+1>.json` with `upper_inclusive`, and
marks the plan `Committed`.

| Failure scenario | Recovery behavior |
| --- | --- |
| Planner crashes before/after `create_plan` | Standby acquires planner Lease; either creates a fresh plan from `C_low` or resumes monitoring/committing the immutable active plan. |
| Executor crashes or loses task Lease mid-task | Task Lease expires; surviving executor acquires a new `task_token`, reloads `tasks/<id>/state.<rev>.json`, and resumes from the last ACKed page. |
| Stale executor receives late `Ack` | `PlanStore` rejects stale revision/`task_token`; executor transitions to `Lost` without corrupting task or source state. |
| One task hits permanent error | Global source cursor stays pinned at `C_low` while sibling tasks finish and checkpoint; no rows in the failed sub-range are skipped. |

### Source consistency contract

Freezing `(C_low, C_high]` prevents range gaps across rows visible by `C_high`,
but cannot prevent a database transaction with timestamp `T <= C_high` from
committing *after* the window was planned. Initial rollout therefore requires a
**monotonic commit-ordered ingestion watermark** (or sequence) with optional
`upper_bound_lag` safety delay. Configurations lacking a composite watermark
fail validation when `planning.enabled: true`.

### Relationship to `WorkCoordinator` (RFC 0009)

[`WorkCoordinator`][rfc-0009] ([#4664][pr-4664]) and Plan-and-Execute Polling
address distinct layers that reinforce each other when combined properly:

| Aspect | `WorkCoordinator` (RFC 0009 / #4664) | Plan-and-Execute Polling (this RFC) |
| --- | --- | --- |
| Scope | Intra-process across local CPU cores | Cross-replica + intra-replica across pods and cores |
| Work unit lifetime | Steady-state catalog items (`replace_catalog`) | Ephemeral wave of finite `PollTask`s inside an immutable `PollPlan` |
| Discovery / planning | Every process runs its own `WorkCoordinator` host | Exactly one cluster-wide Planner freezes `(C_low, C_high]` in `PlanStore` |
| Progress semantics | Independent per-`WorkId` or per-batch commits | Three-level hierarchy with an **all-task barrier** before global cursor commit |

**Where `WorkCoordinator` helps:**

1. **Multi-core pod Task Dispatcher (multi-pod + multi-core)**: without
   `WorkCoordinator`, running an 8-core Collector pod as 8 independent executors
   multiplies Kubernetes Lease renewals, membership heartbeats, and `PlanStore`
   polls by `8x` per pod. With `WorkCoordinator`, a single replica-local
   `WorkCoordinator` host watches `PlanStore`, acquires up to the pod's share of
   task `LeaseGuard`s via `LeaseProvider`, and dispatches leased `(plan_id,
   task_id)` items across local per-core `WorkParticipant`s while keeping DB
   sessions, row normalization, and OTAP batch construction strictly core-local
   (`!Send`).
2. **Single-Collector vertical scale-out**: on a single multi-core host without
   Kubernetes, a node's `WorkCoordinator` host can run `SplitPlanner` directly
   against a local `StateDirectory` `PlanStore` and fan `PollTask`s across all
   local pipeline cores -- giving single-node deployments parallel range polling
   for free using the exact same `SplitPlanner` and SQL boundary compiler.

```mermaid
flowchart TB
    PS["Shared PlanStore + LeaseProvider (Tier 1: cluster)"]
    subgraph Pod["Multi-core Collector replica (Tier 2: local)"]
        WC["Receiver WorkCoordinator<br/>Claims pod share of PollTasks -> feeds local catalog"]
        P0["Core 0 WorkParticipant<br/>Executes Task 1"]
        P1["Core 1 WorkParticipant<br/>Executes Task 3"]
        WC -->|Offer / Grant (plan_id, task_id)| P0
        WC -->|Offer / Grant (plan_id, task_id)| P1
    end
    PS <-->|Planner Lease / Task Leases / CAS checkpoints| WC
    P0 & P1 -->|Fenced task checkpoint writes| PS
```

**How `WorkCoordinator` needs to be extended to support Plan-and-Execute:**

1. **Coordinator host access to `capabilities` (`lease_provider`) and
   `StateDirectory`**: required so the host can read `PlanStore` and acquire
   planner/task `LeaseGuard`s (absent in #4664's `CoordinatorDeclarationsFn`).
2. **Finite / wave-oriented task completion in `WorkProtocol`**: `PollTask`s are
   one-shot bounded ranges (`Pending -> Running -> Complete`), unlike unending
   Prometheus targets. `WorkParticipant` and `CoordinatorRuntime` need clean
   participant-initiated completion (`Complete` + retirement receipt) so wave
   transitions (`plan-42 -> plan-43`) do not stall on catalog retirement timers
   or fail with `"work changed or re-added before retirement"`.
3. **Barrier-aware progress model**: `ProgressRequirement` in RFC 0009 models
   per-grant or single-publication commits; Plan-and-Execute requires separating
   participant-written **task checkpoints** (fenced by `task_token` + local
   grant) from the coordinator/planner-executed **global watermark commit** once
   all wave items complete.
4. **Per-grant `Cooperative` revocation and lease-loss isolation**: losing or
   relinquishing one task Lease must cancel only that `PollTask` on its core
   without tearing down sibling tasks on other cores or failing the pipeline.

### Telemetry and cardinality

Metrics track planner elections, planning attempts/empty windows, cursor lag,
planned span, requested vs. actual task counts, active/pending/complete/failed
tasks, task row/duration skew summaries (min/max/quantiles), and plan commit
latency. `plan_id`, `task_id`, `source_id`, and cursor values are emitted only
in structured logs/spans, never as metric attributes.

## Drawbacks

- **Even-time skew**: `even_timestamp_v1` divides wall time evenly, so bursty
  intervals can produce uneven row counts across tasks (partially mitigated by
  `tasks_per_executor > 1` oversharding).
- **Commit barrier tail latency**: global source cursor advancement waits for
  the slowest task in the active plan; a permanently failing task pins the
  global cursor until retried or reset (though completed sibling tasks never
  re-run).
- **Database concurrency load**: parallel tasks open up to `K` concurrent read
  sessions against the customer database, requiring strict `maximum_tasks` and
  per-replica concurrency caps.

## Rationale and alternatives

| Approach | Tradeoff |
| --- | --- |
| Two-phase frozen window + leased range tasks (proposed) | Zero-gap/zero-overlap SQL predicates, crash-safe task resumption, pluggable splitters, and clean composition across pods and cores. |
| Operator-configured static SQL partitions (`MOD(id, N)`) | Forces full-table/index-unfriendly predicates on time-ordered tables and requires manual config edits whenever scale changes. |
| Unbounded dynamic work-stealing without a frozen `PollPlan` | Difficult to prove contiguous watermark completion or prevent boundary duplicates under crash/rebalance. |
| Contiguous-prefix global commit (`0..k` committed before `k+1..N`) | Reduces watermark lag when high-numbered tasks stall, at the cost of extra state transitions; compatible future optimization on the same `PlanStore`. |

## Prior art

- **Apache Flink FLIP-27 Source API** (`SplitEnumerator` = Planner,
  `SourceSplit` = `PollTask`, `SourceReader` = Executor), adapted to external
  leases and OTAP's ACK-gated PData pipeline.
- **Apache Spark JDBC partitioned reads** (`lowerBound`, `upperBound`,
  `numPartitions` even stride calculation), extended here with recurring
  windows, composite tie-breakers, and ACK-fenced checkpoints.
- [Database polling RFC #3918][db-polling-rfc], [Source coordination epic
  #4001][source-epic], [RFC 0009: `WorkCoordinator`][rfc-0009], and the
  [companion Distributed Leased Receivers RFC][leased-rfc]
  ([#5113][issue-5113]).

## Unresolved questions

- Select initial `PlanStore` backends to ship in phase 1 (shared filesystem
  under `StateDirectory` vs. object-store conditional `PUT` / database table).
- Decide whether source-specific snapshot mechanisms (for example, Oracle `AS OF
  SCN` or PostgreSQL repeatable-read snapshots) should be optional adapter hooks
  alongside `upper_bound_lag`.
- Define the administrative CLI / control procedure for resetting or replaying
  an abandoned or permanently blocked `PollPlan`.
- Determine when to add **contiguous-frontier commit** (advancing `source-state`
  through contiguous completed prefix tasks `0..=k` while `k+1` is still
  running) vs. keeping the simpler all-task commit barrier initially.

## Future possibilities

- **Histogram, database-statistics, and sampled-quantile splitters**
  (`sampled_quantile_v1`, `db_stats_v1`, historical row-density feedback)
  implementing `SplitPlanner` without changing `PollTask` execution or
  `PlanStore` schemas.
- **Lookback overlap with bounded deduplication** for mutable tables lacking a
  strictly commit-ordered watermark column.
- **Cross-vendor rollout** from `oracle` to `postgresql`, `sql_server`, and
  `mysql` adapters via shared `otap-df-scraper` conformance suites.

[db-polling-rfc]: https://github.com/open-telemetry/otel-arrow/issues/3918
[source-epic]: https://github.com/open-telemetry/otel-arrow/issues/4001
[issue-5113]: https://github.com/open-telemetry/otel-arrow/issues/5113
[leased-rfc]: https://github.com/open-telemetry/otel-arrow/pull/5116
[rfc-0009]: ./0009-work-coordinator.md
[pr-4664]: https://github.com/open-telemetry/otel-arrow/pull/4664
