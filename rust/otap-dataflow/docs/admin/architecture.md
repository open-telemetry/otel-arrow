# Admin UI Architecture

## Scope

This document describes the embedded single-page admin UI served by the
`otel-arrow-dfe-admin` crate.

The UI continuously polls the entities and metrics of the engine. Entities tell
what exists, and metrics only give values. From them it renders:

- engine cards,
- pipeline cards,
- Tokio runtime cards,
- time-series charts,
- channel DAG topology (data and optional control),
- selection details for nodes and channels.

Polling cadence is controlled by `POLL_INTERVAL_MS` (currently 2000 ms).

## Runtime overview

The UI and telemetry endpoints are served from one origin by the same admin
HTTP server.

Request flow:

1. `GET /` or `GET /dashboard` serves the embedded UI shell.
2. Browser loads static assets from `/static/*`.
3. UI polls `/api/v1/telemetry/metrics` (or `/api/v1/metrics` alias) with:
   - `format=json`
   - `reset=false`
   - optional `keep_all_zeroes=true|false`
4. In the same poll, UI reads `/api/v1/entities`.
5. Client logic builds selectors, counts and topology from the entities, derives
   deltas/rates/summaries from the metrics, joins the two by entity uid, and
   updates cards, charts, and topology.

When calling endpoints directly outside browser-relative paths, use:

- `http://<admin-host>:<admin-port>/api/v1/telemetry/metrics`
- `http://<admin-host>:<admin-port>/api/v1/metrics`
- `http://<admin-host>:<admin-port>/api/v1/entities`

## Main design principles

- Keep browser interactions single-origin.
- Prefer deterministic transformations over implicit heuristics.
- Handle sparse/missing metrics without UI flicker.
- Keep topology readable first, then dense.
- Keep the UI diagnostic-focused and near-real-time.
- Favor modular JS boundaries over a growing monolith.

## General development guidelines

- Reuse existing controls/styles before introducing new UI patterns.
- When adding metrics, wire extraction/aggregation/rendering together.
- Preserve freeze/scrub and hover synchronization behavior.
- Preserve default selector semantics (`ALL` core where applicable).
- Avoid changing metric-name contracts silently.

## Data source and acquisition

### Entities

`runMetricsPoll()` requests `/api/v1/entities` on every metrics poll, so new
entities appear and removed ones go away even without metrics. `entity-model.js`
parses the response and links the entities along their relationships.

The two requests are separate, so metrics can name an entity that was not listed
yet. The entities are then requested once more in the same poll. A metric set that
is still unknown is skipped until the next poll, in every view and in the engine
cards.

A failed or malformed entity response is shown like a failed metrics request. There
is no fallback to metrics. If only the metrics timestamp is invalid or not newer
than the last one, the sample is ignored but the entities still apply.

Two things do not come from entities:

- links between pipelines, because topics are not entities; they come from the
  `exporter.topic` and `receiver.topic` metric sets of listed instances
- pipeline health, which comes from `/api/v1/status`

### Metrics endpoint strategy

`metrics-api.js` builds same-origin candidates only:

1. `/api/v1/telemetry/metrics?...`
2. `/api/v1/metrics?...`

`fetchMetricsFromCandidates()` probes candidates in order and caches the first
successful URL for the next cycle.

### Snapshot contract

Expected payload:

- `timestamp`
- `metric_sets[]`, each with the `entity_uid` of its entity

Main consumed metric-set families:

- `engine`
- `pipeline`
- `tokio.runtime`
- `channel`
- `channel.sender`
- `channel.receiver`
- `exporter.topic`
- `receiver.topic`
- metric sets of nodes and their ports

## State model

UI state lives in module-level variables in `main.js`.

### Acquisition state

- `lastSampleTs`, `lastSampleSeconds`
- `lastEntityModel`, `lastMetricSets`
- `resolvedMetricsUrl`
- connection/error display state

### Filter and selection state

- `selectedPipelineKey`, `selectedGenerationKey` (null for all), `selectedCoreId`
- `selectedEdgeId`, `selectedNodeId`
- `hideZeroActivity`, `dagSearchQuery`, `metricMode`
- `showControlChannels`, `showPipelineCharts`

