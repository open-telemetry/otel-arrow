# Live Pipeline Reconfiguration

This document describes the live reconfiguration and controller-owned
configuration lifecycle flows exposed by the admin API.

The feature lets a running OTel Dataflow Engine mutate one logical pipeline at
a time without restarting the process or reloading the full startup file.
It also exposes controller-level primitives for reading the full committed
engine config, reconciling against a desired full config, creating empty
pipeline groups, and deleting committed pipelines or groups.

## Goals

- Reconfigure one pipeline in a running engine instance.
- Keep the mutation scoped to a single `(pipeline_group_id, pipeline_id)`.
- Preserve service continuity for topology/config changes with a serial rolling
  cutover that overlaps old and new instances only on the affected cores.
- Support pure resource policy changes, including scale up and scale down,
  without restarting unchanged cores.
- Make progress observable through admin endpoints instead of hidden internal
  controller state.

## Supported Operations

- Create a new pipeline inside an existing pipeline group.
- Replace an existing pipeline with a new topology or node configuration.
- Resize an existing pipeline when the only effective runtime change is
  `policies.resources.core_allocation`.
- Accept an effectively identical update as a `noop`.
- Track rollout progress with a rollout id.
- Shutdown a logical pipeline and track shutdown progress with a shutdown id.
- Change the running engine's internal log level.
- Read the full controller-owned engine config snapshot.
- Reconcile the running engine against a desired full engine config.
- Read, create, and delete committed pipeline groups.
- Delete a committed logical pipeline from a group.

## Terminology

Live reconfiguration uses a few controller-specific terms. They are important
because the admin API exposes both committed pipeline state and in-progress
runtime state.

- Logical pipeline: the named pipeline addressed by `(pipeline_group_id,
  pipeline_id)`. A logical pipeline can have several runtime instances over
  time as it is rolled, resized, or shut down.
- Runtime instance: one concrete execution of a logical pipeline on one core.
  Runtime instances are identified by `(pipeline_group_id, pipeline_id, core_id,
  deployment_generation)`.
- Deployment generation: a monotonically assigned version for runtime
  instances of one logical pipeline. `create` and `replace` rollouts start a new
  generation. `resize` keeps the same generation and only changes the active
  core set.
- Active generation: the generation currently committed by the controller as
  the logical pipeline's desired serving generation.
- Serving generation: the generation currently selected for a specific core in
  observed state. During a rolling cutover, different cores may temporarily
  serve different generations.
- Candidate pipeline config: the pipeline config submitted by the client and
  validated by the controller before it is committed into the live in-memory
  engine config.
- Candidate generation: the target generation for a `create` or `replace`
  rollout while it is still being tested and has not yet been committed as the
  active generation.
- Candidate instance: a runtime instance launched from the candidate generation.
  Candidate instances must become admitted and ready before the controller uses
  them for serving. If the rollout fails before commit, the controller
  best-effort shuts them down.
- Rollout worker: the background controller thread that executes an accepted
  rollout plan after the admin request has been accepted. The API can return
  before this worker finishes when `wait=false`.
- Rollout worker panic: an unexpected Rust panic in the rollout worker itself,
  not a normal pipeline runtime error. The controller catches this panic, marks
  the rollout failed, reports diagnostics, clears the active-operation conflict,
  and cleans up uncommitted candidate instances when needed.
- Drain: a graceful shutdown step. The runtime stops accepting new ingress,
  lets already admitted work finish as far as the node contracts allow, and
  exits before the drain timeout.

This document uses `serial rolling cutover with overlap` for topology-changing
replacement.

During `replace`, the controller overlaps old and new instances only on the
core currently being switched:

- start the new instance for one core;
- wait for `Admitted` and `Ready`;
- drain the old instance on that same core;
- move to the next core.

This does not start a second complete serving fleet and perform one atomic
traffic flip across the whole pipeline.

## Boundaries and Current Limits

- Updates are in-memory only. The startup YAML file is not rewritten.
- The target pipeline group must already exist for per-pipeline
  reconfiguration.
- Empty pipeline groups can be created through the group lifecycle endpoint.
  The first endpoint version allows group-level settings but rejects create
  payloads that already contain pipelines or group-local topic declarations.
- Full-engine reconciliation rejects desired configs that would change runtime
  topic profiles. Deleting or restoring pipelines that use `receiver:topic` or
  `exporter:topic` can therefore be rejected even when the YAML is otherwise
  valid.
