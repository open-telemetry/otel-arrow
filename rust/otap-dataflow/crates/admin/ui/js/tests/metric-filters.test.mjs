import test from "node:test";
import assert from "node:assert/strict";

import { extractEngineSummary } from "../engine-metrics.js";
import { buildGraph } from "../graph-model.js";
import { aggregateMetricSets, getDagMetricSets } from "../metric-filters.js";
import { makePipelineSelectionKey } from "../pipeline-utils.js";
import { deriveClientDeltas } from "../polling-controller.js";
import { channelSets, gauge, pipelineAttrs } from "./channel-fixtures.mjs";

const ALL_CORES = "__all__";

function instanceSets(instance, messages) {
  return [
    { name: "pipeline", attributes: pipelineAttrs(instance), metrics: [] },
    ...channelSets({
      id: "hyperedge:1",
      senders: [["gen", "default", messages]],
      receivers: [["sink", "input", messages]],
      instance,
    }),
  ];
}

function dag(sets, core = ALL_CORES) {
  const selected = getDagMetricSets(
    sets,
    { mode: "single" },
    { selectedPipelineKey: makePipelineSelectionKey("demo", "ingest"), selectedCoreId: core }
  );
  return buildGraph(selected, 1, ["pdata"]);
}

const sentMessages = (graph) =>
  graph.edges[0].data.sender.metrics.reduce((sum, metric) => sum + metric.value, 0);

// Scenario: During a rollout, two instances of a pipeline run on the same core, and the
// first instance still runs alone on another core.
// Guarantees: The view shows one edge with the traffic of all selected instances, for
// one core as for all, and the shared core is counted once.
test("overlapping pipeline instances share one graph", () => {
  const sets = [
    ...instanceSets({ core: 2, generation: 0 }, 5),
    ...instanceSets({ core: 3, generation: 0 }, 7),
    ...instanceSets({ core: 3, generation: 1 }, 2),
  ];

  for (const [core, sent] of [
    [ALL_CORES, 14],
    ["3", 9],
  ]) {
    const graph = dag(sets, core);
    assert.equal(graph.nodes.length, 2);
    assert.equal(graph.edges.length, 1);
    assert.equal(sentMessages(graph), sent);
  }
  assert.equal(extractEngineSummary(sets).coreCount, 2);
});

// Scenario: The engine restarts between two polls. `pipeline.uid` changes and the counters
// start over, already above their previous values.
// Guarantees: The graph is unchanged, the first poll after the restart shows no traffic
// instead of a jump, and the next poll shows only the new messages.
test("an engine restart keeps the graph and does not produce a jump", () => {
  const state = {};
  const poll = (uid, messages, nowMs) =>
    dag(deriveClientDeltas(instanceSets({ uid }, messages), state, nowMs));

  poll("uid-1", 10, 1_000);
  assert.equal(sentMessages(poll("uid-1", 15, 2_000)), 5);

  const restarted = poll("uid-2", 100, 3_000);
  assert.equal(restarted.edges.length, 1);
  assert.equal(sentMessages(restarted), 0);
  assert.equal(sentMessages(poll("uid-2", 104, 4_000)), 4);
});

// Scenario: Two cores report a duration distribution, one of them with percentiles.
// Guarantees: The merged distribution covers both cores, and percentiles that hold for
// only one core are left out.
test("aggregateMetricSets merges distributions across cores", () => {
  const set = (core, value) => ({
    name: "node.completion",
    attributes: pipelineAttrs({ core }),
    metrics: [{ name: "duration", instrument: "exponential_histogram", value }],
  });

  const [merged] = aggregateMetricSets([
    set(2, { min: 2, max: 5, sum: 9, count: 3, details: { p50: 2 } }),
    set(3, { min: 1, max: 4, sum: 5, count: 2 }),
  ]);

  assert.deepEqual(merged.metrics[0].value, { min: 1, max: 5, sum: 14, count: 5 });
});

// Scenario: During a rollout, the queue of the first instance is full and the channel of
// the starting instance has not reported yet.
// Guarantees: The queue depth and capacity on the edge come from the same instance.
test("overlapping pipeline instances do not mix their queue gauges", () => {
  const instance = (generation, depth, capacity) => ({
    name: "channel",
    attributes: {
      ...pipelineAttrs({ generation }),
      "channel.id": "hyperedge:1",
      "channel.kind": "pdata",
    },
    metrics: [gauge("queue.depth", depth), gauge("capacity", capacity)],
  });
  const sets = [
    instance(0, 100, 100),
    instance(1, 0, 0),
    ...instanceSets({ generation: 0 }, 5).filter((set) => set.name !== "channel"),
  ];

  for (const core of [ALL_CORES, "2"]) {
    const { metrics } = dag(sets, core).edges[0].data;
    const value = (name) => metrics.find((metric) => metric.name === name).value;
    assert.deepEqual([value("queue.depth"), value("capacity")], [100, 100]);
  }
});
