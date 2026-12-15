# Filelog configuration

This module checks Filelog settings and prepares them for the receiver. It does
not open files or start reading logs.

See the [Phase 1 spec][settings] for all settings, defaults, and accepted values.

## Experimental Linux receiver

The experimental receiver reads **multiple files on Linux**, including files
discovered after startup, in-place truncation (`copytruncate` with
`rotation.on_truncate: read_new`), and rename+recreate log rotation (such as
kubelet container log rotation). It does not yet support multiple destinations
or multi-core collection.

### Set up the receiver

- Build with `--features experimental-filelog` to enable
  `urn:otel:receiver:filelog`.
- Set `engine.state_dir` to a persistent directory for checkpoints. Follow the
  [state directory requirements](../../../../../../docs/state-directory.md)
  for its path and permissions.
- Run the receiver's pipeline on one core.
- Connect it directly to one destination that reports acceptance (Ack) or
  refusal (Nack). See [Using a topic exporter](#using-a-topic-exporter) below
  if that destination is a topic.

Put these settings in the Filelog receiver's `config` block:

```yaml
include: [/var/log/my-app/*.log]
exclude: [/var/log/my-app/debug.log]
start_at: beginning
include_file_metadata: path
```

Use absolute filenames or patterns in `include`; multiple entries are supported.
Exclusion wins over inclusion. Overlapping includes and hardlink aliases do not
create duplicate readers for an admitted file.

In a fresh checkpoint namespace, this example reads matching files from their
beginnings. Periodic discovery continues after admission and picks up new matches.
On restart with the same stable files and checkpoint namespace, each file resumes
at its own saved source-byte offset, even if `start_at` changes.

Keep these settings at their defaults; other values are not supported by this
experimental receiver:

| Setting | Required value | What it means |
| --- | --- | --- |
| `follow_symlinks` | `false` | The file itself must not be a symlink. Its parent directory may be a symlink. |

### Rotation and truncation

- **Rename and recreate (move/create):** when an admitted file is renamed away
  and replaced by a new inode, discovery admits the replacement immediately at
  byte zero (regardless of `start_at`) while keeping the open rotated descriptor
  pinned so both files can read concurrently. Once discovery confirms
  disappearance across two complete passes and the rotated descriptor stays at
  continuous EOF for `rotation.rotate_wait`, Filelog flushes any unterminated
  trailing record, waits for downstream Ack and durable checkpointing, and
  finalizes the rotated record as `RotatedFinalized`. If the original inode
  reappears at an eligible path before finalization, discovery cancels the
  pending disappearance, unpins the reader, publishes the updated binding path,
  and continues reading. If an evicted reader loses its descriptor before
  disappearance is confirmed, Filelog emits
  `filelog_receiver.rotated_without_handle`, detaches the reader, and keeps the
  checkpoint record `Active` so it can reconnect if the file returns.
- **In-place truncation (`copytruncate`):**
  - `rotation.on_truncate: fail` (default) stops the receiver fail-closed at the
    last durable offset when a file shrinks below its current read offset or
    changes in place (without yet persisting a durable quarantine record).
  - `rotation.on_truncate: read_new` isolates the reset to the truncated file,
    drains and checkpoints already-framed old-epoch records, persists a synced
    `ResetAfterTruncate` epoch increment back to offset zero with the new prefix
    fingerprint, and continues reading from byte zero.

### Idle partial flush

- **`framing.force_flush_period`** (default `0s`): When set to a nonzero
  whole-millisecond duration strictly less than `rotation.rotate_wait`, an
  EOF-gated idle timer flushes buffered multiline records and unterminated
  physical lines after `force_flush_period` of inactivity. If new bytes arrive
  before the deadline expires, the timer is cancelled and framing continues
  normally. Leave at `0s` to disable idle flushes.

### Startup and readiness

Before reporting Ready, Filelog recovers its saved checkpoint state and checks
the process's soft file-descriptor limit. It needs room for
`limits.max_open_files + 11` descriptors (523 with the defaults) and warns when
that requirement exceeds 80 percent of the limit.

**Ready does not mean that matching files have been found yet.** File discovery
can finish after readiness is reported.

### Reading, delivery, and restart

Ready files receive bounded round-robin reading turns. `limits.max_open_files`
caps resident handles independently of the number of tracked files; unfinished
records retain their own framing state when a handle is closed and reopened.
EOF reprobes are independent of directory discovery. Pending candidates and
tracked identities remain bounded by their configured limits.

Filelog keeps up to `batch.max_in_flight` receiver-wide sealed batches in flight
at once (default `1`, range `1..=64`), and each batch may contain records from
several files:

- **Ack:** releases the batch's payload buffers immediately and authorizes
  checkpointing once every earlier in-flight batch has been checkpointed.
- **Nack:** pauses new reads and new-batch dispatch while retrying the retained
  batch during normal operation.
- **Window full:** further reads remain paused until the oldest batch commits.

Ack applies the batch's per-file progress together; a Nack advances none of those
offsets. Retried batches are not reread or reframed. Slow downstream delivery
therefore pauses all files, discovery traversal, and source probes until delivery
can progress. A full tracked-file table defers new identities without preventing
validated recovery of existing ones, including before any readers have been
rediscovered after restart. This slice does not remove tracked history
automatically.

With `batch.max_in_flight > 1`, checkpoint progress still advances strictly in
window order, but retries can reorder downstream delivery across in-flight
batches. A restart or drain timeout while an earlier batch is unacknowledged
resumes from each file's last contiguous committed offset and can replay
already-Acked later batches.

During graceful shutdown, Filelog stops new reads and admissions, settles any
outstanding registration write, and finishes processable buffered records from
all admitted files. Buffered data requiring a file reopen or continuity
revalidation is left for source-byte replay from its saved checkpoint after
restart. Replay requires the source bytes to remain available and pass the
normal identity and continuity checks.

Processable already-owned data may drain within its existing memory
reservations even under hard process pressure. It waits until the earlier of the
engine's shutdown deadline and `drain_timeout`. If that time expires,
unacknowledged bytes (and any already-Acked batches behind an unacknowledged
earlier batch) remain available for replay after restart. A Nack during shutdown
does not trigger a resend. Previously acknowledged progress follows its
configured checkpoint sync deadline.

### File and directory checks

Sources must be regular files. With one literal include, Filelog checks that path
directly; unrelated directory entries do not consume its lookup budget. Multiple
includes and wildcard patterns use bounded scanning and candidate selection.
Incomplete scans never authorize removal of saved progress. Overflow candidates
can be reconsidered on later passes.

An unavailable include directory does not block a validated file under another
healthy include directory. Required exclusion checks still apply to every
candidate. Identity checks normally yield between bounded steps so admitted
files can continue reading. If checkpoint compaction repeatedly invalidates an
admission, the receiver temporarily pauses existing readers until that admission
completes. Control handling and downstream backpressure remain active during
this bounded-step admission work.

Discovery repeats after `discovery.reconcile_interval`, with the configured
jitter, after the previous pass and its admission handoffs finish. Changed or
temporarily unavailable candidates are checked again on later passes. Persistent
scan failures produce a warning at most once per minute. New-file latency is not
guaranteed when traversal, memory, tracked capacity, or delivery is blocked.

Delivery pressure can interrupt an in-progress scan. The next pass starts
traversal again, so frequent interruptions during sustained ingestion can
repeatedly prevent a complete inventory and delay matches beyond the visited
prefix. Positive evidence from an incomplete pass can still admit files, but
cannot authorize disappearance or removal. This receiver does not promise a
bounded discovery latency under that workload.

### Admission-time blocked identities

`identity.on_recovery_mismatch: fail` remains supported. When admission detects
an identity or recovery mismatch, Filelog durably quarantines the candidate
using the configured identity policy instead of stopping healthy files. It
settles any pending quarantine write before continuing, including during drain.
The quarantined identity consumes tracked capacity but gets no reader and
publishes no records.

An already quarantined identity or one with an incompatible stored framing
profile is also skipped without stopping other files. Its retained checkpoint
record is unchanged: Filelog does not advance its offset, automatically reset
its identity, or replace its framing profile. Healthy identities continue
reading and later candidates can still be discovered, subject to the existing
capacity and delivery limits. Repeatedly blocked candidates do not retain
priority over candidates already waiting for admission.

Quarantine persists across restart. A profile-incompatible identity remains
blocked while its stored profile differs from the selected configuration.
Recovery requires inspection of the retained state and appropriate operator
action, such as restoring a compatible framing configuration or audited state
removal or migration. Administrative recovery tooling is not included in this
receiver; a restart alone does not clear these conditions.

`filelog_receiver.admission_blocked` warnings include an opaque checkpoint
`file_id` and `failure_reason`, but no source path or log contents. One shared
warning budget limits admission warnings to at most one per minute per running
receiver, so additional blocked identities can be suppressed within that interval.

If another Filelog receiver in the same process already owns a file, this
receiver skips that file and checks again on later discovery scans. It
continues collecting other eligible files.

After the other receiver releases the file, this receiver uses its own
checkpoint and identity recovery rules. It does not inherit the other
receiver's position. The configured `start_at` policy applies only if the
file is new and unrelated to any of this receiver's saved identities.

Filelog reports `filelog.local_locator_conflict` at most once per minute
per receiver, independently of the admission warnings above. A conflict
with the receiver's own lease is an invariant failure. It stops the receiver,
as do lease-registry integrity failures, checkpoint corruption and required
sync failures. None of these failures results in per-file quarantine.

This containment applies to admission only. Decode failures, `on_truncate: fail`
quarantine, and broader runtime failure containment remain outstanding work.

### Source reopening and remaining limitations

A parent directory may be a symlink. Filelog uses the verified directory for
discovery and reopening, but keeps the configured path in exported file
metadata. Before first reading the file and on each reopen, it refreshes the
exclusion-root mappings and checks the opened file's identity before allowing
reads. Ordinary reads reuse that validated handle.

On a later reopen:

- If the file is now excluded or its parent directory has been replaced,
  Filelog stops and preserves the last durable offset.
- If an exclusion mapping cannot be verified, Filelog retries with backoff
  rather than reading a file it cannot safely check.

This is an experimental milestone, not complete Phase 1 support. Exclusion
retirement, automatic history retention/pruning of finalized records, and
broader failure-containment integration remain unsupported (finalized rotated
records continue to count toward `limits.max_tracked_files`). A changed parent
directory can block discovery until the receiver is restarted; restart still
requires normal identity and continuity validation.

### Using a topic exporter

For a direct connection to `exporter:topic`:

1. Set the destination topic's `policies.ack_propagation.mode` to `auto`.
   The default, `disabled`, is rejected because its Ack only confirms that the
   topic accepted the data, not that a subscriber handled it.
2. Use automatic topic implementation selection and one balanced subscription
   group. This lets the controller select a balanced-only topic. Broadcast
   and mixed topics are rejected.
3. Ensure a subscriber is running. Without one, a publish awaiting
   acknowledgement can time out, and Filelog does not checkpoint those bytes.

These configuration checks apply to the direct connection from Filelog; they
do not validate an entire downstream pipeline.

## What configuration prepares

`Config::from_json` reads the settings supplied by the engine. Unknown fields
and unsupported values are rejected. Errors identify the affected field. Byte
sizes and durations use the shared parsers, including values such as `1MiB`
and `5s`.

`Config::compile` checks the values and how they work together. It prepares:

- File include/exclude rules and the optional multiline matcher.
- The checkpoint ID and information needed to check recovery compatibility.
- Size and memory estimates.

The result separates `ValidatedInputs` from `PathPolicy`. Use `inputs()` and
`paths()` to borrow them, or `into_parts()` to move them to separate owners.
Startup can still use the settings, framing, and checkpoint inputs after sending
the path policy to the discovery worker.

After checkpoint namespace lock contention, `checkpoint.ownership_timeout`
bounds when a retry may start. A retry can start exactly at the deadline.
If the worker wakes later, startup times out. A lock released during the last
poll interval can therefore go unobserved.

## File patterns

Patterns use `globset` syntax. `*` and `?` match within one path component;
`**` supports matching across directories. Brackets and alternatives, such as
`[ab]` and `{app,worker}`, are supported.

Absolute patterns need no base directory. Relative patterns require an explicit
absolute base from the caller. Without a base, the caller passes an empty path
and relative patterns are rejected. There is no working-directory or checkpoint
root fallback.

Pattern text must be UTF-8. Unix filenames keep their original bytes, including
invalid UTF-8. Absolute patterns do not require a UTF-8 base. Unix glob escapes
are removed from literal roots; other root spelling is preserved.

Patterns containing `..` components or ending in a separator are rejected.
Empty or `.` components after a wildcard are also rejected.

The policy avoids directories that cannot contain a match. For example,
`/logs/*.log` does not need to scan child directories. This also works for
alternatives containing separators, such as `{a/b,c}`. After a matching `**`,
traversal can continue deeper, subject to discovery's depth limit.

## Excluding files

Exclusion wins over inclusion. Discovery checks both the path used to find a
file and its verified target, so an alias cannot bypass an exclusion.

`excludes_mapped` checks the remaining relative path under a verified exclusion
root. Its index must follow the order returned by `exclude_roots()`. Invalid
indices and non-relative suffixes are treated as excluded.

A prefix is not automatically excluded because a rule uses it. Only a matching
exclusion ending in `/**` allows the whole subtree to be skipped. Matching a
path does not establish its identity or permission to read it.

## Saved reading progress

An explicit `checkpoint.id` selects the checkpoint namespace. Otherwise, the ID
is derived from the configured pipeline-group, pipeline, and node IDs. Worker
placement and discovery settings do not affect it.

Changing the explicit checkpoint ID, or a logical ID used to derive it, selects
a different namespace. There is no automatic search for old checkpoints or
migration. Configuration and storage share the checkpoint crate's ID encoding,
compatibility digest, and size calculations. See the [checkpoint format][checkpoint]
for the exact rules.

## Fingerprint ambiguity

Fingerprint evidence is a bounded raw prefix after `ignored_header_bytes`, not a
unique file identifier. For a changed locator, a nonempty equal common prefix
can associate the candidate with retained Active state even when the file is
shorter than `fingerprint_bytes`. The candidate then follows
`identity.on_recovery_mismatch`, rather than `start_at` or `ignore_older_than`.
This intentionally favors replay of surviving copied bytes over skipping them.

The configured window is a maximum, not a minimum amount of stored evidence.
A file observed while tiny can leave one-byte evidence even with the default
1,000-byte window, until growth is observed and persisted.

Smaller windows, including the 16-byte minimum, increase false associations.
Independent files can share timestamps or headers; a larger window reduces but
does not eliminate that ambiguity. Under `beginning`, false association can
replay existing content; under `fail`, it can quarantine a new unrelated file.
Under `skip_to_end`, association starts at EOF and can skip unread copied bytes.
An identical retained full path also associates a changed locator, even without
matching fingerprints, and can quarantine the replacement under `fail`.
No association transfers the old file's ID, epoch or committed offset.

### Example: a copy contains unread logs

Filelog has saved acknowledged progress at byte 1,000 of a 2,000-byte `app.log`.
While it is stopped, someone copies the file to `archive.log` and removes the
original. Assume the saved record is still Active, the copy is included, and its
prefix matches.

With `start_at: end`, an unrelated new file would start at byte 2,000. Association
instead uses `identity.on_recovery_mismatch`: the default `beginning` reads the
copy from byte zero. That may repeat the first 1,000 bytes, but preserves the
chance to collect the unread tail. The copy gets a new identity; it does not
inherit the saved offset.

### Example: two unrelated JSON logs

Suppose the saved fingerprint for `orders.log` is just `{`, because that was all
the file contained when observed. A new, unrelated `payments.log` also starts
with `{`. With that evidence still retained, the common prefix can associate
them even when `fingerprint_bytes` is 1,000.

Under `fail`, the new file can be quarantined. Under `beginning`, it is read from
the start. This is why fingerprint matching is a policy choice with possible
false matches, not proof that two files are the same.

## Memory checks

Configuration rejects arithmetic overflow and values above the limits in the
[resource models][resources]. These include the provisional 1 GiB identity
model and checkpoint file/recovery ceilings. Errors report which calculation
failed, why it failed, and the contributing settings.

Estimates cover file tracking, readers, framing, checkpoints, matching, and a
batch plus one carry-over record. Record-size checks include metadata and
attributes. The minimum partial-state estimate includes framing buffers and
unread bytes left from one read turn. Startup must add runtime reader state
before deciding how many unfinished records it can hold.

Snapshot admission includes older fingerprint windows within the existing
checkpoint recovery ceilings. Reducing `identity.fingerprint_bytes` alone does
not shrink that budget. Retained-record and reader estimates allow the format's
maximum fingerprint size; incompatible records keep their existing evidence.

These estimates do not reserve memory or guarantee total process memory use.
Startup must include the remaining costs without counting shared storage twice.

## Matching implementation

Globset translates syntax; the shared regex engine compiles and runs it.
Patterns are compiled before scanning and reused for later queries. Program
limits depend on pattern complexity. Lazy caches have a 2 MiB limit with an
equivalent fallback matcher. These are internal limits, not additional YAML settings.

Mapped exclusions share one indexed matcher and cache; directory-component
checks share another. Each path policy owns its working memory. It can move to
a worker, but is not shared concurrently. Unix queries borrow path bytes rather
than allocating joined paths.

`retained_bytes()` covers programs, metadata, roots, and matching buffers.
Allocation tests check initial storage separately from cache growth. Temporary
compilation memory and allocator overhead are separate costs. The
[matching code][matching] and [regex memory model][regex-memory] document the
implementation assumptions that need review when dependencies change.

## Startup and runtime responsibilities

Configuration validation checks settings and prepares matching rules.
Receiver startup performs the filesystem and runtime checks:

- Use the engine-provided state-root capability to open and recover checkpoints
  under the store's ownership rules.
- Resolve and verify file roots. Call `validate_root_lengths` with the scanner's
  capacity before constructing the scanner.
- Reject direct inclusion of the checkpoint namespace and prevent reading it
  through aliases, using verified file identities.
- Verify Linux discovery support and the receiver descriptor budget.
- Include reader state, worker buffers, channels, leases, batches, and
  compilation memory in the receiver's memory budget.

During operation, the receiver checks deadline and counter arithmetic when
those values are used.

The path policy provides matching decisions. Discovery owns directory scanning
and symlink handling. The runtime owns scheduling.

Each supported platform requires its own path and filesystem qualification.

[settings]: ../../../../../../docs/filelog-receiver-phase1-spec.md#fields-defaults-and-variants
[checkpoint]: ../../../../../../docs/filelog-checkpoint-format.md
[resources]: ../../../../../../docs/filelog-receiver-phase1-conformance.md
[matching]: ../config/glob_program.rs
[regex-memory]: ../multiline_pattern/memory.rs