- Full-engine reconciliation uses fail-closed capability admission. Runtime log
  level and `engine.custom` metadata are mutable. All other current and future
  `engine` fields require restart until they gain an explicit live-apply path.
  If one request combines supported changes with any unsupported change, the
  complete request is rejected before rollout planning starts.
- With `deleteMissing: false`, omitted groups and pipelines remain in the
  effective target.
- There is no dedicated scale endpoint. Change an individual allocation with
  the pipeline `PUT` endpoint. To grow or rename a shared fixed CPU pool, use
  `POST /config/reconcile` so all members are planned together.

### Full-Config Reconciliation Capabilities

| Configuration area | Live behavior | Rejection kind or action |
| --- | --- | --- |
| Regular pipeline topology, node config, and pipeline-level policies | Applied through create, replace, resize, or no-op rollout | Accepted when validation and planning succeed |
| `engine.telemetry.logs.level` | Applied to running log subscribers | Accepted |
| `engine.custom` | Committed as application-owned metadata | Accepted |
| Other current or future `engine` fields | Startup-owned unless an explicit live-apply path is added | `unsupported_mutation`; restart required |
| Process memory limiter | Process-wide sampler is created at startup | `unsupported_mutation`; restart required |
| Topic declaration description | Committed as metadata; broker behavior is unchanged | Accepted |
| Topic additions, removals, backend, selected mode, policies, or inferred runtime profile | Topic broker registry is created at startup | `unsupported_mutation`; restart required |
| System observability pipeline | Created at startup | `unsupported_mutation`; restart required |
| Active fixed CPU pool and its selectors | Rename or grow one pool per reconciliation with the same members | Needs only the additional free CPUs; other pool changes require a restart |
| Other top-level policies, or group policies inherited by current or requested pipelines | Shared inheritance cannot generally be changed live | `unsupported_mutation`; move effective settings to pipeline-level policies and retry |

Policies on empty groups are metadata-only and may be reconciled. Admission
normally rejects a group policy change when either the current or requested
group contains pipelines. An inherited pool selector may follow a supported
pool rename.

`unsupported_mutation` means the submitted configuration cannot be applied by
this live operation. The message and table identify whether the caller should
restart the process or rewrite the request into a supported scope before retrying.

## Consistency Model

The current API serializes normal rollout and shutdown operations per logical
pipeline, identified by `(pipeline_group_id, pipeline_id)`. A rollout or
shutdown conflicts with another active operation for the same logical pipeline,
while operations for different logical pipelines may run concurrently.

Full-engine reconciliation and group/pipeline lifecycle delete operations use
an engine-scoped consistency guard. While one of those operations is active,
other config-mutating lifecycle operations return `409 Conflict`. This prevents
full-config reconciliation, group creation, group deletion, and pipeline
deletion from interleaving with each other or with per-pipeline rollouts.

Capability admission completes before full-engine reconciliation enters rollout
planning. This prevents an unsupported field from being silently committed or
from partially applying an otherwise supported request. It does not make
planning or execution across several pipelines atomic: a valid request can
still fail during planning, and a later rollout can fail after an earlier
rollout has succeeded. The response reports that partial progress.

Rollout planning validates a candidate by patching one pipeline into the
controller's current in-memory `OtelDataflowSpec` snapshot and running full
engine validation on that candidate snapshot. That validation does not make the
operation a whole-config transaction: another logical pipeline can commit before
this rollout commits, and commit applies only the accepted pipeline back into
the latest live config.

The API intentionally leaves room to adjust the consistency scope later. If
group-level invariants become mutable outside full-engine reconciliation, the
controller can serialize config-mutating operations per pipeline group and
return `409 Conflict` for concurrent operations in that group without changing
the existing pipeline endpoint or response schema.

## How It Works

1. The client submits a candidate pipeline config to
   `PUT /groups/{group}/pipelines/{id}`.
1. The controller patches exactly that pipeline into its live in-memory
   `OtelDataflowSpec`.
1. The candidate config is validated as a full engine snapshot:
   - pipeline structure and canonicalization;
   - component config validation;
   - whole-config validation, including topic cycle checks;
   - topic runtime profile compatibility.
1. The controller classifies the update:
   - `create`: the logical pipeline does not exist yet;
   - `noop`: the resolved pipeline and active serving footprint already match
     the request;
   - `resize`: only the assigned cores change and workers can keep their
     existing listener configuration;
   - `replace`: the pipeline needs new worker instances, for example after
     a node config change or a change to a listener group's worker set.
