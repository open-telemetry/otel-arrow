---
Proposal Name: delta-ingest-placement
Start Date: 2026-12-07
RFC PR: https://github.com/open-telemetry/otel-arrow/pull/5088
Tracking Issue: Pending
---

# RFC 0000: Storage-backed placement for a cluster of metrics integrators

## Summary

Start with one ingestor. Route incoming metric names to CPU-local journals,
where each runner hosts the [metrics integrator proposed in draft PR #5087].
Its independent push and pull readers see a committed metric snapshot. Here
we follow the push path: the integrator resolves each writer's observations,
aggregates by the retained dimensions, and emits aligned OTAP points. The
first scaling milestone needs neither a cluster nor Delta. Later, the same
tenant-scoped metric name selects an ingestor peer and then a core within it.

Output placement is independent: route already evaluated OTAP points to a
preferred Parquet publisher and use Delta to make complete output visible.
Peers in one StatefulSet operate the Assigner themselves. The
[implementation worklist] links the [component designs], including the
[Parquet publication plan]. These are proposed contracts, not shipped
capabilities.

## Motivation

The [durable buffer] already uses [Quiver] to absorb bursts, replay a local
write-ahead log (WAL) after a restart, and retry downstream delivery. The
[Parquet exporter] already writes OTAP payloads to object storage. A
self-hosted service needs a way to combine these capabilities across machines:
accept traffic at any healthy endpoint, form reasonably sized files even when
ingress is spread across agents, and add query capacity without moving data.

An exclusive Parquet publisher per shard would make failover harder than
necessary. If two writers publish distinct batches for the same shard, both
belong in the query result. The initial contract is at-least-once ingestion
into an unordered collection, not a broker with ordered partition offsets.

## Guide-level explanation

![A mixed batch takes two core-local paths, then reaches cloud storage][write-path]

**Figure 1.** The partition processor splits on metric name; placement maps
the resulting tenant-qualified keys to slices. Each core journals its own
input and runs the integrator. The dashed lines carry assignments, not
points: the proposed Dicer Assigner extension runs once per peer and serves
all its cores. After evaluation the Clerk can choose a different peer to
publish the aligned output.

Suppose one receiver accepts `requests` and `errors` in the same OTAP batch.
Partition the batch by metric `name` before any integrator journals it. A
pod-wide assignment maps `(verified tenant, requests)` to core 0 and
`(verified tenant, errors)` to core 1. Each fragment keeps its resource,
scope, points, attributes and children. All attribute sets of `requests` go
to core 0 initially; the router need not understand how to combine them.
In durable mode the receiver reports success after **both** owner journals
accept their fragments. Enqueueing to an in-process topic is not admission.

An integrator is a **metric writer**. Its `__spatial` identifies the writer;
`__temporal` distinguishes revisions of a point in the same event-time window.
A **Parquet publisher** can store that output on its behalf. Sending the
point to another pod preserves its resource, scope, descriptor, retained
attributes, start/end timestamps, writer, revision, value and flags.

1. A's integrator produces a minute for shard 17. The router resolves the
   logical destination for that window and uses Dicer's Rust [Clerk API]
   (`get_stub_for_key`) to select a publisher. A can write locally or send
   the OTAP batch one hop to B.
2. B's shard receiver uses the [Slicelet API] to observe assigned slices
   and report work through a per-key handle. It publishes to the resolved
   destination. Only a confirmed Delta publication returns a receipt to A.
   The integrator may already have acknowledged its original input at its
   own durable Quiver admission boundary.
3. Peers agree to move publication from B to A after 12:05 on the minute
   grid. The window `(12:04, 12:05]` uses the old period's destination;
   `(12:05, 12:06]` uses the new one. A correction arriving at 12:08 for the
   first window still goes to its old logical destination. A healthy peer can
   write there even if B is gone. No accumulator, WAL, or file moves.
4. Query workers read committed snapshots directly from shared storage.
   Adding a reader or losing a publisher does not change the query result.

A one-agent deployment exercises the entire export contract without a network
hop. It is the baseline against which to measure any benefit of placement.
Adding a preferred publisher changes where output files are written. Adding
an ingestor changes where input can be evaluated; it needs the stronger
ownership contract below.

## Reference-level explanation

### Input affinity before the journal

Start with a fixed map from logical name shards to core slots. All ingress
workers use that map, including on retry or restart. If a slot is unavailable,
apply backpressure or return a retryable failure rather than send a cumulative
reading to a fresh baseline. In distributed mode the shard key stays fixed:
`shard = hash(verified tenant, metric name)`. The Assigner may decide on a
move at any time, but it may change ownership only at a boundary on the
integrator's declared routing grid: `owner = assignment(shard, window_end)`.
The point's event time selects its window; arrival time is used by the
lateness policy, and `__temporal` orders revisions of the same point.

For a move from A to B **after 12:05**, A owns `(12:04, 12:05]` and B owns
`(12:05, 12:06]`. A correction for the 12:05 point received at 12:08
still goes to A if admissible. The cutover changes who owns the next window;
it does not seal the preceding one. Fence ownership per period and carry
the integrator baseline across the cut as described in [distributed ingest].

![A corrected point stays with the input owner for its original minute][event-time]

**Figure 2.** West is the metric writer (`__spatial`); A and B are the
ingestors. For the same series and minute, `__temporal` identifies a revision.
A retry keeps that revision even if it arrives through another peer. If B
used the earlier baseline, it must revise its result or wait for the final
baseline before publishing a final result.

### Storage is the coordination protocol

| State | Where it lives | Who uses it |
| --- | --- | --- |
| Input name shards | Fixed local assignment for the first milestone | All ingress workers dispatch to the same core and journal for a name. |
| Pending bundles, WAL, local replay progress | Quiver on the writer's disk | The writer and its local recovery path |
| Membership and load | Small control records in shared storage | Each agent publishes its endpoint, incarnation, readiness, and load, including an idle heartbeat |
| Preferred publishers | A versioned map with effective window boundaries in a control table | Peers propose conditional updates; routers cache committed maps |
| Published telemetry | Immutable Parquet files referenced by committed Delta state | Query workers and downstream consumers |

The publisher reads recent agent reports and the previous map. It keeps
healthy placements when possible and moves shards away from unavailable or
overloaded writers. A missing heartbeat makes a writer a candidate for
replacement; it does not prove that the writer has stopped. Reports and map
refreshes run off the ingest path. Agents do not scan telemetry files or
consult storage on every request.

An agent can take over publishing by deriving a proposal from the last
committed map. Publishing must conditionally replace that revision: if two
agents propose successors, one wins and the other rereads before proposing
again. Two blind Delta appends do not implement this check. The control-table
implementation must demonstrate conflict detection for the same map revision.
The map governs routing only, so a data commit needs no transaction spanning
the control and telemetry tables. Use an integrator grid boundary, rather
than arrival time, wall-clock time at the publisher, the cumulative epoch
start, or `__temporal`, to select the period. Keep the logical destination
derivable for the full late-revision and retry horizon.

The Clerk looks up a key in its current assignment; it is not a historical
window catalog. The peer integration must serve committed assignments through
the watches the clients expect and collect Slicelet load reports. A changed
peer preference never changes the logical shard of a retried point.

### Routing and publication

The router computes the logical destination from the authenticated tenant,
shard and output period, independently of pod identity. Split a mixed batch
by destination, preserving OTAP parent/child relationships. Complete its
output receipt only after every part commits. A peer can publish to the
resolved destination or return a retryable refusal; it never re-forwards.
An absent or stale peer preference permits an authorized local write to that
same destination. An unknown destination is a reason to retain and retry.

### Optional Parquet committer

The sole opt-in is an [extension capability] binding on `exporter:parquet`.
Omit `parquet_committer` for today's plain Parquet behavior; bind it to a
[Delta Kernel Rust] provider for transactional publication. No `none` provider
or second mode switch is needed. A configured but unavailable provider fails
at startup; a failed commit never silently becomes a plain file export.

The proposed engine-defined capability has two operations:

- `prepare(destination, schema)` returns a validated write plan, including
  table schema and partition values, **before** the exporter opens files.
- `publish(publication, closed_files)` publishes the complete OTAP group and
  returns a durable receipt. The publication carries its stable ID, source
  snapshot and coverage. A seal can have an empty file set. A retry returns
  the original receipt; different contents under the same ID are an error.

The exporter retains its per-core Arrow batches, buffering and Parquet writer.
Only the Delta provider needs the Kernel dependency. Neither operation selects
a peer, and the committer can ship independently of Dicer.
[RFC 0009] describes hosting a service across one node's per-core instances
and explicitly considers an exporter transaction writer. That is a useful
local boundary; cross-agent placement comes from shared storage, rather than
extending a local `WorkCoordinator` grant across machines. Only file and
commit metadata need cross the local coordinator boundary.

Readers select committed snapshots rather than listing a bucket. One OTAP
batch can produce several related payloads. A publication must make the
complete batch discoverable. A Delta commit is atomic **per table**. If the
payload layout uses separate tables, the writer must first commit the payloads
and then publish a manifest naming the required table versions; readers use
that manifest as their visibility boundary. Closing files or observing a
parent row alone is insufficient. A manifest identifies the exact files or
rows for its group, not every file visible in a payload table at that version.

![Three payload table versions become readable together at one manifest commit][publication]

**Figure 3.** The example table versions advance independently. The commit
to manifest table `M` at version 42 makes this group's files visible together
and supplies the output receipt. The sender's input admission ACK occurred
at the Quiver journals in Figure 1.

The integrator defines point identity and revision semantics. A retry of the
same contribution has no second metric effect; a later revision can correct
the original window. A publication ID answers whether *this export* committed.
It is neither the point's identity nor a claim that blind Parquet appends
enforce row uniqueness. Readers aggregating integrator output must preserve
these distinctions.

### One read token for a standing query

For archived data, the manifest table identity and version form the read
token. For the requested names and event-time range, the snapshot identifies
expected shards on either side of a placement change, their published
integrator cuts (writer, incarnation and commit), and the exact payloads to
scan. Pin it once for the whole evaluation, whether it selects one metric or
joins several. Shards publish independently; the reader consults retained
placement history at that cut, not the current Clerk or each table's latest
version.

A repeatable snapshot can still be incomplete for 12:05. A sealed recording
rule waits for published coverage through its boundary from every required
shard, or reports the gap. A shard can explicitly seal a window with no
points. Silence is not a seal, and an empty series is not a measured zero.
Publish a seal only once all output it covers is visible at the same or an
earlier manifest version.

For example, the [query-rule design] could lower a supported PromQL
expression for error ratio by service into a typed DataFusion plan. Scan
`errors` and `requests` at the same token, resolve revisions and counter
changes per contributor, sum each branch by service and window, then join
and divide. Record the lower-cardinality result with the rule generation
and input token as provenance, not metric labels. An accepted late correction
produces a later view; the original token still reproduces the old result
within retention. This is a proposed reader, not general PromQL support.

### Serving rules from memory

The [push-based monitoring proposal] evaluates `up` on a timer. A scheduled
reader can pin committed integrator state in memory without waiting for the
next Parquet file. Record one position per input writer and incarnation for
the whole evaluation, including unchanged writers. Check placement history,
handoff versions and coverage at those positions. For example, moving a
roster shard must preserve the original selection time: a move cannot give
a silent SDK another grace period.

On startup or for a long dashboard range, pin the archive manifest and
reserve replay from each archived writer position before scanning files.
Restore the reader's working set, including opening memberships, lookbacks
and counter predecessors. Apply subsequent commits through each pinned live
position, in order within that writer incarnation. Report a missing prefix
or incompatible handoff as a gap. This restores a reader; the ingestor
still recovers its private state from its checkpoint and journal.

For example, the archive may contain data through 12:10 while the next live
commit revises 12:03. Splitting the query at 12:10 would lose that change.
At the same input positions and evaluation time, a combined read must return
the same values and coverage as a live read.

[push-based monitoring proposal]: https://github.com/open-telemetry/otel-arrow/pull/5150

### Acknowledgement and recovery

Input and output have different acknowledgment boundaries. On input, wait
for durable admission at every selected integrator. On output, retain the
association between a snapshot delivery and its fragments until their Delta
publication receipts arrive. A local WAL acknowledgment on the output path
does not establish remote publication.

| Event | Required outcome |
| --- | --- |
| Writer restarts with its disk intact | Replay pending Quiver bundles, including shards now assigned elsewhere. |
| Publisher and disk are lost before publication | No remote receipt was returned. The output sender can replay retained points at another peer. |
| Files are uploaded but publication fails | Readers see no partial batch. Retry publication or reclaim unreferenced files after a safe retention interval. |
| Commit outcome or reply is lost | Resolve the publication by a stable ID recorded before the attempt. A fresh client retry can still duplicate telemetry; there is no end-to-end exactly-once promise. |
| Remote storage is unavailable or slow | Limit pending bytes, open files, outstanding commits, and ingress waiters. Apply backpressure or return a retryable failure; never report a local write as a remote success. |

Map staleness, forwarding failures, local spool usage, commit latency, and
the age of the oldest uncommitted batch should be observable separately. An
operator can then distinguish poor placement from a slow storage backend.

## Drawbacks

Remote acknowledgement adds file-flush and commit latency. Smaller files
reduce that wait but increase object and transaction costs. Polling controls
how quickly placement adapts and costs storage requests even when idle.
Advisory routing also allows short periods of fragmented writes during a move.

## Rationale and alternatives

- **Always write locally.** This is a useful baseline and the fallback. Add
  placement only where grouping a shard's traffic produces better file sizes
  or spreads ingest load enough to justify an extra hop.
- **Run the Dicer Assigner.** Its Scala service and Rust clients already
  distribute assignments. That is attractive for an existing Dicer deployment;
  it adds a service and a control RPC to a storage-backed installation.
- **Require an exclusive publisher.** Ordered offsets or noncommutative updates
  would justify fencing. Checking a separate placement table before a blind
  data append leaves a race: the data commit itself must reject a superseded
  writer. This proposal avoids that requirement for unordered telemetry.

## Prior art

[Dicer] separates the placement algorithm from the libraries that route and
serve requests. We propose using its Rust client APIs and evaluating reuse of
its Scala placement policy. The [Delta transaction protocol] supplies the
visibility boundary; Quiver supplies local replay while publication is pending.

## Research: hosting the Scala Assigner policy

Start with Dicer's [assignment algorithm], not its entire JVM service. Given
the previous map, healthy resources, load, configuration and time, it proposes
the next map. The DFE peers retain responsibility for validating and
conditionally publishing that proposal and distributing the winning revision.
Compare two ways of running the same upstream policy off the telemetry path:

- **Scala to WasmGC.** Try the [Scala.js bare Wasm backend] without a
  JavaScript host. The DFE's [experimental Wasm host] already embeds
  Wasmtime, but it loads processor components whose interface operates on
  pdata. The [workspace manifest] disables Wasmtime defaults and does not
  request `gc` or a collector. Estimate three pieces separately: linking
  the policy's dependencies (including `java.time.Instant`, logging and
  Dicer configuration types), enabling the required Wasm features and
  limiting the GC heap as well as linear memory, and adapting the bare module
  to a placement interface (or adding a dedicated core-module host).