Filter changes reset dependent visualization state through
`resetVisualizationStateForFilterChange()`. This includes the automatic choice of
another pipeline, generation or core when the selected one is gone
(`resolveSelection()`). Polls that leave the view as it was do not reset it.

### Time and hover state

- `windowMinutes`
- freeze/scrub: `freezeActive`, `freezeAnchorMs`, `freezeTimeMs`
- synchronized hover: `globalHoverTs`, `pipelineHoverTs`, `nodeHoverTs`

### Derived and chart state

- previous counter value per series for delta derivation:
  `clientDeltaPrevBySeries`
- hold-last engine values: `lastEngineCpuUtilPercent`,
  `lastEngineMemoryRssMiB`, `lastEngineUptimeSeconds`
- bounded in-memory series: `pipelineSeries`, `channelSeries`, `nodeSeries`
- live chart instances: `pipelineCharts`, `channelChart`, `nodeCharts`

Series are trimmed to `MAX_WINDOW_MS`.

## Selector and attribute handling

`pipeline-utils.js` centralizes:

- attribute normalization (`normalizeAttributes`)
- pipeline/group extraction for topic metric sets and chart series
- stable selection-key construction
- core selector fallback (`resolveSelectedCoreId`, default `__all__`)

Selector entries come from `entity-model.js`: pipelines from `getPipelineEntries()`
and the cores that they run on from `getPipelineCoreIds()`. A pipeline without
instances can be selected, and shows no cores and an empty graph.

The generation selector lists the generations of the selected pipeline with their
cores (`getPipelineGenerations()`), and is shown only if there are several, for
example during a rollout:

- The default is all generations. A selected generation that goes away falls back
  to all.
- The core selector lists only cores of the selected generation. A selected core
  that the generation does not run on falls back to all cores.
- A generation is identified by `pipeline.uid` and its number, because a pipeline
  that was deleted and created again starts over with its numbers. The labels then
  name the end of the pipeline uid.
- The view of connected pipelines always shows all generations.
- Only one of the generation and core selectors is open at a time, and Escape
  closes it (`setOpenDropdown()`).
- The engine lists an entity until its last metrics are exported, so a stopped
  generation can stay in the list for a short time.

Pipeline selector UI keeps hierarchy readability using optgroups by
`pipeline_group.id`.

## Metric derivation and card updates

### Engine cards

`engine-metrics.js` provides:

- `extractEngineSummary()`
- `deriveEngineCardValues()`

Rules:

- optional skip of all-zero engine snapshots (`skipAllZeroSnapshots`)
- optional hold-last behavior for sparse snapshots (`holdLastValues`)
- count groups, pipelines and cores from entities (`getEngineCounts()`)
- derive engine uptime from `pipeline.uptime` (max observed)

### Pipeline and Tokio cards

`main.js` derives:

- direct averages/sums for gauge-like fields
- rates from the per-poll deltas of `deriveClientDeltas()`, using the current
  sample interval

Deltas are taken per entity and series before metric sets are added up. Every
pipeline instance has its own entities, so its start or stop does not change the
rates of the others, even if two instances have the same core and generation.

Derived values are also recorded into `pipelineSeries` for chart rendering and
freeze/scrub playback.

### Aggregation

`aggregateMetricSets()` merges the sets of one entity across cores and across the
pipeline instances of one generation that overlap. Data points with different
attributes stay separate.

`updateNodeSeries()` adds one point per node metric and poll, with the traffic of
all selected instances.

A node metric or channel without values in a poll gets a point of nulls: a gap in
the chart, and an idle edge. Its series is removed once only gaps are left.

## Graph construction and topology rules

### Graph construction (`entity-graph.js`)

`buildEntityGraph()` builds the graph of the selected pipeline instances for one
channel kind (`pdata` or `control`), without values:

- nodes and their `node.kind` come from `node` entities
- edges come from `connected_to` relationships: a port sends to a channel, and
  the channel leads to the ports that receive from it