1. The controller executes the plan:
   - `create`: start all target instances in parallel and commit only if they
     all become healthy.
   - `noop`: record an immediately successful rollout result without restarting
     any runtime instances.
   - `replace`: do a serial rolling cutover with overlap per common core.
     Start the new generation on one core, wait for admission and readiness,
     then drain the old generation on that core.
   - `resize`: start only newly added cores and drain only removed cores.
     Common cores stay up and keep serving the current generation.
1. The controller records rollout progress and mirrors a summary into
   `GET /groups/{group}/pipelines/{id}/status`.

### Success Gate

For `replace` and `create`, a new instance must reach both `Admitted` and
`Ready` before the controller commits the new serving state for that step.

The request body carries two timeouts:

- `stepTimeoutSecs`: how long to wait for the new instance to admit and become
  ready. Default: `60`.
- `drainTimeoutSecs`: how long to wait for graceful drain of the old instance.
  Default: `60`.

The query string also supports an overall client wait timeout:

- `timeout_secs` on the `PUT` request when `wait=true`.

### Failure Handling

- `create`: if any target instance fails to admit or become ready, the
  controller shuts down the instances that were already launched and leaves the
  committed config unchanged.
- `replace`: if a core fails during the rollout, the controller stops and
  automatically rolls back already switched cores to the previous generation.
- `resize`: if added or removed cores fail during the operation, the controller
  rolls the resize back by draining newly added cores and relaunching retired
  cores when possible.
- Rollback succeeds when every restored runtime reaches readiness before its
  startup deadline and every undesired runtime thread is confirmed stopped by
  the end of its shutdown completion window. That window includes the
  configured drain timeout followed by an additional grace period after forced
  shutdown begins. A runtime error after either boundary does not retroactively
  fail rollback.
- If rollback cannot reach that target state within the readiness deadline or
  shutdown completion window, the rollout ends in `rollback_failed`. Remaining
  instances may be in a mixed state visible through status endpoints.

### Runtime Recovery Flow

The following flow applies when a serving core in a regular pipeline exits with
a panic or runtime error. Recovery is scoped to the failed core; healthy sibling
cores continue serving on their current generations.

```mermaid
flowchart TD
    failed["Serving core exits with a panic or runtime error"]
    owner{"Who owns the pipeline lifecycle?"}
    shutdown["No replacement<br/>Shutdown continues and records the error"]
    defer["Retain failed generation<br/>Cancel or fence recovery worker"]
    release["Rollout or engine operation releases ownership"]
    selected{"Is the failed generation still<br/>selected for this core?"}
    discard["Discard the superseded failure"]
    eligible{"Recovery enabled and<br/>restart budget available?"}
    fatal["Record a fatal controller error<br/>Request coordinated engine shutdown"]
    reserve["Fence one per-core worker<br/>Reserve the next generation"]
    backoff["Wait exponential backoff"]
    launch["Launch replacement candidate"]
    ready{"Admitted and Ready<br/>before startup_timeout?"}
    stop["Stop failed candidate<br/>Record attempt failure"]
    owns{"Worker still owns the core<br/>and candidate is active?"}
    promote["Promote candidate for this core only<br/>Healthy siblings keep serving"]
    reset["After reset_after healthy time,<br/>the next failure starts a fresh streak"]

    failed --> owner
    owner -->|"Shutdown or global shutdown"| shutdown
    owner -->|"Rollout or engine operation"| defer
    owner -->|"No explicit owner"| eligible

    defer --> release --> selected
    selected -->|"No"| discard
    selected -->|"Yes"| eligible

    eligible -->|"No"| fatal
    eligible -->|"Yes"| reserve --> backoff --> launch --> ready
    ready -->|"No: launch, exit, or timeout"| stop --> eligible
    ready -->|"Yes"| owns

    owns -->|"Yes"| promote --> reset
    owns -->|"No: candidate exited"| stop
    owns -->|"No: shutdown took ownership"| shutdown
    owns -->|"No: rollout or engine operation"| defer
```

Reconfigure and pipeline-shutdown requests synchronously wait for a preempted
recovery worker to release its candidate. If a replacement is already in
flight, candidate cleanup may delay the control-plane response for as long as
`runtime_recovery.startup_timeout`. Clients should include that interval when
choosing their request timeout.

### Controller Safety Behaviors

The controller treats live reconfiguration as a runtime lifecycle operation,
not just as an in-memory config edit. Several edge cases are handled explicitly
to avoid orphaned runtime instances, stale conflicts, or unbounded status
growth.

