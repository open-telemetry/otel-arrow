<!-- markdownlint-disable MD013 -->

# Filelog Receiver Phase 1 Conformance Specification

This document owns the detailed resource-admission models, telemetry semantics,
validation matrix, and normative examples for the [Phase 1 behavioral
specification](filelog-receiver-phase1-spec.md). Moving this reference material
out of the behavioral specification changes review structure, not normative force.

## Resource admission models

The formulas in this section are conservative implementation and test guidance
for the proposed components. Their population bounds and checked-arithmetic
requirements are normative; coefficients and provisional ceilings are not
stable architecture or wire-format constants. They must be revised from
representative measurements when implementation layout changes. They are not
exact RSS, allocator-resident memory, universal throughput, or performance
guarantees.

Every sum, product, cast, and duration conversion uses checked arithmetic,
except the intermediate transaction-byte product in the
[capped WAL bound](filelog-receiver-phase1-spec.md#publication-compaction-cleanup-and-recovery).
That product may saturate only before taking the minimum with the configured
byte threshold, preserving the exact mathematical result. All subsequent
file/recovery sums and prospective append increments remain checked.

### Candidate and identity reconciliation

Let `T`, `Q`, and `O` be `max_tracked_files`, `max_pending_candidates`, and
`max_open_files`. `L = 4096` (complete native path, including terminator)
and `B = 64` (scanner slots) are internal limits. `F` is the configured
fingerprint length; `M = 65535` is the checkpoint format maximum.
`P = 44 + ADVISORY_PATH_STORED_MAX_BYTES = 4140` covers the encoded advisory
path, including its bounded stored bytes and full-path digest.

```text
standalone = T * (3*L + 512)
           + (Q + O) * (2*(L + F) + 512)
           + O * (L + 1024)
           + 4096 + L + F
identity_reconciliation =
    standalone
  + 2 * (B * (L + F + 256) + 2*F) + F
  + O * (10*F + 10*P + 4096)
  + T * (M + P + 34 + 384)
  + T * 1024
```

Standalone construction uses its own supplied limits. Both it and the
combined startup estimate accept equality at 1 GiB (1,073,741,824 bytes).
Charge configured capacity even when few files are present.

| Owner | Simultaneous storage charged at startup |
| --- | --- |
| Reconciler | Each tracked record owns a binding and two full-path aliases; 512 bytes cover its record, ID-only indexes and worklists. Each pending or overflow slot owns a path and fingerprint with room for growth, plus 512 bytes for bookkeeping. Offers borrow these slots. |
| Reconciliation transients | `O*(L+1024)` covers normalized bindings, publication metadata and temporary sets up to the offer limit. `4096+L+F` covers fixed storage and one overlapping buffer replacement. |
| Scanner and identity scratch | The scanner and reader validator each reserve `B` observation slots and two probe prefixes, even when idle. Reconciliation borrows observations; identity owns one `F`-byte reread buffer. |
| Worker handoff and identity group | The selected source owns a lexical path, resolved parent and prefix. The `O`-scaled reserve covers this evidence, association scans, prepared operations and reader seeds, fingerprint-growth updates, WAL encoding and retry state. Do not add these per pending candidate. |
| Checkpoint and admission staging | The durable table retains its own fingerprint (up to `M`, even for incompatible profiles), advisory path and 34-byte committed-frontier guard. Admission blocks incompatible active records before supersession. Replay bounds a compatible record's fingerprint by `F`, so the open-file transaction allowance already covers its staged copy. |
| Provisional margin | The 1 KiB per tracked file is policy margin, not measured lease-registry B-tree storage or retained removal events. The reader table covers its own lease guards and indexes. A smaller margin needs evidence including B-tree node overhead. |
| Admitted reader | The seed moves its prefix and lease into the scheduler; refusal returns the seed. The reopen source retains both paths, **not** a second prefix. The [reader table](#reader-table) and shared source-turn buffer are separate from this ceiling. |

**Discovery handoff:** the producer moves the scanner and reconciler with the
selected source and waits for their return. Count one state, not one batch each
for producer, queue and reader. Revisit the budget before allowing independently
owned discovery batches to coexist. This contract does not limit data delivery.

At defaults, the identity/discovery estimate is **983,425,088 bytes**, leaving
**90,316,736 bytes** under its ceiling. The separate reader-table estimate is
748,521,072 bytes. Setting only `limits.max_tracked_files` to **11,077** changes
the estimate from **1,064,344,257 bytes (accepted)** to **1,073,803,697 bytes
(rejected)**. Reduce the configured populations until the estimate fits.

The [heap fixture][discovery-heap] measures the reconciler only. Qualify the
reader table and whole-receiver RSS separately under integrated load.

[discovery-heap]: ../crates/core-nodes/src/receivers/filelog_receiver/docs/reconciliation.md#memory-accounting

### Framer payload

Use the formula for the selected framer; do not add both for the same reader.
These are payload allowances, separate from inline state and regex storage.

For newline-only `LineFramer`, retain the existing conservative allowance:

```text
copies = 2 for non-raw preserve_raw; 1 otherwise

newline_peak_payload =
  4 * copies *
    (min(max_line_bytes, max_record_bytes) + max_record_bytes)
  + 16 * copies
  + 16
```

For `MultilineFramer`, including line replay:

```text
line_source = max_line_bytes + 8 for raw or preserve_raw
line_source = 2 * max_line_bytes + 8 otherwise
line_text = 0 for raw; max_line_bytes otherwise
record_copies = 2 for non-raw preserve_raw; 1 otherwise

multiline_peak_payload =
  4 * (line_source + line_text + record_copies * max_record_bytes)
```

Grouping retains a complete bounded physical line independently of the record
limit. Exact source bytes support safe-unit replay and source offsets, including
UTF-16 replacement output. UTF-16 source can use two bytes per decoded ASCII
byte; the eight-byte allowance covers BOM and delimiter storage. Preserve-raw
prospective sizing already bounds exact body bytes by the line limit.

The factor four conservatively covers old/new buffer growth. Regex storage,
decoder objects, other inline state, and allocator overhead are separate charges.
The primitive exposes this payload estimate and its actual retained capacities;
receiver admission must account for all simultaneously retained storage.

### Regex construction and worker scratch

Apply the [regex execution policy](filelog-receiver-phase1-spec.md#regex-execution-policy)
before source activation. Keep three charges distinct: transient compilation,
shared retained programs, and worker-local scratch. Per-program NFA limits and
per-cache lazy-DFA limits do not establish either aggregate charge.

For the initial meta-engine implementation, full and one-pass DFAs and the
bounded backtracker are disabled; implicit captures are retained. The worker
model counts the reachable lazy-cache paths, capacity-growth
overlap, and PikeVM storage derived from canonical forward-NFA states,
capture slots, and epsilon branches. The implementation
must document its coefficients and re-audit them when engine internals change.
Fresh-cache measurements alone are insufficient because PikeVM scratch is
allocated lazily. Post-search reports can also omit spare allocation capacity.

Qualification must compare engine-reported storage with measured peak/live
allocations for construction and forced fallback separately. Report any
unqualified compilation reservation, admission integration, or control-latency
target explicitly. Do not treat a successful microbenchmark as a complete
receiver memory or control-latency qualification.

### Aggregate partial-state capacity

`limits.max_partial_state_bytes` bounds charged unfinished state across all
resident and nonresident readers. Durable tracked identities, partial readers,
and resident descriptors are separate populations. Neither `max_open_files`
nor the number of recently active files proves a bound on retained partial
state. `max_tracked_files` still bounds the total logical-reader population,
but does not reserve a maximum-sized payload for every historical identity.

For each reader, the implementation derives a conservative charge from its
owned buffer capacities, mutable decoder/framer allocations, and partial-state
metadata. This is explicit allocation accounting with documented conservative
container overhead, not allocator usable-size queries, RSS, or logical PData
`MemoryTicket` sizes. The framer payload formula above remains a conservative
per-reader payload peak; additional mutable state must be separately bounded.
An implementation cannot claim complete accounting merely from body lengths.

```text
partial_state_slot_bytes = conservative configured single-reader peak
partial_state_slot_count = floor(max_partial_state_bytes / partial_state_slot_bytes)
partial_state_reserved = admitted_slot_count * partial_state_slot_bytes
partial_state_used = sum(actual charged unfinished allocations)
partial_state_used <= partial_state_reserved <= max_partial_state_bytes
```

All arithmetic is checked. Each holder's actual charge must also fit its own
slot. The slot peak includes old/new buffers coexisting during growth, owned
source-turn remainders, source/text representations, mutable decoder/framer
state, and continuity windows. Unused reservations are not allocated payload or
RSS, but are unavailable to other readers. The remaining budget below one full
slot cannot admit another reader. Admission precedes source content reads.
Release follows actual ownership release at a clean framing boundary, removal,
or cleanup, as specified by the behavioral contract. Transfers into a batch or
carry-over require destination admission without an unaccounted interval.
Independent copies count independently; shared allocations count once within
this physical-capacity model. This does not change the proposed logical
retained-work RFC's per-owner attribution semantics.

For aggregate admission, replace an unmultiplied single-reader framer allowance
with the complete partial-state budget. Add the one shared source-turn buffer,
shared immutable regex programs, checkpoint/identity state, and simultaneous
batch/carry-over allocations once in their respective models. Filelog regex
caches are worker-owned and charged for each simultaneously retained worker /
pattern pair, including deferred fallback scratch. Decoder storage and any
other mutable per-reader framing state belong in the partial-state charge. Do not multiply
shared scratch by the durable tracked population or add the same framer payload
again outside the budget.

Startup derives a worst-case single-reader charge, including growth, and
rejects a budget smaller than that value. The budget does not promise that all
tracked files can simultaneously hold maximum-sized partial records. Runtime
slot exhaustion parks new readers while admitted work remains serviceable. All
slots can remain held indefinitely by boundary-less input with idle flush
disabled. Only reservation/accounting violations use the partial-state terminal
failure path; capacity saturation does not permit discard-and-rewind.

At the proposed defaults, the multiline payload formula is 16,777,248 bytes
per worst-case text/preserve-raw reader. A 256 MiB budget therefore admits at most
15 worst-case slots before other mutable state is included, even when actual
records are short. This is a conservative payload estimate, not the final slot
size or a promised reader count. Conversely, 10,000 readers retaining only a 1 MiB payload each
would already need about 9.77 GiB. Qualification must report measured retained
and transient layouts, feasible concurrent partial-reader populations, and
representative defaults rather than equating tracked history with RAM capacity.

Oversize truncate retains its bounded prefix plus decoder/scan state and
counters, never its complete discarded tail. Multiline sizing follows actual
byte-bound and overflow state, not `max_multiline_lines * max_line_bytes`.
Benchmarks include many short records, simultaneous long partial records,
UTF-16/preserve-raw amplification, multiline lookahead, and arbitrarily long
truncate scans. They also measure descriptor churn and control latency.

This cap protects only Filelog unfinished state. It neither replaces the
process-wide memory limiter nor implements the future pipeline retained-work
budget. Deployment qualification includes process headroom and the combined
working set of all configured receiver instances and downstream components.

### Reader table

The bounded clean-yield continuation and guard, plus unread-age and latest-size
observations, belong to each reader's metadata allowance. Qualification must
show that the concrete reader-table layout includes them; the existing numeric
allowance is not proof that new fields fit. Slot release cannot move a variable
partial-record buffer into this metadata allowance.

```text
reader_table_payload =
  max_tracked_files *
    (FINGERPRINT_MAX_BYTES + 2 * P + 1024)
  + max_read_bytes_per_turn
```

The per-reader fixed term covers the logical reader, bounded indexes, ready and EOF
scheduling state, lease guard, and collection overhead. The final term is the single
shared source-turn buffer, not one buffer per reader.

### Batch state

Receiver-wide batch state consists of at most one open batch, a bounded ordered
window of up to `batch.max_in_flight` retained in-flight batches (default `1`,
range `1..=64`), and at most one carry-over record. Simultaneous open plus
retained batches never exceed `batch.max_in_flight`. Each batch is bounded by:

- `batch.max_records`;
- `batch.max_bytes` under the shared logical-size function;
- `min(batch.max_records, 4096)` distinct file deltas and the
  [checkpoint-format-defined](filelog-checkpoint-format.md#maximum-encoded-lengths-summary)
  `MAX_PROGRESS_TX_FRAME_BYTES`;
- one first-record deadline on the open batch;
- one correlation tuple and fixed-size retry state per active window slot; and
- bounded Arrow/library overhead measured separately.

Retained and outgoing batch values may share Arrow buffers. Matching Ack
releases a retained batch's Arrow payload buffers and per-row provenance
immediately so an out-of-order Acked tail batch waiting behind an unresolved
head does not pin payload memory while keeping its progress deltas and
unresolved-delta vetoes until applied. The model does not claim that cloning
has zero overhead.

At most one carry-over may coexist with the retained window (waiting only when
sealing fills all `batch.max_in_flight` slots). It adds at most one record's
`batch.max_bytes` logical projection, exact bounded attributes/ranges, one
progress delta, and one post-frame decoder/framer resume state. Aggregate
admission uses checked arithmetic for the simultaneous retained-window plus
carry-over logical peak:

```text
batch_and_carry_over_bytes =
  batch.max_bytes * batch.max_in_flight + maximum_record_bytes
```

This bound must fit `usize` without overflow; it does not assume the carry-over
shares mutable source or batch storage.

### Checkpoint recovery

Durable artifact maxima are derived from:

- `checkpoint.compact_after_bytes`;
- `checkpoint.compact_after_transactions`;
- `limits.max_tracked_files`; and
- `identity.fingerprint_bytes`.

The configured population at the selected fingerprint window must first fit all
file and recovery ceilings below. The recovery snapshot budget then admits
historical evidence: take the smaller of the maximum snapshot for that population
at the format's 65535-byte fingerprint limit and the largest snapshot budget that
fits all three file/recovery formulas. This budget does not shrink when only the
selected fingerprint window is reduced. It does not reserve every maximum-width
record when that would exceed the recovery ceilings. Retained records remain
subject to the admitted snapshot-byte and tracked-record limits.

The store derives:

- maximum admitted snapshot bytes, including historical fingerprint evidence;
- conservative maximum WAL bytes and transaction count using the checked
  interacting-threshold formulas from the behavioral specification;
- maximum transaction bytes; and
- maximum snapshot-record bytes.

The derived maximum transaction-byte value is the
[checkpoint-format](filelog-checkpoint-format.md#maximum-encoded-lengths-summary)
`WAL_MAX_TX_FRAME_BYTES` hard cap. It therefore covers both the 4,096-operation
progress class and the at-most-256-operation non-progress class, including any
transaction that stops earlier at the 16 MiB body bound. It is necessarily at
least `MAX_PROGRESS_TX_FRAME_BYTES`, so every valid maximum-size Ack/drop
transaction is encodable and recoverable.

The complete `checkpoint.db` is bounded by a fixed 1 GiB ceiling:

```text
maximum checkpoint bytes =
  CHECKPOINT_HEADER_BYTES + maximum snapshot bytes + maximum WAL bytes
```

Snapshot bytes include the snapshot header and footer but exclude the 24-byte
container header. WAL bytes count only transaction frames, with zero for an
empty WAL. All sums are checked. Compaction disk admission additionally covers
the active file plus one replacement header/snapshot prefix. No separate WAL
header or retired generation pair is charged. The conservative recovery working
set is the larger of:

```text
snapshot phase =
  CHECKPOINT_HEADER_BYTES + 4 * maximum snapshot bytes

WAL phase =
  CHECKPOINT_HEADER_BYTES + 3 * maximum snapshot bytes
  + maximum WAL bytes
  + 4 * maximum transaction bytes
```

The combined recovery model also must not exceed 1 GiB. Recovery validates declared
counts and lengths before allocation, reads only the immutable prefix first,
drops its input buffer before loading the WAL, and decodes/applies one
transaction at a time. The `maximum WAL bytes` term is a conservative
configuration allowance, not a buffer sized to the physical WAL. Lowering
compaction thresholds permits streaming recovery of an older, larger WAL
under the fixed 1 GiB complete-file ceiling; snapshot, tracked-record, and
per-transaction admission remain enforced. Such a store must compact before
its next append. No old-WAL-sized allocation is permitted.

The 16 MiB transaction cap contributes up to four transaction buffers, roughly
64 MiB, to the conservative WAL phase. A rejection identifies whether the
complete checkpoint file, snapshot section, WAL section, snapshot phase,
WAL phase, or checked
arithmetic failed and reports the contributing configured values. Actionable
knobs are `checkpoint.compact_after_bytes`, `limits.max_tracked_files`, and
`identity.fingerprint_bytes`; the format transaction cap itself is fixed and is
not presented as a configurable remedy.

The maximum size written by a store is compatible with the maximum size the same
configuration reads. An append or compaction that would exceed the bound is refused
before in-memory authoritative state advances.

### Aggregate admission

Phase 1 admission combines candidate/identity, reader, framer, batch,
checkpoint, regex, decoder, channel, lease, Arrow, and fixed worker state into one
coherent admission decision without double-counting shared terms.

Phase 1 requires this integrated model and representative measurement before claiming
a complete per-instance RSS ceiling.

Until representative measurements replace a provisional coefficient or
ceiling, startup uses the conservative value and prefers rejection to an
unsupported memory claim. Every rejection identifies the failing formula, its
computed value and ceiling, and the contributing configuration knobs rather
than reporting a generic invalid configuration.

## Telemetry and health events

### Cardinality contract

The experimental receiver uses the `receiver.filelog` metric-set namespace.
Its instruments are development stability and are not a stable public API.

Metric labels are bounded and use fixed dimensions such as reason, policy, result, or
rotation type. Paths, `file_id`, runtime locators, fragment IDs, checkpoint IDs supplied
by users, and raw error strings are never metric labels.

Detailed identity and path context appears only in bounded, sampled, and rate-limited
health events. Event payload values are bounded. Repeated failures cannot create an
unbounded event queue or log flood.

### Metric inventory

| Semantic handle, not a stable instrument name | Required semantics |
| --- | --- |
| `records_emitted` | OTAP records/fragments emitted |
| `source_bytes_read` | Original source bytes read |
| `body_bytes_emitted` | Logical body bytes emitted |
| `batches_emitted` | Initial batch sends |
| `batches_acked` | Matching terminal Acks |
| `batches_nacked` | Matching aggregate downstream Nacks |
| `batches_resent` | Retry sends |
| `retry_attempts` | Resend attempts |
| `retry_exhausted` | Initial attempt-budget exhaustion, once per retained batch when that batch first exhausts `retry.max_attempts`; periodic paused failures do not increment it again |
| `delivery_paused` | Gauge active while any retained batch is in paused exhaustion, with bounded reason (aggregate Nack or pre-publication NoRoute); coalesced entry/recovery health events across the paused interval; no per-file labels |
| `delivery_pause_duration` | Gauge of elapsed current delivery pause; zero after no retained batch remains paused |
| `stale_completions` | Ignored stale Ack/Nack completions |
| `ack_membership_failures` | Required publication rejected for zero/unready/unsafe Ack membership |
| `records_dropped_on_retry_exhaustion` | Explicit `drop_and_continue` loss |
| `checkpoint_transactions` | Logical WAL transactions by operation class |
| `checkpoint_persists` | Successful append/sync/publication operations |
| `checkpoint_failures` | Store failures by bounded operation class |
| `checkpoint_duration` | Append/sync latency |
| `checkpoint_sync_delay` | Ack-to-required-sync delay |
| `wal_bytes` | Current bounded WAL size |
| `wal_transactions` | Current transaction count |
| `compaction_duration` | Synchronous compaction latency |
| `recovery_duration` | Bounded namespace recovery latency |
| `files_discovered` | Stable candidate observations |
| `files_tracked` | Current durable tracked population |
| `files_open` | Current resident tail handles |
| `files_quarantined` | Current durable quarantined population |
| `quarantine_entries` | Cumulative transitions into quarantine by bounded reason |
| `identity_resets` | New identity due to mismatch/ambiguity |
| `runtime_lease_wait` | Time waiting for local locator ownership |
| `local_locator_conflicts` | Rejected duplicate local ownership by bounded result |
| `namespace_lock_wait` | Time waiting for checkpoint namespace |
| `rotations` | Move/create finalizations and descriptor-free disappearance containment by bounded outcome |
| `copytruncate_detected` | Observable truncation detections |
| `descriptor_evictions` | Completed resident-handle evictions |
| `partial_state_bytes` | Gauge of current conservative unfinished-state charge, including nonresident readers |
| `partial_state_reserved_bytes` | Gauge of capacity committed to admitted framing slots, including unused reservation |
| `partial_state_admitted_readers` | Gauge of current slot holders |
| `partial_readers_waiting` | Gauge including readers awaiting first admission; one bounded reason per reader, in precedence order: enforced process pressure, partial-state capacity, descriptor capacity, framing boundary |
| `partial_state_accounting_failure` | Count of terminal reservation/accounting invariant failures; ordinary slot saturation is not a failure |
| `descriptor_reopen_failures` | Revalidation/reopen failures by reason |
| `descriptor_budget_warnings` | Startup descriptor-budget warnings by bounded result |
| `pinned_rotated_handles` | Current pinned rotated-handle count |
| `pinned_rotated_oldest_age` | Age of the oldest pinned rotated handle |
| `pinned_rotation_saturation` | Resident-handle saturation attributable to pinned rotation capture |
| `carry_over_records` | Records retained across a full in-flight window because final projected size did not fit |
| `eof_reprobes` | Scheduled EOF source probes |
| `environmental_reprobes` | Bounded transient retries by operation and error class |
| `read_paused_time` | Source-read pause due to backpressure, full in-flight window, or active slot retry |
| `estimated_unread_bytes` | Gauge in source bytes: aggregate observed backlog for validated tracked source identities/epochs; subject to coverage and observation freshness below |
| `oldest_observed_unread_age` | Gauge in seconds: oldest still-unread observation marker; not application event age or exact age of every pending byte |
| `applied_not_durable_bytes` | Gauge in source bytes: applied progress beyond the confirmed durable frontier, counted only within the same file identity/epoch |
| `backlog_observation_sources` | Receiver-wide source counts by bounded status: observed, unknown, or invalidated; not per-file labels |
| `backlog_observation_max_age` | Gauge in seconds: maximum age of size observations contributing to the estimate |
| `backlog_inventory_complete` | Boolean gauge: latest reconciliation completed without coverage gaps; does not claim all source sizes are current |
| `read_turns` | Source turns and bytes by bounded outcome |
| `discovery_scan_duration` | Reconciliation duration |
| `discovery_incomplete` | Incomplete passes by bounded reason |
| `candidate_pending_depth` | Current retained pending population |
| `candidate_oldest_age` | Age of oldest retained pending candidate |
| `candidate_overflow` | Matches not retained due to capacity |
| `candidate_overflow_passes` | Reconciliation passes with overflow |
| `candidate_admission_stall` | Time since admission while overflow persists |
| `pattern_not_matched` | Start-mode fallback physical lines |
| `decode_errors` | Malformed units by configured policy and result |
| `decode_replacements` | Replacement units emitted |
| `records_split` | Logical records producing fragments |
| `fragments_emitted` | Split fragments |
| `records_truncated` | Truncated logical records |
| `truncated_source_bytes` | Source bytes intentionally discarded |
| `multiline_flushes` | Flushes by end/start, line, byte, timeout, rotation, or drain reason |
| `partial_bytes_pending_drain` | Recoverable uncommitted partial bytes at drain |
| `terminal_unterminated_records` | D17 records emitted because confirmed permanent EOF established the terminal boundary |
| `framing_profile_incompatible` | Per-file stored profile version/digest mismatch |
| `advisory_path_truncated` | Native advisory paths represented by bounded suffix and full-path digest |
| `quarantine_resets` | Administrative action by bounded action |
| `checkpoint_records_removed` | Durable records removed by bounded lifecycle/reason, including retention expiry |
| `namespace_resets` | Explicit whole-namespace reset attempts by bounded result |
| `tracked_capacity_saturation` | Time or events at tracked-file capacity |
| `open_capacity_saturation` | Time or events at resident-handle capacity |

The semantic inventory and cardinality constraints above are normative. The
initial implementation qualifies the instruments below, not the entire
inventory. The remaining handles are not public compatibility commitments.

### Initial instrument contract

The table gives suffixes under `receiver.filelog.`. Runtime counters are
incremental; worker counters are sampled cumulative values since receiver
start. Gauges are point-in-time samples. All instruments inherit DFE node
identity; only the bounded item attributes listed below are added.

| Suffix | Instrument and unit | Update point |
| --- | --- | --- |
| `records.emitted`, `body.bytes.emitted` | Counter, `{record}` or `By` | First accepted publication of a logical batch, even if its first attempt failed before publication. Retries never count the same record or logical body again. Body bytes exclude attributes and serialization overhead. |
| `batches.emitted`, `batches.resent` | Counter, `{batch}` | Accepted initial attempts and accepted retry attempts, respectively. Neither is an Ack. |
| `batches.acked`, `batches.nacked` | Counter, `{batch}` | Matched aggregate terminal completion, even for an out-of-order Ack that cannot yet apply progress. A batch can produce several Nacks across attempts. |
| `retry.attempts` | Counter, `{attempt}` | Resends that return acceptance or a closed output. Excludes cancelled sends. |
| `stale.completions` | Counter, `{completion}` | Unmatched or malformed Ack/Nack delivery notifications discarded by the receiver. |
| `worker.retry.exhausted` | Counter, `{batch}` | Initial attempt budget exhausted once per batch, including the terminal fail policy. Failed periodic retries do not increment the count again. |
| `delivery.paused`, `delivery.pause.duration` | Gauge, `1` or `s` | Active from the first exhaustion under the pause policy until every exhausted batch receives a matching Ack. Attribute `filelog.delivery.pause.reason`: `downstream_nack` or `closed_output`, fixed for that interval. Both gauges return to zero on recovery. |
| `worker.source.bytes.read` | Counter, `By` | Bytes charged to scheduler read turns, including successful in-turn revalidation, read-ahead, and rereads. Excludes discovery and admission probes and bytes discarded by a failed validation step. |
| `worker.read.paused.time` | Counter, `s` | Receiver-wide elapsed time the worker gates source reads for Hard memory pressure, full retained window, or delivery retry. Overlapping causes count once; EOF idle time, admission priority, and drain are not separate pause reasons. This measures a closed gate, not evidence that unread data was available. |
| `worker.in.flight.utilization` | Gauge, `1` | Retained sealed batches divided by `batch.max_in_flight`, including Acked but unapplied batches. |
| `checkpoint.wal.transactions` | Counter, `{transaction}` | Logical transactions confirmed once by the live store, including resolved appends. Attribute `filelog.checkpoint.transaction.kind`: `progress` (ordinary progress only), `registration` (contains a registration), or `other`. |
| `checkpoint.persists`, `checkpoint.failures`, `checkpoint.duration` | Counter, `{operation}`, `{operation}`, or `s` | Successful, failed, and total elapsed active-WAL I/O calls. Attribute `filelog.checkpoint.operation`: `append` (frame write) or `sync` (inline, explicit, or live-resolution file barrier). Divide elapsed time by successes plus failures for mean I/O latency; this is not a latency distribution. |
| `worker.wal.bytes` | Gauge, `By` | Active WAL bytes accounted for by the store, excluding the snapshot prefix and unknown write suffixes. Can decrease after compaction. |

An append success does not prove synchronization, a sync can cover more than
one logical transaction, and no store metric implies a downstream Ack. The
delivery pause can end before checkpoint release; the read gate continues to
account for delivery retry until the retained batch can be released.

The pipeline owns metric registration and publication/completion counters.
The blocking worker owns read, retry, and store measurements. It publishes
one fixed-size sample at most once per second while servicing its existing
loop. Collection requests a coalesced wakeup to refresh an idle worker without
adding a timer to delivery waits. Publication and collection never wait on
each other; the collector can see the previous sample until its next tick. A
later cumulative sample subsumes any skipped sample. A blocked I/O call can
delay a sample.
Worker shutdown supplies a final sample for the normal DFE terminal handoff.
There are no per-record cross-thread operations or changes to the records
being collected.

Checkpoint startup/publication, compaction, and authority validation failures
are not active-WAL I/O measurements. Exact `checkpoint_sync_delay` is deferred:
out-of-order Acks can wait before application, and registration, compaction,
or deferred sync can separately make progress durable. A correct bounded
measurement must associate Ack times with the barrier that covered them.
Backlog and applied-versus-durable bytes need source observations and
per-source frontier accounting. Lifecycle, rotation, framing, capacity
diagnostics, and explicit-loss metrics remain outside this initial slice; the
experimental receiver does not implement `drop_and_continue`.

### Backlog and durability-lag semantics

These signals describe different exposures. Unread bytes remain in source files
and may become unavailable through rotation, removal, or truncation. Applied but
not durable progress may be replayed after a failure. Neither metric predicts
lost records, and neither is a measure of retained batch memory.

For each tracked source with a validated identity/epoch and a successful size
observation, its unread contribution is `max(observed_size - read_frontier, 0)`.
The read frontier includes bytes consumed into retained decoder/framer state;
those bytes are not unread, even when their batch has not been Acked. After a
clean yield discards speculative read-ahead, use the reset volatile cursor at
the saved completed-record boundary: discarded bytes become unread again.
The estimate may rise without new appends; this is not a regression of applied
or durable progress. Preserve any still-pending `(S, t)` marker, but do not
reconstruct an earlier cleared marker from guessed history. If needed, install
the latest valid observation covering the now-unread range. Count a
logical source once despite multiple path aliases or handles. Size and frontier
must describe the same stream epoch. Never subtract across truncation/reset or
identity replacement. Quarantined sources can contribute when their stopped
frontier and source evidence remain valid; otherwise classify them as unknown.

This is an observation-based estimate, not an upper bound. Appends since the
last observation and undiscovered files may be missing. Successful existing
bounded reconciliation, identity validation, and EOF/source probes update it;
telemetry does not add full scans, source reads, or descriptor opens during
backpressure or Hard pressure. Preserve the last observation across temporary
probe failure with its increasing age; mark a never-observed source unknown.
Confirmed evidence invalidation removes its numeric contribution and increments
the invalidated coverage population until revalidation or removal. A lower sum
after invalidation or removal is not evidence that those bytes were delivered.
Expose incomplete inventory and counts alongside the numeric estimate. An empty
known subset must not be presented as confirmed zero backlog when coverage is
unknown, invalidated, or incomplete.

Each source with observed unread data retains one marker `(S, t)`: a validated
observed source size and its monotonic observation time. Keep it while the read
frontier is below S. Partial reads and newer appends do not reset t. Clear it
only when the frontier reaches or passes S, or source evidence is invalidated.
If the latest valid observation still shows unread bytes, install that
observation's size and original observation time as the next marker; do not
invent an older observation time for newly discovered bytes. If no observation
shows remaining bytes, leave the marker absent until the next ordinary probe.

Export the maximum elapsed time among valid pending markers. At least some
still-unread bytes below S were present at t, so this is a lower bound on the
oldest observed unread age, not an exact per-byte age or merely a complete-stall
timer. The marker plus the latest observation use bounded metadata per source.
Restart resets volatile ages and observation coverage; age cannot be recovered
from application timestamps or file modification time. Invalidated evidence
invalidates both observations and the marker.

Applied-versus-durable lag is the sum of nonnegative applied-minus-durable
source offsets within matching identities and epochs. Advancing the durable
frontier after confirmed sync reduces it. Unacknowledged read-ahead is excluded.
A reset to a new epoch becomes comparable only under the existing atomic synced
reset contract; no negative difference or cross-epoch subtraction is permitted.
Compaction and ordinary bookkeeping must not appear as new source-byte lag.
During recovery before frontiers are established, report lag unavailable rather
than zero. Unknown write/sync outcomes never advance the confirmed durable
frontier for telemetry purposes. Checked aggregate arithmetic must not wrap;
unrepresentable estimates expose an unavailable/overflow status rather than a
misleading small value. The telemetry review must define availability encoding.

Threshold events use receiver-wide signal identifiers, never file paths or IDs.
The telemetry contract must define configurable or documented thresholds,
hysteresis, and a minimum repeat interval before instrumentation is accepted;
this design introduces no unspecified receiver YAML keys. Emit coalesced crossing
and recovery events with the value, threshold, observation coverage, and freshness.
Missing or invalidated evidence cannot produce a healthy/recovered event. Report
coverage degradation separately, and resume threshold evaluation when evidence
is available. Only these monitored signals are interpreted; an unread-byte
threshold is not a declaration of data loss. Maintain fixed event state per
signal, with bounded emission frequency under oscillation or sustained pressure.
All added per-source observation metadata belongs in reader-table accounting;
metric collection uses bounded/incremental work and never introduces per-file
metric label cardinality.

### Health-event inventory

The experimental receiver emits `filelog_receiver.delivery_paused` on entry
to an exhausted delivery pause and `filelog_receiver.delivery_recovered`
after the last exhausted batch is Acked. The entry reason is bounded. Neither
periodic failed retries nor another exhaustion during the same pause emits a
second entry. Recovery does not assert checkpoint durability.

Rate-limited operator-visible events cover:

- invalid or rejected configuration;
- include patterns apparently covering engine output;
- incomplete reconciliation and its reason;
- candidate overflow and prolonged admission stall;
- unread-byte, observed unread-age, and applied/durable-lag threshold crossings
  and recovery, with observation coverage/freshness and bounded repeat frequency;
- backlog coverage degradation or unavailable/overflow estimates;
- descriptor-budget incompatibility and environmental open/reprobe backoff;
- partial-state saturation and recovery with budget, slot size, reserved/used bytes,
  and admitted/waiting reader counts; coalesced transitions, not per-file events;
- partial-state accounting failure with reserved and requested charge;
- process-pressure intake pause and recovery, distinct from local capacity waiting;
- pinned rotated-handle saturation and oldest pinned age;
- discovery traversal/evidence failure;
- exclusion revocation;
- identity ambiguity, mismatch, and reset policy;
- framing-profile incompatibility;
- local locator ownership conflict;
- runtime lease contention or integrity failure;
- namespace ownership wait and timeout;
- file open, read, permission, and sharing failures;
- descriptor-evicted identity becoming impossible to reopen after removal;
- decode preserve/replace/fail outcomes;
- pattern fallback;
- multiline line, byte, and timeout flush;
- split, truncate, and discarded-byte outcomes;
- carry-over retention and shutdown without carry-over progress;
- advisory-path truncation;
- pending partial bytes at drain;
- D17 terminal-unterminated emission or decode-fail quarantine;
- move/create finalization and late-write limitation;
- copytruncate detection and selected policy;
- durable quarantine and explicit reset action;
- quarantine administration unavailable in an initial delivery;
- checkpoint append, sync, recovery, corruption, compaction, publication, and cleanup
  failures;
- explicit namespace inspection, evidence backup, and whole-namespace reset;
- aggregate-Nack retry, exhaustion, delivery-pause entry/recovery, and explicit drop;
- zero or unsafe required Ack membership;
- stale completion;
- drain timeout and forced shutdown; and
- worker failure or worker join-timeout process-fatal escalation.

## Validation matrix

The following tests are required evidence for conformance. Test names and
benchmark hardware are intentionally not normative. Linux cases gate the
initial Phase 1 release. macOS and Windows cases gate enabling those platforms,
while their semantic and format definitions remain normative from version 1.

### Discovery evidence qualification

Cases below distinguish coverage, presence, policy, and identity evidence under
the [discovery rules](filelog-receiver-phase1-spec.md#complete-and-incomplete-inventories).
Implementations must demonstrate these behaviors using controlled rename
schedules and injected lookup failures. Operator limitations are described in
[Discovery policies and trade-offs](filelog-receiver.md#discovery-policies-and-trade-offs).

### Required cases

| Area | Scenario | Required observation |
| --- | --- | --- |
| Configuration | Empty includes | Rejected before startup |
| Configuration | Unknown field | Rejected |
| Configuration | Invalid checkpoint setting or failed resource-admission calculation | Diagnostics name the setting or budget, distinguish arithmetic overflow from exceeding a ceiling, and report contributing values; grouped store rejection reasons alone do not meet this requirement |
| Configuration | Pattern-count/length/aggregate boundary | Exact bound accepted; next value rejected |
| Configuration | Direct checkpoint self-include | Rejected |
| Configuration | Reconciliation interval outside `100ms..=24h` | Rejected |
| Configuration | Reconciliation jitter outside `0..=25` or jitter arithmetic overflow | Rejected |
| Configuration | EOF reprobe interval outside `10ms..=1h` | Rejected |
| Configuration | Either interval causing clock overflow | Rejected before startup |
| Configuration | Nonzero checkpoint sync interval with unrepresentable duration or deadline | Rejected before startup |
| Configuration | Checkpoint retention outside zero or representable positive `u64` nanoseconds | Rejected before startup |
| Configuration | `checkpoint.compact_after_bytes == WAL_MAX_TX_FRAME_BYTES` | Accepted |
| Configuration | `checkpoint.compact_after_bytes < WAL_MAX_TX_FRAME_BYTES` | Rejected before startup |
| Configuration | Nonzero `force_flush_period >= rotation.rotate_wait` | Rejected before startup |
| Configuration | Idle flush omitted | Resolves to 0s; a live unterminated record does not complete solely because time passes |
| Framing | Explicit 500ms idle flush with slowly appended application message | Existing EOF-gated timing rules apply; partial output and restart reframing remain documented possibilities |
| Parsing integration | Oversized JSON/CSV or idle-flushed partial application message | No assumption of independent parseability or automatic reassembly; parser failure preserves input and reports bounded evidence |
| Parsing integration | Fragment happens to be syntactically valid JSON/CSV | Parse success alone does not establish whole-message completeness; provenance remains available |
| Configuration | Stored profile used 500ms and new configuration omits idle flush | Default resolves to 0s and mismatch remains fail-closed; explicit old setting preserves compatibility |
| Configuration | Both multiline patterns | Rejected |
| Configuration | Unsupported regex construct/profile | Rejected |
| Configuration | Aggregate regex programs exceed admission after acceleration is disabled | Rejected before activation |
| Resource | Regex fallback allocates scratch absent from the initial cache | Covered by the worker reservation |
| Framing | Same normalized pattern through lazy DFA and forced NFA fallback | Same boolean results, including empty matches and text/raw boundaries |
| Performance | Maximum eligible line under cache churn or NFA fallback | Report synchronous blocking time and receiver control latency against the qualification target |
| Configuration | Framing bound exactly minimum | Accepted |
| Configuration | Framing bound below encoding minimum | Rejected |
| Configuration | Record plus attributes equals batch bound | Accepted |
| Configuration | Record plus attributes exceeds batch bound | Rejected |
| Configuration | `ignored_header_bytes` equals `u32::MAX` and its fingerprint range is representable | Accepted |
| Configuration | `ignored_header_bytes` exceeds `u32::MAX` | Rejected |
| Configuration | `max_tracked_files > u32::MAX` | Rejected |
| Configuration | Pending candidates, open files, or read bytes per turn is zero | Rejected |
| Configuration | `max_open_files == max_tracked_files` | Accepted |
| Configuration | `max_open_files > max_tracked_files` | Rejected |
| Configuration | `batch.max_records` equals 1 or 65,535 | Accepted |
| Configuration | `batch.max_records` is zero or exceeds 65,535 | Rejected |
| Configuration | `batch.max_in_flight` equals 1 or 64 | Accepted if `batch.max_bytes * batch.max_in_flight + maximum_record_bytes` fits `usize` |
| Configuration | `batch.max_in_flight` is zero or exceeds 64 | Rejected |
| Configuration | `batch.max_bytes` equals the target `usize` representability bound | Accepted if every dependent size formula (including `batch.max_bytes * batch.max_in_flight + maximum_record_bytes`) is representable |
| Configuration | `batch.max_bytes` exceeds target `usize` or dependent size arithmetic overflows | Rejected |
| Configuration | `checkpoint.id` is exactly 127 ASCII bytes | Accepted; lowercase-hex path component is exactly 254 bytes |
| Configuration | `checkpoint.id` is 128 ASCII bytes | Rejected before namespace creation |
| Configuration | `checkpoint.id` values `AppLogs` and `applogs` | Distinct lowercase-hex components `4170704c6f6773` and `6170706c6f6773`, including on case-insensitive filesystems |
| Configuration | `checkpoint.id` is `.` or `..` | Accepted as raw logical ID and safely encoded as `2e` or `2e2e`; never interpreted as a path component |
| Configuration | Identity-reconciliation or checkpoint-recovery formula equals its named provisional ceiling | Accepted if representable |
| Configuration | A formula exceeds its named provisional ceiling or any admission arithmetic overflows | Rejected with actionable knobs |
| Configuration | Framer, reader, batch, or carry-over formula has no named provisional ceiling | Checked and reported; no invented per-model limit |
| Discovery | Required target exclusion checks cannot be completed, even though a locator was obtained | No admission or content read through that observation; pass incomplete; uncertainty alone does not revoke another validated reader |
| Discovery | Unresolved target has zero link count or a name ending in `" (deleted)"` | No implicit exception to exclusion checks or completeness rules |
| Discovery | Positively excluded target lacks read permission | Exclusion is decided before read-open; no read-open failure manufactured for an already excluded target |
| Discovery | Candidate lookup returns `ENOENT`, including a missing component of a followed target | Record a miss without admission; detected environment or traversal failure still invalidates the pass |
| Discovery | A subdirectory vanishes during traversal, listing fails, or resumption is ambiguous | Pass incomplete; no disappearance confirmation |
| Discovery | Exclusion prefix is absent | Continue only if the full policy remains evaluable; otherwise no dependent admission and pass incomplete |
| Discovery | Ordinary leaf-candidate link loop or nesting limit | Candidate rejected, no eligible name or locator presence; unrelated coverage intact; no claim of physical absence |
| Discovery | Directory traversal cycle, fixed-prefix failure, or required pinned-target policy failure | Pass incomplete; candidate-loop rejection does not bypass magic-link or exclusion policy |
| Discovery | Persistent link loop under a followed recursive include requires unresolved subtree traversal | Coverage failure each pass; diagnostic identifies the link; discovery-based finalization and retention aging blocked receiver-wide; qualified resident-unlink handling remains available |
| Discovery | A final symlink is dangling or cyclic but is not followed under `follow_symlinks: false` | Not admitted; the unattempted target resolution does not itself make the pass incomplete |
| Discovery | Tracked file is now observed only through a lexically excluded name | Required locator evidence supports exclusion and presence accounting without read-open; evidence failures follow the operation-specific outcomes, never proof of disappearance |
| Discovery | A persistent resolution failure spans retention deadlines | Bounded reason remains observable; no fabricated absence or capacity-driven checkpoint removal |
| Discovery | Policy passed and locator presence is known, but content access fails | No admission or cancellation; presence blocks discovery-derived confirmation for that locator without invalidating unrelated coverage |
| Discovery | Bind-mount alias contains an excluded `x.secret` and allowed `x.log` under a `*.secret` exclusion | Full root mapping excludes only `x.secret`; no whole-subtree rejection |
| Discovery | Target path fills its bounded buffer, is unreachable, or verification detects a rename/intermediate symlink substitution | No admission from truncated or inconsistent evidence; policy failure reported |
| Discovery | A live name ends in `" (deleted)"` | Apply normal path verification; no filename-text rejection |
| Discovery | Root or tracked-binding-parent identity changes | Clear pending confirmations and absence history; block negative conclusions receiver-wide until expected environment returns or receiver recreation; bounded diagnostic identifies the changed directory |
| Discovery | Receiver recreated after operator verifies the environment | Fresh discovery baseline and absence history; checkpoints/progress unchanged; sync-failure block not bypassed |
| Rotation | A file moves into an already visited directory and is missed once, then is validated in a later pass | Pending disappearance cancels before permanent EOF; no terminal framing or finalization |
| Rotation | Still-linked resident file stays unseen | Permanent EOF requires a complete later pass started after the first missing pass finished, plus EOF inactivity; neither condition alone suffices |
| Rotation | Reappearance was delivered before permanent-EOF confirmation | Process ordered observation before the cutoff; an empty-channel check is not sufficient serialization |
| Rotation | Reappearance occurs after permanent-EOF confirmation but before finalization append | Do not cancel terminal framing; preserve presence and block competing admission without invalidating unrelated coverage |
| Rotation | Qualified resident handle reports zero links while discovery or root-change handling is stalled | Independent unlink handling starts without discovery confirmation or its coverage dependency; fresh resident unlink evidence is rechecked before permanent EOF; other finalization conditions still apply |
| Rotation | Zero-link evidence comes from an unqualified filesystem backend | No unlink shortcut based on that count; preserve the ordinary path |
| Resource | Resident pool is full of readers awaiting confirmation, with adequate OS descriptor headroom | Discovery directory and shared transient probes still progress; no pinned-reader eviction |
| Resource | Actual `EMFILE` or `ENFILE` prevents a required probe | Backoff and diagnostic; unfinished pass cannot confirm; pinned readers preserved |
| Performance | Steady state after warm-up: unchanged paths/bindings, no rotation, both idle and continuously appended files | Compare identical workloads/configuration against a stated baseline; report p50/p99 append-to-emission and read/control latency, scan time, allocation count/bytes and retained/peak heap across many passes; no heap growth with pass count or rotation-only allocations; resolve material regressions |
| Qualification | Pod-directory churn in symlink and direct-path deployments | Release qualification records confirmation delay, incomplete-pass frequency, pinned-handle pressure, and delayed admission |
| Discovery | Excluded alias and another validated eligible name identify the same locator | Reject excluded name without revoking the eligible reader |
| Discovery | Excluded name encountered during normal traversal identifies a retained locator | Metadata lookup may preserve presence without read-open; no recursive search of pruned excluded subtrees |
| Discovery | Root absent at startup, including with recovered records | Pass incomplete receiver-wide for discovery-based finalization and retention; positive reading and qualified unlink handling remain available; first successful validation establishes identity; bounded diagnostic identifies the absent root |
| Discovery | Unresolved symlink might lead to a subtree required by the include pattern | Coverage failure; unknown target kind is not a rejected leaf candidate |
| Discovery | Established root unavailable or replaced | Coverage failure or identity-change block; never an empty successful scan; bounded diagnostic identifies the root |
| Discovery | Binding parent returns `ENOENT` with otherwise valid root/traversal context | Classify absence by context, not as a replacement directory identity |
| Rotation | A confirming pass is followed by coverage failure before permanent EOF | Invalidate confirmation; one qualifying pass started after the failed pass finishes can replace it |
| Rotation | Validated reappearance cancels, followed by another miss | New pending-disappearance sequence required |
| Rotation | Failure or locator presence arrives during an unfinished pass before the cutoff | Process it immediately for confirmation validity; do not wait for pass completion |
| Rotation | File is renamed to an inspected excluded name, with no other eligible name | Excluded handling, no D17 solely for exclusion, durable state remains Active |
| Rotation | Pending disappearance meets Excluded preconditions before permanent EOF | Exclusion handling replaces pending disappearance without D17; after cutoff the observation preserves presence only |
| Rotation | File moves into a pruned excluded subtree that discovery does not inspect | No promise of exclusion detection; collection may continue after the move (exclusion/privacy limitation), and eventual retention can remove state |
| Discovery | Excluded name identifies an active locator whose distinguished binding remains validated and eligible | Do not revoke the reader |
| Discovery | Excluded name identifies an active locator; binding is positively ineligible and no other validated eligible name is known | Prompt exclusion handling without waiting for complete discovery, under unresolved-delta ordering |
| Discovery | Excluded name identifies an active locator but its binding is truncated, inaccessible, or unstable | No inference of ineligibility; complete-pass fallback required; reading continues until revocation is authorized |
| Discovery | Locator changes between stability probes | Pass incomplete; inconsistent observation does not become locator presence |
| Discovery | Excluded leaf-name lookup returns ENOENT or hits an ordinary link loop | Apply the same contextual miss/rejection rules as nonexcluded lookups; no automatic pass-wide failure |
| Rotation | Unverifiable alias repeatedly reports presence for a qualified resident handle with fresh zero-link evidence | Presence does not block independent unlink confirmation; it still blocks retention aging; validated eligible sighting can cancel before cutoff |
| Discovery | Incomplete pass has validated positive evidence or a successful exclusion binding check | Observed, metadata Updated, and fast-path Excluded transitions remain available; no Disappeared or predecessor binding reselection from partial coverage; uncontested new replacements use the explicit supersession rule |
| Discovery | Only an earlier-pass eligible alias is known during exclusion binding check | Revalidate it before using it to prevent revocation; do not infer current eligibility from stale evidence |
| Discovery | New growing file | Admitted without waiting for close |
| Discovery | Linux verification syscall unavailable or blocked by container policy | VerificationUnavailable; no admission or unrestricted fallback |
| Discovery | Exclusion-root mapping fails while a candidate can be pinned | Root failure is distinguishable from candidate policy failure; original path and errno retained; pass incomplete |
| Discovery | Tmpfs or another unqualified backend requires directory replay | Matching prefix permits positive progress but not complete coverage; no disappearance or retention absence from that pass |
| Discovery | Stable traversal repeatedly exceeds its work budget | Limit is observable; the same undiscovered tail is not treated as absent; persistent exhaustion identifies the need to change scope or budget |
| Performance | Native paths of 255, 256, 257 bytes and longer, including non-UTF-8 names | Byte fidelity and truncation rejection preserved; repeated syscall conversions reuse bounded storage without per-path heap allocations |
| Discovery | Exclude overlaps include | Excluded; lexical rejection may precede pinning while preserving required retained-state evidence; no read-open required |
| Discovery | Lexical alias maps to excluded target | Excluded |
| Discovery | `follow_symlinks: false` final symlink | Not admitted |
| Discovery | `follow_symlinks: true` allowed target | Admitted once |
| Discovery | FIFO, socket, directory, or device candidate | Rejected before a normal read-open; Linux O_PATH probes do not invoke a device open or register a FIFO reader |
| Linux source access | Final symlink rejected under O_PATH + O_NOFOLLOW | Pinned symlink is rejected as non-regular |
| Linux source access | Direct or followed regular-looking file on procfs, sysfs, debugfs, tracefs, securityfs, cgroup v1/v2, or nsfs | Unsupported-filesystem rejection on the pin before read-open |
| Linux source access | Followed `/proc/self/ns/net` namespace handle | Resolved nsfs object rejected before read-open despite its regular-file type |
| Linux source access | Filesystem query fails | Original OS error; no read-open or bypass |
| Linux source access | Regular log file on tmpfs | Filesystem check and pinned reopen succeed subject to ordinary permissions |
| Linux source access | Read permission denied during pinned reopen | Distinct reopen error retains EACCES; all acquired descriptors closed |
| Linux source access | Conflicting write lease | Nonblocking reopen returns WouldBlock for caller-owned bounded retry |
| Linux source access | Descriptor pressure or interruption at different I/O stages | Common OS-error inspection preserves the errno for consistent retry classification |
| Linux source access | Candidate name changes after O_PATH pinning | Read reopen uses the pinned object; no original-path fallback |
| Linux source access | Procfs reopen unavailable, permission denied, or descriptor limit reached | Distinct reopen failure preserves OS error and closes the pin |
| Linux source access | Reopened handle has different type or locator | Distinct reopened-mismatch error; both descriptors closed; no progress or automatic quarantine |
| Linux source access | Cancellation between pin, metadata and read-open stages | All acquired descriptors closed; caller-owned directory unaffected |
| Resource | Concurrent discovery and reader reopen operations | Shared transient source-open population never exceeds two beyond reserved resident handles |
| Discovery | Path target substituted between check and open | Opened handle fails policy/type/identity validation; not admitted |
| Discovery | Symlink directory cycle | Bounded, incomplete pass |
| Discovery | Hardlink/overlapping glob | One locator candidate/reader |
| Discovery | One locator has many matched aliases | One deterministic distinguished binding retained; aliases do not grow durable state |
| Discovery | A lexically smaller alias appears while the distinguished binding still names the locator | Existing binding remains stable; no false rebound |
| Discovery | Distinguished binding is truncated | Kind, full length, digest, and suffix preserve bounded path comparison |
| Rotation | New file first observed at a tracked predecessor's comparable binding during an incomplete pass, with `start_at: end` | Preserve replacement context; uncontested new identity starts at zero without waiting for a complete pass, subject to ordinary admission checks; predecessor path becomes historical evidence and its progress stays unchanged |
| Rotation | Unrelated incompleteness persists across repeated move/create rotations with capacity available | Each stable uncontested replacement can be admitted at zero without complete-pass binding reselection; historical paths are not duplicate live claims |
| Rotation | Replacement-path assignment forms a tracked swap/cycle or observations are unstable/non-unique | Preserve existing state and defer conflicting binding work; do not fall back to start-at-end |
| Rotation | A later complete pass reconciles an already admitted replacement, or recovery sees equal historical advisory paths | Revalidate live path ownership; preserve replacement progress and reconcile historical evidence without duplicate registration or offset reset |
| Recovery | Two records share an AdvisoryPath after incomplete-pass rotation | Runtime live binding resolves by validated locator, without dual assignment or a persisted supersession flag; next complete pass reconciles the predecessor rebound without resetting replacement progress |
| Discovery | Incomplete pass observes the predecessor at a new alias after its old path was superseded | Updated metadata preserves the historical AdvisoryPath; only authorized binding reconciliation may publish a replacement path |
| Rotation | That incomplete-pass replacement matches its own existing durable record | Apply normal identity/lifecycle validation to its own state; do not reset its offset or inherit predecessor progress |
| Discovery | Distinguished binding unavailable or incomparable for a tracked predecessor | Only its possible new replacement uses offset-zero fallback; unrelated first admission still follows `start_at` |
| Discovery | Rebound invalidates A's binding and A's new minimum was another identity's prior binding | Freeze and resolve all prior rebounds before reselection; conflict makes inventory incomplete without dual assignment |
| Discovery | Traversal error | No false removal |
| Discovery | Evidence changes between probes | Incomplete; no unsafe inheritance |
| Discovery | Candidate overflow | Bounded state and later varying opportunity |
| Discovery | Stable-order overflow | No permanent traversal-order exclusion mechanism |
| Discovery | Full tracked table with reconnect | Candidate reaches identity matching |
| Discovery | Full tracked table with new file | Bounded deferral |
| Discovery | Cancellation during large tree | Observed between bounded units |
| Discovery | Traversal reaches maximum recursion depth | At most one directory handle resident; bounded path/locator stack only |
| Discovery | Directory reopen cannot resume unambiguously | Pass incomplete; no false absence or removal |
| Discovery | Very large first root before later roots | Bounded state and cancellation; full-pass/root latency measured, with no Phase 1 finite-latency claim |
| Discovery | Kernel-blocked operation during teardown | Async task remains responsive; missed worker termination deadline invokes process-fatal escalation without declaring worker resources released |
| Discovery | Old unrelated candidate exactly at age threshold | Eligible |
| Discovery | Old unrelated candidate beyond age threshold | Present but not admitted; no checkpoint record |
| Discovery | Ignored candidate receives later append | Later pass may admit it |
| Discovery | Recovered/quarantined/rotation-replacement file is old | Age filter does not hide or exclude it |
| Discovery | Wall clock rolls back or mtime is future | Age zero; no exclusion |
| Identity | Two live equal fingerprints | Distinct `file_id`s |
| Identity | Short or full equal fingerprint at changed locator | New identity; mismatch policy chooses anchor; no progress transfer |
| Identity | Copied file on another device/volume with equal fingerprint | New identity; default beginning permits duplicates rather than skipping copied bytes |
| Identity | Exact locator, valid prefix, and valid committed-frontier guard | Recovery permitted |
| Identity | Exact locator and valid prefix but frontier digest differs or EOF prevents completing the required window | No old offset inheritance; recovery mismatch policy applies |
| Identity | Compatible exact locator; prefix or frontier read returns EIO or WouldBlock under each mismatch policy | Keep the whole saved record unchanged and return the error. Do not resume. Use bounded environmental backoff and health reporting |
| Identity | Frontier read succeeds in partial chunks | Continue reading the bounded window; resume only after the complete guard validates |
| Identity | Interrupted frontier reads recover within the bounded retry budget | Check cancellation between attempts; resume without resetting identity only after the complete guard validates |
| Identity | Interrupted frontier reads exhaust the retry budget, or cancellation occurs between retries | Return the source error or cancellation; preserve saved identity and progress; no admission |
| Identity | Environmental prefix or frontier errors repeat, then a later attempt validates continuity | Repeated errors never imply mismatch. Keep state unchanged; resume the original identity only after continuity validates |
| Identity | Reused Active locator with common prefix but different bytes at prior frontier | Guard rejects inheritance |
| Identity | Replacement matches locator, prefix, size bound, and frontier window but changes unchecked middle bytes | Explicit residual ambiguity; no stronger identity claim |
| Identity | Exact locator and mismatched prefix | Atomic superseded-record removal/new registration; no old offset inheritance or duplicate Active locator claim |
| Identity | Committed offset beyond size | No old offset inheritance |
| Identity | Growing evidence | Same `file_id`, evidence extends |
| Identity | Stored profile mismatch with either Clean or Continuation resume | Phase 1 remains per-file fail-closed; no new identity, profile overwrite, or skip_to_end; Clean alone does not authorize migration |
| Identity | Locator/inode reused after `RotatedFinalized` | New identity; finalized state never reconnects |
| Identity | Snapshot or staged WAL result has two Active/Quarantined records claiming one exact locator | Complete snapshot/transaction fails closed before candidate matching or state publication |
| Identity | `RotatedFinalized` record and one new Active record share a reused locator | Accepted; only the new Active record is candidate-eligible |
| Identity | `start_at: beginning` new file | Durable offset zero before read |
| Identity | `start_at: end` new file | Durable handle-derived EOF before read |
| Identity | Existing checkpoint with different `start_at` | Checkpoint wins |
| Identity | Same-locator quarantine restart | Quarantine reconnects unchanged |
| Identity | Replacement at quarantined path | New identity, no inherited quarantine |
| Identity | Duplicate runtime lease request | One reader; bounded wait/failure |
| Identity | Descriptor closes temporarily | Lease remains held |
| Ownership | Two independent stores in one process open the same effective checkpoint namespace | Exactly one owns the namespace; the other waits or times out without reading or mutation |
| Ownership | Two local processes open the same effective checkpoint namespace and state directory | Exactly one owns the namespace; the other waits or times out without reading or mutation |
| Ownership | Current namespace owner releases its lock | A waiting local store can acquire ownership and recover before reading |
| Reader | More tracked than open files | Resident handles remain bounded |
| Configuration | Partial-state budget is zero, unrepresentable, or smaller than conservative one-reader peak | Startup rejects with formula and contributing values |
| Reader | 513 files, 512 descriptors, 128 KiB turns, 256 KiB newline bodies, beginning admission, sufficient partial budget | Every stable complete record emits and advances after Ack; eviction never repeatedly resets its first chunk |
| Reader | Split or multiline record needs multiple turns before its first eligible result | Progress survives descriptor turnover under the configured budget |
| Reader | Partial EOF readers with idle flush disabled fill resident slots | They remain eviction candidates; other files with framing reservations progress while partial state remains charged |
| Reader | Nonresident partial reader reaches idle deadline | Reopen and reprobe before flushing; new bytes cancel deadline; failed validation never fabricates EOF |
| Reader | Truncate/decode-fail scan greatly exceeds body bound | Prefix and scan state survive eviction; tail bytes are not retained; other readers progress and later malformed input still quarantines before same-record progress |
| Reader | Reopen size below provisional frontier or changed provisional guard | No unvalidated continuation; existing truncate/identity transitions apply after earlier deltas resolve |
| Reader | Temporary reopen or evidence-read failure | Retain charged state, retry environmentally, and do not assert disappearance |
| Resource | Partial-state reservation exactly fits remaining budget | Accepted, including peak old/new allocations and input remainder |
| Resource | Next slot reservation exceeds budget | Reader parks before source reading; no receiver failure, rewind, loss-policy invocation, or quarantine; admitted readers and completion/control work remain serviceable |
| Resource | Slot saturation with open/retained/carry-over data | Existing delivery, Ack, checkpoint, and bounded shutdown remain serviceable; waiting alone never advances progress |
| Resource | Actual allocation would exceed a holder's slot | Terminal accounting failure before allocation; pending work follows existing terminal reporting and unacknowledged progress remains unchanged |
| Resource | Ownership moves partial state to batch/carry-over or releases state | No unaccounted copy, leaked reservation, or double counting across capacity models |
| Resource | All slots hold unterminated records with idle flush disabled; another file contains a complete record | New reader waits observably without a source read or busy loop; no fabricated boundary or automatic restart; no aggregate progress claim |
| Resource | A holder completes and releases its slot while readers wait | Oldest eligible waiter is admitted before the releasing reader can start new framing work |
| Resource | Split output or unfinished logical record survives an emission | Slot remains reserved; only a completed logical-record clean yield may discard later speculative read-ahead under the validated replay rule |
| Resource | Admitted reader grows through its worst-case framing path while all slots are reserved | Growth fits its existing reservation; no additional partial-state admission is required |
| Resource | Shutdown while readers wait for slots | Bounded shutdown remains responsive; actual ownership controls release and no waiting reader advances checkpoints |
| Reader | Idle flush is due but nonresident holder cannot reopen because protected handles occupy every descriptor | Slot remains held; descriptor-capacity waiting is observable; no fabricated EOF or timeout record |
| Memory pressure | Enforced Hard during source intake | Stop new reads/admission between bounded operations; continue bounded completion/control/cleanup without releasing unfinished state |
| Memory pressure | Soft or observe-only Hard | No pressure-driven source pause or terminal failure; local byte cap remains enforced |
| Memory pressure | Recovery or stale pressure generation | Recovery resumes retained state; stale update cannot reopen admission |
| Memory pressure | EOF/source deadline expires while intake is paused | Deadline is parked until recovery; no expired-timer spin or loss of completion/control responsiveness |
| Memory pressure | Paused reader owns unfinished bytes that keep process above recovery threshold | Observable continued pressure pause, never implicit drop or fabricated completion |
| Reader | Receiver FD budget exceeds process soft limit | Startup rejected before source open |
| Reader | Receiver FD budget exceeds warning threshold | Bounded startup warning; no aggregate process-ownership claim |
| Reader | `EMFILE` or `ENFILE` | Bounded backoff/admission pause; no quarantine |
| Reader | Hot and cold ready files | Round-robin bounded turns |
| Reader | Many EOF files | Deadline reprobe, no busy loop |
| Reader | Turn hits source-byte bound | Stops and yields |
| Reader | Descriptor eviction with partial state and no unresolved delta | Preserve charged partial state and provisional frontier; close only the handle |
| Reader | Evict mid-record, reopen, then advance fewer than 64 bytes | Validate applied and provisional windows; continue from retained state with correct rolling guard and no repeated source units |
| Reader | Every eviction candidate owns an open/retained/carry-over delta | Seal/resolve before descriptor reuse; no overlapping reread |
| Reader | Reopen same identity | Exact revalidation and deterministic reread |
| Reader | Reopen mismatch | No read under old identity |
| Reader | Removed resident identity | Descriptor pinned through finalization |
| Reader | Complete reconciliation observes neither an eligible name nor presence for an evicted identity | Report capture limitation; release logical reader and lease; keep durable `Active` state unchanged; begin absence evidence |
| Reader | Exact locator reappears after descriptor-free disappearance containment | Reconnect existing durable progress after full validation; `start_at` does not apply |
| Reader | Descriptor-free record reaches retention with no other veto | Ordinary retention eligibility; no stale reader, lease, or rotation wait blocks removal |
| Reader | Descriptor-free record with retention disabled | Durable `Active` record continues consuming one tracked slot without retaining runtime resources |
| Reader | Reopen fails transiently without a complete missing-file observation | Bounded environmental retry; no detach, progress change, or absence evidence |
| Decoding | UTF-8/ASCII/UTF-16LE/UTF-16BE/raw | Expected body and source offsets |
| Decoding | Matching initial BOM | Stripped body; frame owns BOM |
| Decoding | Conflicting BOM | Configured decode-error policy |
| Decoding | First line with matching/conflicting BOM overflows line or record bounds | Replay strips matching BOMs and preserves conflicting-BOM malformed grouping and source ranges under split/truncate |
| Decoding | BOM away from stream start | Ordinary content/error semantics |
| Decoding | NUL in every encoding | Preserved as data |
| Decoding | Split source unit across reads | No premature emit/commit |
| Decoding | Malformed unit after complete record | Complete record emitted first |
| Decoding | Preserve-raw malformed unsplit | Exact framed source bytes |
| Decoding | Preserve-raw later malformed split | All fragments exact bytes |
| Decoding | Replace | Ordered replacement and count |
| Decoding | Fail | Durable quarantine without overtaking prior records |
| Framing | `a\n` | Body `a`; frame advances through LF |
| Framing | `a\r\n` | Body retains CR |
| Framing | Empty line | Empty body; LF progress |
| Framing | Multiline | Internal LFs retained |
| Framing | Start-pattern fallback | Newline record and bounded counter |
| Framing | Complete unmatched seeking-state line exceeds the record limit but fits the line limit | One fallback observation on its first frame; byte-limit endings remain intact; continuation recovery does not recount it |
| Framing | Next start match | Previous record emits; match starts next |
| Framing | Bounded start match would overflow buffered record | Previous record emits `StartPattern` at its own LF; matching line starts a new record and splits/truncates independently if it alone exceeds the record limit |
| Framing | End match | Matching line included |
| Framing | Body exactly at line/record bound | Fits |
| Framing | Oversize physical line after multiline buffer | Earlier buffer emits first |
| Framing | Appending a line belonging to the current record exceeds its bound | Deterministic boundary at trigger-line LF, or at the source end for authorized partial-line completion |
| Framing | Split crosses Ack boundary | Durable continuation reproduces next fragment |
| Framing | Restart mid-split oversize physical line with `record_end_offset == 0` | Seek committed offset; suppress fresh framing; bounded-scan and fragment through next decoded/raw LF |
| Framing | Scan-to-LF continuation reaches temporary EOF | Remains pending; no fabricated final fragment |
| Framing | Scan-to-LF continuation receives idle/permanent-EOF authority | Empty recovery remains pending; a nonempty suffix completes with correct ranges, final fragment index, and completion evidence; decode-fail suppresses malformed suffix output |
| Framing | Restart mid-split start-pattern multiline | Existing sequence continues without requiring another start match; stored end determines `is_last` |
| Framing | Restart mid-split end-pattern multiline | Existing sequence continues without re-evaluating end pattern; stored end determines `is_last` |
| Framing | Restart continuation committed inside a physical line | Safe-unit fragments continue from committed offset without rereading the prefix |
| Framing | Continuation source shorter than stored record end | Detect truncation and apply configured truncate policy before emitting; no fabricated fragment |
| Framing | Advancing progress remains below a stored known continuation end but supplies `Clean`, a changed start/end, or a non-advanced fragment index | Complete update fails closed; stored continuation remains unchanged |
| Framing | Advancing scan-to-LF continuation before runtime establishes LF boundary | Same start and zero-ended mode retained with advanced fragment index |
| Framing | Zero-delta update against stored continuation | Complete guard and resume, including fragment index, remain bit-for-bit unchanged |
| Framing | New continuation from `Clean` starts before prior committed offset | Complete update fails closed |
| Framing | Later continuation after known record end starts before that end | Complete update fails closed |
| Framing | Resume continuation at empty EOF | No fabricated fragment |
| Framing | Truncate malformed discarded tail | Malformation counted |
| Framing | Truncate tail malformed under decode `fail` | Same-record prefix not emitted; quarantine before malformed unit |
| Framing | EOF then new byte before deadline | Deadline canceled before framing |
| Framing | True idle EOF deadline | Timeout record and clean resume after Ack |
| Framing | EOF first observed after `last_relevant_activity + force_flush_period` | Pending frame is immediately eligible; EOF observation does not add another period |
| Framing | Idle deadline with incomplete UTF-8/UTF-16/BOM under preserve_raw | Complete pending source range emitted byte-for-byte |
| Framing | Idle deadline with incomplete UTF-8/UTF-16/BOM under replace | Decoded prefix plus one exact-range replacement |
| Framing | Idle deadline with incomplete unit under fail | Earlier records resolve, then quarantine without malformed-unit progress |
| Framing | Permanent EOF, framing-eligible incomplete unit under preserve/replace | Exact bytes or one replacement emitted only inside the eligible record |
| Framing | Confirmed permanent EOF with a nonempty pending frame | Emit with terminal-unterminated evidence; progress remains Ack-gated |
| Framing | Confirmed permanent EOF with malformed input under decode-fail | Durable quarantine; no progress over the malformed source unit |
| Framing | Permanent EOF under decode `fail` | Durable quarantine; prior complete records resolve first |
| Framing | Live EOF with incomplete unit or record | No terminal policy and no fabricated completion |
| Framing | Drain with partial bytes | Pending, uncommitted |
| OTAP | Raw and decoded records | Bytes/text body respectively |
| OTAP | Record ready time | `observed_time_unix_nano` set |
| OTAP | Timestamp/severity/JSON | Not interpreted by receiver |
| OTAP | `u16` record boundary | 65,535 accepted; overflow impossible |
| OTAP | Default or explicit metadata none | No registered path/name or project path bytes, kind, truncation marker, or digest exported; internal progress/Ack correlation is unchanged |
| OTAP | Metadata name with complete textual evidence | Only basename exported; no directory, native bytes, or path hash |
| OTAP | Metadata path with complete textual evidence | Registered path and basename exported; no project-native evidence |
| OTAP | Metadata native | Bounded native evidence exported with defined encoding/truncation markers; registered text attributes only when lossless and complete |
| OTAP | Truncated or non-text evidence under name/path | Omit unavailable text attributes; no lossy or native/hash fallback |
| OTAP | Truncated native evidence under native | Bounded stored suffix and complete-path digest follow the registry; no misleading registered path |
| OTAP | Metadata mode changes while a batch is retained | Retries preserve original batch attributes; later batches follow supported configuration transition without profile-digest mismatch |
| Resource | Each metadata mode at maximum path bounds | Exported attributes fit configured record/batch admission; none does not remove internal evidence accounting |
| Configuration | Unknown include_file_metadata value | Startup rejects |
| Configuration | worker_shutdown_timeout is zero or total deadline arithmetic is unrepresentable | Startup rejects; no wrapped or unlimited cleanup budget |
| Lifecycle | Startup recovery completes before any eligible file is discovered | Readiness can be signalled after scheduling infrastructure is ready; complete inventory and first publication are not required |
| Lifecycle | Exclusive replacement requested while old instance owns workers/namespace | New worker creation waits for confirmed old termination and namespace release; construction-only Ready cannot authorize promotion |
| OTAP | Split fragment | Exact project-experimental ID/index/finality/body/frame attributes |
| Batch | Final projected size crosses byte bound after framing | Exact bounded record retained as sole carry-over; no reread |
| Batch | Multiple records same file | Contiguous delta coalesces |
| Batch | Another file has an unfinished record when a batch seals and Acks | Partial state remains charged and resumes without rewind or double processing |
| Batch | Delta gap or epoch mismatch | Rejected |
| Batch | Configuration permits 4,096 records and batch reaches 4,096 distinct file deltas | One atomic progress transaction remains encodable |
| Batch | Configuration permits more than 4,096 records and scheduler selects a 4,097th distinct file | Current batch seals before any source read for that file |
| Batch | Copytruncate occurs while prior batch waits | Already-framed carry-over remains exact and seeds next batch without source reread |
| Batch | Direct shutdown with carry-over | Memory released without progress; restart depends on surviving source |
| Batch | `batch.max_in_flight > 1` with enough input for more than `max_in_flight` batches | Up to `batch.max_in_flight` batches publish concurrently before first Ack; further reads pause once the window is full until the head batch commits |
| Batch | `batch.max_in_flight > 1` overflows `max_bytes` while window capacity remains vs when full | Carry-over seeds the next open batch immediately while window capacity remains; waits only when full and promotes on head release |
| Ack | Matching current attempt | Atomic durable delta application in window order |
| Ack | Out-of-order Ack on a tail batch while head batch is still unacked | Tail batch releases its Arrow payload buffers and per-row provenance immediately; checkpoint does not advance until head Acks, then commits contiguous Acked prefix in window order |
| Ack | Crash or drain timeout with unresolved head and already-Acked tail (payload released) | Durable offset remains at last contiguous committed offset; restart replays both the unresolved head and the already-Acked tail from source |
| Ack topology | Required broadcast with automatic propagation and `all` aggregation | One aggregate Ack only after every required eligible subscriber Acks |
| Ack topology | Zero ready required subscribers | Bounded backpressure or explicit non-success; never Ack |
| Ack topology | Subscriber becomes ready after membership snapshot | Not added retroactively to that attempt |
| Ack topology | Required subscriber Nack or disappearance | One aggregate Nack under the engine topic contract |
| Ack topology | Missing Ack declaration, readiness, automatic propagation, or all-required aggregation | Graph rejected by engine topology validation |
| Ack topology | Retry after partial subscriber success | Same publication may redeliver to the previously successful subscriber |
| Ack | Duplicate/late/old attempt | Ignored and counted |
| Ack | Prior file epoch | Cannot advance replacement |
| Ack | Delta set over transaction operation bound | Entire Ack rejected before any advance |
| Transition ordering | D17 terminal emission with existing file delta | Stop, seal, resolve old-state delta, then emit and Ack-gate the terminal frame |
| Transition ordering | Decode-fail quarantine with existing file delta | Stop, seal, resolve old-state delta, apply progress, then quarantine |
| Transition ordering | Truncation with retained old epoch | Current attempt remains valid until terminal; reset follows progress |
| Transition ordering | Exclusion with existing delta | Resolve delta, then revoke while preserving `Active` checkpoint state |
| Transition ordering | Excluded source remains present beyond retention interval | Active state retained and consumes tracked capacity; ordinary retention cannot remove it |
| Transition ordering | Previously excluded exact locator becomes included again | Existing progress reconnects; `start_at` does not reapply |
| Transition ordering | Administrative action while receiver owns delta | Exclusive tool cannot proceed until receiver releases ownership with no delta |
| Nack | Any aggregate downstream Nack before attempt exhaustion | Same retained batch, bounded initial backoff and paused periodic retries when selected, no reread |
| Nack | `drop_and_continue` | Explicit loss and durable atomic advance |
| Nack | Aggregate Nack or pre-publication `NoRoute` before retry exhaustion | Retained batch remains byte-identical and progress does not advance; the outcome itself never authorizes progress |
| Nack | `drop_and_continue` exhausts retry and progress becomes durable before its health event | Progress remains intentionally advanced; event loss on crash is permitted because telemetry is not durable audit state |
| Nack | Exhaustion | Configured `on_retry_exhaustion` policy |
| Nack | Proposed default retry schedule | Approximately 11.3 seconds of scheduled backoff before pause, excluding send/timeout time; subsequent retries wait max_backoff after terminal failure |
| Nack | Transient outage outlasts the initial retry budget | Same batch retained, no source reads or checkpoint advancement, no receiver restart; periodic retries remain bounded |
| Nack | Paused retry receives matching Ack | Ordinary ordered checkpoint application precedes intake recovery; checkpoint failure does not resend the Acked batch |
| Nack | Head batch Nacks while a later batch is already Acked (`batch.max_in_flight > 1`) | New source reads and new-slot dispatch pause, head retries first (which can reorder downstream delivery), already-Acked tail is not resent, and both commit in order once head Acks |
| Nack | Multiple in-flight slots exhaust initial retry budget under `pause` | `retry_exhausted` increments once per exhausted batch, `DeliveryPaused` entry/recovery health events coalesce across the paused interval, due retries run in window order, and intake stays paused until all retrying slots commit |
| Nack | Drain with Acked head and Nacked tail (`batch.max_in_flight > 1`) | Contiguous Acked head prefix commits, Nacked tail is not retried during drain, drain times out cleanly, and restart replays the uncommitted tail |
| Nack | Repeated paused failures and stale completion | Fixed-size per-slot state, fresh attempt identity, stale completion ignored; no repeated exhaustion-event flood |
| Nack | Drain, Shutdown, or Hard pressure during pause | Lifecycle stays responsive, original drain deadline applies, Shutdown cancels retries; completion work does not reopen source intake under Hard pressure |
| Nack | Explicit fail or drop_and_continue at exhaustion | Fail preserves progress; explicit drop uses the existing atomic authorized-loss transition |
| Delivery | Invalid startup topology | Fail before source admission without unauthorized progress |
| Delivery | Downstream permanent/cause metadata crosses the current tracked-topic boundary | Documented metadata loss does not trigger text-based classification; Filelog follows the uniform retry/exhaustion policy |
| Delivery | Diagnostic reason text suggests permanence | Text does not select control flow; typed permanent handling remains deferred to the engine follow-up and reviewed mapping |
| Delivery | Generic Nack or repeated NoRoute without permanent evidence | Retry/pause policy applies; duration, repetition, or diagnostic text never establishes permanence |
| Nack | Supervisor restarts after explicit `fail` during persistent outage | Checkpoint/source reconstruction can duplicate; repeated failure can restart-loop without progress |
| Nack | Free-form diagnostic text changes | No control-flow change; text is diagnostic only |
| Nack | Typed local `NoRoute` before accepted publication | Consumes attempt, retains exact batch, uses bounded backoff, then applies `on_retry_exhaustion` at exhaustion; no fabricated Ack |
| Checkpoint | Reappearance races a finalization append that has begun or has unresolved outcome | No cancellation by assuming rollback; pending-write and sync-failure protocol retained |
| Checkpoint | Crash before registration sync | File was never eligible to read |
| Checkpoint | More new identities than one non-progress transaction permits | Registration split into independently durable bounded chunks; each file reads only after its chunk is durable |
| Checkpoint | Non-progress transaction exceeds 256 operations or 16 MiB body | Rejected before allocation/application and split by the writer |
| Checkpoint | Transaction mixes `update_progress` with another operation class | Fail closed; progress and non-progress transactions are separate |
| Checkpoint | Progress transaction contains two operations for one `file_id` | Entire transaction fails closed before application |
| Checkpoint | Zero-delta `update_progress` changes stored guard or framing resume | Fail closed with the complete record unchanged |
| Checkpoint | Same-epoch fingerprint update strictly extends the stored prefix | Accepted atomically |
| Checkpoint | Same-epoch fingerprint update is a no-op, shrink, or conflicting replacement | Complete operation fails closed |
| Checkpoint | Compatible registration, snapshot, extension, or reset fingerprint exceeds configured evidence window | Structurally bounded parsing may complete, but semantic application fails closed before state publication |
| Checkpoint | Crash immediately after durable truncate reset | New epoch recovers with replacement-stream fingerprint, zero offset, empty guard, and clean resume; old fingerprint is never paired with new epoch |
| Checkpoint | Stale metadata update crosses truncate, quarantine, or administrative reset | Expected lifecycle/epoch mismatch fails closed; current metadata remains unchanged |
| Checkpoint | Crash after send before Ack | Reconstruct and duplicate if bytes survive |
| Checkpoint | Crash after Ack before delayed sync with missing or allowed torn suffix | Duplicate replay; no skipped unacknowledged bytes |
| Checkpoint | Power/storage failure exposes non-tail damage inside an unsynced WAL region | Namespace fails closed; supported inspect/backup/reset procedure required, never automatic prefix salvage |
| Checkpoint | Torn final transaction | Only exact format-defined tail discarded |
| Checkpoint | Incomplete fixed transaction header | Torn tail |
| Checkpoint | Valid fixed header with incomplete body | Torn tail |
| Checkpoint | Upward/downward corrupted body length | Header redundancy/CRC corruption; never torn |
| Checkpoint | Complete final bad header/frame checksum | Fail closed |
| Checkpoint | Corruption before tail | Fail closed |
| Checkpoint | Unknown version/operation | Fail closed |
| Checkpoint | Snapshot unreachable lifecycle/epoch/resume/path state | `InvalidSnapshotState` before WAL replay |
| Checkpoint | Continuation start is not below committed, or nonzero end is not above committed | Fail closed before replay or progress application |
| Checkpoint | Snapshot namespace digest differs from selected ID | Distinct namespace-mismatch error before applying records |
| Checkpoint | Missing `checkpoint.db` with compaction or unrecognized artifacts | Distinct missing-authoritative-generation error; no temporary promotion or empty-state fallback |
| Checkpoint | `checkpoint.db` is unreadable or has an incomplete immutable prefix | Distinct fail-closed recovery error; no fallback |
| Checkpoint | Genuinely absent namespace | Exact first-generation publish order and sync before read |
| Checkpoint | Crash before or during parent sync for a newly created namespace path component | Namespace is absent or recognized as interrupted publication; no source was registered or read |
| Checkpoint | Parent sync for newly created namespace entry fails | Publication remains incomplete and source reading is prohibited |
| Checkpoint | Process A creates a shared ancestor and crashes before parent sync; process B observes it and publishes another namespace | B unconditionally syncs each ancestor parent before publication; later power loss cannot remove the shared tree |
| Checkpoint | A direct-`checkpoint.id` sibling directory exists outside `filelog/@v1/<hex>` | Not searched, selected, or migrated; v1 recognizes only the versioned lowercase-hex namespace |
| State root | Same explicit absolute root and storage, restart from a different working directory | Same namespace and recovered progress; no new-file `start_at` fallback |
| State root | Missing engine integration, empty/unresolved/relative root, or only journald-local fallback available | Startup fails before namespace publication or source admission |
| State root | Missing root components beneath a trusted durable ancestor | Engine creates with least privilege and completes required parent/root syncs before handoff |
| State root | Crash after any directory creation or before a required sync | Retry the same path, validate and repeat syncs; never delete checkpoint artifacts or treat missing namespace authority as empty |
| State root | Existing root, including one made visible by another creator | Validate opened objects, permissions and identity; repeat required durability steps rather than assuming existence proves sync |
| State root | Untrusted symlink/reparse traversal, non-directory, substitution, permissions failure, unavailable storage, or failed required sync | Actionable startup failure; no alternate root or checkpoint reset |
| State root | Live addition, removal, or replacement through rollout preparation or full reconciliation (including OpAMP) | Rejected before applied configuration or pipeline changes; unchanged roots remain usable |
| State root | Unconfigured engine or configured root on an unsupported platform | Omission preserves existing behavior; unsupported provisioning fails startup clearly |
| State root | Restrictive umask or inherited Linux POSIX ACL | Validate actual owner permissions and ACL mask through mode bits; no chmod or umask repair |
| State root | Pipeline restart/resizing after ancestor rename or live root removal | Reuse the retained handle; no pathname reopening or automatic root recreation |
| State root | Intentional root change | Select only that root; document different-state/new-namespace consequences; no sibling search or automatic relocation |
| Recovery output | Idle flush emits `ABC`; crash before Ack; append `DEF` and LF before recovery | Recovered offset is unchanged; may emit `ABCDEF`, not identical `ABC` replay |
| Recovery output | Idle flush resolves an incomplete UTF-8/UTF-16 unit; crash before Ack; append completing bytes | Decode combined input under the configured policy; body/type and malformed evidence may differ |
| Recovery output | Idle-flushed clean record; crash before Ack; append malformed input before its LF under decode `fail` | Quarantine at recovered progress before the combined record; earlier emission is not guaranteed to reappear |
| Recovery output | Acked idle-flushed record released with nonzero sync interval; fault leaves a permitted missing/torn WAL suffix | Reprocess from recovered progress with the same reframing limits; complete corruption still fails closed |
| Recovery output | Identical source body is reconstructed after restart | Observed time is reassigned; identical metadata is not promised |
| Checkpoint | Artifacts exist without valid `checkpoint.db` | Repair only recognized interrupted first publication; otherwise fail closed |
| Checkpoint | Deferred progress precedes a recoverable write failure | Check identity and size, then sync the original handle before recovery reopens `checkpoint.db`; original-handle sync failure blocks all repair and re-append |
| Checkpoint | Same-inode truncation or extension occurs before periodic/drain sync | Expected-length check latches authority failure before synchronization; synced sequence stays unchanged |
| Checkpoint | WAL append writes no bytes | Retry from known boundary |
| Checkpoint | WAL append is partial | Validate, truncate/sync exact torn suffix, then retry |
| Checkpoint | WAL append result is ambiguous | Accept complete valid expected sequence, repair exact torn suffix, otherwise fail |
| Checkpoint | Compaction byte or transaction threshold is lowered below a valid stored WAL | Recovery succeeds within the hard file and replay bounds; next append requires compaction without changing accepted state |
| Checkpoint | Periodic sync fails after several deferred transactions | No portion of that unsynced suffix is certified by a later fsync; store remains poisoned |
| Checkpoint | A prior process observed a writeback failure during the same boot | Reopen-and-sync is not a durability proof; caller requires explicit storage incident recovery |
| Lifecycle integration | SyncFailed during open or operation is followed by teardown, retry, or reconfiguration | Supervisor retains the terminal condition outside the store and blocks a fresh open; instance-local poisoning alone is insufficient |
| Recovery administration | An operator requests clearance after a known synchronization failure | Approved incident recovery establishes trusted state; deleting a marker or restarting alone is not remediation |
| Checkpoint | WAL append succeeds and sync fails once; later fsync would succeed | Store remains poisoned; no receipt, state use, sync retry, or reopen-based resolution can certify the failed writes |
| Checkpoint | Compaction fault before publication | Previous generation authoritative |
| Checkpoint | Container header offset below 108, excessive for configured snapshot budget, or arithmetically unrepresentable | Rejected before reading/allocating the declared snapshot |
| Checkpoint | CRC-valid WAL offset cuts a snapshot footer or includes WAL bytes in the snapshot | Exact snapshot section validation rejects it |
| Checkpoint | Empty container with generation-zero snapshot | Exactly 108 bytes and zero WAL bytes; next transaction sequence is one |
| Checkpoint | Repair of a permitted torn WAL suffix | Truncates only to `wal_offset + valid_wal_bytes`; immutable prefix remains byte-identical |
| Checkpoint | Successful compaction followed by append and restart | Append reaches the replacement inode; new progress is recovered, and first new WAL sequence is one |
| Checkpoint | Compaction and checkpoint append overlap attempted | Single worker serializes them; replacement snapshot includes all prior applied progress |
| Checkpoint | Byte budget fits snapshot and WAL separately but not the combined container | Checked complete-file 1 GiB admission rejects before startup |
| Checkpoint | Legacy separate-generation artifacts | Fail closed for inspection; no implicit import or reset |
| Checkpoint | Next transaction would exceed byte or transaction compaction threshold | Current state compacts before append; resulting WAL plus transaction remains within both configured maxima |
| Checkpoint | Transaction lands exactly on compaction threshold | Append is accepted without overshoot; compaction occurs before the next append or at an earlier retention deadline |
| Checkpoint | Byte threshold binds before transaction threshold, or transaction threshold binds first | Recovery admission uses the checked interacting conservative bounds rather than claiming both configured thresholds are simultaneously reachable |
| Checkpoint | Transaction-byte product exceeds u64 but the byte threshold and combined budgets fit | Saturating product followed by minimum admits the configuration; raw append thresholds remain unchanged |
| Checkpoint | Compaction crash during `checkpoint.db` replacement | Complete old or complete new container under qualified filesystem guarantees; never mixed sections |
| Checkpoint | Process exits after first-publication or compaction file rename but before directory sync; restart sees the new valid container | Validate selected generation, then sync namespace directory before source reads, appends/progress acceptance, deletion, or another publication |
| Checkpoint | Recovery publication barrier fails, including with nonzero checkpoint sync interval | Store is poisoned and receiver fails; no barrier retry, fallback, or deletion |
| Checkpoint | Power loss after successful recovery barrier and later synced progress/temporary cleanup | Active container and its synced progress remain recoverable; cleanup never deletes it |
| Checkpoint | Process exits again before recovery barrier succeeds | No new source work, append, publication, or cleanup was admitted; next recovery validates visible authority and repeats the barrier |
| Checkpoint | Abandoned creation or compaction temporary with valid active container | Never authoritative; exact temporary removed and directory-synced before another publication |
| Checkpoint | New compaction collides with an uncleared compaction temporary | Exclusive/no-replace creation fails; cleanup must complete before retry |
| Checkpoint | Previously published generation number proposed again | Rejected; published generations are never reused |
| Checkpoint | Generation increment overflow | Fails before writing or wrapping |
| Checkpoint | Temporary cleanup interruption | Resumable, bounded temporary names; active file is protected |
| Checkpoint | Cleanup encounters active file or lock | Neither `checkpoint.db` nor `ownership.lock` is removed |
| Checkpoint | Missing active file with only a compaction temporary | Fails closed; never mistaken for interrupted first creation |
| Checkpoint | Recognized temporary deletion fails during recovery | Recovery remains blocked under bounded store retries; no next publication |
| Checkpoint | Temporary-cleanup directory sync fails | Store is poisoned; no next publication or sync-only retry |
| Checkpoint | Replacement fails ambiguously without a failed sync | Store unavailable until reopen/recovery; no append through old inode, rollback assumption, or duplicate publication |
| Checkpoint | Replacement directory sync fails | Store is poisoned; reopening does not establish durability of the failed publication |
| Checkpoint | Retention age without runtime absence | Not removed |
| Checkpoint | Quarantined retention candidate | Not removed |
| Checkpoint | Administrative removal wrong namespace | Fail closed |
| Checkpoint | Administrative quarantine reset or `keep_failed` names wrong namespace | Namespace mismatch before record lookup; no state change |
| Checkpoint | Administrative removal wrong namespace and absent `file_id` | Namespace mismatch before absent idempotency |
| Checkpoint | Non-administrative `remove_file` is absent or not paired with exact-locator replacement registration | Complete transaction fails closed; retention never uses this operation |
| Checkpoint | Quarantine administration available | Exclusive, audited inspect/reset/remove path operates without manual byte edits |
| Checkpoint | Build can quarantine but has no administration mechanism | Phase 1 conformance rejected |
| Checkpoint | `keep_failed` exact stored resume/epoch/offset | Audit operation appended; operational state byte-identical |
| Checkpoint | `keep_failed` attempts resume/epoch/offset change | Fail closed with no state change |
| Checkpoint | Quarantine reset to beginning or end | New epoch, offset, guard, clean resume, and replacement-stream fingerprint become durable atomically before release |
| Checkpoint | `register_file` replay against Quarantined or RotatedFinalized record | Fail closed; idempotency requires identical Active epoch-1 state |
| Checkpoint | `update_metadata` attempts locator mutation | Unencodable in v1; changed locator requires new identity |
| Checkpoint | Reserved quarantine reason `0x0004` | Decoder accepts opaque value; version-1 encoder never emits it |
| Checkpoint | Unix 5,000-byte advisory path vector | Digest covers all bytes as `UnixBytes`; stored path is the final 4,096-byte suffix |
| Checkpoint | Corrupt namespace before separate crash-safe reset design is implemented | Recovery remains fail closed; supported inspection may copy evidence, but no tool deletes, replaces, or recreates the namespace |
| Checkpoint | Product claims whole-namespace reset qualification | Separately reviewed design proves independent exclusion, durable evidence backup, namespace-incarnation/generation safety, no-replace publication, parent syncs, and every interrupted-reset outcome |
| Rotation | POSIX rename/create | Old and replacement read independently |
| Rotation | Broad include matches `app.log` and renamed `app.log.1` | Path rebound supplies replacement context while old locator remains active; a new B starts at zero |
| Rotation | Path-rebound target B already has exact-locator Active state | B resumes its own state; no reset to zero and no inheritance from A |
| Rotation | Path-rebound target B matches exact-locator Quarantined state | B remains quarantined; no reset or inheritance from A |
| Rotation | Replacement receives bytes before first reconciliation | Recognized replacement starts at zero regardless of `start_at` |
| Rotation | POSIX unlink with resident descriptor | Old reads through wait/finalization |
| Rotation | Windows compatible rename/delete-pending | Old handle continues |
| Rotation | Windows temporary incompatible sharing | Bounded environmental backoff, no quarantine or skipped progress |
| Rotation | Late write before wait expiry | Wait resets; bytes read |
| Rotation | Late write after finalization | Documented possible miss |
| Rotation | Final record remains in open or retained batch | Descriptor stays pinned; no finalizing transaction yet |
| Rotation | Matching Ack reaches final source frontier | Ack transaction may finalize; sync precedes descriptor release |
| Rotation | Zero-delta finalization | Permitted only when stored resume is already `Clean`; update repeats stored guard and resume exactly, and sync precedes release |
| Rotation | Aggregate Nack while retry remains | Batch and descriptor retained; no finalization |
| Rotation | Retry exhaustion under `fail` | Receiver terminal; identity remains unfinalized |
| Rotation | `drop_and_continue` final delta | Explicit-loss transaction applies and syncs before finalization/release |
| Rotation | Drain with unresolved rotated source | No finalization; drain reports failure/timeout without progress |
| Rotation | Pinned descriptors consume all open slots | Bounded backpressure/admission refusal; no deadline-based noncapture |
| Rotation | Pinned descriptors saturate open slots | Distinct high-severity reason, count, and oldest age identify rotation pressure |
| Rotation | D17 pending terminal bytes under preserve/replace | Marked terminal emission resolves before `RotatedFinalized` |
| Rotation | D17 malformed terminal bytes under decode-fail | Quarantine transition, never `RotatedFinalized` |
| Truncation | Size below committed offset | Detected |
| Truncation | Fingerprint mismatch | Detected |
| Truncation | Truncate/regrow between probes | No lossless claim |
| Truncation | `fail` | Durable quarantine |
| Truncation | `read_new` | Durable epoch reset before new read |
| Backpressure | Downstream full | Reads pause; memory stays bounded |
| Backpressure | Drain arrives during blocked send | Control interrupts send |
| Telemetry | Backpressure with several tracked files and path aliases | Observed unread bytes count each identity/epoch once and exclude already-read retained bytes |
| Telemetry | Source grows while probes are paused | Existing estimate is accompanied by increasing observation age; no telemetry-triggered I/O or claim of exact backlog |
| Telemetry | Incomplete inventory, unknown source, or invalidated evidence | Coverage remains visible; an empty numeric subset is not reported as confirmed zero or threshold recovery |
| Telemetry | Partial reads occur below observed size S | Marker time remains unchanged until frontier reaches S; then advance to latest pending observed size/time, without losing freshness evidence |
| Telemetry | Restart or source reset/replacement | Volatile age/coverage reinitializes and offsets are never subtracted across identities/epochs |
| Telemetry | Ack applied with delayed sync, then sync succeeds | Applied-not-durable lag rises then falls; unacknowledged read-ahead is excluded |
| Telemetry | Ambiguous sync, recovery not complete, or aggregate overflow | No fabricated durable advance, zero lag, or wrapped estimate; availability is explicit |
| Telemetry | Repeated threshold crossings and observation loss | Hysteresis/coalescing bound events, evidence loss cannot imply recovery, and no file labels or unbounded event state appear |
| Lifecycle | Teardown releases speculative state after worker access ceases | No drain-time seek is required; future recovery reconstructs uncommitted work and reseeds the guard from validated durable progress |
| Lifecycle | Normal drain | Ack/persist/sync, quiescent resource cleanup, confirmed worker joins and namespace release precede drained notification |
| Lifecycle | Drain timeout with unacked batch | No progress; replay possible |
| Lifecycle | Clean drain receives no Shutdown | Cleanup still completes |
| Lifecycle | Direct Shutdown | Immediate forced path handled |
| Lifecycle | Delivery pause lasts through drain deadline, workers cooperate | Delivery drain reports timeout with unchanged unacknowledged progress; workers receive their separate termination budget and exit without process-fatal escalation |
| Lifecycle | Repeated Shutdown during worker cancellation | First worker deadline remains fixed; no extra allowance per command |
| Resource | Discovery competes with sustained reader reopens on a stable tree within the work budget, with bounded permit holds | Fair handoff allows both complete discovery passes and reader progress; cancellation stays responsive; the shared two-descriptor allowance is never exceeded |
| Resource | More hot/backlogged files than slots, with complete records and validated clean boundaries | Holders yield at a valid completed-record boundary after the source-byte service allowance, discarding only replayable later read-ahead; queued readers progress without waiting for EOF |
| Resource | Saturated slots with many short complete records | Process a source-byte allowance per admission rather than one record; counter survives Ack waits, evidence/read-ahead bytes do not count, and turns remain bounded |
| Resource | All holders reach EOF with no unfinished state before using their service allowance, while readers wait | Holders release empty buffer capacity and slots without waiting for more bytes; eligible FIFO waiters are admitted |
| Performance | More backlogged sources than slots under short-line and multiline workloads | Measure throughput, useful versus reread source bytes, evidence-probe count, admission wait, and control latency against unsaturated cases; qualify the service allowance without weakening revalidation |
| Reader | Resident descriptor changes while its clean-yield reader is parked | Validate saved-boundary evidence before replay even without reopening; apply normal change handling |
| Telemetry | Clean yield discards read-ahead after earlier backlog observation | Unread estimate uses reset volatile cursor and may increase; applied/durable lag is unchanged and age history is not fabricated |
| Resource | Clean yield with decoder or multiline start-line lookahead | Saved source boundary and decoder continuation preserve completed output; replay starts at exact same-epoch boundary with no BOM restart or duplicated completed record |
| Resource | Clean-yield read-ahead replay encounters changed source or pending decode failure | Revalidation and ordered failure handling apply; no mixed stream, hidden failure, or unauthorized progress |
| Reader | Source rotates/unlinks while parked for a slot | Resident handle is not closed merely for parking; normal protection/eviction rules apply, FIFO remains, and disappearance exposure is reported |
| Telemetry | Large backlog drains slowly while read frontier remains below S | Observed unread age continues increasing despite successful small reads |
| Lifecycle | Either worker remains blocked past its worker-termination deadline | Typed process-fatal latch blocks replacement and generation promotion before termination is initiated; no successful-drain signal |
| Lifecycle | Repeated replacement requests after join timeout | No new worker set is created in the process; late worker exit does not clear the fatal latch |
| Lifecycle | Only one worker starts before initialization fails | First cancellation on startup failure starts worker_shutdown_timeout immediately; all started workers share that fixed deadline, and timeout still escalates process-fatally |
| Lifecycle | Drain transitions to forced shutdown | Delivery work stops at its deadline; first cancellation starts one separate worker budget that subsequent commands cannot reset |
| Lifecycle | Full channels or blocked telemetry/exporter during join timeout | Fatal escalation does not depend on channel capacity, downstream completion, or telemetry delivery |
| Lifecycle | Surviving worker retains buffers, source handles, leases, or checkpoint access | Handle detachment does not release charges or exclusion; concurrent namespace acquisition remains blocked while old checkpoint access remains possible |
| Lifecycle | Engine process-fatal integration exercised in an isolated subprocess | Process exits unsuccessfully without waiting again on a deliberately nonterminating worker; unrelated pipelines are not left running; no claim of interrupting a real uninterruptible kernel call |
| Lifecycle | Teardown completes with every worker terminated before deadline | Joins complete, resources are released safely, and replacement can proceed through normal ownership acquisition without fatal escalation |
| Lifecycle | Worker blocked in kernel | Engine wait bounded; no false thread-interruption claim |
| Failure | Per-file read error | Other eligible files continue |
| Failure | `EAGAIN`, temporary permission/sharing, retryable I/O, or mount outage | Bounded environmental reprobe; no durable quarantine |
| Failure | Source-side `ENOSPC` | Bounded environmental reprobe; no durable quarantine |
| Failure | Recoverable checkpoint-side `ENOSPC` without a failed sync | Receiver-level store failure budget, then terminal |
| Failure | Other recoverable store I/O failure without a failed sync | Receiver-wide bounded retry then terminal |
| Failure | Required checkpoint file or directory sync fails, including with `ENOSPC` | Poison the store and fail immediately; no retry or automatic reopen |
| Telemetry | Many unique paths/file IDs | No metric-cardinality growth |
| Telemetry | Repeated identical failure | Event sampling/rate limit bounds output |
| Retention | Removed state later returns with `start_at: end` | Existing contents may be intentionally excluded; prior removal and loss of association are diagnosable without claiming same-source proof |
| Retention | Quiet namespace is full and records reach retention eligibility below both WAL compaction thresholds | Maintenance deadline wakes the worker, revalidates absence, and performs bounded compaction so eligible capacity is reclaimed |
| Retention | Nonempty vetted removal set exceeds 256 records | One filtered compaction publishes the complete set atomically; no `remove_file` chunks or partial removal become durable |
| Retention | Failure before filtered `checkpoint.db` replacement | Previous generation and unfiltered live table remain authoritative |
| Retention | Crash after filtered `checkpoint.db` publication | Recovery observes the complete vetted removal set omitted from the authoritative snapshot |
| Retention | Recovery sees a record absent whose persisted last-seen time is older than retention | Absence age begins at the first complete post-recovery inventory; persisted time alone cannot authorize removal |
| Retention | Permanently absent record restarts repeatedly before one continuous retention interval elapses | Each recovery resets runtime absence evidence; removal may be deferred indefinitely and no cross-restart wall-clock bound is claimed |
| Retention | Previously absent record is observed, or its relevant inventory becomes incomplete | Runtime absence evidence is cleared; uncertain time does not accrue toward removal |
| Retention | Age-eligible record remains vetoed in an otherwise quiet namespace | No expired-deadline or identical-compaction loop; record is parked until a relevant veto transition |
| Retention | Last veto clears for an already age-eligible record | One immediate bounded maintenance pass is scheduled and capacity is reclaimed if all checks still pass |
| Platform | Unix directory-sync fault | Publication guarantee validated |
| Platform | Unix link following enabled/disabled | Follow policy selects open primitive; handle must be regular |
| Platform | Windows reparse following enabled/disabled | `OPEN_REPARSE_POINT` only on non-following path; handle must be regular |
| Platform | Windows directory-sync absence | Limitation reported; no equal power-loss claim |
| Platform | Long Windows path/UNC | Publication and advisory path remain valid |

## Normative examples

### Example 1: LF and CR

Source bytes:

```text
61 0d 0a
```

The text body is `a\r`. The body range is `[0, 2)`. The frame range is
`[0, 3)`. Acked progress advances to 3.

### Example 2: Empty line

Source is one LF at offset 40. The receiver emits an empty text body with empty body
range `[40, 40)` and frame range `[40, 41)`. Matching Ack can advance to 41.

### Example 3: Initial BOM

A UTF-8 stream begins with a matching BOM followed by `x\n`. The body is `x`. The body
range begins after the BOM. The frame range begins at source offset zero and ends after
the LF. Reopen from the committed end does not probe for another BOM.

### Example 4: Internal multiline LF

Physical lines `BEGIN\n`, `value\n`, and `END\n` use end pattern `^END$`. The body is:

```text
BEGIN
value
END
```

Internal LFs remain. The final LF is omitted from the body and included in progress.

### Example 5: Start-pattern fallback

Before the first `^START` match, `noise\n` emits as a newline-framed record. It is not
held indefinitely. The fallback counter increments.

### Example 6: Next start

With start pattern `^20\d\d-`, line `2026-a\n` begins a buffer. `detail\n` joins it.
Line `2026-b\n` completes the first record before that line and begins the second.

### Example 7: Exact bound

If a decoded body is exactly `max_record_bytes`, it fits. The receiver does not split or
truncate it merely because equality was reached.

### Example 8: Deterministic multiline overflow

A buffered multiline record has 90 bytes and the bound is 100. The next complete
physical line has 20 body bytes and LF. Including it would exceed the bound. The
deterministic record ends at that line's LF. Split reconstructs that finite record;
truncate discards only through that LF. Both restart in initial multiline state.

### Example 9: Preserve-raw split

An early clean UTF-8 prefix fills a fragment. A later source unit is malformed before
the bound-terminated record ends. Because preserve_raw was configured, the early
fragment was emitted as exact source bytes prospectively. Every fragment concatenates
to the exact body source bytes.

### Example 10: Later failure ordering

Source contains `ok\n` followed by malformed UTF-8 under `fail`. `ok` is made
emit-ready first. The receiver stops reads and resolves `ok` through terminal
Ack/Nack policy before quarantining at the malformed unit. The failure never
suppresses or overtakes the earlier complete record or invalidates its current
attempt.

### Example 11: EOF-gated timeout cancellation

With explicit `force_flush_period: 500ms`, a partial record reaches EOF and arms
a 500 ms deadline. At 400 ms a new source byte is
read. The deadline is canceled before that byte enters framing. A timeout cannot emit
the old prefix separately at 500 ms.

### Example 12: Continuation at idle EOF

A nonfinal fragment was Acked with continuation index 2 and a stored
`record_end_offset` beyond the committed frontier. After restart, the file is
still exactly at the committed source boundary and EOF, shorter than the stored
end. The receiver emits nothing and enters the configured detectable-truncation
policy; it does not create an empty final fragment or reinterpret the tail as a
fresh record.

### Example 13: Descriptor eviction

A reader has applied offset 100 and unfinished state through provisional read
frontier 140. It owns no open, retained, or carry-over delta. Eviction closes its
descriptor but retains the charged state and frontier. Reopen validates the
exact locator, prefix, applied guard, and provisional trailing window, then
continues at 140 without rereading or decoding `[100, 140)` again. A failed
source-continuity check cannot combine that state with replacement bytes.
Process restart is different: volatile state is gone, so recovery resumes from
the authoritative checkpoint and surviving source bytes. Confirmed
descriptor-free disappearance follows Example 19 and releases volatile state.

### Example 14: Equal fingerprints

Two live empty files have distinct locators and equal zero-length provisional
fingerprints. They receive different `file_id`s. Neither inherits an old record through
fingerprint-only matching. Recovery of one empty file at committed offset zero
initially relies on exact-locator equality, but cannot skip bytes because the
stored offset is zero; later Acked content installs nonempty frontier evidence.

### Example 15: Incomplete discovery

A directory traversal fails after observing one of two previously tracked files. The
pass is incomplete. The unseen file is not removed, and observed fingerprints are not
treated as complete-population unique.

### Example 16: Capacity reconnect

The durable table is full. A candidate has an exact locator matching an existing record.
It still reaches identity resolution and reconnects without consuming a new tracked
slot.

### Example 17: Overflow opportunity

Pending capacity is full and later candidates are unretained. The next reconciliation
changes the bounded selection opportunity. A previously overflowed stable candidate can
be selected. No finite admission deadline is promised.

### Example 18: Move/create

`app.log` locator A is renamed to `app.log.1`; a new `app.log` locator B appears.
Resident A remains pinned. If no eligible alias remains, its terminal handling
waits for a later qualifying pass and EOF inactivity. B receives its own
identity at offset zero and never inherits A's offset, even when
`start_at: end` is configured. This remains true with include `app.log*`: the
matched-path binding for `app.log` rebounds from A to B even though A remains
eligible under `app.log.1`. Replacement context does not override B's own
durable lifecycle: an existing Active B resumes its progress, and an existing
Quarantined B remains blocked. Offset zero applies only when B needs a new
identity.

### Example 19: Evicted rotation

A's descriptor was evicted before unlink. A complete reconciliation observes no presence for A, but the
unlinked identity cannot be reopened by path. The receiver reports the late-write
capture limitation and does not pretend A reached a lossless EOF. After resolving any
existing source delta, it removes A's logical reader, releases A's runtime lease,
discards volatile framing state, and removes A from rotation-finalization state. A's
durable record remains `Active` and byte-for-byte unchanged, and ordinary absence
tracking begins from this complete reconciliation. The record can later expire through
retention or reconnect if the exact locator becomes observable and passes full
validation. A temporary reopen failure without a complete missing-file observation retries
instead and does not detach A.

### Example 20: Copytruncate gap

The application appends bytes after a rotation tool copies the file but before the tool
truncates it. The receiver does not observe those bytes before destruction. No
checkpoint rule can recover them. The receiver reports detectable truncation if later
evidence exposes it, but does not claim capture.

### Example 21: Truncate epoch guard

Batch attempt 1 contains old epoch 7 when truncation is detected. The receiver
stops reads but does not increment the epoch. Attempt 1 remains current until
its aggregate Ack/Nack policy is terminal and any authorized old-stream
progress is applied. Only then does `read_new` persist epoch 8 and offset zero.
A duplicate completion for terminal attempt 1 arriving afterward is stale and
cannot advance epoch 8.

### Example 22: Retry without reread

Batch 10 attempt 1 receives aggregate Nack. The receiver waits bounded backoff and sends
the retained batch as attempt 2. It does not reopen or reread any file. A late Ack for
attempt 1 is ignored.

### Example 23: Atomic distinct-delta bound

With `batch.max_records` configured above 4,096, an open batch already carries
deltas for 4,096 distinct files. A record from a
4,097th file is ready. Distinct-delta preflight seals the existing batch
before a source turn or buffered framing resumes, so no record from the
4,097th file is framed or discarded. The existing batch remains one atomic
progress transaction. Ack preflight would reject the entire transaction rather
than partially apply it if this construction invariant were violated.

### Example 24: Crash duplicate

Committed offset is 100. The receiver emits bytes through 200 and downstream accepts
them. The process crashes before progress is synced. Restart resumes at 100 if source
bytes survive and can re-emit them. This is a duplicate window, not authorization to
skip to 200.

### Example 25: Quarantine replacement

Locator A at `app.log` is quarantined. A is removed and locator B appears at the same
path. B never inherits A's quarantine or offset. A's durable quarantine remains for
administration; B is a new candidate.

### Example 26: Retention veto

A durable active record is older than the retention interval but still has a runtime
lease or appears in the retained batch. It is not eligible for removal. Age alone
cannot authorize deletion.

### Example 27: Drain under backpressure

A downstream send is blocked. `DrainIngress` arrives. Biased control cancels the send
wait, stops reads, and applies bounded drain behavior. If the retained batch remains
unacked at deadline, its offsets do not advance.

### Example 28: Direct Shutdown

The engine sends `Shutdown` without a prior drain. The receiver handles it immediately,
cancels workers and retry waits, and leaves all unacknowledged progress unchanged.

### Example 29: D17 terminal emission

A rotated UTF-8 file ends with a nonempty unterminated newline record. Idle
flush is disabled. After permanent EOF is confirmed under the rotation policy
(including the qualifying-pass or validated-unlink path and EOF inactivity),
D17 makes the pending frame terminally eligible. The receiver emits it with
terminal-unterminated evidence and advances only after aggregate Ack. It never
reports the frame as LF-completed. If malformed input encounters
`on_decode_error: fail`, the identity is quarantined at its last applied offset.

### Example 30: Aggregate broadcast completion

Batch 12 attempt 1 is published to required subscribers A and B. A Acks and B
Nacks. The engine returns one aggregate Nack; filelog retains and retries the
batch. Attempt 2 may reach A again even though A previously succeeded. Only an
aggregate Ack from an attempt on which all required eligible subscribers Ack
can authorize progress.

### Example 31: UTF-8 idle flush with an incomplete scalar

At stream offset zero, source bytes are:

```text
61 62 63 e2
```

With `force_flush_period: 500ms`, expiry establishes frame range `[0, 4)`.
Under `preserve_raw`, the body is the exact four bytes and body range `[0, 4)`.
Under `replace`, the body is text `abc\u{fffd}`; the replacement owns source
range `[3, 4)`, while body and frame ranges are `[0, 4)`. Under `fail`, no part
of this logical record emits and quarantine preserves committed offset zero.
Any emitted variant advances to 4 only after aggregate Ack and checkpoint
application.

With `force_flush_period: 0s`, mere live EOF emits nothing. At confirmed
permanent rotation EOF, D17 establishes terminal eligibility. `preserve_raw`
emits the four exact bytes with terminal-unterminated and malformed-tail
evidence, advancing to 4 only after aggregate Ack and checkpoint application.

### Example 32: UTF-16 idle flush with an incomplete surrogate pair

UTF-16LE bytes:

```text
61 00 62 00 00 d8
```

contain `ab` followed by an unmatched high surrogate in `[4, 6)`. After the
enabled idle deadline, `preserve_raw` emits all six exact source bytes;
`replace` emits `ab\u{fffd}` with the replacement owning `[4, 6)`; and `fail`
quarantines without advancing through the surrogate. The complete eligible
frame range is `[0, 6)`.

### Example 33: Idle flush with an unresolved BOM probe

A UTF-8 stream begins with only:

```text
ef bb
```

After a 500 ms enabled idle deadline, `preserve_raw` emits the exact two bytes
and `replace` emits one replacement owning `[0, 2)`. `fail` quarantines at
offset zero. With idle flush disabled, neither decode policy nor live EOF
creates a record. Confirmed permanent rotation EOF creates a terminally
eligible frame; `preserve_raw` or `replace` emits it with
terminal-unterminated evidence, while `fail` quarantines without advancing.

### Example 34: Decode fail outranks oversize truncate

With UTF-8, `max_line_bytes: 4`, `max_record_bytes: 4`,
`max_log_size_behavior: truncate`, and `on_decode_error: fail`, source is:

```text
61 62 63 64 65 e2 0a
```

The prospective bounded prefix is `[0, 4)` (`abcd`), the valid discarded tail
is `[4, 5)` (`e`), the malformed unit is `[5, 6)` (`e2`), and terminal LF is
`[6, 7)`. The receiver scans through the deterministic frame boundary before
making the prefix emit-ready. Decode fail suppresses this same-record prefix
and quarantines at committed offset zero; no body or frame range is committed.
Under a non-failing decode policy, the truncated body range would be `[0, 4)`
and its complete frame range `[0, 7)`.

### Example 35: Carry-over survives mutable source change

A fully framed record cannot fit the remaining byte budget of a nonempty open
batch. The receiver retains its exact body, attributes, ranges, epoch,
post-frame resume, and delta as the sole carry-over, then sends the prior
batch. The source is copytruncated while that batch waits. After the prior
batch resolves, the next batch is seeded from retained carry-over bytes rather
than rereading the changed file.

### Example 36: Recognized rotation replacement ignores `start_at: end`

Locator A moves from `app.log` while A remains in rotation handling. Locator B
is created at `app.log` and receives bytes before the next reconciliation.
That ordered transition recognizes B as the replacement. B receives a new
`file_id`, clean framing, and offset zero even though `start_at: end` is
configured, so the pre-reconciliation replacement bytes remain eligible.

### Example 37: Active locator reuse rejected at the committed frontier

File A has locator `(dev 8, ino 42)`, a common 1,000-byte prefix, and committed
offset 1 MiB. While the receiver is stopped, A is deleted and the locator is
reused by file B with the same prefix. B is large enough to pass the offset
check, but its 64 raw bytes immediately preceding 1 MiB differ. The
committed-frontier guard fails, so B does not inherit A's offset and the default
recovery-mismatch policy begins the new identity at zero. If B instead matches
the checked prefix and frontier window but changes bytes only in the unchecked
middle, the replacement remains the explicitly documented residual ambiguity;
it need not be byte-identical.

### Example 38: Registration spans bounded transactions

A startup reconciliation identifies more new files than one non-progress
transaction can encode. The receiver preflights ordered chunks, each containing
at most `WAL_MAX_NON_PROGRESS_OPS_PER_TX` operations and fitting
`WAL_MAX_TX_BODY_BYTES`. Files in chunk 1 become readable only after chunk 1 is
durable. A failure while appending chunk 2 exposes no prefix of chunk 2 and does
not invalidate chunk 1.

### Example 39: Idle-flush boundary lost across restart

Start from recovered offset zero with newline framing and idle flush enabled.
The source contains `ABC` without LF. Idle expiry emits body `ABC`, but a crash
occurs before Ack, so no progress transaction has been appended. The writer
appends `DEF` and LF before recovery. With source identity/continuity still valid, recovery
starts at zero and can emit `ABCDEF`. If downstream accepted `ABC` before the
crash, it can observe both outputs. No boundary after `C` is persisted merely
by emission. A retry without a crash instead preserves the retained `ABC` batch.

The same recovery outcome is allowed after Ack and release with delayed sync
if fault injection leaves the progress transaction as a permitted missing/torn
suffix. A surviving complete valid transaction is replayed instead; complete
corruption is never reclassified as missing progress.

### Example 40: Decoding changes after a pre-crash idle flush

UTF-8 source `61 62 63 e2` is idle-flushed under `replace` as `abc` followed by
U+FFFD, owning `[0,4)`. Crash before Ack, then append `82 ac 0a`. Recovery
from zero sees `abc`, a complete U+20AC, and LF, so it can emit `abc` followed by
U+20AC. Under `preserve_raw`, the first emission is a byte body while recovered
clean output may be text. Every original byte survives; the decoding result and
malformed evidence still change.

For UTF-16LE, start with `61 00 00 d8`, idle-flush under `replace`, crash before
Ack, and append `00 dc 0a 00`. Recovery sees `a`, U+10000, and LF instead
of `a` plus the earlier replacement. Apply the equivalent test in UTF-16BE.
The decoder must not recover a volatile pre-crash completion decision.

### Example 41: Appended malformed input prevents record reproduction

Under newline framing, idle flush enabled, and `on_decode_error: fail`, `ABC`
is emitted before a crash that leaves recovered progress at zero. The writer
appends `ff 0a`. Recovery encounters malformed UTF-8 inside the now-combined
logical record. It quarantines without emitting the `ABC` prefix or advancing
that record's progress. Earlier independently complete records, if present,
retain their normal ordering and completion rules. This is not source loss,
but it disproves an unconditional promise to redeliver each prior emission.

### Example 42: Stable state root across working-directory changes

The engine is explicitly configured with absolute root `/var/lib/otelcol`.
It validates/provisions the root and completes the required directory syncs
before Filelog accesses `filelog/@v1/<checkpoint-id-hex>`. Starting once from
`/opt/collector` and later from `/home/service` selects the same checkpoint
namespace on the same storage. Neither launch may substitute `.otap-state`.

Inject interruption after each missing root-component creation and before each
required sync. Retry validates the same components and repeats durability work
before namespace access. Root repair never deletes existing namespace artifacts
or bypasses missing/corrupt `checkpoint.db` handling. Invalid roots or unavailable
required durability fail startup without source admission. Selecting a different
absolute root is an explicit different-state decision, not relocation.

### Example 43: Visible publication needs a recovery barrier

Generation G-1 is durable in `checkpoint.db`. Compaction writes and syncs a
complete generation G container in `checkpoint.db.compact.tmp`, then atomically
replaces `checkpoint.db`. The process exits before syncing the namespace
directory. On restart, G may be visible without its replacement being durable.

Under exclusive ownership, recovery validates the container, its snapshot and
recoverable WAL suffix. It syncs the namespace directory before source reads,
new appends/progress acceptance, tail repair, temporary deletion, or another
publication. Inject barrier-sync failure and verify all protected operations
remain blocked and the store remains poisoned even if a later fsync would
succeed. The active file is never deleted, and no temporary or backup is
selected. Separately test process interruption before a barrier was attempted;
ordinary recovery in that case repeats validation and the barrier. Do not
confuse an interrupted operation with an observed synchronization error.

After successful recovery, append and sync progress through the active file
handle. Inject a later power loss: that progress must remain recoverable.
Also exercise first publication with the same process-exit window; recovery
cannot rely on a visible but unsynced generation-zero container. These cases
require fault modeling that distinguishes process exit from later loss of
unsynced filesystem metadata; process restart alone does not prove durability.

### Example 44: Multi-in-flight out-of-order Ack, retry reordering, and restart replay

Configure `batch.max_in_flight: 3` and `batch.max_records: 1` for a file
containing records `zero`, `one`, and `two`. The receiver dispatches batches 1,
2, and 3 concurrently before the first Ack. Batch 1 (`zero`) Acks and commits
durably to offset 5, leaving batches 2 (`one`) and 3 (`two`) in the window.

Batch 3 (`two`) Acks out of order while batch 2 (`one`) is still unresolved.
The receiver immediately drops batch 3's Arrow payload buffers and per-row
provenance while retaining batch 3's progress delta and unresolved-delta veto;
the checkpoint stays at offset 5.

- If batch 2 Nacks, the receiver pauses new reads and new-slot dispatch, retries
  batch 2 without resending batch 3 (reordering downstream delivery so `one`
  arrives again after `two`), and once batch 2 Acks commits batch 2 then batch
  3 in window order.
- If the receiver instead crashes or hits `drain_timeout` while batch 2 remains
  unresolved, the durable checkpoint remains at offset 5. On restart, the
  receiver skips `zero` and replays both the unresolved head (`one`) and the
  already-Acked tail (`two`) from surviving source bytes even under
  `checkpoint.sync_interval: 0s`.

## Follow-up qualification: framing-profile migration

These cases qualify the separately reviewed
[clean-boundary migration design](filelog-receiver-phase1-spec.md#follow-up-framing-profile-transitions-at-clean-boundaries),
not current v1 support. They do not relax Phase 1 mismatch rejection.

- An allowed framing-only change preserves identity and committed offset at a
  validated durable `Clean` boundary and takes effect only after transition sync.
- Identity incompatibility, active split continuation, unsupported encoding
  transitions, and unresolved old-profile deltas prevent migration.
- A `Clean` checkpoint with live decoder, multiline, lookahead, or source remainder
  follows the approved volatile-state transition without mixing profiles.
- Outstanding Nack/pause, drain, and shutdown never force an unauthorized transition.
- Interrupted publication, replay, compaction, stale expected-profile transactions,
  and partially migrated file populations recover according to the versioned
  authority rules without resetting progress or silently changing interpretation.
