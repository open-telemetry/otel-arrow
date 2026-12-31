# Resource Enricher Processor Design

<!-- markdownlint-disable MD013 -->

**Status:** Draft

**Tracking issue:** [#3094](https://github.com/open-telemetry/otel-arrow/issues/3094)
**Engine dependency:** [#5114](https://github.com/open-telemetry/otel-arrow/issues/5114) (engine- and pipeline-group-scoped extensions)

**Processor URN:** `urn:otel:processor:resource_enricher`
**Extension URN (first provider):** `urn:otel:extension:k8s_metadata`
**Capability name:** `metadata_lookup`

**Target processor module:** `crates/contrib-nodes/src/processors/resource_enricher_processor/`
**Target extension module (first provider):** `crates/contrib-extensions/src/k8s_metadata/`

This design follows
[Reference-Informed OTAP-Native Capability Design](../../../../../docs/ai/reference-informed-otap-native-capability-design.md).

## Summary

The resource enricher processor enriches OTAP telemetry with resource
attributes pulled from an external metadata source -- a Kubernetes cluster,
a cloud provider's resource-tag service, a database, etc.
It associates each inbound resource with a metadata record using a small,
ordered set of association rules, then writes selected attributes from
that record onto the resource's attribute set.

The processor is **provider-neutral** -- it never names a Kubernetes pod,
an AWS task, or any other provider concept. All provider-specific
knowledge (how metadata is discovered, cached, and flattened into
records) lives below the capability boundary in a provider extension.

The responsibility is split into two pieces:

1. **A metadata-provider extension** (first provider:
   `urn:otel:extension:k8s_metadata`) -- an active, shared extension that owns the
   provider client, runs the discovery loop (watch / poll / load-once),
   maintains the in-memory metadata cache, flattens provider objects into
   provider-neutral `EnrichmentRecord` values, and exposes a
   `MetadataLookup` capability to bound processors. It is declared at
   engine scope or pipeline-group scope; see
   [Extension scope is a per-provider choice](#extension-scope-is-a-per-provider-choice).
2. **`resource_enricher_processor`** -- an inline single-route processor
   that resolves each inbound `OtapPdata` resource to an `EnrichmentRecord`
   via the capability and writes the configured attributes onto Arrow
   resource attribute batches.

The split is driven by two engine constraints:

- **Per-core duplication is unacceptable.** Processors are per-core; if
  the discovery loop and cache lived inside the processor, an N-core
  collector would open N watches/polls and hold N copies of the cache.
  The extension hosts both, shared above the per-core boundary.
- **Hot-path safety.** `process()` runs on the per-core async runtime,
  so the processor must never wait on provider I/O. Every capability
  method is synchronous and returns immediately (`snapshot()` is one
  atomic load, `lookup()` is one map read, `set_index_spec()` schedules
  background work). Discovery and back-fill run in the extension's
  background task (see [Required engine support](#required-engine-support)
  for runtime isolation). The processor crate has no provider-client
  dependency.

## Required engine support

The processor side of this design is implementable on the engine as it
exists today; however this design will be implemented only once the
framework provides pipeline-group-scoped and engine-scoped extensions.

Available today (Phase 1 of the extension system; see
[Extension System Architecture](../../../../../docs/extension-system-architecture.md)):

- typed capability binding via `require_shared()` from a processor. The
  processor calls it once, while its factory builds the node. Capabilities
  are built and bound before any extension `start()` is spawned;
- per-pipeline shared extensions whose state is `Arc`-wrapped and
  `Clone + Send`, so per-core processor replicas can share the same
  inner state via cheap handle clones;
- `Active + Shared` extensions with a `start()`-driven background task,
  shut down after every consumer in scope has drained;
- `ExtensionControlMsg` for engine-driven extension lifecycle, and
  `NodeControlMsg::Config` for processor live reconfiguration.

`engine.controller.extensions` also exists today, but it is a separate,
bootstrap-only mechanism. Those extensions are not exposed to pipeline
nodes as capabilities, so they cannot host this provider.

Framework work this design depends on:

- **Broader extension scopes -- pipeline-group scope and engine scope.**
  These are Phase 2 in the
  [extension requirements](../../../../../docs/extension-requirements.md#phase-2---hierarchical-extensions)
  and are tracked in
  [#5114](https://github.com/open-telemetry/otel-arrow/issues/5114).
  Today nodes can only bind to *pipeline*-scoped extensions, which are
  created per core, so a pipeline-scoped provider would run N discovery
  loops and hold N caches on an N-core collector. The processor does not
  name a scope, so it needs no change when group/engine scope ships.
  Config syntax, binding resolution (including an inner scope reusing an
  outer extension ID), and startup/shutdown ordering for these scopes
  come from #5114; this design follows whatever it settles.
- **Runtime isolation for shared extensions.** Discovery I/O and
  snapshot rebuilds must not run on a data-path core. Today's
  pipeline-scoped extensions share the per-core runtime, but this design
  does not use pipeline scope. Where engine- and group-scoped extensions
  run is defined by #5114. The synchronous, non-blocking capability
  surface means the data-path contract does not depend on that choice.
- **Public read access to the connection peer address** (only needed for
  `{from: connection}` rules). Socket-backed receivers already record
  the peer address in the pdata context, but the accessor is
  crate-private to the engine (`pdata_context::Metadata::peer_addr()` is
  `pub(crate)`). [#3926](https://github.com/open-telemetry/otel-arrow/issues/3926)
  plans to replace this hard-coded field with a context entry. The
  processor will read the peer address through whichever public path
  lands. See [Connection-Peer Association](#connection-peer-association).

## Goals

The v1 capability must:

- enrich logs, metrics, and traces with metadata from an external
  provider, expressed entirely through a provider-neutral capability;
- support **composite-key association** with ordered, first-match-wins
  rules over arbitrary resource attributes (not just single-string keys);
- support writing arbitrary provider-published attributes onto the
  resource, with optional explicit renaming of individual attributes;
- support a configurable **conflict policy** for destination attributes
  that already exist;
- ship a first provider (`urn:otel:extension:k8s_metadata`) that enriches from
  Kubernetes objects (pods, namespaces, nodes, and optionally
  deployments / statefulsets / daemonsets / jobs / replicasets /
  cronjobs);
- support associating by a connection peer address for socket-backed
  receivers, expressed generically (no provider vocabulary);
- operate correctly without ever blocking the per-core async runtime on
  provider API I/O;
- emit self-observability metrics through `MeasurementMetricSet`, with
  outcomes as bounded attributes (see [Telemetry](#telemetry)).

## Non-Goals

The v1 capability does not include:

- a second concrete provider extension (the capability is
  provider-neutral by design, but only the Kubernetes provider ships in
  v1; other providers are future work);
- record-level (non-resource) attribute enrichment; v1 projects onto
  resource attributes only;
- OTTL-based key extraction; lookup keys are built from named resource
  attributes, not arbitrary expressions;
- `wait_for_metadata`-style startup blocking. Blocking pipeline start
  until the cache is warm would couple pipeline readiness to provider-API
  latency, and it cannot cover registrants added after the extension is
  running (see
  [Consequence: ordering and first-lookup misses](#consequence-ordering-and-first-lookup-misses)).
- provider-specific watch-narrowing beyond what the first provider's
  config exposes (e.g. the Kubernetes provider supports `node` and
  `namespace` narrowing only; field/label-selector narrowing is
  deferred).

These items are explicit deferrals, not silent omissions. The user-facing
contract must say so.

## Core Decisions

| Decision | Choice |
| --- | --- |
| Component shape | Provider extension in `crates/contrib-extensions` (first: `urn:otel:extension:k8s_metadata`) + generic processor in `crates/contrib-nodes` (`urn:otel:processor:resource_enricher`) |
| Capability surface | Provider-neutral `MetadataLookup` (capability name `metadata_lookup`) plus an optional `ConnectionLookup` companion trait. No provider vocabulary. See [`MetadataLookup` capability](#metadatalookup-capability). |
| Extension scope | Engine scope or pipeline-group scope, chosen per provider. Pipeline scope is rejected because it is per-core. See [Extension scope is a per-provider choice](#extension-scope-is-a-per-provider-choice). |
| Sharing model | `Active + Shared` extension, one instance per scope unit. Processors bind via `require_shared`, hold a `Send + Sync` capability handle, and read through a cheap, immutable `snapshot()`. How the provider backs the snapshot is private to the extension. |
| Lookup key | Composite, level-agnostic AND of `(attribute_name, value)` pairs (`LookupKey<'_>`, a borrowed slice); v1 builds it from resource attributes. |
| Returned record | Provider-neutral flat `EnrichmentRecord` (dotted field name -> `EnrichmentValue`). |
| Hot-path contract | Capability lookups are constant-time, synchronous, and never block. |
| Index spec | Each processor declares `key_shapes` + `record_fields` via `set_index_spec`; the extension indexes the union across processors. See [Index spec registration](#index-spec-registration). |
| Connection peer | `{from: connection}` source, looked up through the optional `ConnectionLookup` trait. See [Connection-Peer Association](#connection-peer-association). |
| Conflict policy | `keep_existing` (default) / `overwrite`. |
| Live reconfiguration | Receives `NodeControlMsg::Config { config }`. Extension and processor reloads are independent. See [Live Reconfiguration](#live-reconfiguration). |
| Startup readiness | Processor is always ready; cache fill is asynchronous and reported via metrics. |
| Telemetry | Processor counters for lookups and attribute writes, with bounded outcome attributes; providers define their own metrics. See [Telemetry](#telemetry). |

## Architecture

```mermaid
flowchart LR
  SRC[external metadata source<br/>K8s API / cloud API / DB] -->|watch / poll / load| W
  subgraph SCOPE[extension scope unit<br/>engine or pipeline group]
    subgraph EXT[metadata-provider extension<br/>single instance per scope unit]
      W[discovery loop<br/>watch / poll / load-once] --> S[provider object cache]
      S --> B[writer<br/>flatten + index by key_shapes]
      B --> SWAP[published immutable snapshot]
      SWAP --> CAP[MetadataLookup capability]
    end
    subgraph PIPE1[pipeline instance core 0]
      R1[receiver] --> P1[resource_enricher_processor]
      P1 -->|require_shared| CAP
      P1 --> E1[exporter]
    end
    subgraph PIPE2[pipeline instance core 1]
      R2[receiver] --> P2[resource_enricher_processor]
      P2 -->|require_shared| CAP
      P2 --> E2[exporter]
    end
    subgraph PIPEN[pipeline instance core N]
      RN[receiver] --> PN[resource_enricher_processor]
      PN -->|require_shared| CAP
      PN --> EN[exporter]
    end
  end
```

Flow on the data path:

1. Receiver emits `OtapPdata` with `resource` attributes that include at
   least one of the configured association sources (e.g. `k8s.pod.uid`).
2. Processor walks `associations` rules in order. The first rule whose
   sources are all present on the resource is used. Each rule's source
   values are joined into a `LookupKey`.
3. On a hit, the processor reads the returned `EnrichmentRecord` and produces a new resource-attribute array with the enrichment merged in -- see [Attribute writes](#attribute-writes) for the cost model.
4. On a miss, the processor counts a lookup with outcome `miss` and
   forwards the resource unchanged.
5. The processor never awaits provider I/O on the hot path.

The control path (build, start, discovery, shutdown) is described in
[Lifecycle](#lifecycle).

## Component Boundaries

| Concern | Lives in |
| --- | --- |
| Provider client construction | extension |
| Discovery loop (watch / poll / load-once) | extension |
| Provider object cache | extension |
| Flattening provider objects into `EnrichmentRecord` | extension |
| Index by `key_shapes`; materialize `record_fields` | extension |
| Provider-specific behaviors (hierarchy traversal, heuristics, ID normalization, special-case projections) | extension |
| Capability surface (`MetadataLookup`) | extension |
| Discovery self-observability (event counts, errors, cache sizes) | extension |
| Association rule evaluation | processor |
| Attribute writes (record field -> resource attribute) | processor |
| Attribute-write-plan compilation | processor (config-time) |
| Conflict-policy application | processor |
| Lookup hit/miss telemetry, attribute-write counts | processor |
| Index-spec derivation and registration | processor |
| Live reconfiguration of association + attribute rules | processor |

The extension owns nothing that depends on a specific pipeline's data
schema. The processor owns nothing that depends on the provider's runtime
state or vocabulary.

## `MetadataLookup` capability

The capability is declared with
`#[capability(name = "metadata_lookup", description = "...")]` in
`crates/engine/src/capability/metadata/`, following the same module and
re-export layout as `capability/auth/`. Processors bind it under the
`metadata_lookup` key in `capabilities:`.

The capability is intentionally narrow, provider-neutral, and
level-agnostic: it matches attribute name/value pairs without knowing
whether they came from resource, scope, or record attributes. v1 of
`resource_enricher` reads and writes resource attributes only; another
processor could bind the same capability for other levels later.

The surface is a generic composite-key lookup, a per-batch snapshot
accessor that gives the
processor one stable view across an entire `process()` call, and a
config-time `set_index_spec()` call that processors use to declare what
to index by and what fields to store. There is no explicit "clear"
call: a registration is removed when the handles that made it drop
(see [Index spec registration](#index-spec-registration)).

```rust
// A single lookup key: an AND of (attribute_name, value) pairs.
// Borrowed so the hot path never copies: names come from config,
// values from the Arrow batch.
type LookupKey<'a> = &'a [(&'a str, KeyScalar<'a>)];

// One borrowed key value. It keeps its attribute type: Int(42) and
// Str("42") are different keys, and providers never convert one into
// the other. There is no float variant: float equality is not reliable
// enough to identify a record, and leaving it out keeps the type
// Eq + Hash.
enum KeyScalar<'a> {
    Str(&'a str),
    Int(i64),
    Bool(bool),
    Bytes(&'a [u8]),
}

// The field names a key is built from -- names only, no values. Owned
// because the extension stores it as config, off the hot path.
enum KeyShape {
    /// AND of attribute names; looked up via `lookup()`.
    Composite(Vec<String>),
    /// Single connection-IP source; looked up via
    /// `ConnectionLookup::lookup_by_connection()`.
    Connection,
}

// One attribute value: a scalar OTAP attribute value
// (`AttributeValueType` in `crates/pdata` `otlp::attributes`) or a
// flat list of scalars. The extension picks the variant.
enum Scalar {
    Str(String),
    Int(i64),
    Double(f64),
    Bool(bool),
    Bytes(Vec<u8>),
}

enum EnrichmentValue {
    Scalar(Scalar),
    Array(Vec<Scalar>),  // e.g. multi-valued attributes
}

// A flat map of catalog attribute-path names to values (see Provider
// catalog). Example fields the Kubernetes provider produces:
//   "k8s.pod.uid"             -> "abc-123"
//   "k8s.pod.label.app"       -> "checkout"
//   "k8s.namespace.name"      -> "shop"
//   "k8s.deployment.name"     -> "foo"
//   "k8s.node.name"           -> "node-1"
type EnrichmentRecord = HashMap<String, EnrichmentValue>;

// Opaque handle to the extension's immutable MetadataTables, held for one
// process() call. Only the provider downcasts it. `#[capability]` does
// not allow associated types, so the snapshot type is erased.
struct MetadataSnapshot(Arc<dyn Any + Send + Sync>);

trait MetadataLookup {
    /// Take a snapshot once per process() call. Cheap atomic load.
    fn snapshot(&self) -> MetadataSnapshot;

    /// Single hot-path lookup. Returns the matching record or None. The
    /// key is a borrowed slice (no allocation at the call site); the
    /// returned reference borrows from `snapshot`, so there is no
    /// per-lookup `Arc` clone.
    fn lookup<'a>(
        &self,
        snapshot: &'a MetadataSnapshot,
        key: LookupKey<'_>,
    ) -> Option<&'a EnrichmentRecord>;

    /// Config-time check of an `IndexSpec` against the provider's
    /// catalog, run before every `set_index_spec`. See
    /// [Provider catalog](#provider-catalog).
    fn validate_index_spec(&self, spec: &IndexSpec) -> Result<(), IndexSpecError>;

    /// Config-time only; never called from `process()`. Declares what
    /// to index and store for `registrant`, replacing its previous
    /// spec. Returns immediately; back-fill runs in the background. The
    /// spec must already have passed `validate_index_spec`. Each handle
    /// registers under one registrant; the registrant's spec is removed
    /// when the last handle that registered under it drops. See
    /// [Index spec registration](#index-spec-registration).
    fn set_index_spec(&self, registrant: RegistrantId, spec: &IndexSpec);

    /// Returns `Some` if this provider also implements
    /// `ConnectionLookup`. Default `None`. See
    /// [Connection-Peer Association](#connection-peer-association).
    fn as_connection_lookup(&self) -> Option<&dyn ConnectionLookup> { None }
}

/// Optional companion capability for providers whose data is keyed by
/// IP. See [Connection-Peer Association](#connection-peer-association).
trait ConnectionLookup {
    /// Hot-path lookup by the batch's peer IP. Never blocks; the
    /// result borrows from `snapshot`, like `MetadataLookup::lookup`.
    fn lookup_by_connection<'a>(
        &self,
        snapshot: &'a MetadataSnapshot,
        peer: IpAddr,
    ) -> Option<&'a EnrichmentRecord>;
}

/// Provider-reported error from `validate_index_spec`, surfaced as a
/// config error so a bad attribute name never reaches `process()`.
enum IndexSpecError {
    /// A `Composite` key shape's source attribute name is not in the
    /// provider's catalog.
    UnknownKeyAttribute { attribute: String },
    /// A `record_fields` path is not in the provider's catalog.
    UnknownRecordField { field: String },
    /// The spec contains a `KeyShape::Connection` entry but this
    /// provider does not implement `ConnectionLookup`
    /// (`as_connection_lookup` returned `None`).
    ConnectionSourceUnsupported,
}

// Identity of the caller that declared a spec, derived from
// `PipelineContext`. Per-core replicas of one processor share it and
// collapse to one registrant (see Per-core fan-in); core_id is omitted.
// The deployment generation keeps a draining generation's spec separate
// from the spec of the generation replacing it during a rolling reload.
struct RegistrantId {
    pipeline_group:        PipelineGroupId,
    pipeline:              PipelineId,
    node:                  NodeId,
    deployment_generation: u64,
}

// What the processor declares to the extension at config time.
// Both fields are derived from the processor's own config:
//   key_shapes    <- associations[].sources
//                    (Composite for resource_attribute sources;
//                     Connection for a single {from: connection})
//   record_fields <- attributes[]
//                    (one path per entry; exact names, no globs)
struct IndexSpec {
    /// What to index by, one KeyShape per association rule.
    key_shapes: Vec<KeyShape>,
    /// Catalog paths to store in each EnrichmentRecord. Also decides
    /// which provider discovery sources to start (e.g. a
    /// `k8s.deployment.name` field starts the deployment informer).
    record_fields: Vec<String>,
}
```

All methods take `&self` and never block. The processor resolves the
capability once, when its node is built, and takes one `snapshot()` per
`process()` call. How the provider backs that snapshot is private to the
extension (see [Cache structure](#cache-structure)).

### Cache structure

The provider extension keeps its own object cache (for the Kubernetes
provider, one `kube::runtime::reflector::Store<K>` per watched kind; the
workspace `kube` dependency does not enable the `runtime` feature yet, so
the provider adds it). That
cache is the writer-side source of truth; the lookup snapshot is a
projection derived from it.

The lookup snapshot is one struct published as a single immutable
snapshot:

```rust
// Extension-internal type.
struct MetadataTables {
    /// The only public-facing index. Stored with owned keys (one
    /// (String, OwnedKeyScalar) pair per element of the key's KeyShape) so the
    /// HashMap owns its data, but the hot-path lookup looks the entry
    /// up by a borrowed `LookupKey<'_>` -- i.e. the processor does not
    /// have to allocate a new owned key just to perform the lookup.
    by_key: HashMap<OwnedLookupKey, Arc<EnrichmentRecord>>,

    // Provider object caches stay private -- used only by the writer to
    // build and refresh `by_key`.
}

// Owned counterparts of LookupKey<'_> and KeyScalar<'_> used for
// storage. Extension implementation details; never on the trait surface.
type OwnedLookupKey = Vec<(String, OwnedKeyScalar)>;
enum OwnedKeyScalar {
    Str(String),
    Int(i64),
    Bool(bool),
    Bytes(Vec<u8>),
}
```

How the snapshot is published is the provider's choice, not part of the
capability contract. The writer applies discovery updates to a builder
and atomically publishes a new immutable `Arc<MetadataTables>`. Because
the processor takes one snapshot per `process()` call, each batch sees a
consistent view even if a new snapshot is published mid-call. For each
resource, the processor builds a small borrowed `LookupKey<'_>` (names
from its config, values from the Arrow batch) and does one map lookup.
The **snapshot read and lookup are lock-free and allocation-free on the
hot path**.

#### How the borrowed lookup stays allocation-free

Storing owned keys (`OwnedLookupKey = Vec<(String, OwnedKeyScalar)>`)
while querying with a borrowed `LookupKey<'_> = &[(&str, KeyScalar<'_>)]`
does **not** work through `std::collections::HashMap::get`, because
`Vec<(String, OwnedKeyScalar)>` cannot `Borrow` as
`[(&str, KeyScalar<'_>)]` (the element types differ), which would force
an owned-key allocation per lookup. The
`by_key` map is therefore a [`hashbrown::HashMap`](https://docs.rs/hashbrown)
and the lookup goes through its
[`Equivalent`](https://docs.rs/hashbrown/latest/hashbrown/trait.Equivalent.html)
trait: a borrowed key type wrapping `&[(&str, KeyScalar<'_>)]` implements
`Equivalent<OwnedLookupKey>` and hashes **identically** to the owned key
it matches (hashing the `(name, value)` pairs in order, including each
value's type, with no concatenation),
so `get` probes and compares without materializing an owned key.
Soundness rests on the standard contract that the borrowed and owned
keys' `Hash`/equality agree, which the writer guarantees by building both
from the same normalized pairs. (`std`'s unstable `raw_entry` gives the
same path; `Equivalent` is preferred only because it is stable.)

The writer's job, on every object update, is: read the already-cached
related objects, pull exactly the `record_fields` from the effective
`IndexSpec` (the union across all registrants) into one
`Arc<EnrichmentRecord>`, and insert one `by_key` entry per `key_shape`
that resolves on that object. All entries for the same object point at
the same `Arc` (so `[pod.uid -> X]` and
`[pod.name, namespace.name -> X]` share one record). See
[Cache and Memory Model](#cache-and-memory-model) for the memory cost.

#### Non-unique lookup keys

`by_key` maps one key to exactly one `Arc<EnrichmentRecord>`, so the
writer must decide what to do when two distinct objects resolve to the
**same** key for a given key shape. This is real: a pod IP can be reused
after a pod is deleted, and `hostNetwork` pods share their node's IP, so
indexing pods by IP can produce collisions even though `k8s.pod.uid` is
unique.

Key uniqueness is a **provider/writer concern** -- the generic processor
never sees the ambiguity, it just gets a hit or a miss. The contract the
writer must honor:

- **Ambiguous keys are suppressed, not silently overwritten.** When the
  writer would insert a second, different record under a key that is
  already populated by another object for the same key shape, it does
  **not** do last-writer-wins (which would non-deterministically attach
  one object's metadata to traffic that may belong to either). Instead
  the key is marked ambiguous and removed from / withheld in `by_key`, so
  a lookup on that key returns a clean **miss** rather than a possibly
  wrong record. A wrong record is worse than no record (see
  [IP Misattribution Risk](#caveats) under Connection-Peer Association).
- **Ambiguity is observable.** The writer increments a provider-defined
  `index.ambiguous_key` counter (under the extension's own metric set)
  so operators can see that some objects were not indexable under a given
  shape. This is an extension metric, not a processor metric, because the
  cause is provider data, not processor config.
- **Providers may pre-exclude known-ambiguous sources.** A provider that
  knows a class of objects cannot be disambiguated by a shape should not
  index them under that shape at all. The Kubernetes provider, for
  example, excludes `hostNetwork` pods from its IP index (their
  `status.podIP` is the node IP and cannot identify the pod), so those
  never even reach the collision path.

The same rule applies to the `ConnectionLookup` IP index: a peer IP that
maps to more than one candidate record is treated as ambiguous and
returns a miss.

## Configuration

Configuration is OTAP-native. The processor's `nodes:` config block lives
inside a pipeline as usual. The provider extension is declared at engine
or pipeline-group scope and bound by its extension ID.

### Processor config (generic)

The processor's config is provider-neutral. Three blocks:

- `associations:` -- which resource-attribute combinations identify the
  record to look up (in priority order).
- `attributes:` -- which provider-published attributes to write onto the
  resource (and, optionally, under what destination names).
- `conflict_policy:` -- what to do when a destination attribute already
  exists on the resource.

The set of attribute names valid in `associations:` and `attributes:`
comes from the bound provider's catalog (see
[Provider catalog](#provider-catalog)). The example below binds the
Kubernetes provider, whose catalog is listed in
[Extension config (Kubernetes provider)](#extension-config-kubernetes-provider).

```yaml
nodes:
  enrich_resource:
    type: urn:otel:processor:resource_enricher
    capabilities:
      metadata_lookup: k8s_metadata     # binds the group-scoped extension
    config:
      # ----- Association rules -----
      # Walked in order; see Association and Connection-Peer Association.
      # Each source is one of:
      #   { from: resource_attribute, name: <attr> }  value of <attr> on the resource
      #   { from: connection }                        the batch's peer IP (lookup only)
      associations:
        - sources:
            - { from: resource_attribute, name: k8s.pod.uid }
        - sources:
            - { from: resource_attribute, name: k8s.pod.name }
            - { from: resource_attribute, name: k8s.namespace.name }
        - sources:
            - { from: resource_attribute, name: k8s.pod.ip }
        - sources:
            - { from: resource_attribute, name: container.id }
        - sources:
            - { from: connection }

      # ----- Attributes to write -----
      # A bare name, or { from, to } to rename. See Attribute writes.
      attributes:
        - k8s.pod.uid
        - k8s.pod.name
        - k8s.namespace.name
        - k8s.deployment.name
        - k8s.node.name
        - { from: k8s.pod.label.app,              to: service.name }
        - { from: k8s.pod.annotation.git-commit,  to: git.commit }

      # ----- Conflict policy -----
      conflict_policy: keep_existing    # | overwrite
```

The processor turns `associations:` into `key_shapes` and `attributes:`
into `record_fields`, and registers both with `set_index_spec` (see
[Index spec registration](#index-spec-registration)).

### Extension config (Kubernetes provider)

Provider-specific. The Kubernetes provider recommends pipeline-group
scope (see
[Extension scope is a per-provider choice](#extension-scope-is-a-per-provider-choice));
the example below shows that form. The extension config holds **only
non-field knobs** -- connection/auth, discovery tuning, filtering,
exclusions, and provider behavior toggles. It has no attribute list: the
fields to store and the discovery sources to start come from the
processors' `IndexSpec`s.

The top-level config key for pipeline groups is `groups:`. Group-level
`extensions:` does not exist yet; it is part of
[#5114](https://github.com/open-telemetry/otel-arrow/issues/5114), and the
exact shape will follow that work.

```yaml
groups:
  agent_node_local:
    # Group-scoped extension. Instantiated once per group; bound by name
    # from any pipeline in this group.
    extensions:
      k8s_metadata:
        type: urn:otel:extension:k8s_metadata
        config:
          # ----- Discovery / authentication / watch behavior -----
          auth_type: service_account            # service_account | kube_config
          kube_config:
            path: ~                              # optional
            context: ~                           # optional
          api:
            qps: 5
            burst: 10
          filter:
            node_from_env_var: KUBE_NODE_NAME    # OR filter.node
            namespace: ~                          # optional single-namespace narrowing
          pod_delete_grace_period: 120s
          watch_sync_period: 0s                  # 0s disables resync; default
          exclude:
            pods:
              - name: jaeger-agent
              - name: jaeger-collector

          # ----- Provider behavior toggles (not a field list) -----
          # K8s-specific behavior that cannot be derived from the
          # processor's `attributes:` paths. Stays here because it
          # changes HOW the record is built, not WHICH fields it
          # contains.
          otel_annotations: true
```

A second group declares its own extension instance with its own config
(e.g. different namespace narrowing or `ServiceAccount`); pipelines in
that group bind by the local name and see a different cache.

Because the Kubernetes provider has a **live writer** -- the
watch/reflector streams apply/delete deltas concurrently with hot-path
reads -- it backs its `snapshot()` with an `Arc<ArcSwap<MetadataTables>>`:
the writer builds a new immutable `MetadataTables` and atomically swaps it
in, and each `snapshot()` is a single lock-free atomic pointer load. This
is the provider's implementation of the generic snapshot contract (see
[Cache structure](#cache-structure)); a provider with no concurrent writer
would not need `ArcSwap` at all.

The Kubernetes provider's catalog publishes the OpenTelemetry K8s
semantic-convention attribute names -- see
[semantic-conventions/docs/resource/k8s](https://github.com/open-telemetry/semantic-conventions/tree/main/docs/resource/k8s).
So `k8s.pod.uid`, `k8s.pod.ip`, `k8s.pod.name`, `k8s.namespace.name`,
`k8s.deployment.name`, `k8s.node.name`, `container.id`, etc. are the
valid names that may appear in a processor's `associations:` and
`attributes:` blocks when binding this provider. Per-key label and
annotation paths use the singular semantic-convention templates
`k8s.pod.label.<key>` and `k8s.pod.annotation.<key>` (matching the
vendored `vendor/semconv/model/k8s/registry.yaml`), one path per key.
These are open namespaces, and `container.id` runtime prefixes
(`docker://`, `containerd://`, `cri-o://`) are normalized inside the
extension; see [Provider catalog](#provider-catalog).

### Config rules

- `serde(deny_unknown_fields)` on every config struct.
- Each `associations` rule has at least one source; the maximum is 4.
- `associations` and `attributes` must be non-empty. v1 picks no default
  rule chain or attribute set: the right chain depends on whether the
  upstream source is socket-backed, file-based, or already-enriched
  gateway traffic.
- An `attributes` entry is either a bare attribute-name string or a
  `{from, to}` object. Neither form may contain wildcard or glob
  characters (`*`, `?`, regex metacharacters); v1 supports exact
  attribute names only. See
  [Open Questions](#open-questions) for the wildcard tradeoff.
- In a `{from, to}` entry, `from` and `to` must differ (use the
  bare-string form for an identity write).
- Every name in `associations.sources[].name`, `attributes[]`, or
  `attributes[].from` must appear in the bound provider's catalog
  (checked by `validate_index_spec`; see
  [Provider catalog](#provider-catalog)).
- A `{from: connection}` source must be a rule's sole source, and is
  rejected with `IndexSpecError::ConnectionSourceUnsupported` unless the
  bound provider implements `ConnectionLookup`.
- The extension must be declared at engine or pipeline-group scope, and
  the processor's binding must follow the
  [binding rules](#binding-rules-any-scope).

## Association

Association is the rule engine that maps `OtapPdata` resource attributes
to an `EnrichmentRecord` in the extension's cache. The semantics are:

- **Rule selection by attribute presence.** The processor evaluates the
  configured rule list in order and picks the first rule whose sources
  are all present on the resource. Sources within a rule are an AND.
- **Single lookup, no fallback.** The chosen rule's source values form a
  composite `LookupKey`. Exactly one lookup is performed; a miss does not
  fall through to later rules (first-match wins, even on miss).
- **Key values keep their type.** A source value is used with its
  attribute type (string, int, bool, or bytes). A source whose value is a
  double, array, map, or empty cannot form a key, so it counts as absent
  for rule selection. If the value's type differs from the type the
  provider indexes, the lookup misses; neither side converts types.
- **Selection is presence-only; predicates live in the provider.** A rule
  is selected purely on source presence (each `resource_attribute` source
  present, each `connection` source has a peer address). There is no
  generic predicate/value-shape syntax in v1. Any "use this source only
  if its value looks like X" logic lives inside the provider's `lookup()`
  / `lookup_by_connection()`, as does value normalization (see
  [Provider catalog](#provider-catalog)). A generic predicate syntax is
  possible future work, not a v1 feature.

The processor reads each rule's referenced attribute names directly from
the Arrow resource attribute batch, batched across resources to avoid
per-row dispatch. Per-rule
attribute name sets are precomputed at `Config` time into a single
rule-scan plan so the hot path performs at most one O(R) pass per resource
(R = referenced attribute names).

### Provider catalog

The processor is provider-agnostic and never invents attribute names.
Each provider publishes a catalog: the public set of attribute paths it
can produce in an `EnrichmentRecord`, documented for operators.

- **`validate_index_spec` checks every name the processor declares
  against the catalog**, during node construction and on every reload,
  and returns the matching `IndexSpecError`. Misspellings,
  catalog-version skew, and capability mismatches become config errors
  instead of permanent silent lookup misses.
- **The catalog has two kinds of entry: fixed paths and open
  namespaces.** Fixed paths are the closed set of well-known
  attribute names the provider always knows how to produce
  (`k8s.pod.uid`, `k8s.namespace.name`, `k8s.node.name`, ...); these
  validate by exact membership. Open namespaces cover attributes whose
  leaf key is created by the workload and is therefore *not* knowable
  ahead of time -- Kubernetes labels and annotations being the canonical
  case. The provider publishes these as **prefixes**, not enumerated
  keys: e.g. `k8s.pod.label.` and `k8s.pod.annotation.` (and the
  namespace/node equivalents). `validate_index_spec` accepts any path
  that either exactly matches a fixed entry **or** begins with a declared
  open-namespace prefix and has a non-empty leaf (`k8s.pod.label.app`
  passes because it sits under `k8s.pod.label.`). This is what lets a
  processor declare `k8s.pod.label.app` without that key already
  existing in any cached object -- validation checks the *shape* of the
  name against the catalog, never the live cache. If the workload turns
  out not to carry that label, the field is simply absent from the
  record and the write is skipped (a normal miss for that field), exactly
  as for any other field that an object happens not to have. Validation
  rejects only a malformed open-namespace path (empty leaf, e.g.
  `k8s.pod.label.`) or a path under no declared prefix.
- **Value normalization is a catalog concern.** Some fields need
  pre-lookup normalization before two surface forms can match (the
  Kubernetes provider, for example, strips runtime-engine prefixes from
  container IDs; other providers may lowercase or canonicalize IPs).
  The extension applies the normalization on both the indexed side
  (writer) and the queried side (`lookup`). The processor never sees
  the normalizer.

A provider that adds a new attribute publishes a catalog update;
processors then reference the new name and the extension materializes
it. No coordination is required beyond the catalog and the `IndexSpec`.

v1 uses a single composite-key map (`by_key`; see
[Cache structure](#cache-structure)) rather than a set of per-attribute
indexes, for two reasons:

1. **User-extended sources.** Any record field the provider exposes can be
   an association source. Hard-coded per-key indexes cannot represent
   that.
2. **Composite rules.** A `(k8s.pod.name, k8s.namespace.name)` rule is a
   composite. A composite-key map keeps lookups constant-time without
   needing a join.

### Index spec registration

The writer can only populate `by_key` entries for the shapes it knows
about, and can only materialize the record fields it is told to. Both come
from the processor's config, declared through `set_index_spec()`.

#### Framework constraint

The extension does **not** see processor configs at its own `start()` --
the extension system wires capabilities one-way (consumers pull through
typed handles) and the engine builds the extension from its own
`extensions:` block alone. The only architecture-legal channel for
processor-to-extension communication is the capability handle, so
index-spec declaration lives on the trait. The flow:

1. When its node is built (inside the processor factory's `create`
   function, which receives the `PipelineContext` and the capability
   registry), the processor builds its `RegistrantId` from
   `PipelineContext` (`pipeline_group_id`, `pipeline_id`, `node_id`,
   `deployment_generation`),
   compiles `associations` -> `key_shapes` and `attributes` ->
   `record_fields`, calls `validate_index_spec(spec)` against the
   bound provider, and on success calls
   `set_index_spec(registrant, spec)`. A validation error fails node
   construction with a config error carrying the provider's reported
   reason (see [Provider catalog](#provider-catalog)).
2. On `NodeControlMsg::Config` reload, the processor re-derives the
   spec, calls `validate_index_spec` again, and on success calls
   `set_index_spec` under the same registrant (set-replacing for that
   registrant). A validation failure keeps the previous spec and plan
   and emits a warning event; there is no reply channel for reload
   results.
3. On shutdown the processor drops its capability handle. The extension
   counts, per registrant, the handles that registered under it, and
   removes the registrant's spec when the last one drops. There is no
   explicit clear call, so one core can never remove the spec that its
   sibling cores still use.
4. The extension keeps `Map<RegistrantId, IndexSpec>` and recomputes
   the **union** of all entries on every call. The union diff drives
   back-fill of added shapes/fields, drop of removed ones, and
   start/stop of discovery sources implied by required fields (e.g. a
   `deployment.*` field starts the Kubernetes deployment informer).
   Back-fill runs on the extension's runtime, reported through the
   extension's own back-fill-progress metric.

#### Consequence: ordering and first-lookup misses

Processors resolve the capability and call `set_index_spec()` while
their nodes are being built. Extension `start()` is spawned after that,
so the specs of pipelines that start together with the extension are
already registered when discovery begins. Two cases still produce
misses:

- **Cold start.** `start()` ordering is not init-completion ordering.
  Data can flow before the first discovery pass finishes, so early
  lookups miss.
- **Late registrants.** A pipeline added later, or a reload that adds a
  new shape or field, registers its spec while the extension is already
  running. Lookups using the new shape or field miss until back-fill
  completes.

Both are counted as lookups with outcome `miss`; steady state is "all
declared shapes hit." The processor cannot wait for the cache to be
warm without coupling pipeline readiness to provider-API latency
(reported as telemetry instead). Readiness gating for scoped extensions
is part of
[#5114](https://github.com/open-telemetry/otel-arrow/issues/5114); this
design does not depend on it.

#### Per-core fan-in and per-pipeline independence

The engine clones one pipeline definition per allocated core, so all N
per-core replicas of a processor have byte-identical config and call
`set_index_spec` with the same registrant and the same spec. The first
call installs; the remaining N - 1 see no change and return immediately.
One processor node, one registrant entry, no duplicate index work.

Different processors stay independent because they have different
registrants -- a different `node_id` (two enrichers in the same
pipeline), `pipeline_id` (different pipelines in the same group, which
the engine permits with independent configs), or `pipeline_group_id`.
A spec change by one registrant only edits its own entry; the union
the extension publishes is recomputed. This is what makes engine-scoped
extensions safe under divergent specs from anywhere in the process.

Generations stay independent the same way. During a rolling reload, the
new generation registers under a new `deployment_generation` while the
old one drains. The union covers both, so the draining pipeline keeps
its shapes and fields. When the old generation's handles drop, only its
spec is removed.

## Attribute writes

The processor applies each enabled attribute from the matched
`EnrichmentRecord` to the resource attribute Arrow batch:

- A **bare entry** (e.g. `k8s.pod.uid`) reads the record field of that
  exact name and writes it to a destination resource attribute of the
  same name.
- A **`{from, to}` entry** reads the record field named by `from` and
  writes it to the destination resource attribute named by `to`.
- A field absent from the record is skipped silently -- the destination
  attribute is not written, and the resource is forwarded unchanged
  for that attribute.

### Write cost (Arrow immutability)

Arrow record batches are immutable: the resource-attribute columns
backing a batch cannot be patched in place. "Writing" an attribute is
therefore a rebuild of the resource attribute structure, not an in-place
mutation. This is the dominant hot-path cost of the processor and the
design optimizes around it:

- **Batched, not per-row.** The processor computes, for the whole batch,
  the set of `(resource_index, attribute_name -> value)` edits implied by
  the matched records and the conflict policy, then materializes the
  updated resource-attribute array(s) once per `process()` call. There is
  no per-resource array rebuild.
  [`apply_attribute_transform`](https://github.com/open-telemetry/otel-arrow/blob/main/rust/otap-dataflow/crates/pdata/src/otap/transform.rs)
  cannot be used as-is: its insert/upsert rules write the same literal
  value to every parent row, while enrichment writes a different value per
  resource. The lower-level `upsert_attributes`
  (`crates/pdata/src/otap/transform/upsert_attributes.rs`) already accepts
  per-parent value arrays for scalar types and is the starting point. The
  processor still has to decode delta-encoded resource IDs, handle
  dictionary columns and missing `resource` structs, and encode
  `EnrichmentValue::Array` values if multi-valued writes ship in v1.
- **Only resource attributes are rebuilt.** Resource attributes live in
  their own `ResourceAttrs` record batch. Only that batch (and the
  resource ID column, if new resources need IDs) is rebuilt; record-,
  scope-, and signal-level batches are shared by reference (`Arc`).
- **No-op batches stay zero-copy.** If no resource in the batch matches a
  rule (all misses), or every matched write is dropped by
  `keep_existing`, the processor forwards the original `OtapPdata`
  untouched and performs no rebuild at all.

So the per-batch write cost is proportional to the size of the resource
attribute structure plus the number of applied edits, paid once per
batch, not the constant-time-in-place cost an in-place mutation would
suggest.

### Conflict policy

When a destination resource attribute already exists on the resource, the
configured `conflict_policy` decides:

- `keep_existing` (default) -- leave the existing value; skip the write.
- `overwrite` -- replace the existing value with the value from the
  enrichment record.

## Connection-Peer Association

Some receivers observe a connection peer address that is only available
at the receiver, so it is carried with the batch. Reading it from a
processor needs engine work (see
[Required engine support](#required-engine-support)).

The processor exposes the peer address as a **typed source kind**
(`{from: connection}`) within an association rule, in the same style as
the Go collector's `k8sattributesprocessor` `pod_association` (see the
[processor config example](#processor-config-generic)).

The peer IP value is fed into a **separate hot-path API**
(`ConnectionLookup::lookup_by_connection`) implemented as an optional
companion capability alongside `MetadataLookup`. It is **lookup-only**:
the value is never written back as a resource attribute, and the user
config does not name an attribute for it.

### Provider opt-in via `ConnectionLookup`

Whether a `{from: connection}` source is meaningful is a provider
concern. Providers with an IP-keyed index implement `ConnectionLookup`
alongside `MetadataLookup` and override `as_connection_lookup()` to
return `Some(self)`:

- The Kubernetes provider implements it, mapping the peer IP to the
  pod whose `status.podIP` matches.
- A future cloud-instance-metadata provider could implement it by
  mapping the peer IP to a cached `(VM, tags)` record.

Providers whose data is not naturally keyed by IP (file / CSV / YAML;
database / KV; DNS / HTTP -- the shape of Go's `lookupprocessor`) inherit
the default `None` and need no changes; support is additive and opt-in.

The processor calls `as_connection_lookup()` during node construction
and on reload. `None` makes `validate_index_spec` reject
`{from: connection}` rules. The processor does not store the returned
reference: it borrows from the boxed capability handle, so storing both
would be self-referential. It calls `as_connection_lookup()` again on the
hot path, which is a cheap method call.

### Hot-path dispatch

A rule's compiled plan is one of:

- `Composite(KeyShape)` -- build a `LookupKey<'_>` from the named
  resource attributes and call `MetadataLookup::lookup`.
- `Connection` -- read the batch's connection peer address, and call
  `ConnectionLookup::lookup_by_connection`. Provider-internal
  normalization of the peer (IPv4-mapped-IPv6 collapsing, etc.)
  applies on the indexed and queried side just like other catalog
  values (see [Provider catalog](#provider-catalog) on value
  normalization).

Both call paths return `Option<&'a EnrichmentRecord>` borrowed from
the per-batch snapshot, so the rest of the processor (`attributes:`
writes, conflict policy) is unchanged.

If the batch has no peer address (non-socket receiver, or the receiver
did not set it), the `Connection` rule is treated as not-resolvable
and the rule is skipped, the same way an absent resource attribute is.
This keeps the first-match-wins semantics consistent.

### Caveats

- Connection IP is not always the originating client's IP: with NAT,
  load balancers, service meshes, sidecars, gateway hops, or an
  intermediate collector, the observed peer is the last network hop, not
  the workload that produced the telemetry. Because one forwarder fronts
  many sources, a single misattribution can mislabel a large fan-in of
  unrelated telemetry with confident-looking but incorrect enrichment
  -- strictly worse than leaving the resource unenriched. Operators should
  only enable `{from: connection}` on ingestion paths where the peer is
  the actual workload (direct socket-backed receivers), and should prefer higher-priority attribute-based rules (e.g. `k8s.pod.uid`) ahead of
  the connection rule so the IP path is a last resort.
- Ambiguous peer IPs (e.g. `hostNetwork` pods) return a miss (see
  [Non-unique lookup keys](#non-unique-lookup-keys)). That prevents
  only *ambiguous* matches; it does not prevent a *confident wrong*
  match when a forwarder's IP uniquely resolves to the forwarder's own
  pod.
- Merging batches from different connections drops the peer address.
  When a processor such as `batch_processor` or
  `temporal_reaggregation_processor` merges inputs from more than one
  peer, the merged batch has no peer address (`PeerAddrMerger`), so
  `{from: connection}` rules skip it. Place the enricher before any
  cross-connection batching.

## Cache and Memory Model

Memory usage scales with the provider's object count and the configured
attribute set. The provider extension exposes the levers that matter;
for the Kubernetes provider:

- node-scoped filtering (default for agent deployments) holds only the
  pods scheduled on the local node;
- namespace-scoped filtering holds only the pods in the named namespace;
- per-key label/annotation writes are the dominant per-object cost; the
  extension stores only the fields the effective `IndexSpec` lists
  (the union of every registrant's `record_fields`; others are dropped
  at index time);
- discovery sources that are off by default are started lazily, driven by
  the spec.

Per-object overhead is one `EnrichmentRecord` plus one index entry per key
shape. Records are `Arc`-shared across key shapes for the same object.
These are design targets, not contractual guarantees; each extension
instance's footprint scales with what its filter admits and what its
bound processors' `attributes:` blocks declare, independent of other
extension instances in the process.

## Extension scope is a per-provider choice

The capability surface is identical regardless of where the extension
lives. What changes between scopes is the framework binding rules, the
blast radius of restarts and back-fills, and how many discovery loops
run in a multi-group collector. Each provider extension documents its
supported scopes and recommendation.

### Pipeline-group scope

Recommended when the provider's discovery loop is naturally scoped by
something groups vary -- filter / region / account / namespace, client
identity, or any case where restart and back-fill blast radius should
be bounded to one group. The Kubernetes provider
(`urn:otel:extension:k8s_metadata`) is the canonical case: agent-mode groups
want node-narrowed watches, control-plane groups want
namespace-narrowed watches, and different groups may need different
`ServiceAccount` identities. **Group scope is the recommended default
for the Kubernetes provider.**

If two groups in a process happen to need identical enrichment from a
group-scoped provider, the operationally simple answer is to declare
the extension in each group and pay for two discovery loops;
independent reloads and telemetry usually outweigh the duplication.
Merge the groups or pick an engine-scoped provider variant if one loop
is actually required.

### Engine scope

Appropriate when the discovery is naturally one-per-collector -- a
read-only file/DB load, or any provider whose client identity and scope are fixed
at the process level. Avoids redundant discovery; the cost is a wider
blast radius for reloads and back-fills (every binding pipeline sees
a transient miss window during a restart or a union-growing
`set_index_spec()` call).

### Binding rules (any scope)

- Exactly one instance per scope unit.
- Pipeline scope is rejected for metadata providers, because
  pipeline-scoped extensions are created per core.
- A processor may bind any shared extension visible to its pipeline:
  its group's own group-scoped extensions plus all engine-scoped
  extensions. Binding to another group's group-scoped extension is
  rejected.
- Within a scope unit, an extension ID (its key under `extensions:`) is
  unique. How a binding resolves when an inner scope reuses an outer
  scope's extension ID is settled by
  [#5114](https://github.com/open-telemetry/otel-arrow/issues/5114).

A provider may support both scopes; the operator picks at config time.
Build, start, and shutdown order is described in [Lifecycle](#lifecycle).

## Telemetry

The processor is a single concrete component, so its metrics are fixed.
Following the [metrics guide](../../../../../docs/telemetry/metrics-guide.md), outcomes are
bounded attributes on one counter instead of one counter per outcome. The
metric sets use `MeasurementMetricSet` and are registered under
`semconv/registry/metrics/`.

| Instrument | Type | Bounded attribute values | Notes |
| --- | --- | --- | --- |
| Lookups | Counter | `hit`, `miss`, `no_rule` | Incremented once per resource the processor inspects. `no_rule` means no rule's sources were all present, so no lookup ran. |
| Attribute writes | Counter | `written`, `kept`, `overwritten` | `written`: destination was absent. `kept`: destination existed and `conflict_policy` is `keep_existing`. `overwritten`: destination was replaced under `overwrite`. |

Exact metric and attribute names are registered with the implementation,
along with the related Weaver registry and codegen files that CI checks.

The capability does not mandate any extension metrics. Each provider
extension defines and documents its own metrics under its own
`extension.<provider>` set name, scoped to whatever its backend makes
meaningful -- cache size, discovery/watch/poll activity, API or I/O
counters, back-fill progress. These vary too much across backends
(watch vs. poll vs. load-once; API vs. file vs. DB) to specify a common
set here. Outcome counters use `MeasurementMetricSet`; sampled gauges
such as cache size use a plain `MetricSet`.

## Lifecycle

### Startup

1. The engine builds each provider extension once per scope unit,
   including its capability handle, before any consumer in that scope
   unit.
2. The engine builds pipelines. Each per-core processor binds the
   capability via `require_shared` in its factory, compiles its plans,
   and validates and registers its `IndexSpec` (see
   [Index spec registration](#index-spec-registration)). A validation
   failure fails node construction with a config error.
3. The engine spawns the extension's `start()`, then the data-path
   nodes. The extension builds its provider client and starts the
   discovery sources the registered specs need; sources off by default
   are deferred until a spec requires them. The first list / poll / load
   is buffered and published as one snapshot; later apply/delete events
   publish updated snapshots.
4. The pipeline reaches Ready without waiting for the cache. Lookups
   miss until the data they need is published (see
   [Consequence: ordering and first-lookup misses](#consequence-ordering-and-first-lookup-misses)).

### Shutdown

1. The engine sends `shutdown` to data-path nodes in every pipeline
   that binds the extension; each processor finishes its current
   `process()` and drops its capability handle. When a registrant's last
   handle drops, the extension clears its spec, dropping its index
   entries and stopping discovery sources only it required.
2. After every consumer in the scope unit drains, the engine shuts
   down the extension. It cancels discovery tasks, drops the provider
   client, and returns.

### Live Reconfiguration

The processor handles `NodeControlMsg::Config { config }` (same
mechanism as `condense_attributes_processor` and
`recordset_kql_processor`): re-parse, recompile plans, and re-register
the spec as described in
[Index spec registration](#index-spec-registration). Config messages are
fire-and-forget, and returning an error from `process()` stops the node.
So a failed reload keeps the previous plan, emits a warning event, and
returns `Ok(())`.

The extension does **not** receive `NodeControlMsg::Config`. The
extension system defines `ExtensionControlMsg::Config`
([Extension System Architecture](../../../../../docs/extension-system-architecture.md)), but
the engine does not send it yet, so extension config changes currently
need a restart of the scope unit. The two reloads are independent (a
processor `associations` / `attributes` change never touches the
extension's discovery/auth/filter config, and vice versa); the only
coupling is the capability surface -- after either side reloads, the
processor's next `set_index_spec()` or the extension's recomputed union
brings the effective index back into agreement.

| Config field | Hot-swappable | Owner |
| --- | --- | --- |
| `associations`, `attributes` | Yes | Processor (atomic plan publish; calls `set_index_spec`) |
| `conflict_policy` | Yes | Processor |
| Provider discovery / auth / filter knobs | No, until extension reload is wired | Extension; a restart restarts discovery for every binding pipeline |
| Provider behavior toggles | No, until extension reload is wired | Extension |

Extension restarts have a blast radius bounded to the scope unit (the
group for group-scoped, the process for engine-scoped).

## Validation Expectations

Per
[Reference-Informed OTAP-Native Capability Design](../../../../../docs/ai/reference-informed-otap-native-capability-design.md),
validation focuses on user-facing scenarios.

First useful end-to-end scenario (Kubernetes provider):

- DaemonSet collector on a Kubernetes node;
- filelog receiver tailing `/var/log/pods/*`, with resource attributes
  including `k8s.pod.uid`, `k8s.pod.name`, `k8s.namespace.name`,
  `container.id`. Today `filelog_receiver` does not produce these: it
  writes `log.file.*` as log record attributes and uses one resource for
  the whole batch. Something upstream of the processor must derive the
  resource attributes from the log path before this scenario works;
- the `k8s_metadata` extension scoped to the local node only;
- `resource_enricher_processor` associating by explicit rules and
  writing selected pod and container attributes;
- an exporter (debug or OTLP) verifies the enrichment.

Additional scenario coverage:

- per-key label and annotation writes via `{from, to}` entries (e.g.
  `from: k8s.pod.label.app, to: service.name`);
- writes onto an existing attribute under each `conflict_policy`
  (`keep_existing` / `overwrite`);
- live reconfiguration of `associations` / `attributes` does not require
  restart and the next processed resource uses the new plan;
- an invalid processor reload keeps the previous plan and emits a
  warning event;
- **scope blast radius.** Run two pipelines on a 4-core collector in the
  same group binding the same group-scoped extension: verify one
  discovery loop and one cache (via the extension's own
  discovery/cache metrics not double-counting). Then run two groups each
  with its own group-scoped extension: verify restarting one group's
  extension does not disturb the other. For an engine-scoped extension
  bound by pipelines in two groups, verify one loop and that an extension
  restart causes a miss window in every binding pipeline;
- **`set_index_spec()` back-fill and first-lookup miss.** Start with one
  pipeline using one association shape against a provider with many
  existing objects; add a second pipeline at runtime whose `associations`
  references a new shape. Verify the extension's back-fill-progress
  metric rises then falls, lookups with outcome `miss` are non-zero during back-fill,
  and subsequent lookups using the new shape hit. Verify another group's
  extension is unaffected.

## Open Questions

1. **Provider-default attribute set as a `{default: true}` entry.** v1
   requires `attributes:` to be a non-empty explicit list -- operators
   copy the recommended set from the provider's docs. An alternative
   is to let providers publish a "default attribute set" that the
   operator opts into with a `{default: true}` entry composable with
   explicit additions and `{from, to}` renames. The tradeoff is that
   the concept only makes sense for providers with a meaningful
   recommended set (K8s; likely Azure / GCP / AWS instance-metadata
   providers) and is nonsensical for providers whose schema is
   user-defined (file / CSV / YAML lookup; database / KV lookup;
   DNS / HTTP lookup -- the same model as Go's `lookupprocessor`).
   Adopting it forces either (a) a per-provider capability flag plus
   processor logic to fall back when the provider has no default, or
   (b) "no default set" surfacing as a runtime miss instead of a
   config error. It also makes a single config's output depend on the
   provider's version (a new provider release that widens the default
   list silently widens what every "defaults + extras" config writes),
   which conflicts with the same predictability goal that motivated
   dropping wildcards. Open: ship v1 explicit-only and revisit if
   operator feedback shows the convenience is worth the per-provider
   asymmetry, or add `{default: true}` now with a provider trait flag.