- Partial `create` launch failure: if one core fails to launch after earlier
  cores were already started, the controller best-effort shuts down the
  candidate instances that were launched by that same create operation before
  returning rollout failure.
- Readiness failure after candidate launch: if a candidate generation starts
  but does not reach `Admitted` and `Ready` before the step timeout, the
  controller shuts down the candidate instance before continuing with failure
  handling or rollback.
- Rollout worker panic: if the detached rollout worker panics, the controller
  records a terminal failed rollout, clears the active-operation conflict, and
  emits internal panic diagnostics. If the panic happened while an uncommitted
  target generation was active, the controller best-effort sends shutdown to
  those candidate instances first.
- Committed generation protection: panic cleanup does not shut down a target
  generation that is already committed as the active serving generation. This
  prevents a late bookkeeping panic from turning a successful rollout into an
  outage.
- Shutdown worker panic: if the detached shutdown worker panics, the controller
  records a terminal failed shutdown and clears the active-operation conflict,
  so later operations for the same logical pipeline are not blocked until
  restart.
- Runtime thread panic or error: a failed serving core in a regular pipeline is
  reported into observed state, then recovered on a newer generation according
  to the inherited `policies.runtime_recovery` limits. Healthy sibling cores
  remain on their current generations. Exhausting the restart budget, or
  disabling recovery, records a fatal controller error and requests coordinated
  engine shutdown.
- Runtime recovery ownership: explicit rollout and engine-level operations
  reserve lifecycle ownership before canceling any in-flight per-core recovery.
  Failures retained during the operation are revalidated when ownership is
  released, so only the generation that still serves the core is recovered.
  Pipeline and global shutdown suppress replacement launches entirely.
- Launch and exit races: a runtime thread can exit before its launch
  registration is visible to the controller. The controller records early exits
  and reconciles them during registration, avoiding stale active-instance
  counts.
- Global shutdown dispatch: `POST /groups/shutdown` snapshots active instances
  and attempts shutdown delivery to all of them. One failed send does not
  prevent later instances from receiving shutdown. Dispatch is idempotent for
  instances that already accepted shutdown.
- Observed-state compaction: after active controller work no longer needs old
  generations, the controller compacts retained instance status to the selected
  serving view. During active rollout overlap, status still exposes both old and
  new generations so operators can debug cutover behavior.
- Bounded operation history: terminal rollout and shutdown records are retained
  only in a bounded in-memory window. Recent terminal ids remain useful for
  follow-up inspection, but old by-id history is intentionally evictable.

## API Surface

### Read current pipeline config

`GET /groups/{group}/pipelines/{id}`

Returns:

- `pipelineGroupId`
- `pipelineId`
- `activeGeneration`
- `pipeline`
- `effectiveCoreAllocation` (including inherited policies, when available)
- optional `rollout` summary

### Create, replace, or resize a pipeline

`PUT /groups/{group}/pipelines/{id}?wait=true|false&timeout_secs=<overall>`

Request body:

```json
{
  "pipeline": {
    "...": "PipelineConfig"
  },
  "stepTimeoutSecs": 60,
  "drainTimeoutSecs": 60
}
```

Behavior:

- If `(group, id)` does not exist, the action is `create`.
- If the submitted config is already in effect, the action is `noop`.
- If only the assigned cores change, the action is normally `resize`. A
  pipeline with a listener group uses `replace` so every worker receives the
  new listener membership.
- Otherwise the action is `replace`.
- This endpoint cannot add a pipeline to a CPU pool, remove it from one, or
  switch it to another. Those changes require a restart.

Response body is a `RolloutStatus` with:

- `rolloutId`
- `action` (`create`, `noop`, `replace`, `resize`)
- `state` (`pending`, `running`, `succeeded`, `failed`, `rolling_back`,
  `rollback_failed`)
- `targetGeneration`
- `previousGeneration`
- `startedAt`
- `updatedAt`
- optional `failureReason`
- `cores`

Status codes:

- `202 Accepted`: request accepted and `wait=false`
- `200 OK`: `wait=true` and the rollout finished successfully
- `404 Not Found`: pipeline group does not exist
- `409 Conflict`: another incompatible live operation is active in the
  controller's current consistency scope, or a waited rollout finished in
  failure. In the current version of the API, that scope is one logical
  pipeline.
- `422 Unprocessable Entity`: validation failure or unsupported runtime
  mutation
- `504 Gateway Timeout`: `wait=true` exceeded the overall wait timeout

### Read rollout progress

`GET /groups/{group}/pipelines/{id}/rollouts/{rolloutId}`