- **Scala Native with a C ABI.** Compile the same policy into a native
  library and call a small [C-compatible interface] from Rust. This route
  requires a native artifact per supported target, rather than generated
  portable C source. Assess the linkable dependencies, runtime/GC
  initialization, buffer ownership and failure handling at that boundary.

Use one recorded move of a hot slice as the comparison: feed the same map,
clock and load into the JVM reference and both candidates. Record assignment
behavior, source changes, host changes, artifact size, peak memory and time
per decision. These results should determine the effort and backend choice;
neither backend is a prerequisite for the Parquet committer.

## Unresolved questions

- When would one hot metric justify subdividing its input shard by selected
  point attributes? That would require splitting points within a metric row
  and preserving their child rows. Name-only routing is the starting case.
- Which OTAP table layout and publication ID let the Delta exporter recover
  an ambiguous commit and expose complete batches most economically?
- Which control-table operation provides the required revision check on
  supported backends? How frequently should agents report load, refresh maps,
  and expire old reports without growing the control log excessively?
- What batching delay and spool limits give operators a useful tradeoff
  between remote acknowledgement latency and Parquet file size?

## Future possibilities

Measured load could justify a more sophisticated placement algorithm without
changing the ingest or query protocol. Manual or OpAMP-triggered moves would
use the same conditional map change as automatic moves. Durable consumer
offsets, exclusive ordered publishers, and serving queries over uncommitted
local data would each add a different correctness contract.

