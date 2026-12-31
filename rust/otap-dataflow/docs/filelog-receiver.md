<!-- markdownlint-disable MD013 -->

# Filelog Receiver Architecture

Status: Proposed for community architecture review

Tracks [#2844](https://github.com/open-telemetry/otel-arrow/issues/2844).
Related work includes [#2321](https://github.com/open-telemetry/otel-arrow/issues/2321)
and the journald receiver
[#2858](https://github.com/open-telemetry/otel-arrow/issues/2858).

## Executive summary

This document proposes an OTAP-native receiver for continuously collecting logs
from local files. It discovers eligible files, assigns durable logical
identities, reads source bytes in bounded turns, decodes and frames records,
handles rotation and restart, emits raw OTAP logs, and advances source progress
only after downstream acknowledgement and checkpoint application, with
filesystem synchronization governed by the configured checkpoint policy.

Phase 1 establishes the single-instance correctness model. It uses one
discovery OS thread, one read/checkpoint OS thread, and one async engine task,
connected by bounded channels. It retains a bounded ordered window of up to
`batch.max_in_flight` receiver-wide in-flight batches (default `1`, range
`1..=64`) plus at most one bounded already-framed carry-over record. At the
default `1`, all files are coupled to one in-flight batch's aggregate
downstream Ack latency. With `batch.max_in_flight > 1`, bounded pipelining
overlaps downstream Ack latency while preserving strict window-order
checkpointing, receiver-wide Nack intake gating, failure policy, and drain.

The receiver preserves source order within each file for initial dispatch and
checkpointing during a run. In-process retries preserve each retained batch
until matching completion or terminal policy. With `batch.max_in_flight > 1`,
downstream can observe batches from the same file out of order even when they
succeed on the first attempt, as well as on retries. A crash or drain timeout
while an earlier batch is unacknowledged resumes from the last contiguous
committed offset and can replay already-Acked later batches. Crash recovery
instead reprocesses surviving source bytes from recovered checkpoint progress;
unpersisted framing boundaries, decoded bodies, body types, and metadata may
change. Phase 1 therefore does not guarantee at-least-once replay of the same
emitted records across a crash. Recovery requires valid
checkpoint state and source identity/continuity, surviving bytes, and successful
processing under the configured policies. The receiver is not a durable
telemetry spool. Ordinary move/create rotation is supported. Copytruncate
copies the active file to another path and then truncates the original in
place; bytes written between those steps can be destroyed before the receiver
observes them, so capture remains best-effort.

Phase 2 may improve local throughput and discovery latency without changing
ownership. Phase 3 is a conceptual target that adds shared identity resolution,
assignment, fencing, and checkpoint persistence. Phase 3 is not implemented by
the Phase 1 local discovery boundary, namespace lock, or runtime leases.

The central responsibility boundary is:

- The receiver decides which source bytes constitute a record.
- Processors decide what the record means.
- Exporters decide how the record is represented and delivered.

## Documentation ownership

The design is split into four normative layers:

| Document | Normative ownership |
| --- | --- |
| `filelog-receiver.md` (this document) | Architecture, scope, guarantees, decisions, and tradeoffs |
| [Filelog Receiver Phase 1 Behavioral Specification](filelog-receiver-phase1-spec.md) | Exact Phase 1 runtime behavior and state transitions |
| [Filelog Receiver Phase 1 Conformance Specification](filelog-receiver-phase1-conformance.md) | Resource models, telemetry semantics, validation cases, and normative examples |
| [Filelog Receiver Checkpoint Format](filelog-checkpoint-format.md) | Exact durable byte format and replay representation |

These four documents form one normative contract set. An implementation can
claim Phase 1 conformance only when it satisfies all four.

The lower-level specifications refine the architecture but cannot contradict
it. For example, the architecture requires Ack-gated source progress, the
behavioral specification defines correlation, retry, stale-completion, and
drain behavior, and the checkpoint-format specification defines its durable
encoding and replay. Any conflict is a design defect that must be resolved
explicitly; no document silently overrides another.

## Goals and non-goals

### Architecture goals

These properties apply across delivery phases and must survive later execution,
ownership, and placement changes.

- Tail eligible local files while they continue to grow.
- Preserve deterministic per-file identity, framing, ordering, and Ack-gated
  source progress.
- Keep filesystem and checkpoint blocking work off the current-thread async
  runtime.
- Bound discovery, readers, descriptors, buffers, batches, channels, retries,
  maps, checkpoint artifacts, recovery allocations, and scheduling work.
- Recover after restart when durable state and the required source bytes
  survive.
- Handle ordinary move/create rotation and state weaker copytruncate behavior
  honestly.
- Emit raw OTAP logs with bounded provenance and observed time.
- Preserve a logical progress contract that Phase 3 can place behind shared
  identity, ownership, fencing, and checkpoint services.

### Architecture non-goals

These responsibilities are outside the filelog receiver architecture rather
than capabilities deferred to a later delivery phase.

- Compatibility with the Go filelog receiver or Stanza operator chains.
- Performing timestamp extraction, JSON parsing, severity mapping, trace
  correlation, enrichment, filtering, or routing inside the receiver; these
  remain processor responsibilities.
- Destination-specific body conversion, field mapping, or delivery behavior.
- Durable telemetry spooling or recovery after required source bytes disappear.
- Guaranteed copytruncate capture or unconditional "never lose data" claims.
- Treating a path, native file locator, fingerprint, or runtime placement value
  as permanent file identity. The receiver assigns an opaque durable `file_id`
  and reconnects it only through validated identity evidence.
- Universal latency, throughput, memory, or production-readiness claims.

### Phase 1 exclusions

These capabilities are deliberately absent from the initial implementation.

- Multi-instance or multi-process ownership.
- Virtual partitions or another shared assignment mechanism.
- Distributed fencing and lossless handoff.
- A claim that local ownership acquisition means source readiness.

### Separately scoped capabilities

These capabilities require separate proposals defining their own capture,
delivery, recovery, security, and operational guarantees:

| Capability | Separate contract required |
| --- | --- |
| Read once and delete | Completion proof, Ack of all records, durable tombstones, and delete retry |
| Compressed streams and archives | Decompression bounds, member identity, and restart rules |
| Network shares | Filesystem-specific identity, outage, advisory-lock, and cross-process or cross-host ownership behavior |
| Windows files denying shared read | A privileged capture mechanism such as a driver, journal, or snapshot |
| Importing unrelated checkpoints | Distribution-specific evidence and an explicit idempotent migration |
| Header-content skipping | Identity, initial-offset, framing, and restart semantics |
| Advanced I/O and parsing | Separate bounds and evidence for `io_uring`, `mmap`, eBPF, language parsers, or structured files |
| Product parity | Explicit processor and product scope rather than receiver architecture |

## Phase 1 guarantees and limitations

These contracts are intentionally near the beginning so review does not require
reading implementation detail first.

| Area | Phase 1 contract |
| --- | --- |
| Capture | Reads eligible complete records while their source bytes remain available; unread bytes destroyed by rotation or retention are unrecoverable |
| Delivery | Retains and retries a bounded ordered window of up to `batch.max_in_flight` emitted receiver-wide batches (default `1`) until Ack or terminal policy; releases each batch's payload buffers immediately on Ack |
| Progress | A Nack never directly advances progress. Progress follows a matching aggregate Ack, or an explicit configured loss policy after terminal retry exhaustion, and is applied strictly in window order through one atomic WAL transaction per batch |
| Crash recovery | Reprocesses surviving source bytes from validated recovered progress; may reframe, change decoding outcomes, or stop under configured failure policy |
| Ordering | Preserves initial dispatch and checkpoint ordering within each file; defines no cross-file ordering. With `batch.max_in_flight > 1`, downstream can observe batches from the same file out of order even when they succeed on the first attempt, as well as on retries |
| Rotation | Supports move/create; a recognized replacement needing a new identity starts at zero, while its own existing durable state wins; copytruncate remains best-effort |
| Delivery semantics | In-process retries preserve each retained batch; with `batch.max_in_flight > 1`, concurrent in-flight batches and retries can deliver out of order, and restart can replay already-Acked batches waiting behind an unresolved earlier batch. Restart does not promise identical record replay and can produce overlapping or differently framed output |
| Durability | Does not spool emitted OTAP batches to disk |
| Resource behavior | Uses fixed workers, bounded state and turns; descriptor turnover preserves partial progress within the local byte budget, whose saturation parks new readers; accounting violations remain terminal |
| Failure isolation | Most source failures are per-file; batch, ownership, runtime-lease integrity, and checkpoint failures can stop the receiver |
| Ownership | Serializes one local checkpoint namespace and prevents duplicate in-process readers; provides no distributed fencing |
| Ack topology | Receives one engine-aggregated completion per batch attempt; required broadcast destinations use automatic Ack propagation and all-required-subscriber aggregation |
| Live rollout | Cannot claim ready-before-ownership or lossless handoff without an engine readiness and distributed ownership contract |
| Platforms | Phase 1 release qualification is Linux-first. Portable locator, path, rotation, and checkpoint semantics remain fixed for macOS and Windows, whose conformance and power-loss evidence are later portability gates |

Three different guarantees must not be conflated:

1. **Capture** covers bytes observed and framed while the source still retains
   them. It excludes bytes destroyed before observation, intentional
   `start_at: end` on first admission of an unrelated file,
   `ignore_older_than` deferral of an unrelated candidate,
   `identity.on_recovery_mismatch: skip_to_end`, and explicit truncate,
   `drop_and_continue`, or reset loss policies.
   Recognized move/create replacements do not use the `start_at: end`
   exclusion.
2. **Delivery** covers a live emitted batch retained until a matching downstream
   completion and terminal policy.
3. **Recovery** reprocesses surviving source bytes from recovered checkpoint
   progress under the configured policies. It does not reproduce a durable copy
   of the emitted batch or its unpersisted timing-dependent boundaries.

An aggregate downstream Ack followed by a crash before its progress becomes
durable can cause rereading and possible reframing, not just identical duplicate
records. An idle-flushed `ABC` can become `ABCDEF` if `DEF\n` arrives before
recovery. Appended bytes may also complete an earlier incomplete character or
cause decode-fail quarantine before an earlier record is re-emitted. These are
not unconditional source-byte delivery guarantees. Recovery never advances over
source bytes merely because they were previously read or emitted. If source
bytes have disappeared, they cannot be reconstructed even with an intact
checkpoint. The behavioral [restart contract](filelog-receiver-phase1-spec.md#crash-recovery-and-record-reproduction)
defines the limits, including changes to observed-time and framing metadata.

In this document, reconciliation is a bounded discovery pass that compares
current filesystem evidence with the receiver's tracked view. It may find new
candidates, refresh existing ones, or identify files that may have disappeared;
an incomplete pass cannot prove that an unseen file was removed. The
[Phase 1 terminology](filelog-receiver-phase1-spec.md#terminology) defines the
related inventory and identity terms.

## Decisions requested

Reviewers are asked to approve or challenge all of the following decisions and
accepted compromises:

| ID | Decision | Rationale or consequence |
| --- | --- | --- |
| D1 | Run one filelog receiver instance in Phase 1 | Engine-scoped assignment and fencing do not exist yet |
| D2 | Isolate local discovery behind a candidate-source abstraction without claiming it is the Phase 3 ownership protocol | Distributed ownership also needs revisions, fencing, reconciliation, and revoke completion |
| D3 | Exclude CPU count and deployment generation from identity and checkpoint keys | Deployment topology must not change source progress |
| D4 | Key durable progress by an opaque persisted `file_id` | Paths, fingerprints, and native locators are matching evidence rather than permanent identity |
| D5 | Allow an explicit checkpoint ID or derive one from the logical receiver key `(pipeline_group_id, pipeline_id, node_id)` | The derived value changes with those configured IDs; topology and runtime-instance values never affect source progress |
| D6 | Reconnect ordinary progress only through a validated exact runtime locator, initial fingerprint, and committed-frontier continuity guard | A changed locator never transfers progress; the frontier guard also detects likely reuse of an `Active` locator whose common prefix still matches |
| D7 | A Nack never authorizes progress. Advance after one matching aggregate Ack, except when an explicitly selected loss policy separately authorizes advancement after terminal retry exhaustion | The engine/topic runtime, not filelog, aggregates a nonempty required-subscriber membership; topology validation must reject a path that cannot provide all-required completion |
| D8 | Run blocking filesystem and checkpoint work on fixed dedicated threads | Blocking work must not stall the current-thread runtime or create an unbounded worker pool |
| D9 | In Phase 1, keep source decoding and framing in the receiver and semantic interpretation in processors | Framing determines source progress; a future codec may translate only after filelog has formed a complete record |
| D10 | Emit raw OTAP logs with bounded source provenance in Phase 1 | A later optional encoded representation may carry complete framed bytes without moving file ownership or checkpointing out of the receiver |
| D11 | Bound readers, descriptors, buffers, batches, channels, retries, maps, candidate populations, and scheduling turns | Overload and memory behavior must remain predictable |
| D12 | Support move/create rotation and describe copytruncate as best-effort | Portable observation cannot guarantee copytruncate capture |
| D13 | Retain a bounded ordered window of up to `batch.max_in_flight` receiver-wide in-flight batches (default `1`, at most `64`) plus at most one bounded already-framed carry-over record | Preserves progress correctness without rereading completed records from mutable source bytes, keeps default single-slot behavior unchanged, and allows bounded pipelining under high downstream latency while advancing checkpoints strictly in window order |
| D14 | Use periodic reconciliation as the Phase 1 correctness mechanism | Native notifications may reduce latency later but cannot be the sole source of truth |
| D15 | Use a namespace lock plus process-local runtime leases for Phase 1 local ownership | The namespace lock serializes in-process and local cross-process writers sharing one effective checkpoint namespace; runtime leases prevent duplicate in-process readers; neither provides distributed fencing or readiness |
| D16 | Fail closed on corrupt durable state and persist fail-policy quarantine | Ambiguous recovery never silently inherits progress, and restart cannot bypass failure |
| D17 | At confirmed permanent rotation EOF, emit a nonempty pending frame with bounded terminal-unterminated evidence | This preserves terminal bytes without silently claiming normal newline or multiline completion; deterministic decode-fail and corrupt-state conditions can still quarantine |
| D18 | Require a nonempty, ready required-subscriber snapshot before a publication can Ack | Zero required membership is backpressure or explicit non-success, never vacuous Ack; this is an engine/topic release dependency |
| D19 | Map the exact raw checkpoint ID into a versioned lowercase-hex filesystem namespace | `${engine.state_dir}/filelog/@v1/<checkpoint-id-hex>/` is injective on case-insensitive filesystems, avoids reserved-name and path-normalization hazards, and keeps the raw ID unchanged in namespace digests and administrative records |

Discovery policies and their operator costs are summarized in the
[trade-off table](#discovery-policies-and-trade-offs).

## Responsibility boundaries

### Receiver, processor, and exporter

| Component | Owns |
| --- | --- |
| Receiver | Discovery, file identity, local ownership, source decoding, record framing, source provenance, `observed_time_unix_nano`, aggregate-completion correlation, and Ack-gated progress |
| Engine/topic runtime | Declaring Ack-required nodes, establishing downstream readiness, snapshotting nonempty required membership, propagating completion, and aggregating required fan-out subscribers into one Ack or Nack for each publication attempt |
| Format-level reassembly (future) | Combine source frames into complete standardized-format events before publication, with bounded state and source-aware completion; not supplied implicitly by a stateless codec |
| PData codecs (optional) | Preserving, batching, forwarding, decoding, or encoding complete independently decodable representations with stable format identity, such as standardized syslog, CEF, GELF, or a versioned JSON telemetry format |
| Processors and OPL | Configurable application interpretation, including JSON/CSV field mapping, timestamp and severity derivation, trace correlation, enrichment, filtering, and routing semantics |
| Exporters | Destination representation and delivery |

The receiver factory validates receiver configuration only. It does not inspect
or validate a timestamp processor, exporter, destination, or cross-pipeline
topic configuration. Engine topology validation owns that graph-level check and
must reject any filelog path that claims Ack-gated progress across required
broadcast destinations without automatic Ack propagation and
all-required-subscriber aggregation.

The intended multi-destination architecture is one receiver feeding processors
or routing and then multiple destinations. Deploying two filelog receivers over
the same local file merely to reach two destinations creates an ownership
conflict; it is not the fan-out design.

Multiline framing remains in the receiver because it determines which bytes
belong to a record and therefore which source offset an Ack may advance.
For application-specific records, configurable timestamp parsing remains in a
processor because it changes interpretation, not record boundaries. A
processor parse failure does not change receiver framing, provenance, observed
time, or source progress. A fixed known-format codec may decode timestamp or
severity fields when those meanings are intrinsic to that representation.

A future codec-aware path may preserve and batch a complete framed message in
its known encoded representation, forward it transparently, or decode it to
native OTAP when a consumer requires native fields. The registered codec may be
implemented through a supported WASM module. Filelog still owns discovery,
source ranges, framing, provenance, and checkpoint progress, and Phase 1 does
not depend on the pluggable-codec series. The encoded payload contract must
preserve filelog provenance and delivery context before such a path is enabled.

A fixed, independently decodable telemetry format can use a PData codec.
Application-specific JSON or CSV whose meaning depends on configured field
names, timestamp/severity rules, headers, enrichment, filtering, or routing
remains processor or OPL work.

Processor and OPL capability assessment, including representative structured,
container, and multiline processing pipelines, belongs in a companion issue or
document. These receiver documents do not define processor functions,
application parsers, or processor implementation design.

### Future format-level reassembly

A source frame is a unit delimited by source framing; a completed log event is
an application message after any required format-level assembly. They need not
map one-to-one. For example, CRI `P` records carry partial content and an `F`
record completes the sequence. Publishing each physical record independently
does not produce independently complete application events, even if each CRI
envelope can be decoded on its own.

For formats requiring assembly, the intended future order is:

```text
source bytes -> source framing -> bounded format-level reassembly
             -> completed-event publication -> application processors/OPL
```

Reassembly occurs before publishing the application event, so OPL can parse the
completed body, such as reassembled JSON, without owning CRI transport state or
source checkpointing. A codec may decode individual envelopes, but stateless
codec support alone does not establish the stateful reassembly contract. The
receiver-integrated format adapter must connect that state to source progress;
its concrete API and placement require a separate design.

That design must define:

- Assembly keys and isolation across source identities, epochs, and format
  streams, including interleaved stdout/stderr records.
- Bounds on active assemblies, retained bytes, contributing-range metadata, and
  work per turn, with explicit admission and capacity behavior.
- Behavior for missing final markers, malformed sequences, oversize events,
  idle waits, rotation, truncation, drain, and shutdown. A timeout must not
  silently claim that a partial event is complete.
- Provenance covering every contributing source frame, including envelope and
  delimiter bytes needed for source accounting. Contiguous contributions may
  use one combined range; interleaved contributions require bounded range sets
  or an equivalent representation that does not claim intervening bytes.
- Completion correlation between the published event and all its contributing
  input. An Ack may authorize those contributions, but a per-source checkpoint
  advances only through a contiguous resolved frontier and cannot skip earlier
  unresolved frames belonging to another assembly. Retry must preserve the
  completed event and its provenance; fan-out completion remains engine-owned.
- Recovery of unfinished assemblies and the relationship between volatile state,
  source replay, and any required checkpoint-format extension. Read-ahead alone
  never authorizes committing partial contributions. Restart and ownership
  handoff must not mix assemblies from different source epochs or owners.

CRI reassembly is outside Phase 1. Phase 1 split-fragment metadata does not
implicitly implement CRI `P`/`F` assembly, and the v1 checkpoint format is not
claimed sufficient for this future state machine without review. Publishing
raw source frames for an explicitly selected raw-record use case is distinct
from claiming completed-event output. Any downstream reassembler alternative
would need its own bounded many-to-one provenance and completion contract; it
is not ordinary application-level OPL extraction.

### Logical component boundaries

Phase 1 co-locates several responsibilities but keeps their contracts distinct:

- Discovery reports candidates; it does not grant distributed ownership.
- Identity resolution creates or reconnects `file_id`.
- Local ownership prevents duplicate readers within the stated local scope.
- Reading, decoding, and framing produce records and source-progress deltas.
- Batch coordination owns the receiver-wide delivery frontier.
- Checkpoint persistence stores the acknowledged logical state.

These are architectural responsibilities, not requirements for separate Rust
types, tasks, threads, services, or extensions.

## Architecture

### Phase 1 architecture

```mermaid
flowchart LR
  subgraph receiver["Phase 1 receiver"]
    subgraph discovery["Discovery OS thread"]
      D["Scan and reconcile<br/>identify candidates"]
    end

    subgraph worker["Read/checkpoint OS thread"]
      W["Resolve identity<br/>read, decode and frame<br/>build OTAP batches"]
      C[("Checkpoint snapshot<br/>and WAL")]
      W <-->|"load and persist"| C
    end

    A["Async engine task<br/>emit, correlate and drain"]

    D -->|"bounded candidate events"| W
    W -->|"bounded batch handoff"| A
    A -->|"bounded commands"| W
  end

  A -->|"publish raw OTAP logs"| T["Engine delivery / topic path<br/>required-membership aggregation"]
  T --> P["Processors"]
  P --> E["Exporters"]
  E -.->|"Completion propagated<br/>through the required path"| T
  T -.->|"Aggregate Ack or Nack"| A

  class D discoveryNode
  class W workerNode
  class A,T controlNode
  class C stateNode
  class P,E downstreamNode

  classDef discoveryNode fill:#DBEAFE,stroke:#2563EB,color:#111827
  classDef workerNode fill:#DCFCE7,stroke:#16A34A,color:#111827
  classDef controlNode fill:#EDE9FE,stroke:#7C3AED,color:#111827
  classDef stateNode fill:#FEF3C7,stroke:#D97706,color:#111827
  classDef downstreamNode fill:#F3F4F6,stroke:#6B7280,color:#111827
```

The discovery thread performs bounded periodic reconciliation and stable
candidate evidence collection. The read/checkpoint thread owns identity
resolution, runtime leases, resident tail handles, decoding, framing, batch
construction, retained batch state, and checkpoint I/O. The async task owns
engine lifecycle, downstream emission, completion correlation, and drain.

A stable, durable engine state root is a Phase 1 release prerequisite. The
engine must supply a validated absolute root independent of the working
directory, under the behavioral [state-root contract](filelog-receiver-phase1-spec.md#stable-engine-state-root).
Filelog does not expand a journald-local placeholder or fall back to a relative
directory. Root provisioning, durability, and validation must finish before
namespace access or source admission.

The topology is fixed: one discovery thread and one read/checkpoint thread per
Phase 1 receiver, never one thread per file, directory, or mount. The factory
rejects a source pipeline with more than one core for this receiver. Downstream
topic fanout is the Phase 1 parallelism boundary.

Bounded worker termination and process-fatal escalation are also Phase 1 release
prerequisites. Delivery drain has its own deadline; first cancellation starts
a separate fixed worker budget, so an ordinary downstream drain timeout does
not itself imply worker failure. If a worker cannot terminate within the separate worker-termination deadline,
the engine must block replacement and initiate process termination, including
unrelated pipelines. Dropping a join handle does not release the worker's
resources. Namespace exclusion remains effective until worker access ceases;
process termination does not promise immediate interruption of a stuck kernel
call. The [worker termination contract](filelog-receiver-phase1-spec.md#worker-termination-and-process-fatal-join-timeout)
defines the required engine integration.

Descriptor residency is independent of bounded unfinished-record state. Closing
an evictable handle preserves its reader's partial state for validated reopen;
confirmed descriptor-free disappearance and terminal cleanup release it. A
separate aggregate partial-state cap reserves worst-case framing slots before
reading and parks new readers when no slot is available. Admitted work continues
within existing source and downstream limits. Unterminated records with idle
flush disabled can retain all slots indefinitely; capacity waiting is observable
but does not terminate the receiver or discard unfinished state.
The process memory limiter remains the outer guardrail and can pause new source
intake while existing completion and cleanup work stays serviceable.

Bounded channels separate the components. Slow downstream delivery eventually
stops source reads, leaving unread bytes in files rather than accumulating an
unbounded memory queue. Control has priority over worker handoff and a blocked
downstream send is interruptible by newly arriving lifecycle control.

### Conceptual Phase 3 architecture

```mermaid
flowchart LR
  subgraph coordination["Shared Phase 3 responsibilities<br/>(deployment model undecided)"]
    direction LR
    S["Candidate discovery"]
    I["Shared identity registry"]
    O["Ownership coordinator"]
    C[("Fenced checkpoint<br/>store")]

    S --> I --> O
  end

  R["Assigned receiver instances<br/>(each independently fenced)"]
  T["Engine delivery / topic path<br/>required-membership aggregation"]
  P["Processors"]
  E["Exporters"]

  O -->|"file_id assignment,<br/>fencing token"| R
  R <-->|"Load and persist progress<br/>with current fencing token"| C
  R -->|"Publish raw OTAP logs"| T
  T --> P
  P --> E
  E -.->|"Completion propagated<br/>through the required path"| T
  T -.->|"Aggregate Ack or Nack"| R

  class S discoveryNode
  class I,O,T controlNode
  class R workerNode
  class C stateNode
  class P,E downstreamNode

  classDef discoveryNode fill:#DBEAFE,stroke:#2563EB,color:#111827
  classDef workerNode fill:#DCFCE7,stroke:#16A34A,color:#111827
  classDef controlNode fill:#EDE9FE,stroke:#7C3AED,color:#111827
  classDef stateNode fill:#FEF3C7,stroke:#D97706,color:#111827
  classDef downstreamNode fill:#F3F4F6,stroke:#6B7280,color:#111827
```

The shared grouping identifies architectural responsibilities, not a required
process, service, thread, or extension boundary. Each receiver instance is
independently assigned and fenced.

Topics carry already-emitted OTAP data. They can parallelize processing and
export but do not resolve source identity, assign source ownership, or fence
checkpoint writes.

Phase 3 changes shared identity resolution, ownership assignment, and
checkpoint persistence. It preserves below-boundary reading, decoding, framing,
Ack/Nack, backpressure, retry, and lifecycle semantics. Every checkpoint
mutation must reject a stale fencing token atomically.

The diagram does not decide whether receivers access storage directly or
through a coordination service. It also does not define the identity-registry
consistency model, assignment protocol, assignment mapping, revoke
deadline, readiness protocol, or migration format. Those remain Phase 3 work.

Phase 1 state is useful migration input because progress is keyed by stable
`file_id` rather than CPU or generation. It is not already partitioned or
fenced. Phase 3 therefore requires an explicit, versioned migration that
preserves committed progress, prevents mixed ownership during cutover, and
either completes or rolls back before a new owner reads.

Checkpoint records remain keyed by stable `file_id`, independently of the
current owner. Issue #2844 currently selects fixed virtual partitions as its
Phase 3 assignment target. Phase 1 neither implements nor depends on that
mechanism because checkpoint continuity is topology-independent. Replacing the
epic's target with direct sticky assignment, rendezvous or consistent hashing,
or another mechanism requires a separately reviewed Phase 3 proposal and
explicit maintainer agreement reflected in the epic.

Phase 1 checkpoint storage uses one `checkpoint.db` containing a snapshot and
an append-only WAL section. Synchronous compaction replaces the complete file
under exclusive namespace ownership. This simplifies local publication; it
does not supply Phase 3 fencing or decide the future shared-storage boundary.
Phase 3 still requires the explicit migration described above.

## Delivery phases

| Phase | Deliverables | Principal limitation or gate |
| --- | --- | --- |
| Phase 1 | One receiver; bounded periodic discovery, reading, decoding, framing, and batching; durable identity and quarantine; bounded ordered window of up to `batch.max_in_flight` retained batches (default `1`); Ack-gated ordered progress; move/create rotation; operable quarantine administration | Receiver-wide head-of-line checkpoint and Nack coupling; no distributed fencing or lossless rollout readiness; checkpoint-format approval and engine D18 support required |
| Phase 2 | Native discovery hints, bounded read-ahead or local shards, additional reviewed source metadata, measured background compaction | Ownership remains local and single-instance; any per-file or per-shard failure isolation requires its own contract |
| Phase 3 | Shared identity resolution, fixed-virtual-partition assignment under the current epic target, fenced checkpoint persistence, revoke/assign and readiness coordination, explicit Phase 1 state migration | Requires shared coordination and storage semantics not provided by Phase 1; changing the assignment target requires separate maintainer agreement |

Phase 1 satisfies the single-instance subset of #2844. It demonstrates
CPU-independent identity keys and restart continuity, but it does not satisfy
the epic's multi-instance assignment, live resize, fenced handoff, or source
readiness criteria.

Phase 2 optimizations cannot weaken periodic reconciliation, boundedness,
ordering, or Ack-gated progress. Any Phase 2 move from the Phase 1
receiver-wide ordered window to per-file or per-shard failure isolation
requires explicit ordering, memory, drain, and failure-domain rules before
adoption.

Phase 3 preserves the source-side semantics approved here while replacing the
ownership boundary. Shared identity must precede file assignment because a
receiver cannot be assigned by an opaque `file_id` that only it can create.
The final scheme remains a future measured proposal.

This Phase 1 proposal does not close the multi-instance epic or add its
coordination machinery. It preserves the current fixed-virtual-partition target
without preempting the detailed Phase 3 design needed to validate assignment
scale, fencing, readiness, and handoff.

## Core architectural invariants for Phase 1

These are the architecture-level safety properties that every Phase 1
subsystem must preserve. The behavioral specification defines their complete
enforcement rules and transition ordering.

The architecture requires these invariants across every conforming
implementation:

### Discovery, identity, and ownership

- Periodic bounded reconciliation is the correctness source; notifications may
  only reduce latency.
- Candidate evidence comes from an opened, validated regular-file handle.
- Durable progress is keyed by opaque `file_id`. Only a validated exact runtime
  locator, initial fingerprint, and committed-frontier continuity guard can
  reconnect ordinary progress. Evidence never transfers progress across
  locators. A replacement indistinguishable under the checked locator, prefix,
  size bound, and frontier window remains an explicitly unavoidable residual
  ambiguity rather than a claim of permanent native identity.
- Move/create recognition follows one deterministic bounded distinguished
  matched-path binding from its old locator to its replacement locator. The
  old locator may remain independently eligible under another matched name;
  the replacement target's own existing lifecycle state still wins.
- Discovery separates coverage, presence, policy eligibility, and identity
  evidence. Missing observations do not prove permanent absence. Still-linked
  resident files require a later qualifying pass and EOF inactivity before
  permanent EOF; validated reappearance can cancel before that cutoff.
- Required exclusion checks fail closed. Root changes or persistent coverage
  failures can stall finalization and admission. Verify the intended filesystem
  environment before restarting to establish a new discovery baseline; restart
  does not clear checkpoints or bypass terminal sync-failure handling.
- The checkpoint namespace lock prevents concurrent in-process or local
  cross-process writers sharing one effective checkpoint namespace.
  Process-local locator leases prevent duplicate in-process readers. Neither
  mechanism is distributed fencing or source readiness.

### Reading, framing, and output

- Files are read incrementally in bounded turns. Descriptor, candidate, reader,
  decoder, framer, batch, carry-over, retry, and checkpoint populations are
  bounded with checked arithmetic.
- Decoding precedes text framing. Every emitted record owns an exact contiguous
  source-byte range, and progress never lands inside an encoded source unit.
- The receiver owns newline and bounded multiline framing. Processors own
  timestamp, JSON, severity, enrichment, filtering, and routing semantics.
- Confirmed permanent rotation EOF may emit a nonempty pending frame only with
  bounded terminal-unterminated evidence. Ordinary live EOF does not establish
  this boundary. Decode-fail can still quarantine malformed input.
- OTAP output remains raw and destination-neutral. Public or experimental
  provenance keys have bounded, documented meanings.

### Delivery and progress

- At most `batch.max_in_flight` receiver-wide sealed batches (default `1`, at
  most `64`) are retained in flight in one ordered window, with simultaneous
  open plus retained batches bounded by `batch.max_in_flight` and at most one
  bounded already-framed carry-over record that is never reconstructed from
  mutable source bytes.
- Filelog receives one aggregate completion for each `(batch_id, attempt)` and
  never implements per-destination completion aggregation.
- A successful aggregate Ack requires a nonempty ready required-subscriber
  membership and all-required completion. This is an engine/topic dependency.
- Matching Ack releases the batch's Arrow payload buffers and per-row
  provenance immediately while retaining its progress delta set until every
  earlier batch in the window has committed. Source progress changes only after
  matching aggregate Ack or an explicit configured loss policy, applied
  strictly in window order with one atomic WAL transaction per batch.
- Every aggregate Nack pauses new source intake and new-slot dispatch while
  retrying the retained batch within the Phase 1 attempt budget (prioritizing
  earlier window slots first); exhaustion applies `on_retry_exhaustion`,
  defaulting to an observable pause with periodic retries of the same retained
  batch. Typed Nack fields already exist in the
  engine but are lost at the tracked-topic boundary. The
  [engine follow-up](filelog-receiver-phase1-spec.md#engine-follow-up-preserve-typed-nack-metadata)
  must preserve them end to end before Filelog changes its uniform policy;
  diagnostic text never selects control flow.
- A typed pre-publication `NoRoute` consumes that same bounded attempt/backoff
  budget and applies `on_retry_exhaustion` at exhaustion without fabricating Ack or progress.
- No lifecycle, epoch, identity, reset, quarantine, revocation, or finalization
  transition can overtake an unresolved delta for the affected file.
- The applied frontier, filesystem-synced durable frontier, and replay frontier
  are distinct. A crash may duplicate Acked data that was not yet durable; it
  never authorizes skipping unacknowledged bytes.

#### Shared checkpoint sync

By default, the same worker reads files and syncs each acknowledged
batch's checkpoint to disk. During [shared-disk testing][disk-test],
median sync time rose from 3.4 ms to 246 ms during writeback. Each sync
stopped the reader.

[Shared sync][shared-sync] lets several batches share one disk flush
while keeping their checkpoint transactions separate. Reading still stops
during the flush. Larger batches also reduce sync frequency, but can delay
delivery at low log rates and increase the amount retried.

Grouping only batches already acknowledged avoids intentional delay.
With a fast exporter, the worker may have only one ready batch before it
needs to read again. A short hold lets it use free slots to collect more.
Multiple in-flight batches can increase memory use and allow downstream
delivery out of order, even within one file.

For future [WorkCoordinator](../rfcs/0009-work-coordinator.md) integration,
keep the sync policy independent of the Phase 1 worker so a `ProgressWriter`
can apply it. Cooperative revocation stops new work. Release ownership only
after outstanding work settles and required syncs succeed.

[disk-test]: https://github.com/open-telemetry/otel-arrow/issues/5220#issuecomment-7883742829
[shared-sync]: filelog-receiver-phase1-spec.md#shared-checkpoint-sync

### Rotation, recovery, and operations

- Move/create keeps the old identity and replacement independent. A recognized
  replacement needing a new identity begins at offset zero; its own exact-locator
  durable state wins when present. Copytruncate remains detect-and-report
  best effort because its destructive interval cannot be closed portably.
- Restart recovery requires valid checkpoint state and surviving source bytes.
  The checkpoint is not a durable telemetry spool.
- Corrupt, incompatible, or ambiguously associated checkpoint state fails
  closed according to the checkpoint-format contract.
- Any release capable of creating durable quarantine provides an exclusive,
  supported inspect/reset/remove mechanism. Operators do not edit checkpoint
  bytes manually.
- Production qualification also requires a supported exclusive namespace
  inspection, evidence-backup, and explicit whole-namespace reset procedure;
  automatic salvage or rollback to an older generation is not implied.
- Whole-namespace reset requires a separately reviewed crash-safe operations
  design before implementation or production qualification. It must establish
  exclusion independently of potentially corrupt namespace authority, finish
  and durably publish an evidence backup before destructive action, avoid
  generation reuse within an existing namespace incarnation, use no-replace
  publication and required parent syncs, never replace a namespace directory
  while holding a lock on an old inode, and define every interrupted-reset
  recovery outcome. Until that design is approved, normal recovery remains
  fail closed and no reset procedure is authorized to replace or recreate the
  namespace.
- Phase 1 release qualification is Linux-first. Portable macOS and Windows
  identity and durable representations remain fixed, while enabling either
  platform requires separate conformance and durability evidence.

The Linux scanner requires Linux 5.6 or newer and a container security profile
that permits `openat2`; blocked or unavailable verification prevents admission.
Native directory resumption is enabled for ext4, XFS, and btrfs. Tmpfs and other
unqualified backends use conservative replay: resumed scans remain incomplete,
so discovery-based cleanup can stall even while positive discovery continues.
Repeated exhaustion of the fixed-order scan work budget can leave the same tail
of files or roots undiscovered.

Exact behavior is defined by the
[Phase 1 behavioral specification](filelog-receiver-phase1-spec.md), with its
[conformance specification](filelog-receiver-phase1-conformance.md). Exact
durable representation is defined by the
[checkpoint-format specification](filelog-checkpoint-format.md).

## Representative Phase 1 configuration

This short example shows the architectural knobs. The complete proposed schema,
defaults, validation relationships, pattern limits, and working-set admission
rules belong to the
[Phase 1 configuration contract](filelog-receiver-phase1-spec.md#proposed-configuration-contract).
The proposed schema is not yet a compatibility promise.

This example shows the Filelog node within the engine configuration structure.
Exporters and pipeline connections are omitted; this is not a complete runnable
pipeline. The engine state-root requirements are defined separately in this
design. The pipeline explicitly requests one core because Phase 1 rejects a
source pipeline allocated more than one core. Multi-instance source ownership
and coordinated scaling belong to Phase 3.

```yaml
version: otel_dataflow/v1
engine: {}
groups:
  default:
    pipelines:
      main:
        policies:
          resources:
            core_allocation: { type: core_count, count: 1 }
        nodes:
          filelog:
            type: "urn:otel:receiver:filelog"
            config:
              include: ["/var/log/app/*.log"]
              exclude: ["/var/log/app/debug-*.log"]
              include_file_metadata: none
              start_at: end
              discovery:
                reconcile_interval: 5s
                reconcile_jitter_percent: 10
              reader:
                eof_reprobe_interval: 250ms
              encoding: utf-8
              on_decode_error: preserve_raw
              framing:
                max_line_bytes: 1MiB
                max_record_bytes: 1MiB
                max_log_size_behavior: split
                force_flush_period: 0s
                multiline:
                  line_end_pattern: '^END request$'
              limits:
                max_open_files: 512
                max_read_bytes_per_turn: 128KiB
                max_partial_state_bytes: 256MiB
              batch:
                max_records: 1024
                max_bytes: 8MiB
              rotation:
                on_truncate: fail
              checkpoint:
                id: app-logs
              retry:
                max_attempts: 8
                initial_backoff: 100ms
                max_backoff: 5s
              on_retry_exhaustion: pause
```

The interval values above are reviewable initial defaults, not latency
guarantees. Full reconciliation and EOF tail reprobe are independently
validated and scheduled.

Some defaults are omitted from the short YAML above and are defined by the
complete configuration contract. They also encode deliberate tradeoffs.
`framing.force_flush_period: 0s` disables idle flush by default. Unterminated
records can wait indefinitely and occupy all partial-state slots; this is
observable capacity backpressure, not permission to invent a record boundary.
`rotation.on_truncate: fail` preserves the no-silent-skip posture by requiring
administration after detected truncation; operators that knowingly prefer
continued collection with an explicit gap select `read_new`.
`checkpoint.retention: 7d` makes inactive durable state eligible for removal
only after a continuous runtime-observed absence interval. Restart or incomplete
discovery resets that evidence, so repeated restarts can defer reclamation
indefinitely; retention is not a wall-clock upper bound across downtime. After
removal, a returning source is unrelated and can have existing contents
intentionally excluded by `start_at: end`.
Pinned rotated handles can occupy every open-file slot and pause descriptor
admission for new/live files until finalization succeeds or capacity is raised;
Phase 1 does not hide that condition behind a deadline-triggered loss policy.
The proposed 256 MiB partial-state budget is independent of tracked checkpoint
history and descriptor capacity; it is not a per-instance RSS promise. Too many
simultaneous unfinished records can fill all reserved framing slots and park
additional readers. Its default and conservative sizing require workload
qualification. Restart alone does not solve sustained capacity saturation.
The default eight-attempt delivery policy contributes about 11.3 seconds of
scheduled backoff before entering a delivery pause; the same budget applies to
pre-publication `NoRoute`. While paused, it retains the same batch and retries
after `retry.max_backoff` following each terminal retryable failure, without
reading new source content. Ack and successful checkpoint handling allow intake
to resume. A persistent outage can pause all files indefinitely. Retries can
still duplicate records at subscribers that accepted an earlier attempt.
Explicit `fail` and `drop_and_continue` remain alternatives. Invalid startup
topology fails immediately. Permanent downstream refusal handling is deferred
until typed metadata survives the topic boundary and its mapping is reviewed;
generic Nacks or `NoRoute` alone do not prove permanent refusal.

Collection pauses are accompanied by receiver-wide estimates of unread bytes,
observed unread age, and applied-but-not-durable progress. Observation freshness
and coverage remain visible, and threshold events are bounded. These describe
potential source-retention and replay exposure, not guaranteed loss or exact
application-record age; see the
[backlog telemetry contract](filelog-receiver-phase1-conformance.md#backlog-and-durability-lag-semantics).

### File metadata export

Internal source identity and Ack/checkpoint provenance are always maintained.
Exporting host file metadata is optional: `include_file_metadata` defaults to
`none`. Select `name` for a losslessly textual basename, `path` for textual path
and basename, or `native` to explicitly include bounded native-path evidence.
Even a basename may contain sensitive information. Text modes do not silently
fall back to native bytes or path hashes, and fragment metadata is controlled
separately by the framing contract. See the
[provenance contract](filelog-receiver-phase1-spec.md#provenance).

### Framing examples and application parsers

These are illustrative choices, not new named configuration profiles. Each
fragment belongs inside the Filelog node's `config` mapping in the engine
structure shown above. Other node settings and pipeline wiring are omitted.

Boundary-based collection (the default) waits for configured record boundaries:

```yaml
framing:
  force_flush_period: 0s
  max_line_bytes: 1MiB
  max_record_bytes: 1MiB
  max_log_size_behavior: split
```

Lower-latency collection explicitly permits partial records after an EOF-idle
interval. Its `rotation.rotate_wait` must remain greater than the flush period:

```yaml
framing:
  force_flush_period: 500ms
  max_line_bytes: 1MiB
  max_record_bytes: 1MiB
  max_log_size_behavior: split
rotation:
  rotate_wait: 5s
```

The second choice can emit incomplete application messages and make their
boundaries timing-dependent. Recovery can regroup surviving bytes. The first
avoids idle-time boundaries, but does not promise identical restart output or
completion of a line whose writer never supplies a boundary.

For JSON/CSV parsing, configure framing for complete application messages and
size limits for the expected records. Split fragments are not necessarily
independently parseable; truncation also breaks syntax and intentionally loses
bytes. Successful parsing alone does not prove that a fragment was a complete
message. Parser examples should preserve input and report failures, and must not
assume automatic fragment reassembly. Multiline JSON and CSV with quoted newlines
need explicitly supported framing/parser behavior. Strict oversized-message
handling needs a separate rejection or bounded-reassembly contract. See
[application-format composition](filelog-receiver-phase1-spec.md#composition-with-application-format-parsing).

### Required broadcast completion

For a required broadcast path, the engine topology--not the receiver
block--must also provide semantics equivalent to:

```yaml
topics:
  filelog-output:
    ack_propagation:
      mode: auto
    broadcast_ack_mode: all
```

The actual topology schema is engine-owned. The requirement is one aggregate
completion whose Ack means a nonempty ready membership of required eligible
subscribers all Acked. The shown capabilities are release requirements, not a
claim that current topic defaults provide them.

Conventional Kubernetes container logs can be collected through symlinks:

```yaml
include: ["/var/log/containers/*.log"]
follow_symlinks: true
```

or directly from resolved pod files without changing the general link default:

```yaml
include: ["/var/log/pods/*/*/*.log"]
follow_symlinks: false
```

Resolved-target exclusions still apply in the symlink form, so an exclusion
matching the corresponding `/var/log/pods/...` target prevents admission.

### Discovery policies and trade-offs

The following policies govern discovery and rotation:

| Policy | Why | Operator cost or limitation |
| --- | --- | --- |
| Later qualifying pass plus EOF inactivity before still-linked finalization; cancellation ends before D17 | Avoid irreversible finalization from one missed scan | Handles and framing state can remain pinned indefinitely; repeated moves or undetected outages can still cause false finalization and replay/skip on rediscovery |
| Pass-wide blocking for missing roots, replaced directories, or required traversal/policy failures | Missing coverage cannot establish absence | Cleanup can stall across the receiver, exhausting resident or tracked capacity; positive reading and qualified resident unlink remain available |
| Binding-check exclusion fast path, with complete-pass fallback for uncertain bindings | Revoke confirmed exclusions without waiting for unrelated scanning | Wrong revocation can lose unread source bytes; uncertain bindings can delay revocation indefinitely |
| Bounded alias inspection and point-in-time target evidence | Keep scanning bounded without claiming an atomic namespace snapshot | Uninspected excluded aliases and later namespace changes may escape detection; exclusions are not an instantaneous privacy boundary |

For late-write capture and terminal framing, prefer include patterns that stop
matching rotated names. Explicit exclusion of an inspected rotated name instead
requests revocation without D17, preserving Active checkpoint state. Moving an
already tracked file into an uninspected excluded subtree may not stop reading
new bytes and may eventually lose its checkpoint association through retention.
A separate eligible alias prevents revocation under the specified binding rules.

Use node-appropriate includes; absent optional roots also block negative
conclusions. Directory removal/recreation, persistent loops under followed
recursive includes, or unavailable exclusion mappings can stall cleanup. Emit
bounded diagnostics naming the reason and relevant path, and report pinned-handle
pressure and delayed admission. Pinned readers are never evicted to hide a stall.
Qualified unlink handling bypasses discovery stalls, but writes, framing,
delivery, or checkpoint failure can still delay disk-space release.

After a detected environment change, restore or verify the intended storage,
then restart or use supported reconfiguration that recreates the receiver.
Checkpoints and progress remain intact, and restart does not bypass sync-failure
handling. Automatic startup can baseline an unexpected environment; root
identity checks do not detect every mount change. Deployment must provide the
expected storage before startup.

Qualification must measure both Kubernetes path
layouts under pod churn: confirmation delay, incomplete-pass frequency,
pinned-handle pressure, and delayed admission.

## Normative architecture examples

These examples illustrate cross-cutting contracts. Exact source ranges, framing
state transitions, malformed-input cases, and fault cases are in the
[Phase 1 conformance specification](filelog-receiver-phase1-conformance.md#normative-examples).

### Multiline timestamp interpreted by a processor

```text
BEGIN request id=42
user=alice operation=payment
event_time=2026-08-21T10:15:02.331-07:00
result=failed
END request
```

An end pattern matching `^END request$` makes the five physical lines one OTAP
record. The receiver sets observed time and source provenance. A processor may
extract and interpret `event_time`; success or failure of that interpretation
does not alter receiver framing or source progress.

### Move/create rotation

`app.log` with locator A is renamed to `app.log.1`, and a new `app.log` with
locator B is created. A retains its identity and resident descriptor and is read
through EOF plus the rotation wait. B is discovered independently and receives
separate progress from offset zero, regardless of `start_at`. B never inherits
A's offset, and bytes written before B's first reconciliation remain eligible.

### Copytruncate observation gap

A rotation tool copies `app.log`, an application appends more bytes, and the
tool truncates the original before the receiver observes those appended bytes.
Those bytes may exist in neither surviving file. Checkpoint logic cannot recover
bytes that were never captured, and truncation followed by regrowth may not be
observable. The receiver therefore reports only detectable evidence and
recommends move/create rotation.

### Crash before Acked progress is filesystem-synced

The synced durable frontier is offset 100. The receiver emits and receives Ack
through offset 200, then appends and applies that progress without syncing it.
After a crash, recovery may stop at 100 if the later WAL suffix is absent or an
allowed torn tail, causing replay from 100, or may replay through 200 if the
complete valid transaction survived. It cannot recover progress beyond a
validated Ack-authorized transaction. Unsynced storage can also expose
non-tail damage that fails the namespace closed and requires explicit recovery.
Duplicate delivery is possible; skipping unacknowledged source data is not.

## Alternatives considered

| Alternative | Why it is not selected for Phase 1 |
| --- | --- |
| Port the Go or Stanza receiver | It mixes semantic operators with source framing and progress |
| Use path as checkpoint identity | Rename and path reuse detach progress from the underlying file |
| Use fingerprint as identity | Empty, short, and common-prefix files collide |
| Use native inode or file ID permanently | Native locators can be reused and are not durable logical identity |
| Partition by CPU, thread, or deployment generation | Topology changes would change ownership and checkpoint keys |
| Perform blocking file work on the async runtime | A slow filesystem could stall the current-thread pipeline runtime |
| Use an unbounded blocking pool | Stuck filesystems could create hidden thread and queue growth |
| Commit progress after emission rather than Ack | Downstream rejection or failure could silently lose data |
| Rewrite the complete checkpoint after every Ack | Ack cost would scale with all tracked files rather than changed files |
| Claim copytruncate correctness | Its destructive transition may be unobservable |
| Treat candidate discovery as ownership | Candidate events lack assignment revisions, fencing, and revoke completion |
| Pre-partition the Phase 1 store | Mapping, identity authority, fencing, and migration remain unresolved |
| Add per-file batches immediately | It requires new ordering, retry, memory, commit, and drain contracts |
| Persist every emitted OTAP batch | That is a durable spool with a different storage, lifecycle, and capacity design |

Journald remains useful lifecycle precedent for a dedicated blocking worker,
bounded handoff, retained batch, and Ack-gated progress. Filelog cannot reuse its
source mechanics because discovery, byte offsets, decoding, framing,
fingerprints, and rotation differ. Quiver provides useful versioning, integrity,
and atomic-publication conventions, but its segment and cursor data model is not
the filelog checkpoint model.

The [shared source-receiver contract](source-receiver-shared-contract.md) defines
the proposed Ack/commit, state-root, ownership, lifecycle/readiness, administration,
and future fencing boundaries with Journald. Agreement on these boundaries
precedes freezing the affected APIs; shared implementation is not a Phase 1
prerequisite, and source-specific checkpoint formats remain separate.

## Future questions -- non-blocking for Phase 1

Safe framing-only reconfiguration at durable clean boundaries is a migration
follow-up. Phase 1 retains fail-closed profile mismatch handling, including for
`Clean` resume state, until the explicit transition and checkpoint-versioning
contract is implemented. See the
[profile-transition requirements](filelog-receiver-phase1-spec.md#follow-up-framing-profile-transitions-at-clean-boundaries).

1. Is the single-instance Phase 1 delivery an acceptable first step for #2844
   while shared identity, ownership, and fencing remain the target?
2. Which engine-, group-, controller-, or service-level boundary should own the
   Phase 3 identity registry and ownership coordinator?
3. What consistency model, fencing-token allocation, measured assignment
   scheme, assignment revision, revoke deadline, receiver confirmation, and
   readiness contract should Phase 3 use?
4. Do Phase 3 receivers access checkpoint storage directly or through the
   coordination service, and how is Phase 1 state migrated without mixed
   ownership, skipped data, or avoidable duplicate ingestion?
5. Beyond Phase 1's receiver-wide bounded in-flight window (`batch.max_in_flight`,
   contiguous head commit, and receiver-wide Nack intake gating), is per-file or
   per-shard failure isolation justified in Phase 2, and what failure domain
   should it use?
6. Which public OTAP attributes, if any, represent body and frame source ranges,
   and what stable meaning should optional record numbers have?
7. What integrated aggregate working-set admission model and representative
   measurements are required before making a per-instance memory claim?
8. What Windows fault evidence is sufficient for a crash-durability claim in
   the absence of Unix-equivalent directory sync?
9. Which implementations of the agreed
   [shared source-receiver contract](source-receiver-shared-contract.md) should
   be extracted after both receivers demonstrate compatible requirements?

## Phase 1 completion criteria

Phase 1 is complete only when implementation, documentation, and evidence
conform to this architecture and the detailed specifications. Source-level unit
tests alone do not establish production readiness. Qualification must demonstrate
the engine process-fatal worker-join path, including blocked replacement and
namespace exclusion while a worker survives.

| Validation category | Required evidence |
| --- | --- |
| Discovery | Growing-file admission; include/exclude and alias behavior; new-only `ignore_older_than`; complete/incomplete inventories; independently bounded jittered reconciliation and EOF reprobe; safe FIFO/device/link probing; cancellation; overflow rediscovery and fairness; no false removal |
| Identity | Exact-locator recovery guarded by prefix and committed-frontier evidence; changed-locator equal fingerprints; lifecycle eligibility; framing-profile incompatibility; locator reuse; growing evidence; unrelated-file `start_at`; matched-path offset-zero rotation replacement; quarantine reconnection; durable registration |
| Ownership | Namespace serialization; overlapping-pattern runtime leases; lease survival across descriptor eviction; fail-closed registry behavior; no readiness overclaim |
| Readers and bounds | Open-descriptor cap plus process-limit warning; transient-probe cap; `EMFILE`/`ENFILE` backoff; shared source-turn buffer; eviction blocked by unresolved deltas; charged partial state across descriptor turnover and Ack waits; upfront framing-slot admission, observable capacity waiting, and process-pressure composition; carry-over without reread; hot/cold fairness; EOF reprobe; checked arithmetic; conservative aggregate admission |
| Decoding and framing | Every supported encoding; LF, CR, BOM, NUL, malformed input, source ranges, multiline bounds, split/truncate determinism and decode-fail precedence, continuation restart, incomplete-unit idle flush, and marked D17 terminal emission |
| OTAP boundary | Raw body; opt-in path/name/native export with none default; internal progress provenance independent of attributes; bounded native-path/fragment registry; observed time; deferred generic offset/number; no receiver semantic parsing; bounded cardinality |
| Delivery | Nonempty ready membership; engine-aggregated all-required Ack; graph rejection without every Ack dependency; universal unresolved-delta ordering; uniform bounded Nack retry; retry exhaustion; atomic progress bound; receiver-wide coupling |
| State root | Engine-supplied absolute root independent of working directory; secure provisioning and ancestor durability; interrupted creation and unavailable/invalid-root failures; explicit root-change semantics |
| Recovery output | Crash after idle flush with appended text, completed UTF-8/UTF-16 units, or malformed input; delayed-sync loss; changed metadata; no claim of identical record replay |
| Checkpoints | Crash-safe first publication and later compaction; recovery directory barrier before source reads, checkpoint mutation, or cleanup; namespace-digest association; bounded transaction classes; append repair; reachable snapshot invariants; bounded advisory paths; missing authority; corruption/torn-tail distinction; protected cleanup; exact keep-failed; durable reset/retention |
| Rotation | Matched-path move/create recognition, descriptor-dependent late writes, finalization behind open/retained/carry-over state, Nack and drain ordering, diagnosable pinned-descriptor pressure, marked D17 terminal emission, detectable truncation, copytruncate gap, both truncate policies, and post-transition old-epoch completion rejection |
| Lifecycle | Startup ordering; drain under backpressure; drain timeout; clean drain without Shutdown; direct Shutdown; cooperative cancellation; blocked-kernel limitation |
| Linux release platform | Logical identity, path, open-file, rotation, lock, publication, crash, and fault behavior validated on Linux |
| Portability preservation | macOS and Windows locator, path, rotation, and checkpoint semantics remain fixed and covered by format vectors; enabling either platform requires its own conformance and durability evidence |
| Operations | Required operable quarantine inspection/reset/removal; production namespace inspection/backup/reset procedure; explicit non-permanent WAL audit history; bounded metrics/events; no per-file metric labels; actionable local-locator conflict, pinned saturation, quarantine, checkpoint, copytruncate, and lifecycle signals |

The
[Phase 1 behavioral specification](filelog-receiver-phase1-spec.md)
must be reviewed and implemented. The
[Phase 1 conformance specification](filelog-receiver-phase1-conformance.md)
must remain aligned with it and provide the required evidence. The
[checkpoint-format specification](filelog-checkpoint-format.md)
must exist, be approved, match the implementation, and provide conformance
vectors for encoding, replay, corruption, torn writes, versions, platforms, and
migration. Its absence is a release blocker. The engine configuration/API and
provisioning path implementing the stable state-root contract must also be
reviewed, implemented, and qualified before Phase 1 release; a literal
`${engine.state_dir}` in this document is not evidence that integration exists.

## Detailed specification references

- [Phase 1 terminology](filelog-receiver-phase1-spec.md#terminology)
- [Phase 1 scope](filelog-receiver-phase1-spec.md#phase-1-scope)
- [Complete proposed configuration and validation](filelog-receiver-phase1-spec.md#proposed-configuration-contract)
- [Discovery reconciliation](filelog-receiver-phase1-spec.md#discovery-reconciliation)
- [Identity and local ownership](filelog-receiver-phase1-spec.md#identity-and-local-ownership)
- [Reader scheduling and descriptor resources](filelog-receiver-phase1-spec.md#reader-scheduling-and-descriptor-resources)
- [Source decoding and framing](filelog-receiver-phase1-spec.md#source-decoding-and-framing)
- [OTAP output](filelog-receiver-phase1-spec.md#otap-output)
- [Ack, Nack, and checkpoint timing](filelog-receiver-phase1-spec.md#ack-nack-and-checkpoint-timing)
- [Checkpoint semantic contract](filelog-receiver-phase1-spec.md#checkpoint-semantic-contract)
- [Rotation and truncation](filelog-receiver-phase1-spec.md#rotation-and-truncation)
- [Backpressure, cancellation, and lifecycle](filelog-receiver-phase1-spec.md#backpressure-cancellation-and-lifecycle)
- [Failure containment](filelog-receiver-phase1-spec.md#failure-containment)
- [Resource admission models](filelog-receiver-phase1-conformance.md#resource-admission-models)
- [Platform requirements](filelog-receiver-phase1-spec.md#platform-requirements)
- [Telemetry and health events](filelog-receiver-phase1-conformance.md#telemetry-and-health-events)
- [Detailed validation matrix](filelog-receiver-phase1-conformance.md#validation-matrix)
- [Detailed normative examples](filelog-receiver-phase1-conformance.md#normative-examples)
- [Exact checkpoint-format specification](filelog-checkpoint-format.md)

## References

- [Epic #2844](https://github.com/open-telemetry/otel-arrow/issues/2844)
  and seed [#2321](https://github.com/open-telemetry/otel-arrow/issues/2321)
- [Journald receiver design](journald-receiver.md) and
  [issue #2858](https://github.com/open-telemetry/otel-arrow/issues/2858)
- [Topic architecture](topic-architecture.md)
- [Extension system architecture](extension-system-architecture.md) and
  [extension requirements](extension-requirements.md)
- [Quiver architecture](../crates/quiver/ARCHITECTURE.md)
- [OpenTelemetry semantic-convention naming guidance](https://opentelemetry.io/docs/specs/semconv/general/naming/)
  and [general log attributes](https://opentelemetry.io/docs/specs/semconv/general/logs/)
- [OpenTelemetry Collector filelog receiver](https://github.com/open-telemetry/opentelemetry-collector-contrib/blob/main/receiver/filelogreceiver/README.md)