Returns the current `RolloutStatus` snapshot for that operation.
Terminal rollout ids are retained only within a bounded in-memory window, so
older ids may return `404 Not Found` after eviction.

### Read observed pipeline status

`GET /groups/{group}/pipelines/{id}/status`

Returns the aggregated pipeline status. Useful fields during rollout:

- `conditions`
- `totalCores`
- `runningCores`
- `activeGeneration`
- `servingGenerations`
- `rollout`
- `instances`

Each `instances` entry is keyed by `(coreId, deploymentGeneration)`, so
overlapping old/new generations stay distinguishable during a rolling cutover.

### Related shutdown endpoints

- `POST /groups/{group}/pipelines/{id}/shutdown`
- `GET /groups/{group}/pipelines/{id}/shutdowns/{shutdownId}`
- `POST /groups/shutdown`

These are separate from reconfiguration, but they use the same resident
controller and the same live-operation consistency scope.
Terminal shutdown ids are retained only within a bounded in-memory window, so
older ids may return `404 Not Found` after eviction.

### Read full engine config

`GET /config`

Returns the controller-owned `OtelDataflowSpec` snapshot currently committed in
memory. This is the source used by the live controller for later
reconfiguration and lifecycle operations. The startup YAML file is not read
again and is not rewritten by this endpoint.

Status codes:

- `200 OK`: full config snapshot returned
- `500 Internal Server Error`: the active control plane does not expose full
  config snapshots or failed unexpectedly

### Change the internal log level

`PUT /telemetry/logs/level` accepts a JSON body such as
`{"level":"info,otel.receiver.otlp=debug"}`. It applies the same directives as
`engine.telemetry.logs.level` and updates only that field in the live config.
`DELETE /telemetry/logs/level` clears the field and restores the startup
`RUST_LOG` filter or built-in default. Both return the effective filter as
`{"level":"..."}` on success. An incompatible live operation returns
`409 Conflict`.

### Reconcile full engine config

`POST /config/reconcile`

Request body:

```json
{
  "config": {
    "...": "OtelDataflowSpec"
  },
  "stepTimeoutSecs": 60,
  "drainTimeoutSecs": 60,
  "deleteTimeoutSecs": 60,
  "deleteMissing": true
}
```

Behavior:

- The desired full config is validated before any live work starts.
- Desired pipelines are created, replaced, resized, or treated as `noop` using
  the same rollout machinery as `PUT /groups/{group}/pipelines/{id}`.
- Placement-sensitive rollouts are planned before they start. Desired
  `core_set` pipelines are considered before desired `core_count` pipelines so
  controller-selected `core_count` placements avoid explicit core requests.
- `core_count` placements avoid both committed `core_set` cores and other
  committed or in-flight `core_count` cores. Explicit `core_set` pipelines may
  still overlap other explicit `core_set` pipelines as operator intent.
- A full-config reconciliation can rename or grow one active fixed CPU pool
  with the same members, including inheriting members omitted with
  `deleteMissing=false`. An omitted member that was shut down keeps its
  reservation without starting workers. A member awaiting recovery after a
  worker failure is not considered shut down. Renaming alone keeps healthy
  workers running. Growth
  keeps the existing CPUs and reserves only the additional CPUs. If those
  CPUs are unavailable, the request fails before any rollout.
- The new pool declaration is published only on success. If reconciliation
  fails, the controller attempts to restore pool members that already
  committed the change, using their pre-request settings and serving CPUs
  and the request's rollout and drain timeouts. Skipped members are not changed.
  An incomplete rollback returns `500` and identifies each member that could
  not be restored. Pool growth cannot claim a CPU held by another exclusive
  allocation, even if its worker is still exiting after a failed rollout.
  `all_cores` workers do not reserve CPUs.
  Shrink, membership changes, and redistribution of `auto` require a restart.
- Reconciliation rejects placement changes that would require another live
  pipeline to vacate cores first. Stage those transitions manually, for example
  by resizing or deleting the conflicting pipeline before reconciling the full
  config. This includes cores held by pipelines that are omitted from the
  desired config, because `deleteMissing` deletes them after desired rollouts.
- When `deleteMissing=true`, omitted pipelines and groups are gracefully
  deleted unless that would remove a CPU pool member. Such a request is
  rejected before any rollout or deletion.
- When `deleteMissing=false`, omitted live pipelines and groups are preserved.
- Engine-level and group-level metadata is committed only after the
  reconciliation succeeds.