- a node control channel is connected to its node and drawn as an edge from the
  node to itself; the control channel of an extension belongs to no node
- a channel with several senders or receivers gives one edge per pair
- nodes and channels with the same id in several instances are drawn once
- stable edge ids: `<channelId>::<source>::<target>::<port>`
- node and port lists are sorted for deterministic behavior

`attachMetricSets()` then adds the values:

- metric sets are joined to nodes, ports and channels by `entity_uid`
- the data points of `channel.sender` and `channel.receiver` name their endpoint
  in `node.id` and `port.id`, which are matched within the instance
- sets and data points that match nothing are skipped
- nodes and edges without metrics stay in the graph without values
- a `channel` set with a capacity of 0 has not been reported yet and is skipped,
  so the queue has no values and does not count in averages
- traffic of all shown instances is added up
- queue depth, capacity and node gauges are averaged over the cores of one
  generation, but never over generations: `getGaugeGroups()` gives each generation
  its own labelled values
- with one core selected, each instance has its own exact values, because two
  instances of one generation can overlap on a core during a resize or rollback
- nodes without channels stay in the graph too; "No pdata channels found." is
  shown only for a graph without nodes
- user-configured (`custom`) node attributes are not part of the entity, so they
  show once the node reports metrics

### Layout and readability rules (`layoutGraph`)

- classify nodes into receiver/processor/exporter lanes using `node.kind`
- compute processor columns from processor->processor topological levels
- rank nodes by traffic for ordering
- size nodes from port count and label width
- reduce overlap/intersection through iterative placement refinement
- emit lane metadata for visual lane backgrounds and labels

### Render-time cleanliness rules (`renderGraph`)

- optional zero-activity filter removes inactive edges/nodes
- optional search filter keeps relevant subgraph context
- a selected node or edge that is no longer in the graph is deselected
- node ports are re-sorted by current traffic intensity
- control channels are overlaid only when explicitly enabled

## How to test

UI JS module tests (from repo root):

```bash
./scripts/run-ui-js-tests.sh
```

Single UI test (or glob):

```bash
./scripts/run-ui-js-tests.sh crates/admin/ui/js/tests/graph-renderer.test.mjs
```

Recommended JS syntax check:

```bash
node --check crates/admin/ui/js/main.js \
  crates/admin/ui/js/charts-controller.js \
  crates/admin/ui/js/dag-interaction-controller.js \
  crates/admin/ui/js/graph-renderer.js \
  crates/admin/ui/js/pipeline-charts-controller.js \
  crates/admin/ui/js/selection-details-controller.js \
  crates/admin/ui/js/metrics-api.js \
  crates/admin/ui/js/pipeline-utils.js \
  crates/admin/ui/js/engine-metrics.js \
  crates/admin/ui/js/pipeline-metrics.js \
  crates/admin/ui/js/selection-model.js \
  crates/admin/ui/js/selectors-ui.js \
  crates/admin/ui/js/inter-pipeline-topology.js \
  crates/admin/ui/js/control-utils.js \
  crates/admin/ui/js/dom-safety.js
```

## Future CI integration

UI module tests should be integrated as a **separate GitHub Actions job**
focused only on JavaScript UI validation.

Recommended UI-only CI job:

1. Trigger only when UI JS paths change:
   - `rust/otap-dataflow/crates/admin/ui/js/**`
   - `rust/otap-dataflow/scripts/run-ui-js-tests.sh`
2. Run only:
   - `./rust/otap-dataflow/scripts/run-ui-js-tests.sh`
3. Mark this job as its own required PR status check
   (independent from Rust checks).

Practical CI notes:

- Pin a Node.js version in CI to avoid drift.
- Keep the JS tests browserless and deterministic
  (no network, no timers by default).
- Keep this job independent from `rust-required-status-check` so UI failures
  are isolated.

## Current limits

- This UI is not a persistence/analytics frontend.
- Snapshot polling is periodic, not event-streamed.
- Some card values are derived from emitted telemetry; fidelity depends on
  metric availability and quality.
