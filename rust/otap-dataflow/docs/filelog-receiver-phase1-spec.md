<!-- markdownlint-disable MD013 -->

# Filelog Receiver Phase 1 Behavioral Specification

Status: Proposed normative Phase 1 contract

This document specifies the exact runtime behavior and state transitions of the
Phase 1 OTAP filelog receiver.

The companion documents divide normative ownership as follows:

| Document | Normative ownership |
| --- | --- |
| [Filelog Receiver Architecture](filelog-receiver.md) | Architecture, scope, guarantees, decisions, and tradeoffs |
| This document | Exact Phase 1 runtime behavior and state transitions |
| [Filelog Receiver Phase 1 Conformance Specification](filelog-receiver-phase1-conformance.md) | Resource models, telemetry semantics, validation cases, and normative examples |
| [Filelog Receiver Checkpoint Format](filelog-checkpoint-format.md) | Exact durable byte format and replay representation |

The architecture remains authoritative for the system boundaries and accepted
compromises. This specification refines those decisions; it does not override them.
The checkpoint-format specification defines durable bytes, magic values, versions,
field widths and ordering, checksum coverage, transaction framing, and vector fixtures.
This document intentionally does not duplicate those definitions.

Requirements in this behavioral specification are written as direct declarative
statements. The checkpoint-format specification states its own normative-keyword
convention.

## Terminology