- Up to four pipeline rollouts run concurrently. Shared-topic rollouts keep
  their plan order: CPU placement (`core_set`, `core_count`, then `all_cores`),
  then group ID and pipeline ID, not YAML declaration order. If a consumer is
  first, its rollout must succeed before the publisher starts.
- If a rollout fails, later rollouts waiting on it directly or through a chain
  of shared topics never start. Their `changes` entries report `skipped`
  without a rollout ID. This also applies to two publishers sharing a topic.
  Unrelated rollouts continue.
- If one rollout gives up a known listener address and another takes that
  same address and protocol, reconcile rejects the request before either
  starts. Move the original listener first, then deploy the receiving pipeline.
- Each rollout commits or rolls back its own pipeline. If a worker cannot
  start, reconcile waits for workers already started and returns an error
  without their individual outcomes.
- Reconciliation is not atomic across pipelines. Apart from the pool-member
  rollback described above, successful pipeline rollouts remain applied even
  when another rollout fails. If any rollout fails, `deleteMissing` deletions
  and engine/group metadata commits are skipped.
- Runtime topic profile mutation is rejected with `422 Unprocessable Entity`.
- Runtime memory limiter mutation is rejected with `422 Unprocessable Entity`.

Response body is an `EngineConfigReconcileStatus` with:

- `reconcileId`
- `state` (`pending`, `running`, `succeeded`, `failed`)
- `startedAt`
- `updatedAt`
- `changes`
- optional `failureReason`

Each `changes` entry identifies the affected group and optional pipeline, the
selected action (`create`, `noop`, `replace`, `resize`, or `delete`), the
terminal state, and the rollout or shutdown status when applicable.

Status codes:

- `200 OK`: reconciliation finished successfully
- `202 Accepted`: reconciliation was accepted but is not terminal
- `409 Conflict`: another incompatible lifecycle operation is active, or
  reconciliation reached a terminal failed state
- `422 Unprocessable Entity`: validation failure or unsupported runtime
  mutation
- `500 Internal Server Error`: the active control plane does not support full
  reconciliation or failed unexpectedly

### Read, create, or delete groups

`GET /groups/{group}`

Returns the committed `PipelineGroupConfig` for one group.

`POST /groups/{group}`

Creates one empty pipeline group. The request body is a `PipelineGroupConfig`.
The first endpoint version rejects payloads that include pipelines or
group-local topic declarations. Group-level policies are allowed.

`DELETE /groups/{group}?timeout_secs=<seconds>`

Gracefully drains and deletes every logical pipeline in the group, then removes
the empty group from the committed live config. If any pipeline is a CPU pool
member, the request returns `422` before draining any pipeline.

Status codes:

- `200 OK`: group was read or deleted successfully
- `201 Created`: group was created successfully
- `404 Not Found`: group does not exist
- `409 Conflict`: the group already exists, another incompatible lifecycle
  operation is active, or delete reached a terminal failed state
- `422 Unprocessable Entity`: invalid group configuration or unsupported
  group creation or deletion
- `500 Internal Server Error`: unexpected control-plane failure

### Delete a pipeline

`DELETE /groups/{group}/pipelines/{id}?timeout_secs=<seconds>`

Gracefully drains the logical pipeline if it has active runtime instances, then
removes the pipeline from the committed live config. The containing group is
kept as an empty group when the deleted pipeline was its last pipeline.
Deleting a CPU pool member returns `422`; shut down the pipeline instead to
stop its workers without removing its membership or releasing its reservation.

Response body is a `PipelineDeleteStatus` with:

- `pipelineGroupId`
- `pipelineId`
- `state`
- `startedAt`
- `updatedAt`
- optional `shutdown`
- optional `failureReason`

Status codes:

- `200 OK`: pipeline was deleted successfully
- `404 Not Found`: group or pipeline does not exist
- `409 Conflict`: another incompatible lifecycle operation is active, or delete
  reached a terminal failed state
- `422 Unprocessable Entity`: the request is invalid for the current runtime
  state
- `500 Internal Server Error`: unexpected control-plane failure

## Manual Examples

The examples below use
[`configs/engine-conf/topic_multitenant_isolation.yaml`](../../configs/engine-conf/topic_multitenant_isolation.yaml).
That config binds admin HTTP to `127.0.0.1:8085` and defines the logical
pipeline `topic_multitenant_isolation/tenant_c_pipeline`.

### Start the sample engine

```bash
cargo run -- -c configs/engine-conf/topic_multitenant_isolation.yaml
```

In another terminal:

```bash
BASE=http://127.0.0.1:8085/api/v1
GROUP=topic_multitenant_isolation
PIPE=tenant_c_pipeline
```