[implementation worklist]: https://github.com/jmacd/otel-arrow/blob/5f5d49ff7c21f67c38d80e1a9abe338134fb8251/rust/otap-dataflow/docs/delta-ingest-placement-worklist.md
[distributed ingest]: https://github.com/jmacd/otel-arrow/blob/5f5d49ff7c21f67c38d80e1a9abe338134fb8251/rust/otap-dataflow/docs/delta-ingest-placement/distributed-ingest.md#scheduled-moves-use-event-time
[component designs]: https://github.com/jmacd/otel-arrow/blob/5f5d49ff7c21f67c38d80e1a9abe338134fb8251/rust/otap-dataflow/docs/delta-ingest-placement-worklist.md#contracts-and-dependencies
[Parquet publication plan]: https://github.com/jmacd/otel-arrow/blob/5f5d49ff7c21f67c38d80e1a9abe338134fb8251/rust/otap-dataflow/docs/delta-ingest-placement/parquet-publication.md
[metrics integrator proposed in draft PR #5087]: https://github.com/open-telemetry/otel-arrow/pull/5087
[write-path]: images/delta-ingest-write-path.svg
[event-time]: images/delta-ingest-event-time.svg
[publication]: images/delta-ingest-publication.svg
[query-rule design]: https://github.com/jmacd/otel-arrow/blob/527f58dfa2404138c8d2380730fa0be4c37d3312/rust/otap-dataflow/rfcs/0000-query-defined-metric-rules.md
[durable buffer]: ../crates/core-nodes/src/processors/durable_buffer_processor/README.md
[Quiver]: ../crates/quiver/README.md
[Parquet exporter]: ../crates/core-nodes/src/exporters/parquet_exporter/README.md
[Delta Kernel Rust]: https://github.com/delta-io/delta-kernel-rs
[RFC 0009]: ./0009-work-coordinator.md
[Dicer]: https://github.com/databricks/dicer
[Clerk API]: https://github.com/databricks/dicer/blob/5cb85c92745111d7355f39d5fc2f0e3ee3b3fe2f/dicer/rust/external/clerk/src/clerk.rs
[Slicelet API]: https://github.com/databricks/dicer/blob/5cb85c92745111d7355f39d5fc2f0e3ee3b3fe2f/dicer/rust/external/slicelet/src/slicelet.rs
[assignment algorithm]: https://github.com/databricks/dicer/blob/5cb85c92745111d7355f39d5fc2f0e3ee3b3fe2f/dicer/assigner/algorithm/src/Algorithm.scala
[extension capability]: ../docs/extension-requirements.md#capability-binding
[experimental Wasm host]: ../crates/wasm-host/README.md
[workspace manifest]: ../Cargo.toml
[Scala.js bare Wasm backend]: https://www.scala-js.org/doc/project/webassembly.html
[C-compatible interface]: https://scala-native.org/en/stable/user/interop.html
[Delta transaction protocol]: https://github.com/delta-io/delta/blob/master/PROTOCOL.md