| Term | Meaning |
| --- | --- |
| Aggregate completion | The single Ack or Nack the engine/topic runtime returns to filelog for one `(batch_id, attempt)` after applying required-subscriber fan-out semantics. |
| Advisory path | A bounded platform-native representation of a last-known path; reversible only when its explicit truncated flag is clear. It is metadata, not identity. |
| Body source range | The half-open source-byte range whose bytes were transformed into the emitted body. |
| Candidate | An eligible opened regular file presented to identity resolution with stable evidence. |
| Candidate inventory | The bounded population and multiplicity evidence used by one reconciliation pass. |
| Clean resume | Durable framing state in which the next complete source unit begins a new logical record. |
| Applied progress | An Ack-authorized or explicitly loss-authorized transaction successfully appended to the WAL and applied atomically to the live checkpoint state; it may be newer than the durable frontier. |
| Committed offset | The source-byte offset in live applied checkpoint state; it becomes crash-durable only when covered by the durable frontier. |
| Committed-frontier guard | A bounded SHA-256 digest over raw source bytes immediately preceding committed progress, persisted atomically with that progress and used to detect likely locator reuse or in-place replacement on recovery. |
| Complete inventory | A pass meeting the [coverage and policy requirements](#complete-and-incomplete-inventories); presence, identity evidence, and multiplicity diagnostics remain distinct facts. |
| Confirmed permanent EOF | The lifecycle decision that starts D17 terminal framing after rotation confirmation and EOF inactivity; pending disappearance can no longer be canceled. It does not fence writers. |
| Coverage failure | Required traversal or reconciliation evidence is unavailable; the pass cannot supply discovery-based negative conclusions. |
| Continuation | Durable split-fragment state containing the original record start, termination evidence, and next fragment index. |
| Downstream Ack | The matching aggregate completion that authorizes, but does not itself apply or sync, one retained batch's progress transaction. |
| Durable frontier | The latest applied checkpoint progress guaranteed to survive by a successful required filesystem sync; recovery may also replay a later complete valid WAL prefix that survived. |
| Distinguished matched-path binding | The one bounded path retained in an identity's `AdvisoryPath`, used as its live binding or as superseded binding evidence. Additional aliases do not expand durable state. |
| EOF reprobe | A scheduled handle read for an already admitted reader at temporary EOF; it does not traverse directories or reconcile discovery. |
| Exact locator | The platform runtime locator obtained from an opened file handle. |
| File epoch | A monotonic generation of one `file_id` stream. A truncate reset or administrative reset increments it. |
| `file_id` | An opaque durable logical identity used as the checkpoint key. |
| Fingerprint | Bounded raw source bytes used as matching evidence. It is not a unique identity. |
| Frame source range | The half-open source-byte range owned by a framed result, including framing bytes omitted from the body. |
| Full reconciliation | A bounded traversal that refreshes discovery evidence and may establish a complete inventory. |
| Incomplete inventory | A pass with unresolved coverage, policy, or required reconciliation evidence; non-observation cannot confirm disappearance. |
| Live binding | A distinguished path currently validated as naming its identity's locator through an eligible name. |
| Locator presence | A policy-consistent observation of a retained locator that blocks retention absence aging and discovery-derived disappearance confirmation; it alone authorizes neither admission, reconnection, nor cancellation. |
| Logical record | A newline-framed record, multiline record, or deterministic bound-terminated record before oversize projection. |
| Matched path | The lexical path that satisfied an include glob. |
| Open batch | The one receiver-wide mutable OTAP batch under construction. |
| Pending candidate | Retained candidate evidence waiting for an admission opportunity. |
| Physical line | Decoded content ending at decoded U+000A, or raw content ending at byte `0x0a`; the delimiter is not part of line content. |
| Policy failure | Required candidate eligibility or exclusion checks cannot be completed; dependent admission fails closed and the pass cannot confirm disappearance. |
| Qualifying pass | A complete pass meeting the timing and no-presence conditions for discovery-derived confirmation of a pending disappearance. EOF inactivity is a separate requirement. |
| Quarantine | Durable per-identity failure state that prevents reading until an explicit administrative action. |
| Resident-unlink path | Independent finalization path based on fresh zero-link evidence from a validated resident handle on a qualified backend; framing, delivery, and checkpoint conditions still apply. |
| Resolved target | The canonical target opened after alias and symlink policy is applied. |
| Retained batch | A sealed receiver-wide batch held in the bounded ordered in-flight window (up to `batch.max_in_flight`, default `1`) for Ack, Nack, resend, or ordered checkpointing. |
| Runtime lease | Process-local ownership of one exact locator. It survives descriptor closure. |
| Runtime locator | POSIX device/inode or Windows volume/file-ID evidence obtained from an opened handle. |
| Source turn | One bounded read opportunity for one scheduled file. |
| Superseded binding evidence | A retained prior path that no longer claims live ownership, kept for rebound reconciliation. This role is runtime-only; no second path or new checkpoint field is persisted. |
| Stable evidence | Two handle-based observations whose locator agrees, whose size does not shrink, and whose later fingerprint extends the earlier fingerprint. |

Unless stated otherwise, source ranges are half-open ranges `[start, end)` and all
offsets count original source bytes.

## Phase 1 scope

Phase 1 runs one receiver instance for the source pipeline. The factory rejects a
pipeline configured with more than one core for this receiver. The instance uses:

- one discovery OS thread;
- one read/checkpoint OS thread;
- one async engine task on the pipeline core;
- one bounded discovery-to-worker channel;
- one bounded worker-to-async batch handoff channel (scaled to `batch.max_in_flight`);
- one bounded async-to-worker command channel (scaled to `batch.max_in_flight`);
- one checkpoint namespace lock; and
- process-local runtime leases for live locators.

Phase 1 provides:

- periodic local discovery;
- bounded candidate admission and identity resolution;
- durable logical identity;
- bounded source reading, decoding, and framing;
- deterministic newline and multiline behavior;
- one receiver-wide open batch, a bounded ordered window of up to
  `batch.max_in_flight` retained in-flight batches (default `1`, at most `64`;
  with open plus retained batches bounded by `batch.max_in_flight`), plus at
  most one bounded carry-over record;
- one engine-aggregated completion per batch attempt, matching-Ack-gated
  ordered applied progress, and a filesystem-synced durable frontier;
- bounded Nack retry;
- restart recovery when checkpoint state and required source bytes survive;
- durable quarantine and audited administrative recovery;
- ordinary move/create rotation; and
- best-effort detection and handling of copytruncate.

Phase 1 preserves source ordering within each file for initial dispatch and
checkpointing. It defines no ordering across files. In-process retries preserve
each retained batch until matching completion or terminal policy and can
duplicate delivery. With `batch.max_in_flight > 1`, downstream can observe
batches from the same file out of order even when they succeed on the first
attempt, as well as when an earlier Nacked batch retries. A crash or drain
timeout while an earlier batch is unacknowledged resumes from the last
contiguous committed offset and can replay already-Acked later batches. Across
a crash, recovery reprocesses source bytes and may produce different records;
it does not guarantee at-least-once replay of previously emitted records. See
[Crash recovery and record reproduction](#crash-recovery-and-record-reproduction).

Initial Phase 1 release qualification is Linux-first. Portable macOS and
Windows locator, path, rotation, and checkpoint semantics remain normative so
their later implementations do not require an incompatible durable format.
Enabling either platform requires separate conformance and durability evidence.

Phase 1 does not provide:

- distributed ownership or fencing;
- multiple concurrent receiver instances for one source namespace;
- durable spooling of emitted OTAP batches;
- recovery when required source bytes no longer exist;
- lossless copytruncate capture;
- proof that no late writer exists after `rotate_wait`;
- lossless ready-before-ownership live rollout;
- network-filesystem identity guarantees;
- read-once/delete, archives, compressed streams, or header-content skipping;
- built-in timestamp, JSON, severity, trace, enrichment, filtering, or routing
  semantics; or
- universal latency, throughput, RSS, or allocator guarantees.

The receiver decides which source bytes form a record. Processors decide what the
record means. Exporters decide how the record is represented and delivered.
The engine/topic runtime owns completion aggregation across required fan-out
subscribers.

## Proposed configuration contract

The schema in this section is proposed. It is not yet a compatibility promise. Unknown
fields are rejected. Each component factory validates only its own configuration. In
particular, receiver validation never reads, interprets, or validates timestamp-
processor configuration.

### Complete proposed schema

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
              exclude: []
              include_file_metadata: none
              recursive: true
              follow_symlinks: false
              max_recursion_depth: 64
              start_at: end
              discovery:
                reconcile_interval: 5s
                reconcile_jitter_percent: 10
              reader:
                eof_reprobe_interval: 250ms
              ignore_older_than: 0s
              identity:
                fingerprint_bytes: 1000
                ignored_header_bytes: 0
                on_recovery_mismatch: beginning
              encoding: utf-8
              on_decode_error: preserve_raw
              framing:
                max_line_bytes: 1MiB
                max_record_bytes: 1MiB
                max_log_size_behavior: split
                force_flush_period: 0s
                multiline:
                  regex_profile: re2-v1
                  line_start_pattern: null
                  line_end_pattern: null
                max_multiline_lines: 500
              limits:
                max_tracked_files: 10000
                max_pending_candidates: 10000
                max_open_files: 512
                max_read_bytes_per_turn: 128KiB
                max_partial_state_bytes: 256MiB
              batch:
                max_records: 1024
                max_bytes: 8MiB
                max_flush_period: 1s
                max_in_flight: 1
              rotation:
                rotate_wait: 5s
                on_truncate: fail
              checkpoint:
                id: app-logs
                sync_interval: 0s
                max_sync_hold: 0s
                compact_after_bytes: 64MiB
                compact_after_transactions: 10000
                retention: 7d
                ownership_timeout: 30s
                max_consecutive_failures: 5
              retry:
                max_attempts: 8
                initial_backoff: 100ms
                max_backoff: 5s
              on_retry_exhaustion: pause
              drain_timeout: 10s
              worker_shutdown_timeout: 5s
```

### Fields, defaults, and variants

| Field | Default | Accepted values or meaning |
| --- | --- | --- |
| `include` | None | Required nonempty list of nonempty path globs |
| `exclude` | `[]` | Path globs; exclusion wins over inclusion |
| `include_file_metadata` | `none` | `none`, `name`, `path`, or `native`; controls exported file metadata only |
| `recursive` | `true` | Whether traversal descends below each include root |
| `follow_symlinks` | `false` | Whether eligible descendant and final symlinks or reparse points are followed |
| `max_recursion_depth` | `64` | Integer in `1..=1024` |
| `start_at` | `end` | `beginning` or `end`; durable state wins |
| `discovery.reconcile_interval` | `5s` | Reviewable initial full-reconciliation delay in `100ms..=24h`; not a discovery-latency guarantee |
| `discovery.reconcile_jitter_percent` | `10` | Integer percentage in `0..=25`, independently sampled for each completed pass |
| `reader.eof_reprobe_interval` | `250ms` | Reviewable initial tail reprobe interval in `10ms..=1h`; does not trigger traversal |
| `ignore_older_than` | `0s` | Zero disables the new-unrelated-candidate modification-age admission filter |
| `identity.fingerprint_bytes` | `1000` | Raw evidence window in `16..=65535` bytes |
| `identity.ignored_header_bytes` | `0` | Prefix bytes skipped before evidence, at most `u32::MAX` |
| `identity.on_recovery_mismatch` | `beginning` | `beginning`, `skip_to_end`, or `fail` |
| `encoding` | `utf-8` | `utf-8`, `ascii`, `utf-16le`, `utf-16be`, or `raw` |
| `on_decode_error` | `preserve_raw` | `preserve_raw`, `replace`, or `fail` |
| `framing.max_line_bytes` | `1MiB` | Nonzero physical-line body bound |
| `framing.max_record_bytes` | `1MiB` | Nonzero logical-record body bound |
| `framing.max_log_size_behavior` | `split` | `split` or `truncate` |
| `framing.force_flush_period` | `0s` | Zero disables idle partial flush; a nonzero value can split a slowly written record after an EOF-idle interval |
| `framing.multiline.regex_profile` | `re2-v1` | The sole Phase 1 executable profile |
| `framing.multiline.line_start_pattern` | `null` | Optional start boundary |
| `framing.multiline.line_end_pattern` | `null` | Optional end boundary |
| `framing.max_multiline_lines` | `500` | Nonzero physical-line count bound |
| `limits.max_tracked_files` | `10000` | Durable identity population in `1..=u32::MAX` |
| `limits.max_pending_candidates` | `10000` | Nonzero retained pending population |
| `limits.max_open_files` | `512` | Nonzero resident tail-handle population |
| `limits.max_read_bytes_per_turn` | `128KiB` | Nonzero source-byte turn bound |
| `limits.max_partial_state_bytes` | `256MiB` | Aggregate charged unfinished-record state, independent of descriptor residency; provisional default, not an RSS limit; unavailable framing slots park new readers |
| `batch.max_records` | `1024` | `1..=65535` |
| `batch.max_bytes` | `8MiB` | Nonzero logical batch-size bound |
| `batch.max_flush_period` | `1s` | Nonzero first-record batch deadline |
| `batch.max_in_flight` | `1` | Bounded ordered window of concurrent in-flight batches in `1..=64`; default `1` preserves single-slot behavior |
| `rotation.rotate_wait` | `5s` | Nonzero post-EOF inactivity interval |
| `rotation.on_truncate` | `fail` | `fail` durably quarantines; `read_new` accepts an explicit reported gap and continues at epoch-reset offset zero |
| `checkpoint.id` | Derived logical receiver key | Optional stable namespace name of 1 to 127 ASCII bytes; set explicitly to preserve continuity across logical-key renames |
| `checkpoint.sync_interval` | `0s` | Zero syncs every Ack transaction before release; nonzero permits rereading/reframing and, after storage/power failure, possible fail-closed recovery of a damaged unsynced WAL region |
| `checkpoint.max_sync_hold` | `0s` | Maximum intentional wait to [share a checkpoint sync](#shared-checkpoint-sync), capped by `batch.max_flush_period`. Zero disables sharing. |
| `checkpoint.compact_after_bytes` | `64MiB` | WAL-section byte threshold, excluding the immutable header/snapshot prefix; at least one maximum transaction |
| `checkpoint.compact_after_transactions` | `10000` | Nonzero transaction threshold |
| `checkpoint.retention` | `7d` | Continuous runtime-observed absence interval before eligibility; restart or incomplete evidence resets it, zero disables removal, and removal loses durable association |
| `checkpoint.ownership_timeout` | `30s` | Nonzero bounded ownership wait |
| `checkpoint.max_consecutive_failures` | `5` | Nonzero store-failure budget |
| `retry.max_attempts` | `8` | Nonzero attempts before applying the exhaustion policy, including the first; `pause` continues periodic attempts afterward |
| `retry.initial_backoff` | `100ms` | Nonzero initial retry delay |
| `retry.max_backoff` | `5s` | Retry delay ceiling |
| `on_retry_exhaustion` | `pause` | `pause`, `fail`, or `drop_and_continue`; applies to retry exhaustion, not every Nack |
| `drain_timeout` | `10s` | Nonzero delivery-drain budget; worker termination has a separate bound |
| `worker_shutdown_timeout` | `5s` | Nonzero worker cancellation/join budget from first cancellation request; provisional default, shared by all workers |

The reconciliation and EOF-reprobe defaults are reviewable initial values.
They are neither universal latency targets nor performance guarantees.

When `checkpoint.id` is omitted, derive it as:

```text
"auto-" + lowercase_hex(
  SHA-256(
    UTF-8("otel-arrow-filelog-checkpoint-id-v1\0") ||
    u32_be(len(UTF-8(pipeline_group_id))) || UTF-8(pipeline_group_id) ||
    u32_be(len(UTF-8(pipeline_id)))       || UTF-8(pipeline_id)       ||
    u32_be(len(UTF-8(node_id)))           || UTF-8(node_id)
  )
)
```

The three configured IDs are the complete input set. Renaming the pipeline group,
pipeline, or receiver node ID changes the default. A receiver component name, component
URN, deployment generation, CPU count, core ID, and runtime instance ID do not. Each
encoded input length must fit `u32`; otherwise validation fails.

The exact validated `checkpoint.id` remains the logical namespace identity used
by the namespace digest and administrative WAL fields. Its filesystem
namespace is:

```text
${engine.state_dir}/filelog/@v1/<checkpoint-id-hex>/
```

`<checkpoint-id-hex>` is the lowercase hexadecimal encoding of the exact UTF-8
bytes of `checkpoint.id`, with two ASCII hex digits per byte and no prefix or
separator inside the encoded component. For example, `AppLogs` maps to
`4170704c6f6773`, while `applogs` maps to `6170706c6f6773`. The mapping is
injective even on case-insensitive filesystems and never exposes a raw ID as a
Windows reserved name or path-normalized component. The literal `@v1`
directory is the version boundary for this namespace-layout contract.

The configured raw ID is limited to 127 bytes, so its encoded component is at
most 254 bytes and fits the common 255-byte filesystem component bound. A
filesystem with a smaller actual component bound still fails before creating
an unusable namespace.

Continuity across any logical-key rename requires an explicit ID from initial
deployment, an explicit ID equal to the current effective derived value before the
rename, or an explicit namespace migration. Startup opens only the selected ID. If it
is genuinely absent--directory and artifacts are absent--the receiver runs the
checkpoint-format first-publication state machine, emits a bounded health
event, and applies new-file admission policy. Existing artifacts without valid
`checkpoint.db` are not an empty namespace. The receiver never searches sibling
namespaces. Changing the ID therefore selects different existing state or a
genuinely new namespace and can cause replay or intentional `start_at`
exclusion.

Version 1 has no released predecessor namespace layout. The versioned
lowercase-hex path above is the first supported v1 layout. The receiver does
not search for, import, or migrate a direct-`checkpoint.id` sibling directory.

### Stable engine state root

The engine facility is configured by `engine.state_dir` and exposed as an
optional handle-backed `StateDirectory` through pipeline contexts. See
[Engine state directory](state-directory.md) for its Linux provisioning policy,
path validation, live-update invariant, and legacy-consumer adoption boundary.
Filelog namespace storage must adopt the capability in its integration task;
the engine facility alone does not provide checkpoint storage or recovery.

`${engine.state_dir}` denotes a root supplied by the engine, not a Filelog
string-expansion rule. The engine state-root configuration/API, provisioning
implementation, and platform qualification are explicit Phase 1 release
prerequisites. Filelog must not start without that integration.

For Phase 1, require an explicitly configured absolute root. There is no
Filelog-selected default, working-directory-relative fallback, or receiver-local
lookup of `OTAP_DF_STATE_DIR`. In particular, converting `.otap-state` to an
absolute path at startup does not satisfy stability across different launch
directories. The engine integration must document the public setting and any
supported engine-wide configuration-source precedence; every selected value
must meet this contract. A future automatic platform default requires separate
review of its stable resolution and provisioning rules.

The engine establishes the root once before handing it to Filelog:

1. Reject empty, unresolved, or relative root values. Resolution must not depend
   on process working directory, pipeline/core placement, or deployment
   generation. Freeze the selected root for the instance's lifetime.
2. Resolve and validate opened directory objects from a trusted ancestor.
   Reject untrusted symlink/reparse-point traversal, non-directory components,
   and replacement substitution. Path-string normalization alone is not
   validation. Preserve validated directory identity during provisioning and
   namespace access using platform-appropriate handles or equivalent checks.
3. Create missing directories with least-privilege permissions for the engine
   service identity. Validate existing directories and their access controls;
   they must prevent untrusted principals from replacing checkpoint state.
   Do not silently repair an invalid root, change existing ownership, or select
   a different root after access, storage, or validation failure.
4. Establish durable directory creation from the already durable trusted
   ancestor downward. After each component is opened or created, synchronize
   the parent directory entry, including when that component already exists
   because a previous attempt or another creator made it visible. Synchronize
   the root as required by the platform before declaring it ready. Mere
   existence after interrupted creation is not proof of durability.
5. On interrupted root creation, retry only the same configured path, revalidate
   existing components, and repeat the required syncs. Never remove existing
   checkpoint artifacts or interpret a namespace lacking valid authority as
   empty. Namespace repair remains governed by the checkpoint-format state
   machine, not root provisioning.
6. Supply the validated absolute root and its established access/identity
   context to Filelog. Root setup may perform blocking filesystem work only
   outside the pipeline's async runtime. Missing integration, unavailable
   storage, invalid permissions/objects, or failed required sync fails startup
   with an actionable state-root error before namespace publication or source
   admission. No alternate location is tried.

A platform may be enabled only after its implementation demonstrates the
required directory durability and substitution checks. An unsupported required
sync is not silently treated as success; the existing platform qualification
limitations still apply.

With the same configured root and underlying storage, restarting from a
different working directory selects the same namespace. An intentional root
change selects different existing state or a genuinely new namespace; it is
not checkpoint relocation and may cause replay or new-file `start_at`
exclusion. Filelog does not search the old root or migrate state automatically.
Administrative tools must use the same root-resolution and namespace-ownership
contract. Changing the selected root requires restart and an explicit operator
state-location decision, not an unnoticed live reload.

### Configuration variants

UTF-16 input selects an explicit byte order:

```yaml
encoding: utf-16le
on_decode_error: preserve_raw
```

Raw input keeps bytes and uses byte-newline framing:

```yaml
encoding: raw
```

Start-pattern multiline treats each matching line as the start of a new record:

```yaml
framing:
  multiline:
    regex_profile: re2-v1
    line_start_pattern: '^\d{4}-\d{2}-\d{2}T'
```

End-pattern multiline includes the matching line in the completed record:

```yaml
framing:
  multiline:
    regex_profile: re2-v1
    line_end_pattern: '^END request$'
```

An operator can explicitly accept reset after detectable truncation:

```yaml
rotation:
  on_truncate: read_new
```

### Structural and relationship validation

Validation completes before threads start or a checkpoint namespace is opened.
Arithmetic used for counts, byte sums, products, deadlines, and conversions is
checked. Overflow rejects configuration; values are never wrapped. The sole
saturation exception is the intermediate transaction-byte product in the
[capped WAL bound](#publication-compaction-cleanup-and-recovery): saturation
is permitted only before taking the minimum with the configured byte threshold.
It preserves the exact mathematical bound and does not saturate configured
values, prospective append increments, or subsequent file/recovery sums.

The following relationships are enforced:

1. `include` is present and nonempty. No include or exclude entry is empty.
2. Include plus exclude contains at most 1,024 patterns.
3. Each pattern contains at most 4,096 UTF-8 bytes.
4. Aggregate include-plus-exclude pattern text contains at most 1 MiB.
5. Include and exclude globs compile once during validation.
6. An include resolving directly to the receiver checkpoint namespace is rejected.
7. `max_recursion_depth` is in `1..=1024`.
8. `discovery.reconcile_interval` is in `100ms..=24h`.
9. `discovery.reconcile_jitter_percent` is an integer in `0..=25`.
10. `reader.eof_reprobe_interval` is in `10ms..=1h`.
11. Jitter multiplication, interval conversion, and every resulting deadline are
    representable with checked arithmetic.
12. `identity.fingerprint_bytes` is in `16..=65535`.
13. `identity.ignored_header_bytes` is at most `u32::MAX`.
14. `ignored_header_bytes + fingerprint_bytes` is representable as `u64`.
15. Exactly zero or one multiline boundary pattern is configured.
16. `re2-v1` is the only accepted regex profile.
17. A multiline pattern contains at most 4,096 bytes.
18. Counted repetition bounds do not exceed 1,000, including nested products.
    Parsed syntax-tree depth does not exceed 64.
19. The canonical forward-NFA compiler has a 10 MiB limit. Each compiled matcher
    also has a provisional 10 MiB aggregate engine-reported
    program-payload limit, including simultaneously retained forward/reverse
    programs and prefilters. Allocator and capacity allowances are separate.
20. Each lazy-DFA cache has a provisional 2 MiB capacity limit. This is not a
    total worker-memory limit; all caches and fallback scratch require aggregate
    admission under the [regex execution policy](#regex-execution-policy).
21. Text patterns compile for validated decoded UTF-8.
22. Raw patterns compile in non-Unicode byte mode.
23. Backreferences, look-around, Unicode properties, unsupported set operations,
    unsupported flags, and other non-RE2 constructs are rejected.
24. `framing.max_line_bytes` and `max_record_bytes` fit the target `usize`.
25. The minimum framing bound is one byte for raw and ASCII/fail.
26. The minimum is three bytes for ASCII with preserve_raw or replace.
27. The minimum is four bytes for UTF-8 and UTF-16 under every decode policy.
28. `framing.max_multiline_lines` is nonzero.
29. A nonzero `force_flush_period` resolves exactly to whole milliseconds, fits
    `u64` milliseconds, and is strictly less than `rotation.rotate_wait`.
30. `ignore_older_than` is zero or representable as positive `i128`
    nanoseconds.
31. `checkpoint.sync_interval` and `checkpoint.max_sync_hold` are each zero
    or resolve exactly to a positive duration representable by the runtime
    clock. Check deadline arithmetic for overflow. A positive hold requires
    `checkpoint.sync_interval: 0s` and `batch.max_in_flight > 1`.
32. `checkpoint.retention` is zero or representable as positive `u64`
    nanoseconds; retention-age subtraction and comparison use checked
    arithmetic.
33. `limits.max_tracked_files` is in `1..=u32::MAX`; pending candidates, open
    files, and read bytes per turn are nonzero.
34. `limits.max_open_files <= limits.max_tracked_files`.
35. Candidate-population and aggregate reader-count sums fit `usize`.
36. `batch.max_records` is in `1..=65535` and `batch.max_in_flight` is in
    `1..=64`.
37. `batch.max_bytes` and the simultaneous batch-and-carry-over logical bound
    `batch.max_bytes * batch.max_in_flight + maximum_record_bytes` fit `usize`
    without overflow, where `maximum_record_bytes` is the maximum logical
    record size derived by rule 48.
38. The hard distinct-file progress-delta limit is 4,096 and the maximum
    Ack/drop transaction size derived from it is representable.
39. `batch.max_flush_period`, `rotation.rotate_wait`, `retry.initial_backoff`,
    `checkpoint.ownership_timeout`, `drain_timeout`, and
    `worker_shutdown_timeout` are nonzero. Worker timeout and the total local
    drain-plus-worker-cleanup bound are representable with checked arithmetic.
40. `retry.max_attempts` is nonzero. `on_retry_exhaustion` is `pause`, `fail`,
    or `drop_and_continue`; the former proposed `on_nack` key is not an alias.
41. `retry.max_backoff >= retry.initial_backoff`.
42. `checkpoint.compact_after_bytes` is at least
    `WAL_MAX_TX_FRAME_BYTES = 16,777,256` bytes;
    `checkpoint.compact_after_transactions` and the consecutive-failure budget
    are nonzero.
43. Every UTF-8 input to the derived checkpoint-ID recipe has a length representable
    as `u32`.
44. `checkpoint.id` is nonempty after defaulting.
45. `checkpoint.id` contains only ASCII alphanumerics, `_`, `-`, and `.`.
46. Its ASCII byte length is at most 127.
47. Two lowercase hexadecimal digits per exact ID byte fit in a path component
    of at most 254 bytes under the `@v1` namespace-layout version directory.
48. The maximum logical size of any single emitted record permitted by the
    framing configuration, including its worst-case enabled attributes and
    conservative fixed record overhead, is representable and does not exceed
    `batch.max_bytes`. Framing bounds are evaluated according to the framing
    state machine; they are not added together.
49. Identity reconciliation, framer, reader, carry-over, and checkpoint recovery
    admission models are representable with checked arithmetic. Each model for
    which the conformance specification defines a provisional ceiling remains
    within that named ceiling; models without one are not compared against an
    invented limit.
50. `limits.max_partial_state_bytes` is nonzero, fits `usize`, and admits the
    implementation-derived conservative peak for one unfinished reader under
    the selected encoding and framing configuration. This includes allocation
    growth, mutable decoder/framer state, and owned source-turn remainder. Startup
    derives the slot size and slot count using the conformance resource model.
    The aggregate working-set sum
    includes this budget once, with shared buffers and batch state separately
    accounted. Overflow or an insufficient budget rejects startup.

51. `include_file_metadata` is one of `none`, `name`, `path`, or `native`.
    Rule 48 includes the maximum exported attributes for the selected mode;
    disabling export does not remove internal identity or path-storage charges.

Separately, engine topology validation rejects a filelog path that requires
Ack-gated progress across broadcast subscribers unless it provides automatic
Ack propagation, all-required-subscriber aggregation, a nonempty ready
membership, downstream lifecycle handling, and a node-level Ack requirement.
That graph-level validation is not performed by the receiver factory.

The logical size of a record is:

```text
body bytes
+ every projected attribute-key byte
+ every projected attribute-value byte
+ 128 bytes conservative fixed record overhead
```

Configuration reserves worst-case exported path encodings for the selected
`include_file_metadata` mode and policy-specific attributes. Internal path
storage remains accounted independently even when no path is exported. The same logical size function governs runtime batch admission. This is not
an Arrow allocation or wire-size measurement.

### Configuration changes and resumable state

The v1 checkpoint stores one versioned compatibility digest covering both
identity evidence and inputs that affect record boundaries or deterministic
replay. Identity compatibility and framing compatibility are separate semantic
questions, but v1 does not store independently comparable digests for them. A mismatch against
resumable state is stored framing-profile incompatibility: it fails closed for
the affected file and requires audited removal or a separately designed
versioned migration. It is never routed through
`identity.on_recovery_mismatch`, never creates a new identity automatically,
and never applies `skip_to_end` because configuration changed.

Without an explicit profile-transition mechanism, changing these values is
therefore not an ordinary live reload, even when the durable resume is `Clean`:

- fingerprint profile or evidence window;
- ignored header bytes;
- encoding;
- decode-error policy;
- multiline mode, profile, or source pattern;
- physical-line or logical-record bounds;
- oversize policy;
- multiline line limit; or
- idle flush period.

This is a conservative Phase 1 restriction, not a claim that every framing
change requires losing checkpoint continuity. For example, a new multiline
pattern could apply to subsequent records at an explicitly validated boundary.
The migration direction below is a follow-up, not an implemented v1 capability.

#### Follow-up: framing-profile transitions at clean boundaries

A separately reviewed migration design should distinguish identity compatibility
from framing compatibility and define an explicit transaction installing a new
framing profile without changing file identity or committed source progress.
It must establish all of the following before enabling such transitions:

- Identity settings remain compatible. The current combined digest alone cannot
  prove this after a mismatch; the design must define durable profile evidence
  or separately comparable versioned identity and framing profiles.
- The receiver holds exclusive namespace/source ownership, stops source reads,
  and resolves outstanding old-profile batches and deltas under their existing
  delivery policy. Delivery pause may defer a transition indefinitely; a reload
  does not bypass Ack requirements or authorize dropping unresolved work.
- The committed boundary is durable and its stored resume is `Clean`. Active
  split continuations remain fail-closed. `Clean` alone does not prove that the
  live reader has no decoder, multiline, lookahead, or source-remainder state;
  the migration must define how that volatile state is resolved or safely
  reconstructed without mixing profiles or silently losing source coverage.
- Source identity and committed-frontier evidence are revalidated. The allowed
  change set must establish that the boundary is valid under the new profile.
  In particular, `Clean` does not establish alignment for a different encoding
  or authorize restarting BOM detection at an arbitrary nonzero offset.
- An atomic transition checks the expected old profile and durable boundary,
  installs the new profile, and is synced before any new-profile reads or
  emission. It does not advance the committed offset merely to enable reload.
- Recovery has an unambiguous authoritative profile at every interruption point,
  including failure before sync, compaction, and restart with mismatched
  configuration. The design must specify rollout behavior if only some files
  have transitioned; partial migration must not silently permit mixed ownership
  or reinterpret untransitioned checkpoints.

The follow-up must specify wire-version compatibility, replay validation,
configuration behavior, and conformance vectors together. The current v1 digest
recipe and operation set remain unchanged; an existing progress or administrative
reset operation must not be repurposed to overwrite a profile. Until this design
is approved and implemented, both `Clean` and `Continuation` profile mismatches
retain the Phase 1 fail-closed behavior above.

Shrinking tracked-file, fingerprint, or WAL bounds below an existing namespace's
validated durable population fails recovery closed. The receiver does not silently
truncate durable state.

## Discovery reconciliation

### Discovery contract

- Report coverage, locator presence, policy eligibility, and identity evidence
  separately. None substitutes for another.
- A scan miss is not proof of permanent absence. Resident finalization requires
  the [confirmation policy](#late-writes-and-finalization).
- Reappearance can cancel pending disappearance only before confirmed permanent
  EOF, which precedes D17 terminal framing and the finalization WAL append.
- Required exclusions fail closed before read-open. Unverifiable evidence does
  not authorize admission or automatically revoke an existing reader.
- Observed locator presence prevents retention absence aging and
  discovery-derived confirmation; it does not defeat qualified resident unlink.
- Keep traversal, observations, handles, and delivery bounded. Resource pressure
  never authorizes discarding unresolved source progress.

The rules below define discovery behavior. Their operator costs are listed in
[Discovery policies and trade-offs](filelog-receiver.md#discovery-policies-and-trade-offs).
Implementations must satisfy these rules and the
[qualification requirements](#implementation-qualification).

### Complete and incomplete inventories

A complete pass finishes the required traversal with no coverage or policy
failure below and retains the observations needed to reconcile bounded state.
Identity and fingerprint-multiplicity evidence have their own validity; a
complete traversal does not authorize reconnection.

| Outcome | Evidence and action |
| --- | --- |
| Individual candidate lookup returns `ENOENT`, including a missing component of a followed link target | No admission; record a miss, unless a detected environment or traversal failure invalidates the context. |
| Leaf-candidate link chain fails with an ordinary resolution loop or nesting limit | Reject this candidate without eligible-name or locator-presence evidence; this alone does not invalidate unrelated coverage or prove physical absence. |
| Root missing at startup / established root unavailable | Coverage failure receiver-wide until first validation (startup), or recovery/reinitialization (established); a still-missing root remains a coverage failure after restart. |
| Subdirectory vanishes during traversal; directory open/listing fails; reopen cannot resume reliably | Coverage failure; pass cannot confirm disappearance. |
| Detected root or tracked-binding-parent identity change | Invalidate pending confirmations and absence history; follow discovery reinitialization rules. |
| Required exclusion mapping or pinned-target policy check cannot be completed | Policy failure; no dependent admission; pass cannot confirm disappearance. Preserve locator presence. |
| Policy passed and locator presence established, but read-open or fingerprint read fails | Candidate-local failure: no admission or cancellation; preserve presence and block discovery-derived disappearance confirmation for that locator. Retry without invalidating unrelated coverage. |
| Locator, size, or fingerprint observations are unstable | Pass incomplete; retain only observations whose locator stayed consistent as locator presence, without claiming identity continuity. |
| Descriptor exhaustion prevents required probing | Retry with backoff; unfinished pass cannot confirm. Never drop unresolved pinned readers to recover capacity. |
| Cancellation, depth/cycle limit, or bounded-state overflow loses required reconciliation evidence | Pass incomplete. |
| Known locator reappears during terminal finalization | Preserve presence; block competing admission until release. This lifecycle block alone does not invalidate the pass. |

A non-followed final symlink is rejected without resolving its target. Leaf-only
rejection must not skip required subtree traversal: unknown directory targets,
directory cycles, and fixed-prefix failures invalidate coverage. It does not
cover magic-link policy rejection or failed pinned-target exclusion checks.
Classify by operation and context, not errno alone. Persistent failures retain
the pass-wide rule; qualified resident unlink remains independent.

Pending overflow alone does not invalidate coverage when every retained locator
can still be accounted for. Missing fingerprint-multiplicity diagnostics do not
block unrelated finalization and must not be presented as complete counts.

An incomplete pass cannot infer removal from non-observation, evict unseen
pending evidence, or admit stale pending evidence as current. Valid positive
observations remain usable. Phase 1 never transfers progress across locators
using either complete or incomplete fingerprint populations.

### Root baselines and reinitialization

Retain bounded identity evidence for include roots and tracked-binding parents.
An absent startup root has no identity until first validation and makes the
pass incomplete receiver-wide, including for recovered records. An established
root becoming unavailable is also a coverage failure. Parent `ENOENT` is a miss
only when root availability and traversal context permit; it is not a
replacement identity.

A different directory at an established path clears pending confirmations and
absence history and blocks discovery-based negative conclusions receiver-wide.
Do not automatically adopt it, even on the same device. Resume after expected
identities return and fresh evidence is collected, or after receiver recreation.
A new instance resets runtime discovery evidence, not checkpoints or committed
progress; ownership handoff and terminal sync-failure handling still apply.
Positive reading and qualified resident unlink remain available during these
blocks. See the design document for diagnostics and operator recovery.

### Implementation qualification

The scanner must qualify pin-bound target evidence under rename, intermediate
symlink changes, unreachable targets, truncation, and exclusion-root aliases.
Alias mapping must preserve full glob semantics, including an excluded file and
an allowed sibling. A full path-result buffer must be treated as potentially
truncated, and a final-component no-follow check alone cannot qualify
intermediate-component validation. Implementations choose a syscall sequence
and demonstrate that it meets these requirements.

The resident-unlink shortcut requires qualification for the opened object's
filesystem/backend; report the tested filesystems and conditions. Root and
binding-parent checks also require mutation and mount-change tests. Do not
infer support from a platform name or a successful metadata call. Where required
evidence is unavailable, use the specified failure or ordinary lifecycle path,
not an undocumented weaker fallback.

Steady-state performance is a qualification requirement. With unchanged names
and bindings and no rotation, keep reconciliation work off the per-record read
path, reuse bounded scan storage, and avoid allocating rotation-only state.
Required identity and exclusion checks still apply. Measure latency and heap
cost against an explicitly described baseline; bounded memory alone does not
establish acceptable performance. Report fixed retained-state costs separately
from ongoing allocations and resolve material regressions before qualification.

### Compilation and path semantics

Discovery receives validated, precompiled include and exclude matchers. It does not
recompile patterns per scan or per path.

Absolute patterns are accepted without a base directory. Relative patterns
require an explicit absolute lexical base supplied by the embedding caller.
If that integration has no explicit base, it must reject relative patterns;
it must not infer a base from the process working directory or checkpoint state
root. This is a compilation input, not a new Filelog YAML setting.

On Unix, `/` is the separator. Backslash escapes glob metacharacters and is removed
when deriving a literal traversal prefix. On Windows, both platform path behavior and
the glob compiler treat backslash as a separator rather than as a glob escape.

Each include has:

- a configured lexical pattern;
- a fixed lexical traversal prefix;
- a canonicalized traversal root; and
- mappings needed to preserve operator-visible aliases.

Lexical matching determines whether the configured path matches. Opening and identity
evidence use the resolved target. Exclusion is evaluated against:

- the lexical matched path;
- the canonical resolved target; and
- the target mapped through each canonicalized exclusion root.

An alias therefore cannot bypass an exclusion merely because canonicalization changes
its prefix. Exclusion always wins over inclusion.

Derive exclusion roots using the glob compiler's escape and path-component
semantics. When an alias identifies such a root, map the relative suffix through
that root and evaluate the full exclusion pattern. Root identity alone does not
exclude its whole subtree: `*.secret` must still allow an adjacent `*.log` file.
A missing exclusion prefix is acceptable only while the full policy remains
evaluable; retain its matcher and re-evaluate mappings each pass.

The receiver unconditionally excludes its resolved checkpoint namespace. Direct
inclusion of that namespace is a configuration error. Apparent inclusion of the
engine's own output produces a bounded warning. Discovery integration must
supply evidence identifying this namespace through aliases; the narrow identity
interface is implementation work and must not widen exclusion to the whole
state root.

If required target exclusion checks cannot be completed, reject admission and
mark the pass incomplete; locator equality does not waive the failure. Neither
zero link count nor a name ending in `" (deleted)"` creates an admission exception.
An unverifiable alias alone does not authorize revoking an existing reader.

Locator presence, including an excluded, age-filtered, or unreadable
candidate, clears or withholds `absence_since` for the retained locator; it does
not by itself establish identity continuity. A temporary retention veto must
not allow absence time to accumulate through observed presence.

### Reconciliation schedule

At most one full reconciliation pass runs at a time. After a pass completes,
the discovery worker schedules the next pass from that completion time:

```text
base_ns = discovery.reconcile_interval in nanoseconds
spread_ns = floor(base_ns * discovery.reconcile_jitter_percent / 100)
next_delay_ns is selected in [base_ns - spread_ns, base_ns + spread_ns]
```

All arithmetic is checked. The selection is independently varied per pass,
need not be persisted or cryptographically random, and is exactly `base_ns`
when jitter is zero. Jitter reduces synchronized scans; it does not create a
latency guarantee. An explicit startup pass and a bounded reconciliation
request may run earlier, but neither permits overlapping traversals.

Traversal retains bounded state and checks cancellation between directory
entries, but Phase 1 does not promise a bounded full-pass duration or bounded
fairness between include roots. Large-tree and multi-root discovery latency is
measured before production qualification. Resumable time-sliced traversal is a
future optimization unless that evidence shows it is required.

### Symlinks, reparse points, hardlinks, and cycles

With `follow_symlinks: false`:

- an alias in the fixed include prefix is followed to reach the configured root;
- descendant directory symlinks or reparse points are not traversed;
- a final symlink or reparse point is not accepted as a regular-file candidate; and
- handle validation prevents a path-check/open substitution race.

With `follow_symlinks: true`:

- eligible links may be followed;
- resolved-target exclusions still apply;
- directory cycles are detected by runtime locator;
- the traversal stack and ancestor-locator population are bounded by
  `max_recursion_depth`; and
- a cycle or exhausted traversal bound makes the inventory incomplete.

Overlapping globs, hardlinks, aliases, and rename-visible paths that resolve to the same
live runtime locator produce one candidate identity. Advisory-path updates obey
the binding rules below. Equal fingerprints do not deduplicate distinct locators.

Each `Active` identity retains one distinguished path in `AdvisoryPath`, bounded
by `max_tracked_files`. It is either a live binding or superseded binding evidence:

| Event | Binding result |
| --- | --- |
| Existing path remains eligible and names the locator | Keep the live binding, even if a smaller alias appears. |
| Stable, unique path now names an uncontested candidate requiring a new identity | Retain the predecessor's path as superseded binding evidence; admit the candidate with the live binding at offset zero without waiting for a complete pass. Normal admission checks still apply. |
| Complete pass reconciles a superseded binding | Resolve its rebound, then select the predecessor's next binding without re-registering or resetting the replacement. |
| Assignment conflicts with tracked paths, or observations are unstable/non-unique | Defer conflicting binding work and preserve prior durable paths; do not create two live claims. |
| Recovery finds multiple records with the same advisory path | Only the record whose validated locator the path currently names obtains the live binding. Retain other paths as superseded binding evidence for a complete pass; an unverifiable path grants no live binding. |

The following rules apply to the table:

1. **Selection and bounds.** Choose the deterministic minimum of
   `(path_kind, complete native path bytes)` at initial selection or reselection,
   visiting aliases incrementally rather than retaining them. Reselecting the
   predecessor's binding requires a complete pass. A truncated `AdvisoryPath`
   preserves comparison through kind, complete length, digest, and suffix.
2. **Replacement context.** Carry possible-replacement context to identity
   resolution even during incomplete passes, whether the predecessor's binding
   is comparable or unavailable/incomparable. The candidate's own matching
   durable state wins. A replacement requiring a new identity starts at zero,
   never inheriting predecessor progress; unrelated first admission follows
   `start_at`. The predecessor keeps its reader and progress independently.
3. **Deferral.** An uncontested replacement is stable and unique, requires a new
   identity, and has no conflicting tracked-path assignment beyond the
   predecessor being superseded. Only real binding conflicts (including swaps
   or cycles), instability, or non-unique evidence require binding-order
   deferral; ordinary capacity, ownership, and durability checks still apply.
4. **Recovery.** Live/superseded roles are runtime-only and reconstructed from
   the existing `AdvisoryPath` and validated observations. No additional alias
   map or checkpoint field is persisted. Ordinary identity validation still
   governs resuming progress.

A complete pass orders reconciliation as follows:

1. Freeze prior distinguished paths for transition evaluation.
2. Build current path-to-locator observations incrementally.
3. Resolve all prior rebounds, including superseded binding evidence, through
   normal identity resolution.
4. Select new deterministic bindings only after those transitions are consistent.

If reselection would use another tracked identity's prior path, resolve that
identity's rebound before selecting either new binding. Conflicting, unstable,
or non-unique observations make the inventory incomplete and preserve prior
durable paths rather than assigning two live bindings to one path.

`follow_symlinks` controls symbolic-link and reparse-point traversal, not
hardlinks. A hardlink is another eligible name for the same opened file and is
deduplicated by runtime locator. Whether an untrusted principal can create a
hardlink to another readable file depends on filesystem, OS hardlink
protections, ownership, directory permissions, and collector privilege. The
receiver does not authenticate the provenance of a hardlinked source.

### Candidate evidence

Candidate probing must not block indefinitely. Pre-open path metadata may reject
an obviously ineligible entry but never establishes acceptance. Discovery opens
the candidate using the selected link policy and validates both type and identity
from that opened handle. FIFO, socket, device, directory, and every other
non-regular-file handle are rejected without entering identity resolution. A
path-check/open substitution that changes the selected target is not accepted.

On Unix, each probe uses a nonblocking, close-on-exec opening strategy.
When `follow_symlinks: false`, it also uses `O_NOFOLLOW`, `openat2` resolution
constraints, or an equivalent non-following primitive. When link following is
enabled, it resolves and opens according to that policy without
unconditionally applying `O_NOFOLLOW`. `fstat` or an equivalent handle query
must prove that the opened object is a regular file before any content read.

On Linux, pin the candidate with `O_PATH | O_CLOEXEC`, adding `O_NOFOLLOW`
only for the non-following policy. Validate type and any expected locator on
that handle before a normal read-open. This rejects devices without invoking
an ordinary device open and rejects FIFOs without registering a reader.
`O_PATH | O_NOFOLLOW` pins a final symlink itself; reject its non-regular type.

Before a read-open, query the pinned source with `fstatfs`. Reject procfs,
sysfs, debugfs, tracefs, securityfs, cgroup v1/v2, and nsfs as unsupported source
filesystems, even when their objects report regular-file type. Apply this rule
to both direct candidates and followed symlinks. Process-state and kernel-control
pseudo-files are not ordinary log files. Failure to query the filesystem rejects
the operation with the original OS error rather than bypassing the check.

Namespace handles, such as a followed `/proc/self/ns/net`, belong to nsfs even
though they are reached through procfs and report regular-file type. Reject
them on the pin before read-open; they are not log sources.

This checks the resolved source object's filesystem, not the procfs transport
used to reopen an eligible pin. Regular files on tmpfs remain eligible. The
rule is not a filesystem allowlist or path confinement: links to sensitive
regular files on otherwise eligible storage still require resolved-target
policy and least-privilege access. Network and unstable-locator filesystem
qualification remains governed by the platform requirements.

Lexical exclusion may reject a name before pinning. For excluded names met
in normal traversal, a bounded metadata lookup may supply locator presence,
not admission or reconnection. Apply the outcome table to lookup failures.
Do not search pruned excluded subtrees for aliases; presence and exclusion
handling cover inspected names only.

For remaining candidates, evaluate target policy after pin/type/filesystem
validation and before read-open or fingerprint reads. Keep the pin alive through
verification and read-open. Path evidence must be bounded, untruncated, and
associated with the pin. Preserve full patterns through root mappings.
Detected substitution, inconsistent ancestry, or unverifiable evidence fails
closed. A positively excluded object needs no read-open. The
[qualification criteria](#implementation-qualification) cover path-buffer and
intermediate-component checks.

This admission check does not prohibit continued reads from a validated resident
handle; an unverifiable alias alone is not a positive exclusion. Restrictions
on untrusted candidate resolution must preserve the trusted pinned reopen below,
without an unrestricted retry that bypasses policy. Qualification must establish
the mechanism's guarantees and the limitations listed in the design document.

Reopen only the pinned regular file through trusted Linux `/proc/self/fd`,
keeping the pin alive until the read handle is acquired and checked. Validate
regular-file type and equal locator on the read handle and capture fresh
metadata from it. A missing or inaccessible procfs reopen is a distinct
operation failure that preserves the OS error, including source read-permission
failures. Never fall back to the original pathname. All cancellation and failure
paths close both descriptors; successful conversion retains only the read handle.

Distinguish selection-locator changes from a reopened-handle mismatch so callers
can report the failing stage. Neither authorizes progress or automatic quarantine.
OS-error classification must preserve errno across ordinary I/O and pinned-reopen
failures; descriptor pressure and `EAGAIN` do not depend on which stage failed.
Keep `O_NONBLOCK` on the read-open so a conflicting write lease returns
`EWOULDBLOCK` for bounded retry instead of waiting for lease release. This does
not bound all open latency: fanotify permission responses and filesystem work
already executing in the kernel can still delay completion.

On Windows, probing uses reparse-point behavior appropriate to the selected
follow policy. `FILE_FLAG_OPEN_REPARSE_POINT` applies to the non-following path
and is not unconditional. Handle type, attributes, reparse state, volume, and
file ID are queried from the opened object; only an eligible regular file
continues.

Identity evidence is derived from the validated handle, not from pre-open path
metadata.

Candidate stability uses two bounded observations:

1. Open and observe the regular file.
2. Close the first transient probe.
3. Open and observe it again.
4. Require equal runtime locators.
5. Require the second observed size not to be smaller.
6. Require the second fingerprint evidence to extend the first.

A replacement, truncation, path-resolution change, or unstable observation makes
the pass incomplete. Content-access failure with locator presence
is candidate-local as specified in the outcome table; it never authorizes
admission or turns known presence into absence.

Discovery and reader reopens share at most two transient source-open descriptors
beyond `max_open_files`. Reserve the two-descriptor peak before starting a
conversion; concurrent workers must share this allowance rather than each owning
one. A returned discovery probe remains charged until closed; a resident handle
must transfer into a reserved resident slot. The two candidate observations are
sequential: close the first before starting the second. Never retain a probe per
candidate.

Watched directories are a source trust boundary distinct from checkpoint state.
Application-writable directories can supply adversarial names, links, churn, and
contents. Least-privilege read access, nonblocking probes, bounded traversal,
buffers, records, and deterministic failure classification limit resource
impact; they do not authenticate source content.

### Ignore-older admission filter

`ignore_older_than` is evaluated only after handle validation and identity
classification prove that a candidate is an unrelated new file. It does not
apply to recovered `Active` state, exact-locator `Quarantined` reconnection, or
a recognized move/create replacement. A `RotatedFinalized` record never
reconnects; a candidate reusing its locator is a new file and may be filtered.

The timestamp is the last-modification time obtained from the same validated
opened handle. One wall-clock observation is captured for the candidate. Both
values are converted to signed `i128` nanoseconds, and:

```text
age = max(0, observation_time - modification_time)
ignored = ignore_older_than != 0 && age > ignore_older_than
```

Arithmetic is checked. Equality is eligible. A future modification timestamp or
wall-clock rollback produces age zero and therefore does not filter. A forward
clock jump can temporarily filter an unrelated new candidate but never changes
durable state. If the platform cannot provide a valid modification timestamp,
the candidate is admitted rather than silently excluded and a bounded health
event records that the filter could not be applied.

An ignored candidate remains presence evidence in a complete reconciliation.
Filtering never proves disappearance, revokes a reader, or initiates rotation
finalization. No `file_id` or checkpoint record is created for it. A later
append that advances its handle modification time can make it eligible on a
later pass.

Modification time is source-controlled metadata, not trusted security evidence.
Enabling this filter intentionally permits an application to defer its own
unrelated file by presenting an old timestamp.

### Bounded populations

| Population | Bound |
| --- | --- |
| Traversal stack and ancestor locators | Incremental state bounded by `max_recursion_depth` |
| Current directory entry and match state | One bounded traversal unit |
| Discovery directory handles | One, independent of recursion depth |
| Candidate transition batch | At most `max_open_files` observed/updated transitions plus bounded tracked removals |
| Discovery event channel | One bounded batch |
| Pending candidates | `max_pending_candidates` |
| Candidate identity-resolution batch | At most `max_open_files` |
| Distinguished matched-path bindings | One per durable tracked identity; additional aliases visited incrementally |
| Root and binding-parent identity evidence | Bounded by configured roots plus `max_tracked_files`; no retained directory handles |
| Durable tracked identities | `max_tracked_files` |
| Resident tail handles | `max_open_files` |
| Transient source opens | Two shared by discovery and reader reopens beyond the resident-handle pool |

The scanner never materializes the full filesystem match set. It keeps generation
markers only for bounded tracked identities and retained pending candidates, while
visiting other matches incrementally.

Traversal holds at most one directory descriptor or enumeration handle at a
time, independent of `max_recursion_depth`. Before descending or yielding, it
closes the current directory and retains only bounded path, ancestor-locator,
and resumption evidence. Reopen validates the directory locator and resumes
without treating skipped or unstable enumeration as complete; inability to
resume unambiguously makes the pass incomplete. Phase 1 never retains one open
directory handle per recursion level.

### Admission and fairness

Retained pending candidates are ordered by oldest discovery time. Strict oldest-first
ordering applies only to that retained population.

When pending capacity is full, additional matches are counted and reported but are not
retained indefinitely. Periodic reconciliation makes stable overflow candidates
eligible again. A generation-varying selection keyed by runtime locator, or an
equivalent bounded mechanism, varies their admission opportunity across passes.

The receiver guarantees recurring opportunity, not a finite per-candidate or global
starvation bound for candidates whose arrival state could not be retained. Telemetry
reports pending depth, oldest retained age, overflow, overflowing passes, and time since
the last successful admission while overflow continues.

Identity resolution still receives a bounded candidate subset when
`max_tracked_files` is exhausted. A candidate may reconnect an existing durable record,
which consumes no new tracked slot. Only after identity resolution proves that a new
`file_id` is required may the candidate be deferred back to bounded pending state.

With retention disabled, tracked capacity can remain exhausted until configuration is
raised or an operator explicitly removes state. Quarantined records also consume
capacity and are not ordinary retention candidates.

### Reconciliation transitions

Each pass may produce an ordered transition stream. Incomplete passes can emit
validated Observed transitions, Updated metadata, and binding-check Excluded
transitions. They do not authorize Disappeared or the complete-pass exclusion
fallback. Uncontested replacement admission may supersede a live binding using
stable positive evidence as described above. Publishing rebounds for superseded
binding evidence and reselecting the predecessor's binding retain complete-pass
ordering.
Observed candidates preserve replacement context while that reconciliation is
deferred.

| Transition | Preconditions | Effect |
| --- | --- | --- |
| Observed | Eligible stable locator is not retained or active | Present candidate and any possible-replacement context to identity resolution |
| Updated | Retained locator remains eligible and mutable metadata changed | Refresh bounded non-binding metadata; preserve the retained binding path |
| Path rebound | A distinguished matched path changes from locator A to locator B while A remains live or eligible under another name | Preserve A independently and present B to normal identity resolution with recognized-replacement context |
| Excluded | Inspected excluded name identifies an active locator and the binding check or complete-pass fallback below authorizes revocation | Stop reads, resolve existing deltas, then revoke without changing durable progress or lifecycle |
| Disappeared | Complete pass observes no eligible name or locator presence for the retained locator | Begin pending disappearance; resident finalization requires the later conditions below |

Neither Updated nor an ordinary `update_metadata` may overwrite a retained live
or superseded `AdvisoryPath` with a newly observed alias. Path publication must
follow the binding reconciliation rules; uncontested supersession preserves the
predecessor's superseded binding evidence until complete-pass reconciliation.

The implementation-facing transition must preserve the reason distinction between
exclusion revocation and disappearance. A reasonless `Removed` event is insufficient
because confirmed exclusion requires prompt revocation while disappearance can
require descriptor-dependent late-write capture and rotation finalization.

Transition order for one locator is preserved; stale removal cannot overtake a
later observation. Before confirmed permanent EOF, an eligible, validated
observation ordered after the initial miss cancels pending disappearance when
its locator matches the still-held validated resident handle. Fingerprint-only
matching is insufficient; cancellation does not bypass truncation or unresolved
source-delta handling. Locator presence without eligible validation still blocks
discovery-derived confirmation for that locator. After permanent EOF, preserve
presence but block competing admission until ownership is released. After
finalization, a later observation follows new-identity rules; descriptor-free
containment instead permits normal validated reconnection of the retained
`Active` record.

A lexical exclusion rejects that name, not every alias of its locator.
Resolved-target exclusions still take precedence when evaluating each candidate.
When an inspected excluded name identifies an active locator, check its
distinguished binding under the selected link policy:

- A currently validated eligible binding or another currently validated
  eligible name keeps the reader eligible; an earlier-pass sighting alone
  does not establish current eligibility.
- Positive evidence that the binding is no longer eligible, with no other known
  currently validated eligible name, authorizes exclusion handling without a
  complete pass. Examples are a stable lookup identifying a different locator,
  or `ENOENT` with the binding parent available and unchanged and no detected
  environment failure. Other lookup failures or unstable results are not
  positive evidence.
- A truncated, inaccessible, or unstable binding does not establish ineligibility.
  Fall back to a complete pass establishing no other validated eligible name;
  until then reading continues, potentially indefinitely during a stall.

Before permanent EOF, an authorized Excluded transition replaces pending
disappearance without D17. After the cutoff, it preserves locator presence but
cannot undo finalization. The data-loss and delayed-revocation trade-offs are
listed in the [design document](filelog-receiver.md#discovery-policies-and-trade-offs).

Exclusion is not disappearance or rotation. After the
[unresolved-delta invariant](#universal-unresolved-delta-ordering) is satisfied,
the receiver closes the descriptor and releases the runtime lease, but the
checkpoint record remains `Active` with identical epoch, offset, guard, framing state,
identity evidence, and lifecycle. If the same exact locator becomes included
again, it reconnects that state after ordinary validation; `start_at` does not
apply. Exclusion alone never writes `RotatedFinalized` or removes state.

An excluded file observed through an inspected name remains locator presence
for retention. Its `Active` record is not an ordinary retention
candidate, so re-inclusion reconnects existing progress rather than applying
`start_at`. Such excluded records continue consuming `max_tracked_files`.
Removing one requires explicit audited administration with documented
replay/skip consequences. This protection requires observed locator presence;
it does not promise detection of names inside pruned excluded subtrees.

Cancellation is checked between bounded directory entries, path resolutions, evidence
observations, and channel handoff waits. A filesystem operation already blocked in the
kernel may not be interruptible. The async lifecycle never synchronously waits forever
for the discovery thread to join. Failure to terminate within the teardown
deadline follows the [process-fatal join-timeout contract](#worker-termination-and-process-fatal-join-timeout).

## Identity and local ownership

### Evidence roles

| Value | Role | Explicit non-role |
| --- | --- | --- |
| `file_id` | Opaque durable checkpoint key and future partition input | Not derived from path, locator, fingerprint, CPU, or generation |
| Runtime locator | Open-reader key, discovery dedup key, and runtime-lease key | Not permanent identity |
| Fingerprint | Validation evidence for one exact-locator recovery and ambiguity diagnostics | Not identity or continuity proof across locators |
| Advisory path | Bounded diagnostics, distinguished matched-path binding, and recovery context | Not file identity or authority to transfer progress |
| File epoch | Guards progress against stream reset | Not distributed fencing |

`file_id` is created from operating-system randomness, checked against the loaded
table, and durably registered before reading. It never changes because a path changes
or a fingerprint grows; a different runtime locator requires a different `file_id`.

Advisory paths retain a bounded native representation. Unix uses native bytes;
Windows uses explicit UTF-16LE code-unit bytes. When the complete native path
exceeds the bound, the checkpoint stores the defined suffix, full-length
evidence, and a digest rather than claiming reversibility. The
checkpoint-format specification owns the exact durable encoding.

### Lifecycle eligibility during matching

Only records eligible under this table participate in candidate matching:

| Durable lifecycle | Candidate eligibility |
| --- | --- |
| `Active` | May reconnect only through the same exact runtime locator after fingerprint-prefix, committed-frontier guard, size, offset, and framing-profile validation |
| `Quarantined` | May reconnect only through the exact immutable quarantine locator and remains `Quarantined`; no progress or quarantine transfers to a replacement |
| `RotatedFinalized` | Never eligible for a live candidate; locator or inode reuse creates a new logical identity |

In later sections, "eligible durable record" means exactly an `Active` record
eligible under this table. Quarantined matching is governed only by the
separate exact-locator reconnection rule, and `RotatedFinalized` records are
retention evidence rather than recovery candidates.

### Matching hierarchy

Identity resolution uses this order:

1. A live in-process runtime lease wins and prevents a second reader.
2. An exact locator matching a `Quarantined` record follows
   [Quarantine reconnection](#quarantine-reconnection) and never reaches
   ordinary recovery.
3. An exact locator matching an `Active` record first checks stored
   framing-profile compatibility. Incompatibility blocks that file as described
   below; it never creates another identity.
4. A framing-compatible exact-locator `Active` record reconnects only when its
   fingerprint prefix and committed-frontier guard validate and
   `committed_offset <= current_size`.
5. Any changed locator, including one with byte-identical fingerprint evidence,
   is a new file and receives a new `file_id`. If fingerprint or path evidence
   associates it with an old durable record but cannot prove exact-locator
   continuity, `identity.on_recovery_mismatch` selects the new identity's
   initial anchor. A recognized move/create replacement instead uses offset
   zero.
6. Exact-locator identity-evidence mismatch follows
   `identity.on_recovery_mismatch` without inheriting uncertain progress.

Phase 1 performs no fingerprint-only recovery. Fingerprints can validate the
same locator, detect ambiguity or likely reuse, and grow as evidence under an
already reconnected `file_id`; they never transfer `file_id`, committed offset,
epoch, or framing state across changed locators.

Two live locators with equal fingerprints are distinct files and receive distinct
logical identities. Cross-device or cross-volume copy/unlink is a new file. Fingerprint
equality never merges independent live streams.

Fingerprint evidence for a growing file may extend under the same `file_id`. An update
replaces only matching evidence. It never rekeys progress or changes lifecycle state.

### Committed-frontier continuity guard

Every durable record stores the checkpoint-format-defined guard for its
`committed_offset`. For a nonzero offset, the guard covers the final
`min(committed_offset, COMMITTED_FRONTIER_GUARD_WINDOW_BYTES)` raw source bytes
immediately preceding that offset. Offset zero uses the format-defined empty
guard. Registration at `start_at: end` reads the required preceding window from
the same validated handle before persisting the initial anchor.

Each progress transaction updates offset, committed-frontier guard, and framing
resume atomically. The runtime derives the guard from source bytes already owned
by the reader; it does not reread mutable path content after Ack. A zero-delta
update preserves both the existing guard and framing resume bit-for-bit.
Zero-delta finalization therefore requires the stored resume to already be
`Clean`. Reset-to-beginning and truncate reset install the empty guard;
reset-to-end supplies the validated current-EOF guard.

Registration, reopen, and recovery retain the validated trailing window as the
seed of one rolling 64-byte raw-source window. Each later source read updates
that bounded window before the associated delta can become emit-ready. This
allows an advance shorter than 64 bytes to combine newly read bytes with the
required pre-resume bytes without rereading mutable path content after Ack.

Recovery must validate the guard from the reopened handle before resuming at the
saved offset. Apply these rules:

| Read result | Required handling |
| --- | --- |
| Complete window with a different digest | Apply `identity.on_recovery_mismatch`; do not inherit the old progress. |
| EOF before the required window is complete | Apply `identity.on_recovery_mismatch`; do not inherit the old progress. |
| Successful partial read | Continue the bounded read until the window is complete, EOF is reached, a read error occurs, or cancellation is requested. |

An I/O error while reading the prefix or frontier window is not mismatch
evidence. Preserve the entire saved record, including file ID, epoch, offset,
prefix and frontier guard, and return the original source error. Regardless of
`identity.on_recovery_mismatch`, do not reset, supersede or quarantine the record
solely because of that error. Repeated errors do not change this rule.

Retry or termination must follow [Failure containment](#failure-containment).
Do not assume every source error is temporary. Environmental retries require
bounded backoff and rate-limited health reporting, including for persistent
unreadability. Keep the record's tracked slot. Do not resume from its saved
offset or advance its progress until continuity validates.

Retry `Interrupted` only within a finite per-operation budget, checking
cancellation between attempts. On exhaustion, return the source error for the
same failure handling. Cancellation preserves saved state and does not permit
admission. Failed checkpoint file or directory syncs remain terminal.

The guard materially reduces same-locator reuse and in-place replacement
ambiguity but cannot distinguish a replacement that reproduces the checked
locator, prefix, size bound, and frontier window while
changing unchecked bytes between the sampled regions. Phase 1 states that residual
ambiguity rather than claiming that native locators or hashes are permanent
identity.

For an empty file at offset zero, both prefix evidence and the frontier window
are empty, so recovery initially reduces to exact-locator equality. This cannot
skip source bytes because committed progress is zero. After content is Acked,
the atomic frontier guard supplies nonempty continuity evidence.

### Ambiguity and mismatch

The following conditions never inherit an old offset:

- the candidate has a changed runtime locator, even with an equal full
  fingerprint;
- an exact-locator fingerprint prefix fails;
- an exact-locator committed-frontier digest differs, or EOF prevents reading
  its complete required window;
- committed progress exceeds current size;
- exact-locator identity evidence changed while it was observed; or
- a native locator appears reused after a `RotatedFinalized` record.

For a changed locator associated with old durable evidence, or an exact-locator
identity-evidence mismatch, the candidate becomes a new logical identity and
applies `identity.on_recovery_mismatch`:

| Policy | Initial durable progress |
| --- | --- |
| `beginning` | Offset zero, clean resume |
| `skip_to_end` | Current EOF from the validated handle, clean resume; explicit intentional loss |
| `fail` | Durable quarantine pending operator action |

The receiver records an identity-reset signal. It does not silently guess.
The default `beginning` policy intentionally prefers possible duplicate
ingestion to skipping copied or replaced bytes. A changed locator with no
durable association is an unrelated new file and uses `start_at`.

For an exact-locator evidence mismatch, after satisfying the
[unresolved-delta invariant](#universal-unresolved-delta-ordering), one atomic
checkpoint transaction removes the superseded `Active` record and registers
the new `file_id` at the selected anchor. Under `fail`, that transaction
registers the replacement at offset zero and quarantines it before any read.
The store never leaves two live-matchable records (`Active` or `Quarantined`)
claiming the same exact locator. `RotatedFinalized` history is exempt so a new
identity can legitimately reuse the native locator.
For a changed-locator copy or ambiguity, the old record is not removed because
its original locator may still exist independently; only the new candidate is
registered.

Stored framing-profile incompatibility is not an identity mismatch. A
recognized record whose stored profile version or digest is incompatible with
the selected configuration fails closed for that file. It remains blocked
without changing `file_id`, epoch, offset, or framing state and requires either
audited administrative removal followed by registration or a separately
designed versioned migration. It never automatically creates a new identity or
applies `skip_to_end` merely because framing configuration changed. Namespace
corruption remains receiver-wide rather than a per-file profile failure.

### `start_at` and durable state

`start_at` applies only to first admission of an unrelated file with no
recoverable durable relationship. It does not apply to exact-locator recovery
or to a replacement recognized as part of move/create rotation.

For `beginning`, registration stores offset zero, the empty
committed-frontier guard, and clean framing state.

For `end`, the receiver obtains EOF and the required preceding guard window from
the validated opened handle and durably stores that offset and guard as the
initial anchor. Bytes before the anchor are intentionally excluded
and need no downstream Ack. Bytes appended after the anchor use normal Ack-gated
progress. Because discovery is periodic, bytes written before the file's first
successful observation are also before this anchor. This is the intentional
initial-exclusion window selected by `start_at: end`, not accidental data loss.
It is the initial default because a newly configured tailer otherwise replays
an unbounded and operationally surprising historical backlog; operators that
require existing bytes select `beginning`.

Recovered durable state always wins over `start_at`.

A move/create replacement recognized while the prior locator remains in
rotation handling follows its own exact-locator durable state when one exists.
Only a replacement requiring a new identity is registered at offset zero with
clean framing, regardless of `start_at`. Bytes written between replacement
creation and first reconciliation are therefore included for that new identity.
Skipping bytes already present in every new rotation replacement would require
a separately named explicit-loss policy; Phase 1 defines none.

### Quarantine reconnection

A quarantined record reconnects only through equality with its immutable exact
quarantine locator. It remains quarantined; later fingerprint or size changes
are bounded diagnostics and general recovery-mismatch policy does not release,
replace, or transfer it.

A different locator at the same path never inherits the old quarantine. It is evaluated
as a new candidate.

Quarantine evidence is immutable:

- lifecycle state does not change through ordinary metadata updates;
- the recorded quarantine locator does not change;
- reason, observed size, quarantine epoch, and quarantine time do not change; and
- only bounded last-seen and advisory-path metadata may be refreshed.

Configuration reload never releases quarantine.

### Namespace ownership and runtime leases

The receiver acquires an exclusive advisory lock for the stable checkpoint namespace
before loading or mutating it. Acquisition retries are bounded by
`checkpoint.ownership_timeout`. Timeout is terminal.

One process-local runtime lease exists for each active locator. A lease:

- is acquired before a logical reader starts;
- is bounded by configured tracked populations;
- contains no telemetry payload or durable progress;
- survives temporary descriptor closure and reopen;
- is released on finalization, exclusion revocation, descriptor-free
  disappearance containment, normal drain, receiver failure, or panic
  unwinding; and
- fails closed on registry poisoning, corruption, or inconsistent release.

Lease-map critical sections contain only bounded map operations. No filesystem I/O,
sleep, retry, or channel wait occurs while the registry lock is held. Async pipeline
tasks do not block on that lock.

If another filelog node already owns the exact locator, the requesting node
does not start a second reader and emits a bounded, rate-limited, high-severity
`filelog.local_locator_conflict` health event with the two logical node
identities and bounded locator/path evidence. Static overlapping-glob detection
is not required: globs can overlap without resolving to the same file, and
aliases or replacement can create runtime conflicts that static text cannot
prove.

The namespace lock serializes checkpoint writers that open the same effective
checkpoint namespace, including independent filelog nodes in one engine process and
separate local processes sharing the same state directory. Its lock mechanism must
conflict across both independently opened in-process store instances and processes.
Process-local runtime leases separately prevent two filelog nodes in one engine process
from reading the same exact locator. Neither mechanism provides distributed fencing.
Independent state directories and unreliable network-filesystem advisory locks are
outside the Phase 1 ownership guarantee.

## Reader scheduling and descriptor resources

### Logical reader table

Admission creates a logical reader after identity resolution, lease acquisition, and
durable registration or recovery. The logical reader may exist without a resident file
handle.

`max_tracked_files` bounds logical identity state. `max_open_files` independently bounds
resident tail handles. Discovery and reader reopens share the separately bounded
transient source-open allowance.

The receiver-local descriptor budget is:

```text
filelog_fd_budget =
  limits.max_open_files
  + 1 discovery traversal directory
  + 2 transient source-open descriptors (shared by discovery and reader reopens)
  + 8 checkpoint/namespace descriptors
```

The checkpoint allowance covers the namespace directory and lock, active
`checkpoint.db` and a bounded temporary publication descriptor; the
store must close intermediate handles before exceeding it. Startup rejects a
receiver-local budget above the process soft `RLIMIT_NOFILE` or platform
equivalent and emits a warning when it consumes more than 80 percent of that
limit. This is not an aggregate process admission claim: other nodes,
libraries, and concurrent startup can consume the remaining descriptors.

At runtime, `EMFILE` and `ENFILE` pause new opens and admissions, retain logical
state, and use the bounded environmental backoff defined under
[Failure containment](#failure-containment). They never directly quarantine an
identity.

### Source turns

Ready logical readers are scheduled round-robin. One source turn:

- selects one reader;
- owns the one shared source-turn buffer;
- performs at most one outstanding source read;
- reads at most `max_read_bytes_per_turn` original source bytes;
- returns the shared allocation to the scheduler; and
- yields to control, batch, lifecycle, or another reader decision.

The bound counts source bytes, not decoded UTF-8 size. A hot file cannot consume an
unbounded turn. Round-robin provides recurring turns among ready admitted readers, but
it does not remove receiver-wide Ack head-of-line blocking. Within the admitted
partial-state budget, descriptor turnover alone cannot repeatedly erase progress
toward an available framing-eligible record. This applies to every framing
policy, including records that need multiple turns before their first split
fragment. It assumes successful source I/O and downstream/checkpoint progress;
it does not promise a boundary from a writer that never supplies one with idle
flush disabled. Readers without a partial-state reservation wait for admission
as specified below; the progress guarantee applies to admitted readers, not to
all tracked files under sustained capacity saturation.

### EOF scheduling

A temporary EOF reader is moved to an EOF deadline set. It is re-probed at
`reader.eof_reprobe_interval` unless an earlier framing, rotation, batch, retry,
checkpoint, or lifecycle deadline applies. The reprobe reads only that reader's
validated handle; it does not run discovery or traverse a directory. EOF readers
are not continuously requeued and cannot spin.

The configured interval must be representable when added to the scheduling clock.
Deadline overflow is a configuration or terminal scheduling error; it is never wrapped.

### Descriptor eviction

When a ready logical reader needs a descriptor and all resident slots are occupied, the
least-recently-served eligible resident reader is selected.

Eviction is a handshake:

1. Stop scheduling the victim.
2. Ensure it owns no outstanding read turn.
3. Require that the victim owns no unresolved delta in the open batch, any
   retained batch in the in-flight window, or the carry-over record. If every
   potential victim owns such a delta, seal the open batch and pause further
   reads until retained batches resolve enough to clear an eligible victim.
4. Preserve the reader's bounded unfinished state and provisional source frontier
   under its existing partial-state reservation.
5. Close the descriptor without resetting decoding, framing, idle-flush evidence,
   or the provisional frontier.
6. Keep its runtime lease and logical scheduling state.
7. Make the descriptor slot available.

A partial record alone never pins a descriptor. An EOF reader with an unfinished
record remains an eviction candidate, including when idle flush is disabled.
The separate pinned-rotation and unresolved-delta protections still apply.

### Retained partial state and reopen

Each logical reader owns its unfinished state independently of its descriptor.
The state is volatile and includes only what bounded continuation requires:

- exact retained raw bytes and decoded text required by the selected policy;
- decoder partial units and BOM state, physical-line/multiline state, pending
  separators and lookahead, and any unread remainder of the shared source turn;
- provisional source positions and body/frame ranges, split/scan mode and
  counters, and the bounded prefix retained during oversize truncate;
- the rolling 64-byte raw-source window at the provisional read frontier and
  its digest, plus continuity evidence needed at the applied frontier; and
- EOF, last-activity, and idle-flush scheduling evidence.

Discarded truncate-tail bytes are not retained. The reader retains the bounded
prefix, decoder state, scan position, counters, and rolling continuity window.
Under decode `fail`, scanning still checks the complete discarded range before
making that record emit-ready. A descriptor close neither authorizes progress
nor changes this precedence. Mutable source-turn bytes needed after yielding
must be transferred into charged reader-owned storage before the shared buffer
is reused. Batch and carry-over ownership must not alias mutable partial state.

Reopen validates the opened regular file, exact locator, fingerprint, and latest
applied committed-frontier guard. Before combining retained state with any new
bytes, it also requires current size to cover the provisional read frontier and
validates the retained trailing window at that frontier using the existing
frontier-guard digest recipe. It then seeks to that provisional frontier,
processes any already-owned input remainder in source order, and continues
without rereading the partial record. Ordinary close/reopen never resets its
activity clock or treats reconstruction as newly appended source activity.

Observed same-stream shrink or replacement evidence follows the existing
`rotation.on_truncate` transition after resolving earlier deltas. A changed
locator is handled through normal identity resolution and never receives the
old reader's partial state. Evidence-read/open failures without deterministic
change follow environmental retry, preserve charged state, and never authorize
mixing unvalidated input or advancing progress. As with ordinary recovery,
matching sampled prefix/frontier evidence cannot detect every rewrite of
unchecked bytes; this is not whole-file authentication or writer fencing.

An idle deadline on a nonresident reader requests descriptor service; before
flushing it must revalidate and reprobe the source. Newly observed bytes cancel
the old deadline under the ordinary idle-flush rule. Failure to obtain or
validate a handle cannot manufacture EOF or an eligible timeout record.

This state does not enter the checkpoint format. Process restart still loads
the authoritative snapshot and complete valid WAL prefix, validates source
identity, and reconstructs from recovered committed progress and surviving
source bytes. No provisional frontier authorizes a restart seek.

### Partial-state admission and exhaustion

`max_tracked_files` bounds durable identity/history, `max_open_files` bounds
resident descriptors, and `max_partial_state_bytes` bounds the aggregate
charged unfinished state of resident and nonresident readers. They are distinct
resources. The partial-state budget is reserved in the aggregate admission
model, but payload allocations may be lazy.

Before a reader starts source decoding or framing, including consuming a new
source turn, it obtains one worst-case partial-state slot. Slot size is the
implementation-derived conservative peak under the configured encoding and
framing rules, including allocation growth, decoder/framer state, continuity
windows, and an owned remainder of the shared source-turn buffer. Startup rule
50 requires the budget to admit at least one slot. Slot reservations are capacity
commitments; their payload allocations may be lazy. Actual charged allocations
must remain within the holder's reserved slot, including old and new buffers
coexisting during replacement. An admitted reader never needs to compete for
additional partial-state capacity to finish its current framing work.

A reader without a slot is parked before reading source content. Parking alone
does not close an already resident descriptor. It remains an ordinary eviction
candidate under descriptor pressure unless existing unresolved-delta or rotation
protections prohibit eviction. Parking does not acquire an extra descriptor
solely to wait for partial-state capacity. The worker keeps
servicing admitted readers, eligible idle flushes, already completed batches,
Ack/checkpoint work, control, and cleanup, subject to their existing bounds and
process-pressure rules. A file cannot bypass admission merely because it might
contain a complete record: that cannot generally be established before reading
and framing it.

A slot remains owned across source turns, descriptor closure, EOF waits, and
Ack waits while any decoding, framing, lookahead, or source remainder needs it.
Completing a split fragment does not by itself release the slot. To amortize
read-ahead replay and revalidation, a holder receives a source-byte service
allowance of `max_read_bytes_per_turn` per slot admission, not merely one record.
Count original source-frame bytes assigned to completed logical records while
holding the slot, saturating the counter at that allowance. Speculative read-ahead,
evidence probes, and repeated reads of the same completed contribution do not
count. Batch sealing or an Ack wait does not reset the counter.

When eligible waiters exist and the allowance has been reached, yield at the
first completed logical-record boundary that permits a clean decoder/framer
resume, after preserving completed output in separately admitted batch/carry-over
storage. Before reaching the allowance, the holder may process multiple complete
records across bounded turns. After reaching it, the holder must not start another
logical record merely to consume the rest of the source-turn buffer. A record
spanning the allowance completes under the ordinary framing rules; the allowance
never forces a boundary or bypasses an unfinished-record restriction. Ordinary
per-turn I/O and control responsiveness limits remain unchanged. An EOF probe
with no unfinished state must release its slot without waiting to fill the
allowance. Any retained empty buffer capacity must first be released under the
accounting rules below; it is not a reason to retain an idle slot indefinitely.

At this boundary it may discard only speculative read-ahead belonging to later
work and reset its volatile read cursor to the completed record's frame end.
This is not a rollback of applied/durable progress or of the completed batch.
No unfinished current record, emitted fragment, unresolved delta, or pending
failure disposition may be discarded under this rule. Decoder lookahead and a
multiline start-pattern lookahead line may establish the boundary while belonging
to the next record: they are replayable only when they have not been emitted,
assigned progress, or accumulated into another logical record. A decoded error
already requiring ordered handling remains pending under the existing failure
contract; yielding must not erase it.

The yield records the exact same-epoch source boundary and bounded continuation
facts needed to resume the configured decoder, including byte-order/alignment
and whether initial BOM handling has completed. These facts and the validated
boundary guard are charged to the bounded reader table; they do not retain a
partial-record payload outside the slot. No nonzero boundary restarts BOM
recognition. If the boundary cannot be represented by this bounded clean-resume
state, it is not a valid yield point. Implementation qualification must establish
such yield points for every supported completed-record path, including multiline
lookahead, rather than silently keeping slots until EOF.

Before rereading discarded read-ahead, revalidate source identity, epoch, size,
and continuity evidence at the saved boundary using the existing reopen rules,
even if the descriptor stayed resident. Residency alone does not establish
continuity: the file may have been rewritten or truncated while parked. Do not
skip evidence validation merely because no change was previously observed.
Observed change follows the existing
identity/truncation transition after earlier deltas resolve; failed validation
never mixes streams. A pinned source that cannot be revalidated cannot use this
optimization to discard its only retained copy. This limited replay depends on
surviving source bytes, like descriptor eviction; it is not a new durable buffer.

After release of the payload allocations, the reader releases its slot and
rejoins admission behind existing eligible waiters. Without waiters it may keep
the reservation across clean boundaries, but must reconsider on each subsequent
completed record. With waiters, continuously backlogged, normally terminated
records must yield after the bounded service allowance and a valid boundary,
without needing to reach EOF. Reset the service counter only on a new slot
admission. The conservative slot count
still limits simultaneous holders even for short records.
An EOF probe that leaves no unfinished state also releases its slot. Retained
empty buffer capacity must be freed or remain charged; resetting a length does
not release capacity. Confirmed removal and terminal cleanup release a slot
only after its owned allocations are actually released or accounted elsewhere.
A detached or kernel-blocked worker is not proof of memory release.

Admission uses a bounded FIFO of eligible waiting readers, with at most one
entry per logical reader. A reader releasing a slot cannot bypass existing
eligible waiters. Readers with no current source-service eligibility are parked
outside that queue until their ordinary reprobe or lifecycle event makes them
eligible. Capacity changes wake admission; lack of capacity does not cause a
busy retry loop. Fairness applies when slots become available, subject to
successful source I/O and existing descriptor, downstream, and process limits.

Ordinary slot exhaustion is observable backpressure, not receiver-terminal
failure. It never discards unfinished state, rewinds applied progress, invents a
framing boundary, quarantines a valid file, or invokes `on_retry_exhaustion` as a memory-loss
policy. If all slots hold unterminated records with idle flush disabled, waiting
readers may remain parked indefinitely, including files containing complete
records. Reserved holders can also wait on environmental or downstream failures,
unresolved split continuations, or a boundary that cannot yet be safely replayed.
Capacity waiting increases exposure to source rotation/removal before collection.
A parked resident handle helps only while retained; descriptor eviction or lack
of an initial handle can still make unread bytes unrecoverable after unlink.
Protected rotated handles retain their normal protection, and admission remains
FIFO rather than granting an unbounded priority class to rotated sources.
No guarantee of progress for every tracked file is made under these conditions.
Report reserved and used bytes, admitted readers, and capacity waiters through
bounded telemetry. Capacity saturation and recovery produce bounded health
events; they do not restart the receiver. Existing terminal I/O or delivery
policies remain unchanged.

Exceeding a holder's conservative reservation or violating accounting is a
receiver-terminal `partial_state_accounting_failure`, detected before any
out-of-budget allocation. Forced cleanup preserves the existing rules for
unacknowledged progress and pending batch/carry-over reporting. Transfers
between owners must be pre-admitted by the destination and preserve accounting;
shared allocations count once, independent copies count separately, and a
source reservation cannot be released while its allocations remain unaccounted.

The 256 MiB initial default is provisional and is not shared among receiver
instances. Deployment sizing leaves room for each instance's other state,
downstream retention, thread/runtime overhead, and process-memory headroom.
The sum of local caps is not a safe RSS target. Qualification reports the derived
slot size and resulting concurrency, including the cost of conservative unused
reservations. Increasing the budget, reducing framing bounds, or narrowing the
source workload may be necessary. Enabling idle flush is an explicit framing
choice, not an automatic response to saturation. Restart alone does not ensure
capacity becomes available under the same workload.

### Composition with engine memory controls

This local capacity bound follows the distinction in
[Memory Resource Management](memory-resource-management.md#local-capacity-and-durable-buffering).
It is a source-buffer safety limit, not an engine-wide retained-work quota,
allocator measurement, or RSS guarantee. It applies at every process pressure
level and is not disabled by memory-limiter observe-only mode. Its reservations
are worker-local bookkeeping, not the proposed engine `MemoryTicket` API.

The existing [process memory limiter](memory-limiter-phase1.md) remains the
outer guardrail. The async receiver initializes its admission view from the
engine snapshot, handles `MemoryPressureChanged`, ignores stale generations,
and delivers the latest state to both workers through bounded, coalesced
control independent of ordinary work-channel capacity. Under enforced `Hard`
pressure, workers pause new candidate admission and source-read turns between
bounded operations. They do not sample RSS or query allocator statistics on
read paths. Already-running kernel calls retain the documented cancellation
limitation.

Ack/Nack handling, admitted batch delivery, checkpoint completion, control,
telemetry, and cleanup remain serviceable while source intake is paused, within
all existing bounds. Already-owned data may complete without admitting new
source bytes; pressure never fabricates Ack, drops a partial record, or enables
an allocation beyond its local capacity. On engine pressure recovery, scheduling
resumes with the retained state. A pause can persist when live retained data
keeps the process above its recovery threshold; this is observable process
backpressure, not proof of local capacity exhaustion. Source/EOF deadlines
blocked by pressure are parked until recovery rather than repeatedly scheduling
expired timers; control and completion deadlines remain active. `Soft` alone and
observe-only pressure do not invoke this pause or terminal failure.

[RFC 0002](../rfcs/0002-pressure-aware-rate-throttling.md) limits ingress rate,
not retained bytes. A Filelog-specific rate unit, admission point, and binding
require separate integration; this proposal does not silently reinterpret an
OTLP request-byte policy as a Filelog memory budget. Until that integration is
defined, unsupported Filelog rate-policy bindings must be rejected.

The [observe-only retained-work proposal](../rfcs/0000-observe-only-retained-work-accounting.md)
can later attribute partial-reader, batch, and carry-over retention at their
actual ownership sites. Its logical ticket estimates and allocator-origin
telemetry are diagnostic, not inputs to this capacity decision. Allocation on
the dedicated worker must not be assumed to appear in pipeline-thread heap
metrics. Local capacity telemetry reports its declared conservative charge,
separately from logical retained-work and process-memory measurements.

### Removal and pinned descriptors

A disappeared reader whose descriptor is resident keeps that handle pinned while
rotation finalization is possible. It is not an eviction victim. On POSIX this permits
reading an unlinked inode. On Windows it permits compatible rename/delete-pending
continuity.

If the descriptor was evicted before the path disappeared, the receiver cannot
portably reopen that unlinked or delete-pending identity by path. A complete
reconciliation that observes no eligible name or locator presence therefore contains the logical
reader after the
[unresolved-delta invariant](#universal-unresolved-delta-ordering) is
satisfied:

1. Report a high-severity late-write capture limitation.
2. Remove the logical reader, discard its volatile decoding and framing state,
   and release its runtime lease.
3. Remove any rotation-finalization wait or drain state for that reader.
4. Leave the durable record `Active` and byte-for-byte unchanged. Do not
   advance its progress, quarantine it, or write `RotatedFinalized`.
5. Start ordinary runtime absence evidence from that complete reconciliation.

The detached durable record has no logical-reader, descriptor, lease, or
rotation-finalization veto. It may become eligible for ordinary retention, or
reconnect its existing progress after full identity and frontier validation if
the exact locator becomes observable again. `start_at` does not apply on
reconnection. A transient open or evidence-read failure does not prove
disappearance and instead follows bounded environmental retry.

When `checkpoint.retention` is zero, the detached record remains in the
checkpoint and continues consuming one `max_tracked_files` slot until it
reconnects or audited administration removes it. Containment releases runtime
resources; it does not implicitly expire durable state.

Unlike descriptor eviction, confirmed descriptor-free disappearance discards
the volatile partial state and releases its reservation after the existing
unresolved-delta conditions hold. Temporary reopen failure is not this path.

This containment admits that late writes may have been missed; it does not
claim a lossless EOF or authorize source progress. Phase 1 has no implicit
deadline-based loss policy for this case.

Pinned removed handles consume `max_open_files` slots. Waiting present readers cannot
evict them, and they remain subject to bounded scheduling and finalization deadlines.

### Batch sealing and carry-over

The scheduler preflights every bound it can know before reading:

- a worst-case partial-state slot is already reserved for the reader; otherwise
  park it under the partial-state admission rules;

- a full record-count or expired first-record deadline seals the open batch
  before another source turn;
- a file not yet represented in an open batch with 4,096 distinct deltas does
  not read or resume buffered framing until that batch seals, window capacity
  permits a new open batch, and unresolved constraints clear; and
- a known minimum projected record that cannot fit the remaining byte budget
  causes sealing before the read.

The final projected size of a variable record may be known only after framing.
If one fully framed record cannot enter the current nonempty batch because of
byte, count, deadline, or defensive distinct-delta admission, it becomes the
single receiver-wide carry-over record. It is never discarded and reconstructed
from mutable source bytes.

The carry-over owns:

- the exact body representation;
- every projected attribute and bounded metadata value;
- exact body and frame source ranges;
- `file_id` and file epoch;
- the complete post-frame decoder/framer resume state; and
- the required progress delta with its expected/resulting offsets and resulting
  committed-frontier guard.

Its logical projected size is at most `batch.max_bytes`, and its body and
metadata obey the ordinary record bounds, so it always fits an empty next
batch. A second carry-over cannot be created: source reading stops when the
first is retained.

The current open batch seals and joins the tail of the retained in-flight
window. Unfinished state after its last included delta remains charged and
owned by its logical reader, including provisional positions and rolling guard
bytes; it is not discarded on sealing or Ack release. The carry-over and its
post-frame state remain separately owned. Applying progress updates the applied
frontier without rewinding a validated provisional frontier or processing owned
bytes twice. When window capacity remains (`retained_len < batch.max_in_flight`)
after sealing, the carry-over immediately seeds the next open batch so
pipelining does not stall. When sealing fills the in-flight window
(`retained_len == batch.max_in_flight`), the carry-over stays owned and reading
stops until the head retained batch reaches its terminal Ack/Nack or
explicit-loss outcome and applicable checkpoint progress is applied; the
carry-over then seeds the next open batch before any source read. This works
even if the source was renamed, truncated, or otherwise changed while the prior
batch waited.

On direct shutdown or receiver-terminal failure, an unsent carry-over is
released only as uncommitted in-memory state, with no progress advancement and
an explicit pending-capture report. Normal drain emits it after the in-flight
window has capacity and resolves within the drain deadline; otherwise restart
depends on surviving source bytes.

No source read occurs when the in-flight window is full, while any retained
batch is retrying or delivery-paused, while a carry-over waits on a full
window, or while a checkpoint store block or overdue sync requires attention.

## Source decoding and framing

### Offset domain and pipeline order

Every source offset counts original bytes. The processing order is:

1. read bounded source bytes;
2. decode source units according to configured encoding;
3. identify physical lines;
4. apply newline or multiline framing;
5. apply deterministic line/record bounds;
6. construct an OTAP record or fragment; and
7. attach a progress delta owning the complete frame range.

Text newline and regex framing always follow decoding. With `preserve_raw`, text
patterns see the decoded line with U+FFFD for malformed units, even when the
emitted record uses exact source bytes. With `replace`, patterns see that same
replacement text. With `fail`, malformed input stops decoding before matching.
Raw-mode patterns inspect source bytes directly, without decoding.

### Encoding behavior

| Encoding | Source units | Physical-line delimiter | Emitted clean body |
| --- | --- | --- | --- |
| `utf-8` | Valid UTF-8 scalars | Decoded U+000A | Text |
| `ascii` | Bytes `0x00..=0x7f` | Decoded U+000A | Text |
| `utf-16le` | Little-endian UTF-16 code units and surrogate pairs | Decoded U+000A | Text |
| `utf-16be` | Big-endian UTF-16 code units and surrogate pairs | Decoded U+000A | Text |
| `raw` | Individual bytes | Source byte `0x0a` | Bytes |

Encoding is never inferred from content.

A matching BOM is recognized only at offset zero of a new stream. It is validated and
stripped from the body. It remains owned by the first frame source range. Detectable
truncate reset begins a new stream at offset zero and repeats BOM handling.

A conflicting BOM follows `on_decode_error`; it never switches encoding. Raw mode does
not recognize or strip a BOM.

NUL is ordinary data in every encoding. It is neither EOF nor a record boundary.

### Source-unit boundaries

The decoder and framer never split, commit, truncate, or end a fragment inside:

- one UTF-8 scalar;
- one UTF-16 code unit;
- one UTF-16 surrogate pair;
- an unresolved BOM probe;
- one malformed source unit; or
- the exact source bytes associated with one decoded replacement unit.

An incomplete source unit remains uncommittable until completed or handled by an
explicit terminal policy.

### Permanent EOF and terminal framing

Live EOF is temporary. Its mere observation never applies terminal decode
policy, completes an unterminated record, or proves that a writer is gone. An
explicitly enabled EOF-gated idle deadline may establish framing eligibility
when the deadline expires under the rules below. In Phase 1, only rotation
finalization may request permanent-EOF handling for bytes still ineligible,
after the [rotation confirmation conditions](#late-writes-and-finalization)
are satisfied, including EOF through `rotate_wait` on the same resident handle. The wait
is an inactivity heuristic, not writer fencing.

D17 is evaluated in two ordered stages.

**Stage 1 -- framing eligibility.** Confirmed permanent rotation EOF is an
explicit terminal framing rule. A nonempty pending newline or multiline frame
becomes eligible even when ordinary LF, pattern, bound, or idle-flush rules did
not complete it. The result is marked with bounded terminal-unterminated
evidence and is never represented as normal newline or multiline completion.

Before permanent EOF, an unterminated record is eligible only if one of these
configured rules completed it according to that rule's ordinary semantics:

- a physical-line LF, multiline start/end match, multiline line-count bound,
  or deterministic line/record byte bound already established a boundary; or
- `framing.force_flush_period` is nonzero and its EOF-gated idle deadline
  actually expired without intervening source activity.

The first category normally completes before permanent EOF; it is listed to
make clear that already-complete records remain eligible. `rotate_wait` alone
does not complete live input. Only the confirmed permanent-EOF transition
creates the terminal boundary. `preserve_raw` and `replace` remain decode
policies and do not create a live-EOF framing boundary.

**Stage 2 -- decode and terminal outcome.**

| Condition | Required permanent-EOF behavior |
| --- | --- |
| Framing made the record eligible and `on_decode_error: preserve_raw` applies to an incomplete UTF-8 scalar, UTF-16 code unit or surrogate pair, or BOM probe | Emit a byte-for-byte recoverable representation of the complete eligible source range, including the exact malformed tail, and mark bounded malformed evidence |
| Framing made the record eligible and `on_decode_error: replace` applies | Emit the decoded prefix plus one replacement owning the exact incomplete source range |
| Framing made the record eligible and `on_decode_error: fail` applies | Durably quarantine without advancing over the malformed source unit |
| Confirmed permanent EOF made a nonempty pending frame eligible and `preserve_raw` or `replace` applies | Emit according to that decode policy, attach terminal-unterminated evidence, and advance only after matching aggregate Ack |
| Confirmed permanent EOF made a nonempty pending frame eligible and `on_decode_error: fail` encounters malformed or incomplete encoded input | Durably quarantine without advancing over the malformed source unit |

Earlier complete records and any carry-over for the file are emitted first and
must satisfy the
[unresolved-delta invariant](#universal-unresolved-delta-ordering) before a
terminal emission or quarantine is applied. An emitted preserve or replacement
result advances only after matching aggregate Ack, atomic WAL application, and
the configured sync policy. A decode-fail quarantine preserves the last applied
offset, committed-frontier guard, and framing resume, records bounded terminal evidence, and is synced
before the descriptor and lease are released.

Silent discard, silent commit, representing terminal emission as ordinary
newline or multiline completion, a finalize-with-explicit-noncapture fallback,
and treating ordinary live EOF as permanent are prohibited.

### LF, CR, and ranges

Decoded U+000A is the sole text physical-line delimiter. Raw byte `0x0a` is the sole raw
delimiter.

For a terminal LF:

- the LF is excluded from the emitted body;
- the LF is included in frame progress;
- a preceding CR is retained as ordinary body data; and
- an empty line emits an empty body but advances through the LF.

For example, UTF-8 source `a\r\n` emits text body `a\r`. Its body source range owns
`a\r`; its frame source range additionally owns `\n`.

Multiline joins retain internal LF characters between physical lines. Those internal
LFs are body data and belong to both body and frame ranges. Only the final physical
line's terminal LF is omitted from the body.

The body source range can begin after the frame source range when an initial BOM was
stripped. The frame range can end after the body range for a terminal LF or discarded
truncated tail.

### Malformed input ordering

Decode policy is applied in source order:

| Policy | Behavior |
| --- | --- |
| `preserve_raw` | Emit the complete framed source slice as bytes and mark/count malformed evidence |
| `replace` | Emit decoded text with replacement, mark/count loss |
| `fail` | Stop at the earliest malformed unit, make every earlier complete record emit-ready, resolve its deltas, then quarantine without malformed-unit progress |

An earlier complete record is emitted before a decode failure caused by later source
bytes. The quarantine transition waits for that file's open, retained, or
carry-over deltas under the
[unresolved-delta invariant](#universal-unresolved-delta-ordering). Later errors
never overtake earlier complete records.

Under `preserve_raw`, an open-ended split sequence may emit before a later malformed
unit is observed. Every fragment in that sequence therefore uses exact source bytes,
including fragments that were clean when emitted. Concatenating fragment bodies
reconstructs the deterministic bound-terminated body.

Prospective split sizing under `preserve_raw` uses:

```text
max(decoded UTF-8 body bytes, exact source body bytes)
```

This ensures that a later representation change to bytes cannot make an earlier
fragment exceed the configured body bound or become unreconstructable.

A clean unsplit record may remain text. A clean prefix emitted under explicit truncate
policy may remain text. Malformed units in a discarded truncate tail are still decoded
enough to detect and count them, even though their evidence is not emitted.

### Newline framing

With no multiline pattern, each complete physical line is one logical record. Its body
excludes the final LF, and its progress includes it.

A trailing partial line remains buffered. It is emitted only by:

- EOF-gated idle flush;
- deterministic oversize split/truncate behavior; or
- confirmed permanent rotation EOF under D17, with terminal-unterminated
  evidence.

Permanent rotation EOF does not reinterpret the frame as LF-completed.

Drain without an enabled and satisfied idle flush does not redefine the partial line as
complete.

### Start-pattern multiline

Start-pattern mode begins in `seeking`.

In `seeking`:

- a matching physical line starts a multiline buffer;
- a complete nonmatching line is emitted under newline framing; and
- each such fallback increments bounded `pattern_not_matched` telemetry.

Match complete physical lines within `max_line_bytes` even when they exceed
`max_record_bytes` in seeking state. An unmatched line still counts as one
fallback when it must split or truncate. Fallback evidence is independent of
completion reason: byte-limited fragments retain their byte-limit reason, and
only the first emitted frame carries the fallback observation. Do not count
both that observation and the completion reason. Stored continuations do not
reconstruct the original match result or produce another fallback observation.
Partial lines completed by idle/permanent EOF and oversized physical lines do
not produce this complete-line fallback evidence.

In `buffering`:

- a nonmatching line is appended with its internal LF;
- a matching line completes the previous record immediately before the matching line;
- the matching line begins the next record;
- an end-of-line-count bound completes the current record;
- a deterministic byte bound completes the current bound-terminated record; and
- an EOF-gated idle deadline can complete the current record with timeout reason.

After timeout or line-count completion, the state returns to `seeking`.

The receiver never permanently disables a valid pattern because no match has yet been
observed.

### End-pattern multiline

End-pattern mode begins buffering with the first physical line.

- Each nonmatching complete line remains buffered with its internal LF.
- A matching line is included and completes the record.
- Line count, deterministic byte bound, or EOF-gated idle timeout completes the record.
- The next physical line begins a new buffer.

### Executable `re2-v1` subset

`re2-v1` provides a bounded linear-time executable profile:

- RE2 inline flags `i`, `m`, `s`, and `U` are accepted.
- Perl classes `\d`, `\s`, `\w`, their negations, and word boundaries use RE2's
  ASCII semantics.
- Counted repetition limits are at most 1,000.
- Text patterns run over decoded UTF-8, including U+FFFD replacements for
  malformed units under `preserve_raw` or `replace`.
- Raw patterns use non-Unicode byte semantics. Fixed and braced hex escapes
  denote bytes (`\xFF` and `\x{FF}` both denote byte `FF`); values above `FF`
  are rejected in raw mode, including in classes and range endpoints.
  Literal non-ASCII pattern characters outside character classes use their
  UTF-8 source bytes. Non-ASCII literals inside raw character classes are
  rejected; use byte hex escapes for class members and range endpoints.
- Backreferences and look-around are rejected.
- Rust-only `u`, `R`, and `x` flags are rejected.
- Unicode property escapes are rejected.
- Nested or set-operation character classes outside the profile are rejected.
- Constructs unsupported by the selected linear-time engine are rejected.
- Program admission and cache reservations are established before source activation.

The receiver compiles defensively as well. A defensive mismatch fails the affected data
source. It never silently falls back to different regex semantics.

### Regex execution policy

The `re2-v1` profile defines which patterns are supported and what they
match. Choosing a different execution engine must not change those results.

Implementations may use literal prefilters, a lazy DFA, or equivalent
non-backtracking NFA matching. A bounded backtracker may be evaluated if
it visits each input/state pair at most once. Unbounded backtracking is
prohibited.

#### Fallback and failures

If an accelerator cannot be built, or repeatedly fills and clears its
cache, the implementation may use an equivalent fallback. A pattern must
not be rejected solely because its accelerator is too large when a
fallback fits the applicable limits.

Every search must return the correct match/no-match result or report an
error that fails the affected source. Resource exhaustion and engine
errors must never be treated as "no match."

Switching engines must not change the original pattern, framing-profile
digest, source boundaries, or decoding behavior.

#### Memory budgeting

The receiver must account for memory before activating a source. These
are integration requirements; a matcher memory estimate alone does not
reserve memory.

1. **Compilation:** Before construction, reserve a conservative amount of
   memory for temporary compilation allocations and limit how many patterns
   can compile at once. Compilation during configuration is still subject
   to the memory budget.

2. **Compiled patterns:** Before activation, check the total retained program
   payload against its limit. Count shared storage, allocated capacity, and
   bookkeeping once. Limiting each individual NFA does not establish a limit
   for the complete matcher.

3. **Worker memory:** Reserve working memory for each worker and active
   pattern. Include all lazy caches and memory that may be allocated when
   fallback first runs. Workers own their caches; do not create a cache
   for every pending file. Check arithmetic for overflow when calculating
   totals. Never silently enlarge a cache to make an accelerator fit.

4. **Verification:** Use engine memory reports to check the accounting
   model. These reports may omit spare capacity or memory allocated later,
   so they are not a complete measure of allocated memory. Exceeding the
   reservation is an accounting failure, never a "no match" result.

#### Matching time and worker responsiveness

The initial limits must be qualified through testing. They do not
guarantee a maximum matching time.

Matching can require work proportional to program size multiplied by
line length. A synchronous search cannot pause just because the worker
has exhausted its turn budget.

Oversized lines are not matched. However, a line within the size limit
can still take long enough to delay other work on the worker.

Before production qualification:

- Define a numeric maximum acceptable delay to pending control work and record
  the Linux hardware used for measurement.
- Test maximum-sized lines that do not match, with both cold and warm
  caches.
- Exercise actual fallback paths and test with and without prefilters.
- Measure peak allocations, throughput, and control-work delay in the
  integrated receiver.

If the latency target is missed, explicitly revise the bounds or supported
workload, or implement matching that can pause and resume. Changing engines
alone does not establish that the target is met.

Any resumable implementation must preserve matching state across chunks,
including anchors and word boundaries.

### Physical-line and logical-record bounds

`max_line_bytes` bounds one decoded physical-line body. `max_record_bytes` bounds the
emitted logical-record body. In raw mode the values count source body bytes. In text
mode they count emitted UTF-8 body bytes, with the preserve_raw prospective rule above.

A body exactly equal to a bound fits.

When a physical line crosses `max_line_bytes`:

1. Any earlier buffered multiline content is emitted first with reason
   `oversize_line_boundary`.
2. The oversize physical line becomes a self-contained logical record.
3. Regex matching is not attempted over that unbounded line.
4. `split` or `truncate` scans to its physical-line LF in bounded units.
5. Multiline state returns to its initial state after the line.

No unbounded physical-line buffer is created.

In start-pattern mode, match a physical line within `max_line_bytes` before
checking whether appending it would exceed the buffered record's byte limit.
A matching line first completes the previous record immediately before that line,
then begins a new record. The previous record ends cleanly at its own LF and
requires no continuation state. A matching line that exceeds `max_record_bytes`
on its own is split or truncated as its own record, with its own start and end.
Oversized physical lines remain isolated and are never matched.

For a line that belongs to the current record (including a new record's first
line), if adding it would exceed `max_record_bytes`, the deterministic logical
boundary is the LF of that overflow-triggering line. End-pattern and line-count
decisions are suppressed for that line, and no further pattern decisions occur
during its split/truncate replay. The framer then resets multiline state.
An authorized partial-line completion uses its source end in place of the LF.

For a body exactly equal to `max_record_bytes`, retaining another internal separator
would overflow. The current body is emitted as a clean forced boundary before any later
source unit is decoded. The next physical line begins from initial multiline state.

This boundary rule ensures restart needs no hidden regex or line-count state.

### Split behavior

`split` emits every body byte of the deterministic bound-terminated record in source
order. Each fragment:

- fits `max_record_bytes`;
- ends only at a safe source-unit boundary;
- has a stable correlation ID;
- has a zero-based fragment index;
- states whether it is final;
- carries exact body and frame source semantics;
- can participate in a batch ending before the sequence is complete; and
- reconstructs the bound-terminated record, not a hypothetical unlimited multiline
  record.

The durable continuation contains only:

```text
record_start_offset
record_end_offset
next_fragment_index
```

`record_end_offset` is either the exact deterministic bound-terminated frame
boundary already established before the fragment becomes emit-ready, or zero
for an oversized physical line whose remaining deterministic boundary is the
next decoded/raw LF and is still being found through bounded scanning. Zero is
only this termination-mode sentinel; a continuation always has positive
committed progress. The state contains no hidden line count, regex state,
buffered body, BOM probe, or decoder partial unit. A nonfinal fragment records a
continuation only after its batch is Acked and its transaction is appended and
applied. The continuation becomes crash-durable when covered by filesystem sync.

### Split-continuation restart

Recovery of `FramingResume::Continuation` validates:

```text
record_start_offset < committed_offset
record_end_offset == 0 || committed_offset < record_end_offset
next_fragment_index >= 1
```

It then:

1. validates and retains the committed-frontier guard window;
2. seeks the source to `committed_offset`, never `record_start_offset`;
3. enters continuation scanning rather than ordinary newline or multiline
   framing;
4. uses the stored fragment ID origin and `next_fragment_index` and either
   emits safe-unit-bounded fragments through the nonzero `record_end_offset`,
   or, when it is zero, continues the oversized-physical-line scan until the
   next decoded/raw LF;
5. suppresses fresh start-pattern, end-pattern, line-count, and record-boundary
   decisions until the stored exact end or scan-to-LF boundary;
6. marks only the fragment ending at that boundary as `is_last`;
7. advances the fragment index and continuation atomically after each nonfinal
   fragment Ack; and
8. installs `Clean` resume only after the final fragment's matching Ack and
   checkpoint application.

Checkpoint application relates each new resume to the stored resume. While an
advancing offset remains below a stored nonzero `record_end_offset`, it must
preserve that record's start and end, advance the fragment index, and remain a
continuation. The codec rejects early `Clean` or unrelated continuation state.
From `Clean`, a new continuation starts at or after the prior committed
frontier. After a known record end, a later continuation starts at or after
that end. For the zero-ended scan-to-LF form, source framing establishes the
boundary at runtime; a nonzero-delta update preserves the same start and mode
until that proof exists, and any later continuation starts at or after the
prior committed frontier. Zero-delta updates remain bit-for-bit preserving.

Continuation stores no completion reason. For a recovered known-end sequence,
the stored boundary makes the final fragment eligible; the original idle or
permanent-EOF reason is not reconstructed. Do not infer
`terminal_unterminated` from a stored end alone. This follows the
[record-reproduction contract](#crash-recovery-and-record-reproduction):
stored continuation coordinates remain authoritative, but completion metadata
can change
across a crash. In-process retries still preserve the retained batch unchanged.
A scan-to-LF continuation that reaches LF retains its oversized-line reason;
new idle or permanent-EOF authority is reported only when it actually completes
that recovered pending frame.

The committed prefix is neither reread nor re-emitted. For a nonzero stored end,
a current source size below `record_end_offset` is detected truncation and
follows `rotation.on_truncate` before any continuation byte is emitted. For the
zero scan-to-LF mode, temporary EOF remains pending and cannot fabricate a final
fragment. An environmental inability to read follows bounded reprobe. A
source-unit or framing inconsistency with available bytes fails closed for that
identity rather than inventing a different fragment sequence.

The fragment ID is stable across retry and restart and is derived from the durable
identity, file epoch, and record start. It is the lowercase 64-character hexadecimal
encoding of the full SHA-256 digest over:

```text
UTF-8("otel-arrow-filelog-fragment-v1\0") ||
file_id as its exact 16 opaque bytes ||
file_epoch as u32 big-endian ||
record_start_offset as u64 big-endian
```

The checkpoint-format document owns no fragment-ID byte layout; this value is emitted
metadata, not checkpoint encoding.

Fragment index overflow fails before emitting a nonfinal fragment whose successor
cannot be represented. A final fragment at the maximum representable index is allowed.

A resumed continuation with no newly observed source bytes remains pending. It cannot
fabricate an empty final fragment.

Fragment projection uses the
[project-owned experimental attribute registry](#provenance). Standardization
requires an explicit migration; an implementation does not silently rename the
keys to a future standard.

### Truncate behavior

`truncate` emits the largest safe prefix within the body bound and marks it truncated.
It discards through the same deterministic logical boundary that `split` would have
used:

- through the physical-line LF for an oversize line; or
- through the overflow-triggering physical-line LF for multiline.

Discarded source bytes count toward frame progress only after the truncated record is
Acked. They are included in discarded-byte and malformed-unit telemetry. The receiver
never advances over them merely because they were read.

`on_decode_error: fail` takes precedence over oversize `truncate`. Before a
truncated prefix from one logical record becomes emit-ready, the decoder scans
that record's complete deterministic discarded range through its terminal LF
in bounded units. If a malformed unit occurs anywhere in that range:

- no prefix from that same logical record is emitted or committed;
- independently complete earlier records resolve first under the
  [unresolved-delta invariant](#universal-unresolved-delta-ordering);
- quarantine preserves the committed offset before the failing logical record;
  and
- oversize policy cannot reclassify the malformed bytes as harmless discarded
  tail.

Under `preserve_raw` or `replace`, truncate may still emit the bounded prefix
and own the complete frame range after applying the configured malformed-unit
representation and telemetry rules to the discarded tail.

### Composition with application-format parsing

Phase 1 does not implement standardized-format event reassembly such as CRI
`P`/`F` sequences. A physical frame or oversized split fragment is not necessarily
a completed application event. The
[future format-level reassembly contract](filelog-receiver.md#future-format-level-reassembly)
places bounded assembly after source framing and before completed-event
publication, with source-aware provenance and checkpoint authorization. It does
not alter Phase 1 framing or the current checkpoint format.

JSON/CSV processors require complete independently parseable application records;
a receiver frame is not automatically such a record. JSON documents spanning
lines require suitable multiline framing. CSV headers and quoted embedded
newlines require explicitly supported framing and parser behavior, not an
assumption that every LF-delimited input is a complete CSV row.

The default `split` policy preserves oversized input across bounded fragments,
but a fragment can end inside a JSON token or CSV field. `truncate` intentionally
omits bytes and can also produce invalid application syntax; it is not a safer
parsing default. Nonzero idle flush can produce the same incomplete-input issue
without reaching any size limit. Neither mode implies downstream reassembly.

Application examples must select bounds large enough for expected records,
state their framing assumptions, and configure parser failure handling to retain
the original input and report a bounded failure rather than silently drop it.
Even an independently parseable fragment need not be a complete application
message. Consumers must not infer completeness solely from parsing success.
Strict handling of oversized whole messages requires a separately specified
rejection/quarantine policy or bounded reassembly; Phase 1's split/truncate modes
do not provide that guarantee. Filelog remains responsible for source ranges and
fragment provenance, while processors own application interpretation.

### Idle partial flush

`force_flush_period: 0s` is the default and disables idle partial flush. Timing
alone does not complete a live partial record. An unterminated record can retain
its admission slot indefinitely, and all slots can become occupied. The receiver
reports capacity waiting rather than automatically enabling a timeout.

Nonzero idle flush is an explicit latency tradeoff. It can split a slowly written
application message, resolve an incomplete encoded unit under the configured
error policy, and allow restart to reframe surviving bytes differently. Disabling
it removes this timing-based boundary but does not promise identical records
across restart or protect against source mutation and other documented recovery
limitations.

A nonzero deadline is armed only after a source read observes EOF while a nonempty
partial record is pending. It is measured from the most recent relevant physical-line
or source activity: `deadline = last_relevant_activity + force_flush_period`,
using checked clock arithmetic. EOF observation arms that already-derived
deadline; it does not add another full period. If the deadline has already
elapsed when EOF is first observed, the pending frame is immediately eligible.

When a later read observes any new source byte:

1. Cancel the old idle deadline.
2. Feed the new bytes to decoding.
3. Continue framing.
4. Arm a new deadline only after EOF is observed again.

When the EOF-gated deadline expires, it establishes a framing boundary over the
complete pending source range, including an incomplete encoded unit or
unresolved BOM probe. Decode policy then applies in source order:

- `preserve_raw` emits a byte-for-byte recoverable representation covering the
  complete range and exact malformed tail;
- `replace` emits the decoded prefix followed by the defined replacement that
  owns the exact malformed source range; and
- `fail` first resolves any earlier complete record under the
  [unresolved-delta invariant](#universal-unresolved-delta-ordering), then
  quarantines without advancing across the malformed unit.

An emitted timeout record's ending source offset becomes eligible for clean
resume only after matching aggregate Ack and checkpoint application. Later
appended bytes begin a new record. This is an explicit slow-writer split risk.
When idle flush is disabled, neither live EOF nor decode policy establishes a
boundary. Confirmed permanent rotation EOF establishes the distinct D17
terminal boundary and marks the emitted frame as terminal-unterminated.

### Rotation and drain framing

When idle flush is enabled, its period is validated to be strictly less than
`rotate_wait`, so an already-armed idle deadline cannot be preempted by
permanent rotation classification. Rotation and drain may use the same
reason-marked flush only after its EOF-gated condition is satisfied.

Without such a flush, recoverable drain bytes remain pending and uncommitted. They are
reported, not counted as dropped.

At rotation finalization, any pending incomplete unit, unresolved BOM probe, or
unterminated framed record follows
[Permanent EOF and terminal framing](#permanent-eof-and-terminal-framing).
Confirmed permanent rotation EOF makes a nonempty pending frame terminally
eligible and marks it as terminal-unterminated. Decode-fail may still
quarantine malformed or incomplete input. Drain remains restartable and never
invokes this permanent outcome merely because its deadline expires.

## OTAP output

### Record content

Each logical record or split fragment becomes one OTAP log record.

The receiver sets:

- `body` to decoded text or exact bytes according to decoding and oversize policy;
- `observed_time_unix_nano` when the framed result becomes ready;
- required bounded file provenance;
- project-experimental bounded path/fragment attributes when applicable; and
- experimental reason, truncation, or decoding metadata when applicable.

The receiver leaves unset:

- `time_unix_nano`;
- severity number and text;
- trace and span correlation;
- parsed JSON or structured fields;
- host identity;
- destination-specific fields; and
- customer-specific enrichment, filtering, and routing decisions.

Processors own those semantic transformations. A timestamp-processor failure does not
change record framing or source progress.

### Provenance

Internal provenance and exported log attributes are separate contracts. Source
identity, byte ranges, ownership, and delivery/checkpoint correlation remain
available internally regardless of `include_file_metadata`. They must not depend
on attributes that downstream processors can remove or modify.

`include_file_metadata` defaults to `none` because file names and native paths
can expose sensitive host layout. It controls only receiver-generated file-path
metadata, not source content, fragment attributes, or metadata independently
added by processors. It is not a general redaction mechanism.

| Mode | Export behavior |
| --- | --- |
| `none` | Emit neither `log.file.path`, `log.file.name`, nor any `otel.arrow.filelog.path.*` attribute, including the path digest |
| `name` | Emit only `log.file.name`, extracted using source-platform basename rules from complete untruncated advisory evidence when losslessly representable as text |
| `path` | Emit `log.file.path` and `log.file.name` when complete untruncated advisory evidence converts losslessly to text |
| `native` | Emit the bounded `otel.arrow.filelog.path.*` evidence below; also emit registered path/name attributes when the same complete evidence converts losslessly to text |

Textual modes never fall back to exporting native bytes, a path hash, lossy text,
or a truncated suffix. If their required complete evidence is unavailable, omit
the affected attributes. Basename extraction must not interpret a separator byte
inside a native code unit as a path separator. `name` is still opt-in because a
basename can contain sensitive information. `native` explicitly opts into host
path disclosure, including a complete-path digest when evidence is truncated.
Existing advisory-path bounds apply; export must not read an unbounded path just
to populate attributes.

Changing this setting does not change source identity, framing, or the checkpoint
compatibility digest. A retained batch keeps the attributes selected when built
through every retry; configuration changes must not rewrite it. Subsequent
batches use the new setting only through the supported configuration/lifecycle
path. Exported key/value sizes count toward record and batch admission, while
internal evidence remains charged in its own resource model.

Phase 1 defines the following project-owned experimental attributes in one
normative registry. The four `otel.arrow.filelog.path.*` keys are emitted only
under `include_file_metadata: native`; fragment and terminal evidence retain
their separate emission conditions:

| Key | Type | Semantics |
| --- | --- | --- |
| `otel.arrow.filelog.path.kind` | string | `unix_bytes` or `windows_utf16le` for native advisory evidence |
| `otel.arrow.filelog.path.native` | bytes | Exact bounded stored native bytes; the defined suffix when truncated |
| `otel.arrow.filelog.path.truncated` | boolean | Whether the stored native bytes omit a prefix of the complete path |
| `otel.arrow.filelog.path.sha256` | string | Lowercase full SHA-256 hex for the complete native path; emitted when truncated |
| `otel.arrow.filelog.fragment.id` | string | Stable lowercase 64-hex fragment identifier defined by the split contract |
| `otel.arrow.filelog.fragment.index` | integer | Zero-based fragment index |
| `otel.arrow.filelog.fragment.is_last` | boolean | Whether this is the final fragment of the deterministic bound-terminated record |
| `otel.arrow.filelog.fragment.body.start` | integer | Inclusive original-byte start represented by the fragment body |
| `otel.arrow.filelog.fragment.body.end` | integer | Exclusive original-byte end represented by the fragment body |
| `otel.arrow.filelog.fragment.frame.start` | integer | Inclusive original-byte start owned by this fragment's complete frame progress |
| `otel.arrow.filelog.fragment.frame.end` | integer | Exclusive original-byte end owned by this fragment's complete frame progress |
| `otel.arrow.filelog.terminal_unterminated` | boolean | `true` only when confirmed permanent EOF, rather than an ordinary newline, pattern, bound, or idle deadline, made the pending frame eligible |

These keys are a version-1 project contract, not registered OpenTelemetry
semantic conventions or permanent telemetry API names. A later standardized
surface requires explicit migration rather than silent renaming.

General body/frame ranges remain internal when the record is not fragmented.
Phase 1 exposes no configuration for generic record offset or record number;
those surfaces are deferred until semantic-convention review. Opaque `file_id`
is not exposed by default, and host identity comes from resource detection or
enrichment.

### Batch construction

The receiver uses one logical sizing function for build-time admission and runtime
batching. A record larger than `batch.max_bytes` is rejected as an invariant violation;
configuration must have made that state unreachable through framing and attribute
bounds.

The open batch seals before adding a record that would exceed:

- `batch.max_records`;
- `batch.max_bytes`;
- `MAX_DISTINCT_FILE_DELTAS_PER_BATCH = 4096`;
- the first-record `batch.max_flush_period` deadline; or
- the OTAP `u16` log-record ID space.

`batch.max_records` has a hard maximum of 65,535. Record IDs never wrap.
The effective distinct-file limit for one configured batch is:

```text
min(batch.max_records, MAX_DISTINCT_FILE_DELTAS_PER_BATCH)
```

At defaults, `batch.max_records = 1024` binds first. The separate 4,096-delta
guard remains required for configurations permitting more than 4,096 records.

The first record arms the batch deadline. Later records do not extend it. A sparse
nonempty batch flushes when the deadline expires.

Progress deltas for multiple records from one file coalesce only when contiguous,
monotonic, and in the same file epoch. With `batch.max_in_flight > 1`, the
builder validates that same contiguity, epoch, and framing-resume continuity
across the retained window before accepting subsequent records for a file that
already has retained progress. A gap, overlap, regression, or epoch change is
terminal rather than silently merged. When `batch.max_records > 4096`, before
selecting a source turn for a 4,097th distinct `file_id`, the current open batch
seals. No source byte for that file is read until window capacity permits a new
open batch and unresolved constraints clear.

An Ack or `drop_and_continue` transaction contains exactly one
`update_progress` operation per distinct-file delta and no unrelated operation.
Version 1 reserves zero additional operations in that transaction, so:

```text
MAX_DISTINCT_FILE_DELTAS_PER_BATCH
  = WAL_MAX_OPS_PER_TX - ACK_TX_RESERVED_OPS
  = 4096 - 0
  = 4096
```

The [checkpoint-format specification](filelog-checkpoint-format.md#maximum-encoded-lengths-summary)
derives the exact
`UPDATE_PROGRESS_MAX_OP_FRAME_BYTES` and `MAX_PROGRESS_TX_FRAME_BYTES`
constants from this 4,096-operation limit. Configuration and recovery admission
must accommodate that maximum. Seal-time enforcement is the primary guard;
Ack preflight repeats both operation-count and encoded-size checks. One valid
retained batch can always be applied in one atomic transaction and is never
split into partially successful progress.

There is at most one receiver-wide open batch while reading, a bounded ordered
window of up to `batch.max_in_flight` retained in-flight batches (default `1`,
range `1..=64`), and at most one bounded carry-over record already framed at
seal time. Simultaneous open plus retained batches never exceed
`batch.max_in_flight`: when sealing fills the window, no new open batch is
populated until the head retained batch commits and releases a slot (at which
point any waiting carry-over seeds the next open batch before reading).

For the default `batch.max_in_flight = 1`, this matches single-slot behavior
and adds no cross-batch retained-file tracking overhead. For a steady stream of
full batches, one useful illustrative relationship is:

```text
ideal full-batch ceiling ~= batch.max_in_flight * batch record count / downstream Ack round-trip time
```

Actual throughput can be lower because of `batch.max_bytes`,
`batch.max_flush_period`, record sizes, processor time, exporter latency,
retries, filesystem and checkpoint work, and source distribution. The formula
is neither a benchmark nor a production limit.

With `batch.max_in_flight > 1`, the following Phase 1 rules govern the window:

- Progress checkpoints advance strictly from the contiguous authorized prefix
  at the head of the window, one atomic WAL transaction per batch, checking
  cancellation between consecutive applies.
- Matching Ack immediately releases the batch's Arrow payload buffers and
  per-row provenance while retaining its progress delta set for ordered
  checkpointing and unresolved-delta vetoes so out-of-order Acked tail batches
  do not pin payload memory.
- Any aggregate Nack or retryable pre-publication failure pauses new source
  reads and new-slot dispatch until the retried batch commits; due retries run
  in window order (oldest Nacked slot first).
- Filelog dispatches initial attempts and commits checkpoints in source order
  within each file, but downstream can observe concurrent in-flight batches
  from the same file out of order even when they succeed on the first attempt,
  as well as when an earlier batch retries.
- A crash or drain timeout while an earlier batch is unacknowledged resumes
  from the last contiguous committed offset and replays any already-Acked later
  batches even under `checkpoint.sync_interval: 0s`.

## Universal unresolved-delta ordering

No operation may change a file's lifecycle, epoch, committed stream
interpretation, or durable identity while that file owns an unresolved progress
delta in the open batch, any retained batch in the in-flight window, or the
carry-over record.

This invariant applies to decode-failure quarantine, D17 terminal emission,
truncation reset, rotation finalization, exclusion revocation, administrative
reset/removal, and every other lifecycle or epoch transition. The required
sequence is:

1. Stop further reads for the affected file.
2. Seal the open batch when it contains that file's delta or when its carry-over
   must follow the retained window.
3. Resolve every existing delta for that file across the retained window
   through matching aggregate Ack/Nack handling or the configured explicit-loss
   policy.
4. Atomically append and apply the old-state progress authorized by that
   terminal outcome.
5. Only then apply quarantine, truncate reset, finalization, revocation,
   administrative reset/removal, epoch change, or another interpretation
   change.

An aggregate Nack leaves the old-state delta unresolved during initial retry
and default paused periodic retry, potentially blocking the transition
indefinitely. Explicit retry exhaustion under `fail`
terminates the receiver without applying the transition. `drop_and_continue`
resolves the old delta only after its explicit-loss progress transaction is applied.

An old-attempt or old-epoch completion is stale only after that attempt already
reached a terminal outcome and the guarded transition completed. The receiver
must not deliberately invalidate its current retained batch by incrementing an
epoch or changing lifecycle first.

An administrative tool satisfies this invariant by excluding or stopping the
receiver, acquiring exclusive namespace ownership, and proving no open,
retained, or carry-over delta exists before changing state.

## Crash recovery and record reproduction

In-process retries resend the retained logical batch without reframing it.
That batch, uncommitted idle/terminal framing boundaries, partial decoder
state, and observed-time metadata are volatile; Phase 1 does not persist them
before emission. The checkpoint's applied operations and durable framing resume
remain authoritative only under their existing append, replay, and sync rules.

After a crash, recover the selected namespace, validate source identity and
continuity, and reprocess surviving bytes from recovered committed progress.
Persisted split continuations still follow their exact restart rules; ordinary
recovery must not invent an unpersisted boundary merely to reproduce previous
output. Even with unchanged configuration and all old bytes surviving:

- an idle-flushed `ABC` can be reread as `ABCDEF` when `DEF\n` was appended
  before recovery, changing body and frame boundaries;
- an incomplete UTF-8/UTF-16 unit previously emitted under `replace` may now
  decode as a valid character; under `preserve_raw`, an earlier byte body may
  become clean text with different malformed evidence;
- newly appended malformed input under `on_decode_error: fail` can quarantine
  the now-combined logical record before an earlier emitted record is
  re-emitted; survival of its bytes alone does not promise eventual delivery;
- multiline grouping and time-dependent completion reasons may change; and
- `observed_time_unix_nano` is assigned again when recovered output becomes
  ready. Body equality does not imply equality of record metadata.

The same limitation applies to previously Acked output when its progress did
not survive under delayed checkpoint sync, and with `batch.max_in_flight > 1`
when an already-Acked tail batch was still waiting behind an unresolved earlier
batch at crash or drain timeout (even under `checkpoint.sync_interval: 0s`).
Recovery can also replay a later complete valid WAL prefix that survived; it
never deliberately rewinds valid recovered progress to reproduce earlier output.
With the default `batch.max_in_flight: 1` and synchronous checkpoint policy,
durably applied progress is not reread solely to replay its records, but
uncommitted emissions still have the limitation above.

Consequently, Phase 1 promises neither identical emitted-record replay across
restart nor unconditional source-byte delivery. Source survival and validated
checkpoint/identity state are necessary but not sufficient: configured decoding,
framing, explicit-loss and failure policies still apply. No previously read or
emitted byte is checkpointed merely to avoid rereading it. Downstream consumers
may see overlapping or differently framed output, not only identical duplicates;
fragment correlation metadata is not a general record deduplication guarantee.

Exact replay of pre-crash emissions would require durable pre-emission boundary
and reconstruction state or durable batches, with its own admission and
publication protocol. That is outside Phase 1; this clarification changes no
version-1 checkpoint bytes or Ack authorization.

## Ack, Nack, and checkpoint timing

### Correlation

Each sealed logical batch has a stable `batch_id` and a send `attempt`.

Before every send or resend, the async task subscribes for Ack/Nack completion and
places `(batch_id, attempt)` in opaque engine `CallData`. The engine transports that
opaque data; filelog owns its meaning and validation.

The engine/topic runtime returns exactly one aggregate completion for that tuple.
It owns required-subscriber membership and Ack/Nack aggregation; filelog does
not maintain a per-destination completion set. For broadcast fan-out:

- subscriber membership is snapshotted atomically with accepted publication
  for the attempt, only after downstream readiness establishes at least one
  required eligible subscriber;
- aggregate Ack is produced only when every member of that nonempty required
  snapshot Acks;
- a required subscriber's Nack, or disappearance before its required Ack,
  produces aggregate Nack according to the engine topic contract; a later
  disappearance does not retract an Ack; and
- retrying the publication may redeliver to subscribers that already
  succeeded, consistent with at-least-once delivery.

Zero eligible required subscribers never produces Ack. The engine must keep
the publish under bounded backpressure or return `NoRoute`, Nack, or another
explicit non-success outcome. Subscribers becoming ready after the membership
snapshot do not join that accepted attempt.

A required broadcast path must provide behavior equivalent to:

```yaml
ack_propagation:
  mode: auto
broadcast_ack_mode: all
```

The names above describe the required engine semantics, not receiver fields.
The receiver factory does not inspect cross-pipeline topic configuration.
Engine topology validation rejects a graph that claims Ack-gated progress
across required broadcast destinations without automatic propagation and
all-required-subscriber aggregation.

Phase 1 also depends on:

- a user-configurable automatic Ack-propagation mode;
- a user-configurable all-required-subscriber broadcast mode;
- nonempty membership enforcement;
- downstream readiness and subscriber-lifecycle behavior;
- a node-level declaration that filelog requires aggregate Ack; and
- graph validation connecting those declarations to every required path.

No default topic behavior is assumed to satisfy these requirements. If any
dependency is unavailable, the topology is rejected and Phase 1 cannot claim
Ack-gated delivery through it.

A completion can mutate receiver state only when:

- its batch ID matches an active retained batch in the in-flight window;
- its attempt equals that slot's currently subscribed attempt;
- that retained batch is still awaiting completion; and
- every progress delta still passes its file-epoch precondition.

Duplicate, late, superseded-attempt, and post-reset completions are stale. They are
ignored and counted. They never mutate a replacement stream.

### Ack

Matching Ack marks the matching window slot authorized for checkpoint
application and immediately releases its Arrow payload buffers and per-row
provenance so an out-of-order Acked batch behind an unacked earlier batch does
not pin payload memory. Matching Ack does not itself append a WAL transaction,
apply logical progress, advance the durable frontier, release the batch's
progress delta or unresolved-delta vetoes, or resume source reading.

Checkpointing advances strictly in window order from the contiguous authorized
prefix at the head of the window, checking cooperative cancellation between
consecutive head applications. Unless shared sync is enabled, the worker
handles each authorized head batch as follows:

1. Validates every delta against current `file_id`, expected offset, and file epoch.
2. Validates the entire transaction operation count and encoded-size bound.
3. Rejects the complete Ack atomically if the delta set exceeds the WAL transaction
   operation limit.
4. Never divides an overlarge Ack into partially successful progress transactions.
5. Appends one atomic logical progress transaction for all deltas.
6. Applies that transaction all-or-nothing to live checkpoint state.
7. Syncs according to the checkpoint policy.
8. Releases the head retained batch from the window at the release point defined
   below, recycling its progress and provenance buffers and seeding any waiting
   carry-over before allowing further source reads.
9. Resumes readers from their retained volatile state when window capacity is
   available and no slot is retrying or blocked on store I/O or overdue sync,
   performing reopen validation for nonresident readers before continuation and
   respecting any enforced process-pressure pause.

No retained batch is released and no source scheduling resumes past a full or
retrying window if preflight, WAL append, or logical application fails. With a
zero sync interval, sync failure also blocks release. Store failure never
permits partial release of a batch.

### Sync interval

With `checkpoint.sync_interval: 0s`, every Ack transaction must be synced
to disk before its slot can be reused. By default, the worker syncs each
eligible batch separately before reading more. With [shared sync](#shared-checkpoint-sync),
the worker can read ahead while slots are available.

With a nonzero interval:

- an Acked transaction must append and apply successfully before release;
- the retained batch is then released and source scheduling resumes without waiting
  for filesystem sync;
- the applied progress newer than the last successful sync is not yet at the durable
  frontier;
- the worker drives the next-sync deadline even while every source is idle;
- the interval may widen the crash-duplicate window;
- the unsynced WAL region has no guaranteed persistence or write-ordering
  outcome and can recover as an allowed missing/torn suffix or as complete
  mid-WAL corruption that fails the namespace closed;
- ordered later sync covers all previously applied progress; and
- drain syncs all outstanding applied progress before releasing namespace ownership.

A crash after aggregate downstream Ack and release but before filesystem sync may recover only
the guaranteed durable frontier and reprocess the Acked source range, with the
possible reframing and decoding changes described in
[Crash recovery and record reproduction](#crash-recovery-and-record-reproduction).
It may instead replay a
later complete, valid, Ack-authorized WAL prefix that survived even though its sync was
not guaranteed. A structurally complete corrupted transaction still fails closed.
Delayed sync never permits recovery beyond validated Ack-authorized progress or
skipping unacknowledged source data.

The ordinary expected consequence of delayed sync is rereading, with possible
duplicates or reframing. It is not the only permitted crash consequence: storage or power failure can expose
zeroed, reordered, or corrupt bytes before a later surviving transaction. Such
non-tail damage follows D16 and requires the supported namespace
inspection/backup/reset procedure; it is never softened into automatic prefix
recovery. To minimize additional crash replay and exposure to unsynced WAL
damage, keep both `checkpoint.sync_interval` and `checkpoint.max_sync_hold`
at `0s`.

A failed required synchronization is terminal, with either interval. Preserve
retained work and fail the receiver; never release a batch based on a later
successful fsync alone. This includes periodic/drain sync and recovery,
publication, repair, or cleanup barriers. The
[format failure contract](filelog-checkpoint-format.md#wal-append-failure-and-repair)
defines the storage-remediation boundary and the limits of recovery after an
earlier process's writeback error.

### Shared checkpoint sync

Shared sync is disabled by default. This example enables it:

```yaml
batch:
  max_in_flight: 8
checkpoint:
  sync_interval: 0s
  max_sync_hold: 50ms
```

Unlike a nonzero `sync_interval`, a hold never allows slot reuse before
the checkpoint is durable.

1. Once the oldest batch is authorized, the worker may keep reading into
   free slots. The first decision to hold starts a fixed deadline using
   the shorter of `max_sync_hold` and `batch.max_flush_period`. Later Acks
   never extend it. This bounds intentional waiting, excluding disk I/O.
2. End the hold when the window fills, no source work can proceed, memory
   pressure pauses reads, a retry or drain starts, or registration or a
   file state change needs pending progress. With future WorkCoordinator
   integration, cooperative revocation ends the hold immediately.
   Do not start another hold while any of these conditions applies.
   The worker may sync earlier. Never wait solely for more Acks or sleep
   past the deadline.
3. Starting at the oldest slot, group consecutive authorized batches.
   Stop at the first gap. Retry exhaustion under `drop_and_continue`
   authorizes that batch and ends any hold. Freeze the group before writing.
   Pause source reads and apply steps 1-6 under [Ack](#ack) to each batch
   in order, checking cancellation between batches.
4. Share one sync for ordinary progress where possible. Compaction,
   pending-write recovery and rotation finalization keep their existing
   sync requirements. Release slots in order only as their
   transactions become durable, even across checkpoint generations.
   A failed sync stops the receiver without releasing affected slots.

Sharing can delay slot reuse. A crash can replay even the oldest acknowledged
batch while it waits. The window bounds the number of batches held for sync.
Several transactions may be unsynced at once. A torn final frame can be
discarded, but a corrupt complete frame still blocks recovery.

### Delivery retry

Phase 1 treats every aggregate downstream Nack uniformly. The current topic
boundary does not preserve typed retryability end to end, as described in the
[engine follow-up below](#engine-follow-up-preserve-typed-nack-metadata). It
schedules bounded exponential backoff until `retry.max_attempts` is exhausted:

```text
delay(attempt) = min(initial_backoff * 2^(attempt - 1), max_backoff)
```

Every multiplication and deadline addition is checked. The delay never wraps or
becomes a zero-delay unbounded loop.

With the proposed defaults, seven waits before exhaustion are approximately
`100ms + 200ms + 400ms + 800ms + 1.6s + 3.2s + 5s = 11.3s`, excluding send,
timeout, and scheduling time. This horizon applies to aggregate Nack and
pre-publication `NoRoute`. Default `on_retry_exhaustion: pause` then retains the
same batch and pauses source intake while periodically retrying delivery. It
does not terminate or request a supervisor restart merely because this initial
attempt budget is exhausted. Explicit `fail` can still produce a restart loop
under a persistent outage and can duplicate or reframe surviving source bytes.

After the delay:

1. The worker selects the earliest due retrying slot in window order so an
   earlier Nacked batch unblocks ordered checkpointing first.
2. It increments that slot's attempt and returns the same retained logical
   batch.
3. The async task subscribes before sending.
4. It sends the retained batch without rereading any source.

Retry state is bounded by at most `batch.max_in_flight` retained window slots,
the earliest active retry deadline, and fixed-size per-slot counters. When any
slot enters retry backoff, the receiver pauses new source intake and new-slot
dispatch until every retrying slot commits and leaves the window. With
`batch.max_in_flight > 1`, retrying an earlier batch while a later batch has
already been sent or Acked can reorder downstream delivery across in-flight
batches without weakening ordered checkpointing. Each slot's initial-budget
counter saturates at `retry.max_attempts`; its attempt identity used for
completion matching remains distinct for every resend, including paused
attempts. It is never reset or reused for the retained batch. Identity arithmetic
is checked; exhaustion is an invariant failure, not permission to accept a stale
completion. No per-attempt history accumulates.
In a broadcast topology, this resend can duplicate delivery at a required
subscriber that Acked the prior attempt before another subscriber caused the
aggregate Nack.

### Retry exhaustion and local terminal outcomes

Retry exhaustion applies `on_retry_exhaustion`:

| Policy | Result |
| --- | --- |
| `pause` (default) | Retain the batch(es), stop source intake and new-slot dispatch, and retry periodically until Ack or lifecycle termination |
| `fail` | Receiver terminates without advancing uncommitted progress |
| `drop_and_continue` | Receiver records explicit loss, marks the exhausted slot authorized under the loss policy, applies its atomic delta set in window order, and releases according to the configured sync policy |

An aggregate Nack or pre-publication failure never directly authorizes progress.
The default `pause` policy and explicit `fail` both preserve Ack-only advancement. An operator
who explicitly selects `drop_and_continue` authorizes intentional loss only
after the complete retry budget reaches terminal exhaustion; that policy, not
the preceding Nack or `NoRoute`, authorizes the atomic progress transition.

Under `pause`, enter `DeliveryPaused` as soon as any retained batch exhausts
its initial attempt budget. For each exhausted slot, schedule its next attempt
after `retry.max_backoff`; after each subsequent retryable terminal non-success
for that slot, wait that same interval before another attempt. Waits are
measured from the previous terminal outcome, not from send start. Each slot has
at most one accepted attempt awaiting completion at a time, with no overlapping
resends of the same batch or zero-delay loops, and due retries across multiple
retrying slots are dispatched in window order. An unresolved send or accepted
attempt follows the existing bounded-send/completion and lifecycle contract; a
timer never fabricates its outcome.

Every paused attempt resubscribes before sending the same retained batch under
the ordinary completion-matching rules. A matching Ack authorizes that slot for
ordered checkpoint application (and releases its payload buffers immediately).
The receiver exits `DeliveryPaused` once no retained batch remains in paused
exhaustion, and new source reads resume only after every retrying slot has
committed and the existing release, sync, and backpressure conditions succeed.
Checkpoint failure must not cause an already-Acked batch to be resent as a
delivery retry. A retryable Nack or `NoRoute` leaves the receiver paused
without resetting that slot's initial retry sequence. Carry-over and unrelated
partial state remain bounded and owned; no new source content or new window
slot is admitted while any slot is retrying or delivery is paused.

Paused delivery remains responsive to drain, shutdown, and process-pressure
control. Delivery retries are completion work, not permission to resume source
intake under Hard pressure. Drain uses its existing deadline and does not wait
indefinitely for recovery. Shutdown cancels retry timers. Pausing neither advances
progress nor converts retained data into an explicit drop. Expose one bounded
pause reason, current pause duration, and coalesced entry/recovery health events:
increment `retry_exhausted` once per retained batch when that batch first
exhausts its initial budget, do not emit another exhaustion or pause-entry
event on periodic retries or when a second in-flight slot also reaches
exhaustion while `DeliveryPaused` is already active, and emit recovery once the
receiver leaves `DeliveryPaused`. A persistent outage can pause all files
indefinitely. Source rotation or removal while paused can still affect unread
source bytes; this is not a durable spool or a guarantee against source-side
loss.

`drop_and_continue` is an intentional data-loss policy and an explicit exception
to Ack-only progress authorization. It does not provide record-level replay
across restart. After applying its progress, the receiver counts
the loss and attempts a bounded operator-visible event. Metrics and health
events are not durable audit state, so a crash after progress becomes durable
can prevent that evidence from being emitted. A requirement for permanent loss
attribution needs a separate durable audit sink; version 1 does not encode an
Ack-versus-explicit-loss provenance field in `update_progress`.

Drain or direct Shutdown interrupts retry backoff. Uncommitted progress remains
unchanged.

The default `drain_timeout: 10s` is shorter than the maximum default retry
horizon. Drain interruption does not wait out the remaining retry schedule; if
the retained window cannot reach its terminal policy within the drain budget,
any contiguous authorized prefix at the head still commits while drain times out
with remaining uncommitted progress unchanged (including any already-authorized
tail batches behind an unresolved earlier batch).

Typed local outcomes that occur before an accepted publication, including
`NoRoute`, do not fabricate a downstream Nack or Ack. The failed send consumes
the current delivery attempt, keeps the retained batch byte-identical, records
that no publication was accepted, and uses the same checked exponential
backoff before the next attempt. When `retry.max_attempts` is exhausted,
`on_retry_exhaustion` applies exactly as for aggregate-Nack exhaustion; under the default
`pause` policy collection waits with no progress advancement. A later retry subscribes before sending in
the ordinary order.
Direct Shutdown and drain are lifecycle commands, not Nack classes. Invalid
topology or configuration detected during startup fails before source admission.
Phase 1 does not classify an aggregate downstream Nack as permanent. Generic
Nacks and pre-publication `NoRoute` follow the retry/exhaustion policy. Diagnostic
text, elapsed pause time, or repeated failure never selects a different policy.

### Engine follow-up: preserve typed Nack metadata

The engine's `NackMsg` already contains `permanent` and `cause`, and the fan-out
processor preserves these fields. The tracked-topic boundary currently loses
them: the topic receiver forwards the reason string to the subscription,
`TrackedPublishOutcome::Nack` retains only that reason, and the topic exporter
reconstructs `NackMsg::new`, yielding `permanent: false` and
`cause: Unspecified`. Filelog therefore cannot interpret the received transient
status as proof that the original downstream refusal was transient.

[Issue #4065](https://github.com/open-telemetry/otel-arrow/issues/4065) tracks
preserving typed Nack metadata through topic submission, tracked completion,
and exporter reconstruction. It must define the aggregation rule when
subscribers return different permanence/cause values, including topic-generated
failures, and test the complete path. This document does not claim that this
integration already exists.

Until that follow-up is implemented and Filelog's outcome mapping is separately
reviewed, Phase 1 retains the uniform Nack policy, including the default pause
on retry exhaustion. A future permanent-refusal policy requires explicit typed
evidence and an exhaustive mapping; it must never parse diagnostic strings.
Invalid startup topology remains fail-fast independently of this limitation.

### Receiver-wide coupling

A single receiver-wide ordered in-flight window intentionally creates:

- head-of-line checkpoint-ordering coupling across files;
- source-read pause when the window is full (`batch.max_in_flight` sealed
  batches, default `1`) or while any slot is retrying;
- receiver-wide backoff gating on aggregate Nack;
- receiver-wide observable delivery pause on default retry exhaustion;
- checkpoint transaction coupling across unrelated files; and
- receiver-wide drain delay.

Setting `batch.max_in_flight > 1` overlaps downstream Ack RTT latency across up
to `batch.max_in_flight` batches without providing post-emission per-file
failure isolation. Round-robin source turns do not provide post-emission
failure isolation.

## Checkpoint semantic contract

The [shared source-receiver contract](source-receiver-shared-contract.md) defines
the proposed common authorization and lifecycle boundary with Journald. The
operations, progress representation, and recovery rules below remain Filelog-specific.

This section defines logical operations and their timing. The
[checkpoint-format specification](filelog-checkpoint-format.md) alone defines how they
are encoded, framed, checksummed, published, and replayed as bytes.

### Durable states

| State | Meaning |
| --- | --- |
| Absent | No durable record exists |
| Active | Identity can be reconciled and read |
| `RotatedFinalized` | Old identity completed its rotation-finalization policy |
| Quarantined | Reading is blocked until explicit administration |

Framing-profile incompatibility is a fail-closed runtime condition on the
existing durable record, not a fourth lifecycle state and not identity
mismatch. The record remains unchanged and unreadable until audited
administration or separately designed migration resolves compatibility.

Every mutation names `file_id` and carries expected state and epoch evidence. Stale,
conflicting, impossible, unknown, or overflowing transitions fail closed.

### Logical operations

| Operation | Preconditions | Effect and timing |
| --- | --- | --- |
| `register_file` | `file_id` absent, or exactly identical Active idempotent replay; no other live record claims its locator | Create active identity, initial offset, guard, clean resume, evidence, and metadata; durable before read |
| `update_progress` | Active; expected offset and epoch match | Atomically append and apply Ack- or explicit-loss-authorized offset, committed-frontier guard, and framing resume; may finalize rotation; sync follows policy |
| `reset_after_truncate` | Active; expected epoch matches; `read_new` selected | Increment epoch and atomically reset offset, guard, framing, and replacement-stream fingerprint; sync before reading replacement bytes |
| `update_fingerprint` | Active; expected evidence and epoch match | Strictly extend same-stream evidence without changing identity or progress |
| `update_metadata` | Expected Active or quarantined lifecycle and epoch match | Update allowed advisory fields; quarantine evidence remains immutable |
| `quarantine_file` | Active at expected epoch, or identical idempotent replay | Enter durable quarantine; sync before reporting durable state |
| `reset_quarantined_file` | Matching quarantined record | Apply `reset_to_beginning`, `reset_to_end`, or `keep_failed`; sync before release/report |
| `remove_file` | Exact matching prior state and epoch | Non-administrative removal only inside a named atomic identity-supersede transition, or audited administrative removal; retention is compaction-only |

### Registration

Registration contains the initial identity evidence, initial offset, epoch, compatible
framing profile, clean resume, active lifecycle state, and bounded advisory metadata.

Newly generated IDs are checked for collision. A conflicting existing ID fails closed.
The staged table also enforces one `Active` or `Quarantined` claimant per exact
locator. A supersede transaction removes the old live claim before registering
its replacement; `RotatedFinalized` history does not block locator reuse.
A reconciliation batch may register multiple new identities, but registration
is chunked into format-bounded non-progress transactions. Each chunk contains
at most `WAL_MAX_NON_PROGRESS_OPS_PER_TX` operations and fits
`WAL_MAX_TX_BODY_BYTES`. A file becomes readable only after the complete chunk
containing its registration is durable. Files in an earlier durable chunk need
not wait for a later chunk, because registration requires no atomicity across
otherwise independent new identities.

Registration is fully preflighted and encoded before append. Candidate evidence
that cannot satisfy a documented bound is rejected before constructing the
transaction. A codec/invariant failure or partial append changes no live table,
makes no candidate readable, and enters the receiver-level checkpoint-store
failure path. One registration chunk never exposes a successful prefix.

### Progress

Progress is monotonic within one file epoch. Offset, committed-frontier guard,
and framing resume advance atomically. An ordinary Ack cannot change file epoch. A finalizing progress update may
transition `Active` to `RotatedFinalized` only after all included source progress is Acked.
Applied progress controls live reading. Crash recovery starts from the authoritative
snapshot and replays every complete valid WAL transaction present in sequence. The
filesystem-synced durable frontier is the guaranteed replay floor, not a cap on a later
valid prefix that survived.

### Truncate reset

`reset_after_truncate` is the only non-administrative operation that increments file
epoch. It records observed truncation and explicit `read_new` intent, resets to source
offset zero with the empty committed-frontier guard and clean resume, atomically
replaces the prior stream's fingerprint with bounded evidence from the validated
replacement stream, and is synced before replacement bytes are read.

After the unresolved-delta invariant made every prior-epoch current attempt
terminal, later duplicate/superseded deltas fail their epoch guard and cannot
advance the new stream.

### Fingerprint and metadata updates

Fingerprint growth changes initial matching evidence only. The expected old
evidence must match, and the new value must be a strict byte-prefix extension.
Evidence cannot shrink, remain a no-op, or conflict silently. Epoch-changing
reset operations own atomic replacement-stream fingerprint rebasing. Progress
correctness does not depend on a separately timed fingerprint-growth operation;
the committed-frontier guard changes atomically with progress.

Registration, compatible snapshot recovery, same-stream extension, truncate
reset, and quarantine reset all require the resulting fingerprint length to be
no greater than configured `identity.fingerprint_bytes`. A compatible durable
record exceeding that window fails closed rather than exceeding its admitted
identity-evidence allocation.

Active and quarantined metadata may update bounded advisory path and last-seen
time only when the expected lifecycle and file epoch still match. A stale
reconciliation result cannot cross truncation, quarantine, or administrative
reset. A runtime locator is immutable checkpoint evidence for the lifetime of
one `file_id`; a different locator requires a new identity. Quarantine evidence
remains immutable.

### Quarantine and administrative recovery

Quarantine is persisted and synced before the receiver reports it as durable. Restart
therefore cannot bypass the condition.

Administrative actions require exclusive namespace ownership, exact
`checkpoint.id`, exact `file_id`, expected lifecycle, matching epoch, and a
bounded nonempty audit reason. The tool inspects and reports bounded quarantine
reason, locator, observed-size, and time evidence before accepting an action.

| Action | Effect |
| --- | --- |
| `reset_to_beginning` | Validate and atomically install replacement-stream fingerprint evidence, increment epoch, offset zero, empty committed-frontier guard, clean resume, Active |
| `reset_to_end` | Validate current same-locator stream fingerprint, EOF, and preceding guard window; atomically install that evidence, increment epoch, store the EOF offset and guard, clean resume, Active |
| `keep_failed` | Append only the audited decision; preserve every operational field and all quarantine evidence bit-for-bit |

A configuration change is not an administrative action.

Administrative removal names the exact namespace and `file_id`, matches prior state and
epoch, and carries an audit reason. It can remove quarantined state. Ordinary retention
cannot.

Every quarantine reset carries the same exact raw `checkpoint.id` guard as an
administrative removal. The store validates it against the selected namespace
before record lookup, so opening or targeting the wrong namespace cannot mutate
a coincidentally matching cloned `file_id`.

This specification defines operation semantics, not a complete administrative CLI or
API. An operable Phase 1 release with durable quarantine must provide a
separately reviewed engine administrative interface or offline tool that can
inspect quarantine and invoke reset-to-beginning, reset-to-end, keep-failed,
and audited removal. The interface must stop or exclude the receiver, acquire
exclusive namespace ownership, prove the
[unresolved-delta invariant](#universal-unresolved-delta-ordering), use
supported checkpoint operations rather than edit bytes, validate exact
namespace, `file_id`, expected lifecycle, and epoch, and record the required
audit reason.

Normal receiver configuration never releases quarantine or rewrites incompatible
framing state. An incompatible Active profile requires a separately reviewed
versioned migration, or audited administrative removal followed by explicitly
selected registration semantics. `reset_quarantined_file` does not apply to an
Active incompatible record. It never falls through to
`identity.on_recovery_mismatch`.

This administrative mechanism is a Phase 1 release requirement for any build
that can create durable quarantine. A build without it cannot claim Phase 1
conformance. Selecting a different `checkpoint.id` opens another namespace; it
is not a reset of the blocked state.

WAL reason fields and administrative transactions are operational records.
Compaction preserves their resulting state but is not required to retain every
historical action. A permanent audit history, if required, belongs in a
separate protected audit sink rather than the checkpoint namespace.

### Retention

Retention is applied through bounded compaction, but it does not depend on WAL
traffic reaching a compaction threshold. When retention is nonzero, each
durable record has runtime-only `absence_since` evidence. Recovery initializes
it as unknown; persisted `last_seen_time_unix_nano` never proves continuous
absence across downtime. The first complete post-recovery inventory that
observes no presence for the record sets `absence_since` to that observation's monotonic
time. Observing the source clears it. An incomplete inventory that cannot
preserve the continuous-absence evidence also clears it rather than aging through
uncertainty. Absence aging is a polling policy, not proof against continuing
namespace movement or an undetected outage; all runtime removal vetoes still
apply.

The worker maintains one checked maintenance deadline for the earliest future
`absence_since + checkpoint.retention` crossing. It recomputes that deadline
after complete reconciliation, record removal, every compaction, and every
transition that adds or removes a veto listed below. Reaching the deadline
wakes an otherwise idle worker and revalidates the complete removal set. An
already age-eligible but vetoed record is parked without scheduling its expired
deadline again. Clearing its last veto schedules one immediate bounded
maintenance pass; if no future crossing or newly unvetoed eligible record
exists, the timer is disarmed. An empty vetted removal set does not publish an
identical compaction generation. A full tracked table therefore cannot remain
blocked solely because its WAL is quiet, and a permanent veto cannot create a
compaction loop.

Runtime-observed continuous absence is necessary but never sufficient.

The runtime supplies an explicitly vetted removal set. A record is eligible only when
it has been absent for the retention interval from:

- complete discovery evidence;
- logical reader state;
- resident descriptors;
- runtime leases;
- pending candidates;
- current open-batch deltas;
- any retained batch in the in-flight window;
- the carry-over record; and
- rotation-finalization state.

Retention has one persistence sequence: compaction only. After final
revalidation, the worker stages one complete table with the entire nonempty
vetted removal set omitted, while the current live table and generation remain
unchanged. It writes and publishes the filtered snapshot and fresh WAL through
the ordinary compaction state machine. The filtered table becomes live only
after the replacement `checkpoint.db` is durably published. Failure before
replacement leaves the prior table and generation authoritative. An ambiguous
replacement failure blocks the store until recovery establishes which
complete file is authoritative; it never assumes rollback. A failed required
sync instead poisons the store under the terminal sync-failure policy. Recovery of the
new file observes the complete filtered set. The vetted set is therefore
atomic regardless of its size and is never divided into `remove_file`
transactions or partially durable chunks. An empty set does not compact.

An excluded source with observed locator presence fails the first absence
condition and is not eligible. Exclusion is configuration policy, not proof
that the source ceased to exist.

Quarantined records are never ordinary retention candidates. Wall-clock jumps
do not advance the runtime monotonic absence interval. Returning after removal
can cause duplicate ingestion or `start_at: end` exclusion, which is the
explicit retention tradeoff.

### Publication, compaction, cleanup, and recovery

Namespace creation follows the
[checkpoint-format first-generation state machine](filelog-checkpoint-format.md#first-generation-namespace-publication).
A namespace is new only when its directory and artifacts are absent. Missing
`checkpoint.db` is recoverable only as the exact recognized interrupted initial
publication state; every other authority gap fails closed. No source is
registered or read before file publication, namespace directory sync, and all
required ancestor syncs complete.

For compaction accounting, `wal_bytes = file_length - wal_offset`, using checked
arithmetic, and `wal_transactions` counts complete transactions in that section.
The container header and complete snapshot prefix are excluded. A fresh file
has zero WAL bytes, so configuration requires at least `WAL_MAX_TX_FRAME_BYTES`
in `checkpoint.compact_after_bytes`.

Before every append, the worker computes with checked arithmetic:

```text
prospective_wal_bytes = wal_bytes + transaction_frame_bytes
prospective_wal_transactions = wal_transactions + 1
```

If either prospective value would exceed its configured threshold, the worker
synchronously compacts the current state before appending. The fresh WAL then
accepts the complete transaction. Equality is allowed and there is no
post-threshold overshoot. Because either threshold may bind first, checked
conservative upper bounds are:

```text
maximum_wal_bytes =
  min(
    checkpoint.compact_after_bytes,
    checkpoint.compact_after_transactions * WAL_MAX_TX_FRAME_BYTES
  )

maximum_wal_transactions =
  min(
    checkpoint.compact_after_transactions,
    floor(
      checkpoint.compact_after_bytes
        / TX_MIN_FRAME_BYTES
    )
  )
```

Evaluate the capped transaction-byte product without wrapping. Saturating
multiplication followed by the minimum preserves this bound: when the product
exceeds `u64::MAX`, the representable byte threshold is necessarily smaller.
That intermediate overflow alone does not reject configuration. Subsequent
file-size and recovery-memory sums, and prospective append increments, still
use checked arithmetic and must satisfy their respective limits.

These bound newly written WALs under the selected configuration; they are not
claims that every byte/count combination is reachable. An append that cannot
satisfy the preconditions is refused before live state advances.

Lowering either compaction threshold must not make an otherwise valid existing
namespace unreadable. Startup streams the complete existing WAL under the
fixed 1 GiB complete-file ceiling and the configured snapshot, record, and
per-transaction bounds, even if its WAL exceeds the new append thresholds.
Checksums, sequence ordering, and transition validation remain mandatory.
Before the next append, an over-threshold store requires compaction of the
recovered state. No new source progress is applied until that compaction and
append succeed. Recovery never allocates the whole older WAL; aggregate
memory admission still includes bounded replay state and transaction staging.

For an Ack-authorized transaction that requires pre-append compaction, the
retained batch remains owned and unresolved while compaction publishes the new
generation. Only then does the worker append and apply the progress transaction,
perform the sync required by policy, and release the batch. Compaction failure
enters the checkpoint-store failure path without appending the transaction,
advancing progress, or releasing the batch. A transaction that lands exactly
on a threshold need not trigger immediate second compaction; compaction occurs
before the next append or at the independently scheduled retention deadline.

Compaction proposes `new_generation = current_generation + 1` with checked
arithmetic; overflow fails before writing. The generation is stored inside the
snapshot for diagnostics and monotonic publication, not encoded in filenames.
The worker holds the separate namespace ownership lock throughout compaction
and pauses all WAL appends and mutations while preparing and publishing the
replacement. Source work remains subject to the existing retained-batch rules.

1. Finish required recovery and temporary cleanup before starting. Exclusively
   create `checkpoint.db.compact.tmp` in the same opened namespace directory,
   with no symlink following and least-privilege permissions.
2. Write a complete container header and snapshot of the current table,
   including any vetted retention removals, followed by an empty WAL section.
   Validate the complete immutable prefix and configured bounds, sync the file,
   and close it. Do not change the live table or release retained work yet.
3. Close the old data-file handle while retaining `ownership.lock`. Atomically
   replace `checkpoint.db` with the temporary file using the qualified platform
   replacement operation. Never truncate or overwrite the active file in place.
4. Sync the namespace directory. Only after successful durable publication may
   the filtered table become live. Open/validate the new `checkpoint.db` for
   appending, with the new `wal_offset`, zero WAL bytes/transactions, and next
   transaction sequence one. Never reuse a handle to the replaced inode.
5. Resume checkpoint work only after all these steps succeed. A failed sync
   poisons the store and requires storage remediation. Other recoverable
   failures after replacement may have changed authority: mark the live store
   unavailable and reopen through recovery before retrying mutation or
   publication. Do not append to the old file, assume rollback, or report
   successful compaction.

Before replacement, `checkpoint.db` remains authoritative. The replacement
contains all current logical state, so once its publication is durable the old
file is no longer needed. On qualified filesystems a crash during replacement
recovers the complete old or new file. There is no independently published WAL
and no retired generation pair to unlink. A successful publication never
reuses a generation; an unpublished attempted number can be retried only after
recovery establishes the active generation and cleans the temporary.

Disk admission covers the old complete file plus the replacement header and
snapshot while compaction is in progress. Recovery recognizes only the fixed
creation and compaction temporary names. Under exclusive ownership, after
validating `checkpoint.db`, replay, and the recovery barrier, remove a recognized
leftover temporary, treat already-absent as success, and sync the directory.
Never delete `checkpoint.db` or `ownership.lock`. Unexpected artifacts fail
closed for inspection. A cleanup failure blocks another publication and uses
bounded store retries when recoverable. A cleanup-sync failure poisons the
store; another fsync or reopen is not a repair. This protocol admits no normal
accumulation of retired files.

#### Recovery and publication barrier

Recovery holds exclusive namespace ownership throughout validation and the
barrier. An atomic replacement can remain visible after process exit without
its directory update being durable. Reading a complete `checkpoint.db` does not
by itself establish durable publication. Recovery never selects a temporary
file or an older generation to bypass a missing or corrupt authoritative file.

1. Open `checkpoint.db` through the validated namespace handle. Handle absence
   only through the exact first-publication rules; unreadable or incomplete
   authority fails closed.
2. Read its fixed 24-byte container header. Validate magic, version, flags, CRC,
   minimum `wal_offset`, checked arithmetic, and configured snapshot byte bound
   before reading or allocating the snapshot section.
3. Derive the expected namespace digest from the exact selected `checkpoint.id`.
   Read exactly `[24, wal_offset)`. Validate snapshot header, namespace digest,
   record-count and physical bounds, records, footer, and exact section end.
   The generation counter comes from this validated snapshot.
4. Replay complete WAL transactions incrementally from `wal_offset`, starting
   at sequence one. Validate all checksums, operation and sequence rules, and
   apply each transaction atomically to recovery state that is not yet live.
5. Classify only the mechanically incomplete final transaction at proven
   physical EOF as a discardable torn suffix. Corruption, impossible state,
   invalid section boundaries, and non-tail damage fail closed.
6. Sync the opened checkpoint namespace directory before relying on the visible
   file replacement. Until this recovery publication barrier succeeds, source
   reads, progress acceptance, tail repair, temporary deletion, and another
   publication remain blocked. File sync and engine-root sync do not replace it.
7. If necessary, truncate the allowed torn suffix to the absolute file offset
   `wal_offset + valid_wal_bytes`, using checked arithmetic, then sync the file
   before appending. Never truncate below `wal_offset` or modify the header or
   snapshot prefix. Finish recognized temporary cleanup and its directory sync.
8. Install recovered state and resume appends only through the validated active
   file handle, with the exact next sequence and WAL byte/transaction counts.

A failed synchronization barrier poisons the store and fails the receiver;
no protected work or sync-only retry is admitted afterward. Reopening is not
an escape from a known sync failure. The checkpoint store enforces this only
within an instance; it has no durable or process-wide poison history.
The receiver and lifecycle supervisor must preserve the terminal condition
outside that instance and block automatic reopen, including after startup
errors, reconfiguration, and supervisor-driven restart. This remains a
required integration gate.
Ordinary recovery after process interruption repeats validation and the barrier, but cannot prove that an
earlier process never observed a writeback error during the same boot. The
[terminal sync-failure contract](filelog-checkpoint-format.md#wal-append-failure-and-repair)
applies to first publication and compaction independently of
`checkpoint.sync_interval`. Read-only inspection does not grant mutation authority. File sync before replacement, tail-repair sync, and cleanup
sync are additional requirements. Platform crash qualification must cover the
replacement protocol and repeated process exits before its directory barrier.

Live WAL append failure distinguishes no-write, known-partial, ambiguous-write,
and append-success/sync-failure outcomes using the
[format repair contract](filelog-checkpoint-format.md#wal-append-failure-and-repair).
No retry appends after an unresolved partial frame.

Recovery never guesses from modification time when authority is ambiguous. An
unknown checkpoint format/envelope version fails the namespace closed. A stored
framing-profile incompatibility fails only the affected file unless corruption
prevents trustworthy record boundaries.

Fail-closed namespace recovery does not authorize automatic salvage. Production
qualification requires a supported exclusive procedure that can inspect and
validate bounded artifacts, preserve an evidence backup, and deliberately
reset the complete namespace with explicit replay or `start_at` consequences.
Restoring an older checkpoint file is not a Phase 1 recovery operation;
it requires separate review because it can roll progress back and duplicate
previously delivered data.

The whole-namespace reset procedure is a separately reviewed operations design,
not an implicit extension of ordinary recovery or the version-1 codec. Before
implementation it MUST define exclusion that does not depend on opening a
possibly corrupt namespace lock, durable no-replace publication of the complete
evidence backup before destructive action, preservation of the current
namespace directory while any lock inside it is held, generation/incarnation
rules that do not reuse published authority, required directory and parent
syncs, and recognized recovery for every interrupted reset step. Until that
design is approved and implemented, corruption remains fail closed and an
operator may inspect or copy evidence but MUST NOT delete, replace, or recreate
the namespace through an unsupported procedure.

### Checkpoint trust boundary

`engine.state_dir` and the checkpoint namespace are trusted host-local state. The
operator must prevent writes by untrusted principals and apply least-privilege local
file and directory permissions. Namespace and artifact access validates opened
objects and rejects symlink, reparse-point, non-regular-file, and replacement
substitution rather than trusting path text alone.

CRC and framing digests detect accidental corruption or incompatibility; they do not
authenticate state or protect against hostile replacement. Advisory paths, locators,
fingerprints, and failure evidence in health events may be sensitive. Their values are
bounded and emitted only through appropriately protected, sampled, and rate-limited
engine telemetry.

## Rotation and truncation

### Move/create

Suppose the active path has locator A. Rotation renames A and creates a replacement at
the original path with locator B.

The receiver:

1. Keeps A's logical identity, lease, descriptor, epoch, and progress.
2. Updates A's advisory path when evidence permits.
3. Independently discovers B.
4. If B validly reconnects its own separate exact-locator `Active` state, uses
   that state; otherwise recognizes B as A's move/create replacement, gives B
   a new identity at offset zero with clean framing, and does not apply
   `start_at: end`.
5. Reads A through its retained descriptor.
6. Reads B under its own source scheduling and progress.
7. Never gives B A's offset.

Same-filesystem or same-volume rename continuity comes from the locator. Cross-device or
cross-volume copy/unlink is a new identity.

Recognition follows A's distinguished matched-path binding rather than
requiring A to disappear from every included name. One ordered reconciliation
transition observes that path P stopped naming A and now names B. A may remain
independently eligible under another path such as `app.log.1`; it retains its
identity and reader. The rebound supplies replacement context to B's normal
matching hierarchy: an exact-locator `Quarantined` B remains quarantined, an
exact-locator `Active` B resumes its own state, and only B requiring a new
identity is registered at offset zero. B never inherits A's offset. Bytes
written to a newly registered B between creation and first reconciliation are
therefore read from offset zero. A B first observed after A is already
finalized, with no retained binding evidence, is an unrelated new file and
follows ordinary `start_at`.

### Late writes and finalization

A removed resident handle remains pinned. After each EOF, `rotate_wait` begins or
restarts. New bytes cancel the wait before framing continues.

Both confirmation paths require EOF inactivity and the framing, delivery, Ack,
and checkpoint conditions below:

| Path | Confirmation evidence |
| --- | --- |
| Still-linked resident file | A complete pass started after the initial missing pass finished and found no eligible name or locator presence. |
| Qualified resident unlink | Fresh zero-link evidence from the validated resident handle, rechecked at confirmation; no discovery event or qualifying pass required. |

A later coverage/policy failure invalidates discovery-derived confirmation.
One qualifying pass started after that failed pass finishes can restore it;
failure alone does not restart the sequence. Locator presence also blocks this
path until fresh qualifying evidence. Validated eligible reappearance cancels
pending disappearance, so a later miss starts a new sequence. New bytes restart
EOF inactivity; confirmation need not fit within `rotate_wait`.

The unlink shortcut is selected per opened object from backend qualification,
not configuration or filesystem type alone. Without that qualification or fresh
unlink evidence, use the ordinary path. Discovery coverage/policy/root blocks
and presence-only aliases do not block this shortcut. Presence still blocks
retention aging, and validated eligible reappearance can cancel before the
cutoff. This does not permit admission of unverifiable zero-link candidates.

The lifecycle owner processes already-delivered observations and failures,
including unfinished-pass evidence, before confirming permanent EOF. The latest
processed completed pass must qualify for the discovery-derived path. Serialize
confirmation against ordered delivery; an empty-channel check is insufficient.
Confirmed permanent EOF is the cancellation cutoff, before D17. Later
observations cannot undo terminal delivery or checkpoint work;
`RotatedFinalized` remains terminal.

The read/checkpoint worker is the sole originator of an
`update_progress(finalize = 0x01)` transaction. It may originate that operation
only when every precondition below holds:

1. The disappearance confirmation conditions above were satisfied when the
   lifecycle owner confirmed permanent EOF with the resident handle pinned.
2. The checkpoint record is `Active` at the exact expected epoch and applied
   committed offset.
3. The same validated handle observed EOF continuously through `rotate_wait`;
   any new byte canceled and restarted the wait.
4. Normal framing and any explicitly enabled, satisfied idle-flush rule have
   emitted every eligible record.
5. D17 has emitted and resolved any nonempty terminal pending frame, or has
   durably quarantined malformed input under `on_decode_error: fail`; no
   terminal source bytes remain unresolved.
6. The identity owns no unresolved source delta in the open batch, retained
   batch, or carry-over record and no completion or retry remains pending for
   such a delta.
7. Its final applied committed offset equals the source frontier eligible for
   finalization and its durable framing resume is `Clean`.

When the final record is in the retained batch, the matching Ack transaction may
carry its `update_progress` with `finalize = 0x01`. If the committed offset is
already current, a zero-delta finalization operation with
`new_committed_offset == expected_committed_offset` is permitted only when it
repeats the stored committed-frontier guard and already-`Clean` framing resume
bit-for-bit. In either case, the finalization transaction is
filesystem-synced before the descriptor is closed and the runtime lease is
released, even when ordinary Ack progress uses a nonzero sync interval.

The finalization WAL append is a second boundary: an append already started or
with unresolved outcome follows the pending-write and sync-failure protocol.
Never assume rollback because synchronization has not completed; a complete
valid transaction may survive recovery before its required sync finishes.

The ordering around non-Ack outcomes is:

- an open batch containing this identity is sealed and resolved before
  finalization;
- a retained batch or carry-over keeps the identity and descriptor pinned;
- aggregate Nack retains the same batch during initial retry and default paused
  periodic retries, and cannot finalize;
- retry exhaustion under `fail` leaves the identity
  unfinalized and terminates the receiver;
- `drop_and_continue` may finalize only after its explicit-loss progress
  transaction is atomically applied and synced;
- drain may complete finalization only if these same preconditions and
  completion steps finish within its deadline; otherwise the durable record
  remains `Active` and the drain reports the unresolved rotated source; and
- D17 terminal emission follows ordinary Ack-gated progress before finalizing;
  a decode-fail quarantine is synced as `Quarantined`, closes the descriptor,
  releases the lease, and never also writes a finalizing progress operation.

`rotate_wait` is an inactivity heuristic, not writer fencing. Writes after finalization
can be missed.

If A's descriptor was already evicted before unlink or delete-pending state, portable
reopen is impossible. The receiver reports the limitation and does not claim
late-write capture or silently finalize the identity. After the
[descriptor-free disappearance containment](#removal-and-pinned-descriptors),
the durable record remains `Active` and unchanged without retaining a logical
reader, runtime lease, or rotation-finalization veto. Exact-locator
reappearance may reconnect it; otherwise ordinary retention or audited
administration may eventually remove it.

Waiting for a qualifying pass can be indefinite under churn, coverage failures,
backpressure, or slow filesystem operations. Retained framing state remains
charged to memory limits. Startup descriptor-budget checks include the discovery
directory and both transient slots as well as resident and other required handles;
this accounting does not reserve OS capacity against other components.

Pinned removed handles consume `max_open_files` slots and are never eviction
victims. Descriptor pressure pauses or refuses new descriptor admission and
uses bounded environmental backoff. Phase 1 defines no implicit
deadline-triggered loss policy: `rotate_wait`, drain timeout, or capacity
pressure cannot close a pinned handle and convert unresolved source bytes into
noncapture. A future configured loss policy would require separate review.

The receiver reports pinned-handle count, oldest pinned age, and a distinct
high-severity saturation reason so operators can distinguish rotation capture
pressure from ordinary open-descriptor saturation. Deployment guidance sizes
`max_open_files` for simultaneously active readers plus expected concurrent
rotations.

### POSIX move/create

POSIX locators use device and inode evidence obtained from the handle. An unlinked file
remains readable through a retained descriptor. Rename or unlink alone does not revoke
the reader.

The receiver does not rely on path reopen after unlink. It never treats inode identity
as permanent across deletion and reuse.

### Windows move/create

Windows locators use volume serial plus 128-bit file-ID evidence from the handle. The
receiver requests compatible read/write/delete sharing so ordinary rotation can rename
or delete-pend while the handle remains open.

Compatible name removal does not close the reader. Incompatible writer sharing can
prevent open, rename, or continued access. A temporary sharing violation uses
bounded environmental backoff and does not quarantine the identity. The exact
platform error is reported, and no unread bytes are checkpointed.

### Copytruncate

Copytruncate has an unavoidable observation gap. Bytes appended after the copy but
before truncation may exist in neither the copied file nor the truncated original by the
time the receiver observes it. Truncate and regrow between observations may look like a
normal append.

No platform receives a lossless copytruncate claim.

Observable truncation includes:

- current size below committed offset;
- current size below an uncommitted reader frontier;
- fingerprint-prefix mismatch; or
- stable evidence proving stream replacement or reset.

The receiver never advances over unacknowledged bytes.

### `on_truncate: fail`

The receiver stops old-stream reads and satisfies the
[unresolved-delta invariant](#universal-unresolved-delta-ordering). Only after
every prior old-epoch delta reaches its terminal policy and authorized progress
is applied does it persist and sync quarantine for the exact `file_id`. An
aggregate Nack delays quarantine while retry is pending, including indefinite
delivery pause under the default policy. Explicit retry exhaustion under `fail`
terminates the receiver without changing lifecycle. A crash may
make source bytes destroyed
by truncation unreconstructable, but no transition deliberately invalidates the
current retained batch.

Restart and configuration reload preserve quarantine.

### `on_truncate: read_new`

The receiver:

1. Stops old-epoch reads.
2. Seals and resolves every open, retained, or carry-over old-epoch delta under
   the [unresolved-delta invariant](#universal-unresolved-delta-ordering).
3. Invalidates only speculative state not owned by a resolved delta.
4. Computes the next file epoch with checked arithmetic without applying it.
5. Uses an evidence-only handle probe to derive the bounded fingerprint from
   the validated replacement stream; these bytes do not enter decoding,
   framing, or a batch.
6. Persists and syncs one `reset_after_truncate` that atomically installs the
   new epoch, zero offset, empty guard, clean framing, and replacement
   fingerprint.
7. Treats offset zero as a new stream for BOM handling.
8. Emits a high-severity intentional-reset event.
9. Begins collection reads for replacement bytes only after durable reset.

Only a completion from an attempt that was already terminal before the epoch
reset is stale. The receiver never increments the epoch merely to reject the
currently retained old-epoch completion.

## Backpressure, cancellation, and lifecycle

### Backpressure

Every queue, map, descriptor pool, candidate population, reader, source turn, decoder,
framer, batch, delta set, retry, and checkpoint transaction is bounded.

When downstream send blocks:

- the async task races the send against incoming control;
- control has biased priority;
- the worker eventually fills the bounded handoff channel and in-flight window
  and stops source reads;
- unread bytes remain in source files; and
- no hidden unbounded queue absorbs overload.

A closed route produces a typed non-success. Closure of a required subscriber
for an accepted attempt produces aggregate Nack and bounded retry; failure
before accepted publication, including `NoRoute`, consumes the same bounded
attempt/backoff budget and then applies `on_retry_exhaustion`. The default pause
continues periodic delivery attempts without admitting more source content.
Neither failure outcome authorizes progress; only Ack or the explicitly selected
exhaustion loss policy does.

The receiver exposes aggregate backlog and durability-lag estimates alongside
pause duration: observed unread source bytes, oldest observed unread age, and
applied-but-not-durable source progress. These use existing bounded observations,
not additional I/O during backpressure. Coverage and observation age accompany
the estimates so unknown data is not mistaken for zero exposure. Source backlog
and replay exposure are distinct; neither is a prediction of data loss. The
[conformance telemetry contract](filelog-receiver-phase1-conformance.md#backlog-and-durability-lag-semantics)
defines accounting, threshold events, and qualification requirements.

### Lifecycle states

| State | Required behavior |
| --- | --- |
| Starting | Construct bounded channels and workers; do not read |
| Waiting for ownership | Report alive, acquire namespace lock with bounded retry; do not load/read |
| Recovering | Load and validate durable state; fail closed |
| Reconciling | Produce initial complete or incomplete inventory |
| Running | Admit, read, frame, batch, emit, and checkpoint |
| DeliveryPaused | Retain the in-flight batch(es), stop source intake and new-slot dispatch, retry exhausted slots at `retry.max_backoff`, and service lifecycle control |
| Draining | Stop new discovery/admission/reads; finish bounded delivery and sync |
| Forced shutdown | Cancel workers and stop without advancing uncommitted progress |
| Terminal | Release local resources possible without unbounded wait; report outcome |

Controller `Ready` currently means pipeline construction succeeded. It does not
prove that receiver runtime tasks have started, or that filelog owns the namespace,
completed recovery, reconciled sources, or is actively collecting.
[Receiver startup readiness and exclusive-source rollout support](https://github.com/open-telemetry/otel-arrow/issues/4049)
tracks readiness gating on namespace ownership and successful checkpoint recovery,
including safe replacement when the old receiver still holds the namespace lock.
Until that integration is available, controller `Ready` must not be interpreted as
Filelog startup completion. Startup readiness is distinct from ongoing receiver
health.

### Startup

Startup order is:

1. Parse and validate configuration; require the engine to establish and supply
   the [stable durable state root](#stable-engine-state-root) before proceeding.
2. Create bounded channels and fixed workers.
3. Enter waiting-for-ownership.
4. Acquire the checkpoint namespace lock.
5. Recover durable state fail-closed.
6. After workers and the recovered store are ready to schedule safely, signal
   receiver startup readiness through the required #4049 integration. This does
   not wait for a complete inventory, an eligible file, or first publication.
7. Start initial reconciliation.
8. Resolve identities.
9. Acquire runtime leases.
10. Durably register new identities.
11. Start source scheduling.

No source byte is read before registration or recovery establishes durable progress.
Exclusive-source replacement uses stop-before-start: confirm old workers have
terminated and namespace ownership is released before starting the replacement
worker set. Safe rollout and meaningful startup readiness require #4049 engine
integration before Phase 1 qualification; controller construction-only Ready
cannot substitute for it.

### Control responsiveness

The async task polls lifecycle control with biased priority over worker handoff and
downstream completion. A blocked downstream send is directly raced with newly arriving
control, not only with a precomputed deadline.

Workers receive cooperative cancellation independently of bounded command-channel
capacity. They check it between bounded work units.

### Worker termination and process-fatal join timeout

Phase 1 requires engine integration for bounded worker termination and a
process-fatal escalation path before release. A receiver-local error or a
successful cancellation request is not sufficient. This is a required contract,
not a claim that the current engine already supplies it.

Delivery drain and worker termination have separate deadlines. Delivery drain
ends at the earlier of the engine delivery-drain deadline and `drain_timeout`.
On completion or expiry of that phase, stop delivery work and request cooperative
worker cancellation. The first cancellation request starts one fixed
`worker_shutdown_timeout` deadline shared by all started workers. Direct Shutdown
or terminal startup/runtime failure starts this phase immediately. Subsequent
lifecycle commands never reset either active deadline; partially started worker
sets follow the same rule. Termination observation and joining must not block
the async runtime on an unbounded synchronous join.

The proposed worker timeout defaults to 5s, separately from the 10s delivery-drain
default. The local total stop bound is at most the delivery-drain budget plus
this worker-termination budget, excluding the stated kernel termination limit.
The engine integration must provide this separate cleanup allowance rather than
spend it waiting for downstream Ack. Any stricter process hard-stop deadline is
an engine termination decision, not evidence of a stuck worker. A receiver that
exhausts its delivery-drain budget but whose workers terminate within their own
budget reports drain timeout, not `filelog_worker_join_timeout`. No successful
drain or checkpoint advancement is synthesized to meet either deadline.

Before reporting successful drain or permitting an in-process replacement to
create workers, the engine must have confirmation that every worker from the
old instance has terminated and its joins have completed. If any worker has not
terminated by the worker-termination deadline, latch a typed process-fatal
`filelog_worker_join_timeout`. The latch blocks receiver replacement and new
runtime-generation promotion in that process, and invokes the engine's
process-termination path. It cannot be cleared by a late worker exit or routed
through ordinary receiver restart/backoff. The termination path must not wait
again for the stuck worker, a full channel, or downstream completion. Reporting
is best-effort and bounded; telemetry delivery is not a condition for escalation.
A controller that cannot enforce this path cannot qualify Phase 1 Filelog.

Dropping a join handle never counts as releasing memory, descriptors, runtime
leases, or namespace ownership. Resources that a surviving worker can still use
remain owned and accounted until that worker actually exits. In particular,
namespace exclusion must remain effective while any old worker can access its
checkpoint store; the async task must not unlock it to enable replacement.
Successful cleanup and namespace release require quiescent worker access.

This policy deliberately makes a failed worker join fatal to the entire engine
process, including unrelated pipelines. It prevents repeated in-process
replacement from accumulating abandoned worker sets. The engine still cannot
guarantee interruption of an uninterruptible kernel filesystem call or immediate
OS resource reclamation after requesting process termination. A supervisor must
not assume that an exit request proves resource release; any new process must
acquire namespace ownership through the ordinary exclusive-lock protocol before
accessing checkpoint state. No timeout or termination request authorizes
checkpoint advancement or successful-drain reporting.

### Normal drain

On `DrainIngress` while downstream remains live:

1. Stop discovery and new admissions.
2. Capture each reader's current provisional source frontier and stop ordinary tail
   scheduling and advancement beyond it.
3. Cancel ordinary pending descriptor acquisition. Do not require a pathname
   reopen to frame bytes already acquired from a validated file epoch.
4. Process retained input only up to those captured frontiers, including
   complete records buffered for a reader whose descriptor was evicted or
   whose reopen is in backoff. Deliver and checkpoint them under the original
   file identity. This does not authorize reading replacement bytes, ignoring
   a confirmed validation failure, or reattaching a detached reader.
5. Apply a partial-record flush only when the existing EOF-gated idle-flush condition
   is already satisfied.
6. Seal and flush a nonempty open batch when window capacity permits.
7. Await terminal completion and apply Ack/Nack policy for all retained batches
   in window order, committing any contiguous authorized head prefix (Acked or
   explicitly loss-authorized under `drop_and_continue`). During drain, a Nack
   suppresses scheduling retry backoff. If that Nack exhausts
   `retry.max_attempts` on an already-in-flight attempt, including when
   `retry.max_attempts` is `1`, `on_retry_exhaustion` still applies: `fail`
   terminates without advancing uncommitted progress, `drop_and_continue`
   authorizes that slot for ordered commit, and `pause` retains the slot
   without scheduling periodic retries. Any slot that stays unauthorized leaves
   itself and all later batches uncommitted.
8. If a carry-over exists, seed the next batch from its retained representation
   without rereading once a window slot frees, emit it, and await its terminal
   Ack/Nack policy.
9. Sync all outstanding applied progress to the durable frontier.
10. Measure and report every recoverable uncommitted byte as pending, including an
    incomplete source unit or unresolved BOM probe.
11. Complete an already-eligible rotation finalization only under the full
    finalization preconditions; drain does not shorten `rotate_wait` or invoke
    permanent EOF for an ordinary live reader.
12. Stop delivery work and request cooperative worker cancellation, starting the
    separate fixed worker-termination budget. This phase is also entered on
    delivery-drain timeout; it does not require a later Shutdown command.
13. Confirm termination and join every started worker within that budget. Keep
    worker-accessible state, leases, and namespace exclusion owned until access
    ceases. A missed worker deadline follows process-fatal escalation.
14. Release remaining volatile buffers, descriptors, and runtime leases after
    worker access has ceased. Worker-local cleanup may occur as part of its exit;
    no async-side early release may invalidate resources it can still use.
    Any future recovery reconstructs uncommitted work from durable progress.
15. Complete namespace ownership release after worker checkpoint access has ceased.
16. Report the drain outcome only after joins and cleanup. Report success only
    if delivery-drain requirements completed; otherwise retain the timeout/failure
    outcome even when worker termination succeeds.
17. Exit.

The effective delivery-drain deadline is the earlier of the engine drain
deadline and `drain_timeout`; it does not consume the separate worker budget. Drain does not read bytes appended after its captured frontiers and
does not synthesize a completion or Ack at the deadline. Expiry leaves unacknowledged
offsets unchanged. If a pinned rotated descriptor still owns unresolved bytes,
the receiver reports drain failure/timeout rather than successful finalization.
A forced process exit may then close the OS handle, but it does not advance or
mark those bytes captured. Drain-only rewind permits restart reconstruction
when the source remains reopenable; it never invokes D17 for a live identity.

A cleanly drained receiver normally does not receive `Shutdown`. Cleanup never waits
for it.

### Direct or forced Shutdown

Direct `Shutdown` is always handled, even when no prior drain command arrived. The
receiver:

- stops reads and emission attempts immediately;
- cancels retry backoff;
- does not advance unacknowledged progress;
- requests cooperative worker shutdown;
- may release early only resources that surviving workers cannot access;
- confirms worker termination within the fixed worker-termination budget, or
  escalates through the process-fatal join-timeout contract;
- releases remaining leases and namespace ownership only after worker access
  has ceased; and
- exits only under the resulting shutdown outcome, never reporting a successful
  drain while a worker survives.

### Source readiness limitation

Slow or blocked discovery delays new sources but does not stop already admitted readers
unless shared receiver-wide delivery or checkpoint state is blocked. A source is not
considered ready merely because the controller task is ready.

## Failure containment

Failure classification is normative and based on the failing operation and
evidence, not merely an OS error number:

| Class and examples | Containment | Required result |
| --- | --- | --- |
| Worker does not terminate by the worker-termination deadline | Engine process | Latch `filelog_worker_join_timeout`, block replacement and generation promotion, and initiate process termination; retained worker resources are not declared released |
| Record policy: oversize under split/truncate; malformed input under preserve_raw/replace | Record | Apply configured bounded record policy and telemetry |
| Transient descriptor pressure: `EMFILE`, `ENFILE` | Receiver-local admission | Pause new opens, preserve state, and use bounded environmental backoff; never quarantine |
| Transient source/environment: `EAGAIN`, source-side `ENOSPC`, temporary permission or sharing violation, retryable I/O, temporary filesystem or mount unavailability | File, traversal root, or probe operation | Preserve progress and candidate/reader state, reprobe with bounded environmental backoff, and keep other eligible sources running; never directly quarantine |
| Deterministic decode failure under `on_decode_error: fail` | File | Durable quarantine at the earliest failing source unit |
| Deterministic truncation under `on_truncate: fail` | File | Durable quarantine |
| D17 terminal frame under `preserve_raw` or `replace` | Record | Emit with terminal-unterminated evidence; advance only after matching aggregate Ack |
| D17 terminal malformed input under `on_decode_error: fail` | File | Durable quarantine without advancing over the malformed source unit |
| Deterministic identity or recovery mismatch under `identity.on_recovery_mismatch: fail` | File | Durable quarantine |
| Stored framing-profile version or digest incompatible with selected configuration | File | Fail closed without new identity or `skip_to_end`; require audited removal or separately designed migration |
| Another per-file integrity failure | File | Quarantine only if an explicit normative rule in this specification names it; otherwise fail or retry in its documented domain |
| Ambiguous identity under a non-fail mismatch policy | File | New identity and configured initial anchor; never inherit uncertain progress |
| Runtime lease timeout | File | Do not start a duplicate reader |
| Aggregate downstream Nack | Receiver-wide batch | Retain and retry uniformly within delivery bounds |
| Retry exhaustion | Receiver-wide delivery | Apply `on_retry_exhaustion`; default observable pause with periodic retries and no new source reads |
| Invalid startup topology/configuration | Receiver | Fail before source admission; downstream permanent-refusal handling is deferred until typed Nack metadata survives end to end |
| Recoverable checkpoint append/compaction I/O failure, including checkpoint-side `ENOSPC` without a failed sync | Receiver | Bounded consecutive store failures, then terminal; never per-file quarantine |
| Failed required checkpoint file or directory sync | Receiver | Poison the store and fail immediately; no sync-only retry or automatic reopen; require explicit storage incident recovery |
| Structurally complete checkpoint CRC failure, namespace mismatch, impossible transition, or other checkpoint/namespace corruption | Receiver startup or receiver | Fail closed; never quarantine one file and never recover an automatic WAL prefix |
| Namespace lock timeout | Receiver startup | Terminal without reading |
| Lease-registry integrity failure | Receiver | Fail closed |
| No partial-state slot available | Reader admission | Park before source reading; preserve admitted work and expose capacity waiting; no quarantine or checkpoint advancement |
| Partial-state allocation exceeds its reserved slot or accounting invariant fails | Receiver | `partial_state_accounting_failure` and forced cleanup before out-of-budget allocation; no unauthorized progress |
| Worker failure | Receiver | Terminal; do not invent progress |
| Downstream closure or pre-publication `NoRoute` | Receiver-wide batch or receiver lifecycle | Aggregate Nack after accepted publication, or typed route error before acceptance; both consume bounded attempts and apply `on_retry_exhaustion` at exhaustion, never Ack |

Environmental retries use one bounded state entry per affected locator,
traversal root, or receiver-global descriptor condition:

```text
delay(failure_count) =
  min(250ms * 2^(min(failure_count - 1, 7)), 30s)
```

Arithmetic and deadline addition are checked. Success clears the failure count.
At the 30-second ceiling, reprobe may continue at that bounded rate while the
condition remains environmental; repeated failure alone does not reclassify it
as deterministic quarantine.

Per-file quarantine preserves actionable reason, operation, locator/evidence context,
and source error chain in bounded state and rate-limited health events. It never turns a
file failure into silent progress.

## Platform requirements

The semantic and durable representations below are normative for portability.
Initial Phase 1 release qualification requires the Linux behavior and evidence.
The macOS and Windows subsections constrain later implementations but do not
block that first Linux-qualified delivery.

### Common behavior

Linux, macOS, and Windows provide the same logical contracts for:

- candidate probes that do not block indefinitely;
- handle-derived regular-file evidence;
- opaque durable identity;
- exact-locator guarded recovery;
- bounded advisory paths;
- descriptor residency and reopen validation;
- per-file ordering;
- move/create replacement separation;
- copytruncate limitations;
- Ack-gated progress;
- fail-closed recovery; and
- lifecycle cancellation.

Platform-specific APIs may differ, but they do not change logical identity or progress.

### Linux

Linux uses close-on-exec `O_PATH` probes and handle-derived device and inode
locator evidence. Non-following probes reject final symlinks when
`follow_symlinks: false`; following mode resolves and validates the target
instead of applying `O_NOFOLLOW` unconditionally. `fstat` or equivalent must
prove a regular file before reopening the pinned object for reading through
trusted `/proc/self/fd`. The read handle uses nonblocking, close-on-exec flags;
its type and locator are checked again. The conversion requires the shared
transient source-open allowance and never reopens the candidate pathname.
Open unlinked files remain readable through resident descriptors.
Checkpoint publication uses same-directory atomic rename and file and directory sync.
Opening or creating a namespace path component additionally syncs its immediate
parent before relying on that component; syncing the new child alone does not
make its name durable after an earlier creator crashes before its parent sync.

Validation covers FIFO and device candidates, rename, unlink, late writes, inode
reuse guards, both symlink policies, cycle handling, permission failures, torn
writes, and directory-sync fault points.

### macOS

macOS uses nonblocking, close-on-exec probes and handle-derived device and
inode evidence with the same logical regular-file and selected-follow-policy
rules as Linux. APFS and platform path behavior receive native validation
rather than being assumed from Linux results.

Validation covers rename/unlink continuity, symlink aliases, native path bytes,
descriptor eviction, durable namespace-parent creation, checkpoint replacement,
and crash-recovery fault points.

### Windows

Windows uses volume serial plus 128-bit file-ID evidence obtained from the opened
handle. This is required for ReFS correctness. The receiver applies
`FILE_FLAG_OPEN_REPARSE_POINT` only for the non-following path, follows links
according to the enabled policy otherwise, and validates regular-file type and
reparse state from the opened handle. It preserves native UTF-16 advisory paths.
If the required volume/file-ID locator cannot be obtained, the candidate is not
registered or read and a bounded per-file health event is emitted; Phase 1
does not substitute an `Unspecified` durable locator.

Tail handles request compatible read, write, and delete sharing. Writers that deny
shared read access remain unsupported without a separately scoped capture mechanism.

Checkpoint publication can use `ReplaceFileW` for replacement and
`MoveFileExW` with write-through semantics for first publication. Handles are closed
before replacement. Absolute extended-length paths preserve long drive and UNC forms.
Errors that may have changed one or both names make the live store unusable until reopen
re-establishes authority.

Rust standard filesystem APIs do not provide the same directory-handle sync used by
Unix in this design. After syncing the temporary file, Windows directory sync is a
documented no-op. Atomic replacement remains required, but power-loss durability of the
directory entry relies on filesystem metadata journaling.

The design does not claim equal Windows crash-durability evidence until platform
power-cut or equivalent fault testing demonstrates it. Ordinary CI rename and fault-
injection tests are necessary but not sufficient for that stronger claim.

Windows validation covers:

- non-regular candidates and both reparse-point follow policies;
- NTFS and ReFS identity where available;
- compatible rename;
- delete-pending/name removal;
- late writes;
- incompatible sharing;
- first checkpoint publication;
- replacement of existing authority;
- long paths and UNC forms;
- interrupted compaction and cleanup;
- namespace-lock contention; and
- reopen after ambiguous publication errors.

### Unsupported filesystem assumptions

Network shares and filesystems with weak, unstable, or nonlocal locator and advisory-
lock behavior require separate contracts. Phase 1 does not infer their correctness from
local Linux, macOS, or Windows validation.

Some overlayfs configurations can change the observed device/inode pair during
copy-up. Treat a selection or reopened-handle mismatch as failed continuity
validation; do not accept the new locator implicitly. The exact behavior depends
on the layer filesystems and mount options, so generic Linux tests do not qualify
every overlay configuration.

Detailed resource-admission models, telemetry semantics, validation cases, and
normative examples are owned by the
[Phase 1 conformance specification](filelog-receiver-phase1-conformance.md).