Inspect the current committed config and observed runtime state:

```bash
curl -s "$BASE/groups/$GROUP/pipelines/$PIPE" | jq .
curl -s "$BASE/groups/$GROUP/pipelines/$PIPE/status" | jq .
```

### Example: Topology change with serial rolling cutover

This example inserts a debug processor between the topic receiver and the retry
processor.

Build the request body from the live config:

```bash
curl -s "$BASE/groups/$GROUP/pipelines/$PIPE" \
  | jq '
      {
        pipeline: (
          .pipeline
          | .nodes += {
              tenant_c_debug: {
                type: "processor:debug",
                config: {
                  verbosity: "basic"
                }
              }
            }
          | .connections = [
              {from: "tenant_c_receiver", to: "tenant_c_debug"},
              {from: "tenant_c_debug", to: "tenant_c_retry"},
              {from: "tenant_c_retry", to: "tenant_c_sink"}
            ]
        ),
        stepTimeoutSecs: 60,
        drainTimeoutSecs: 60
      }
    ' \
  > /tmp/tenant_c_pipeline-debug.json
```

Submit the update and wait for completion:

```bash
curl -sS -X PUT \
  "$BASE/groups/$GROUP/pipelines/$PIPE?wait=true&timeout_secs=120" \
  -H 'content-type: application/json' \
  --data-binary @/tmp/tenant_c_pipeline-debug.json | jq .
```

Expected result:

- `action` is `replace`
- `state` ends as `succeeded`
- `targetGeneration` is greater than `previousGeneration`

Verify the committed config and rollout-aware status:

```bash
curl -s "$BASE/groups/$GROUP/pipelines/$PIPE" | jq .
curl -s "$BASE/groups/$GROUP/pipelines/$PIPE/status" \
  | jq '{
      conditions,
      totalCores,
      runningCores,
      activeGeneration,
      servingGenerations,
      rollout,
      instances
    }'
```

### Example: Async rollout tracking

Use `wait=false` to return immediately, then poll the rollout resource:

```bash
ROLLOUT_ID=$(
  curl -sS -X PUT \
    "$BASE/groups/$GROUP/pipelines/$PIPE?wait=false" \
    -H 'content-type: application/json' \
    --data-binary @/tmp/tenant_c_pipeline-debug.json \
  | jq -r '.rolloutId'
)

curl -s "$BASE/groups/$GROUP/pipelines/$PIPE/rollouts/$ROLLOUT_ID" | jq .
```

### Example: Pure resource-policy resize

This example changes only `core_allocation.count` from `1` to `2`. The
controller detects that the runtime shape is otherwise unchanged and executes a
`resize` rollout instead of a full replace.

```bash
curl -s "$BASE/groups/$GROUP/pipelines/$PIPE" \
  | jq '
      {
        pipeline: .pipeline,
        stepTimeoutSecs: 60,
        drainTimeoutSecs: 60
      }
      | .pipeline.policies.resources.core_allocation.count = 2
    ' \
  > /tmp/tenant_c_pipeline-scale-up.json
```

```bash
curl -sS -X PUT \
  "$BASE/groups/$GROUP/pipelines/$PIPE?wait=true&timeout_secs=120" \
  -H 'content-type: application/json' \
  --data-binary @/tmp/tenant_c_pipeline-scale-up.json | jq .
```

Expected result:

- `action` is `resize`
- `targetGeneration` stays equal to `previousGeneration`
- only the added core is started

Verify the pipeline footprint:

```bash
curl -s "$BASE/groups/$GROUP/pipelines/$PIPE/status" \
  | jq '{totalCores, runningCores, activeGeneration, servingGenerations, rollout}'
```

Scale back down by setting `core_allocation.count = 1` in the same request body
pattern.

### Example: Full-config and lifecycle endpoints

This scenario uses a small no-topic config so delete and restore stay within
the current runtime-topic mutation boundary.

Create a temporary config:

```bash
cat >/tmp/otap-admin-lifecycle.yaml <<'YAML'
version: otel_dataflow/v1
engine:
  http_admin:
    bind_address: 127.0.0.1:18085
groups:
  default:
    pipelines:
      main:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: receiver:traffic_generator
            config:
              data_source: synthetic
              generation_strategy: pre_generated
              traffic_config:
                signals_per_second: 100
                max_signal_count: null
                metric_weight: 0
                trace_weight: 0
                log_weight: 100
          exporter:
            type: exporter:noop
            config: null
        connections:
          - from: receiver
            to: exporter
YAML
```

Start the engine:

```bash
cargo run --bin df_engine -- -c /tmp/otap-admin-lifecycle.yaml
```

In another terminal:

```bash
BASE=http://127.0.0.1:18085/api/v1
GROUP=default
PIPE=main
```

Snapshot the committed full config:

```bash
curl -sS "$BASE/config" | jq -S . > /tmp/otap-engine-before.json
curl -sS "$BASE/config" | jq '{groups: (.groups | keys)}'
```

Create and delete an empty group:

```bash
curl -sS -X POST "$BASE/groups/scratch_admin_test" \
  -H 'content-type: application/json' \
  --data-binary '{}' \
  | jq .

curl -sS "$BASE/groups/scratch_admin_test" | jq .

curl -sS -X DELETE "$BASE/groups/scratch_admin_test?timeout_secs=10" \
  | jq .
```

Delete the live pipeline:

```bash
curl -sS -X DELETE "$BASE/groups/$GROUP/pipelines/$PIPE?timeout_secs=10" \
  | jq '{
      state,
      pipelineGroupId,
      pipelineId,
      shutdownState: (.shutdown.state // "none")
    }'

curl -sS -o /tmp/otap-deleted-pipeline.json -w 'HTTP %{http_code}\n' \
  "$BASE/groups/$GROUP/pipelines/$PIPE"
```

The delete response should have `state: "succeeded"`, and the follow-up `GET`
should return `HTTP 404`.

Restore the deleted pipeline from the saved full config:

```bash
jq '{
      config: .,
      stepTimeoutSecs: 30,
      drainTimeoutSecs: 30,
      deleteTimeoutSecs: 30,
      deleteMissing: false
    }' \
  /tmp/otap-engine-before.json > /tmp/otap-reconcile-restore.json

curl -sS -X POST "$BASE/config/reconcile" \
  -H 'content-type: application/json' \
  --data-binary @/tmp/otap-reconcile-restore.json \
  | jq '{
      state,
      changes: [
        .changes[]
        | {
            group: .pipelineGroupId,
            pipeline: .pipelineId,
            action,
            state
          }
      ]
    }'
```

The reconcile response should have `state: "succeeded"` and include a `create`
change for `default/main`.

Verify that the pipeline is readable again and the committed full config
matches the snapshot taken before deletion:

```bash
curl -sS "$BASE/groups/$GROUP/pipelines/$PIPE" \
  | jq '{pipelineGroupId, pipelineId, activeGeneration}'

curl -sS "$BASE/config" | jq -S . > /tmp/otap-engine-after.json
diff -u /tmp/otap-engine-before.json /tmp/otap-engine-after.json
```

No diff means the delete and restore cycle returned the committed config to the
original state.

## Operational Notes

- Different logical pipelines may roll concurrently in the current
  implementation.
- A single logical pipeline allows only one active rollout or shutdown at a
  time.
- Full-config reconciliation, group creation, group deletion, and pipeline
  deletion use an engine-scoped lifecycle guard and return `409 Conflict` when
  another guarded operation is active.
- Full-config reconciliation also returns `409 Conflict` when any logical
  pipeline has an active rollout, even one omitted from the desired config.
  This prevents a reconcile request from committing a stale live-config
  snapshot that reverts the in-flight rollout's eventual update once it
  commits.
- `GET /groups/{group}/pipelines/{id}` always returns the committed
  live config, not an uncommitted candidate.
- `GET /groups/{group}/pipelines/{id}/status` is the best endpoint
  for watching serving generations and per-instance phase changes during a
  rollout.

## Transport Header Context Limitation

Live updates may add, remove, or change nodes with context declarations and
may change transport-header capture or propagation policy. Each pipeline
generation runs on its own compiled context bindings, so old and new
generations that overlap during a rollout keep their own behavior. A change
to a composite context definition that a pipeline uses, at any policy scope,
replaces that pipeline even when its node configuration is unchanged. Changes
to unused definitions, moving a definition between scopes, and reordering a
definition's parts do not.

The one engine-wide restriction is original transport-header name retention.
The engine decides at startup whether captured headers keep their original
wire names, which header propagation with `name: preserve` requires. A live
update that would require original names the running engine does not retain is
rejected and requires a full engine restart. Removing the last consumer of
original names is accepted, and the engine keeps retaining them until restart.

Dependency-aware live context-policy updates remain follow-up work tracked in
[issue #3917](https://github.com/open-telemetry/otel-arrow/issues/3917).
