import test from "node:test";
import assert from "node:assert/strict";

import { attachMetricSets, buildEntityGraph } from "../entity-graph.js";
import { parseEntities } from "../entity-model.js";
import { deriveClientDeltas } from "../polling-controller.js";
import {
  channelSets,
  counter,
  extensionControlSets,
  gauge,
  nodeControlSets,
  nodeSet,
} from "./channel-fixtures.mjs";
import { entitiesResponse, instanceEntities } from "./entity-fixtures.mjs";

const WIRING = {
  nodes: [
    ["router", "receiver"],
    ["filter_a", "processor"],
    ["filter_b", "processor"],
    ["sink", "exporter"],
  ],
  channels: [
    {
      id: "hyperedge:1",
      senders: [["router", "logs"]],
      receivers: [
        ["filter_a", "input"],
        ["filter_b", "input"],
      ],
    },
    {
      id: "hyperedge:2",
      senders: [
        ["filter_a", "default"],
        ["filter_b", "default"],
      ],
      receivers: [["sink", "input"]],
    },
  ],
};

const instancesOf = (...lists) => parseEntities(entitiesResponse(...lists)).instances;
const edgeNames = (graph) =>
  graph.edges.map((edge) => `${edge.source}[${edge.port}]->${edge.target}`).sort();
const total = (metrics) => metrics.reduce((sum, metric) => sum + metric.value, 0);
const findEdge = (graph, source, target) =>
  graph.edges.find((edge) => edge.source === source && edge.target === target);

function trafficSets(instance, messages, depth = 0) {
  return [
    ...WIRING.nodes.map(([id, kind]) =>
      nodeSet(id, kind, instance, [counter("consumed", messages)])
    ),
    ...channelSets({
      id: "hyperedge:1",
      senders: [["router", "logs", messages]],
      receivers: [
        ["filter_a", "input", messages],
        ["filter_b", "input", 0],
      ],
      depth,
      instance,
    }),
    ...channelSets({
      id: "hyperedge:2",
      senders: [
        ["filter_a", "default", messages],
        ["filter_b", "default", 0],
      ],
      receivers: [["sink", "input", messages]],
      depth,
      instance,
    }),
  ];
}

// Scenario: A pipeline that has not reported any metrics is shown.
// Guarantees: All its nodes, ports and edges appear with their kinds, and hold no values.
test("buildEntityGraph needs no metrics", () => {
  const graph = attachMetricSets(buildEntityGraph(instancesOf(instanceEntities(WIRING))), []);

  assert.deepEqual(edgeNames(graph), [
    "filter_a[default]->sink",
    "filter_b[default]->sink",
    "router[logs]->filter_a",
    "router[logs]->filter_b",
  ]);
  assert.deepEqual(
    graph.nodes.map((node) => [node.id, node.attrs["node.kind"], node.outPorts]),
    [
      ["filter_a", "processor", ["default"]],
      ["filter_b", "processor", ["default"]],
      ["router", "receiver", ["logs"]],
      ["sink", "exporter", []],
    ]
  );
  assert.ok(graph.nodes.every((node) => node.metricSets.length === 0));
  assert.ok(graph.edges.every((edge) => edge.data.metrics.length === 0));
  assert.ok(graph.edges.every((edge) => edge.data.sender.metrics.length === 0));
});

// Scenario: One instance, all of whose nodes and channels report metrics, is shown with
// and without scoped ids.
// Guarantees: Nodes and edges have every field that the layout, rendering and detail stages
// read, and only the ids change when they are scoped.
test("the graph of a reporting instance has the shape that rendering expects", () => {
  const sets = trafficSets({}, 5, 1);
  const instanceAttrs = {
    "pipeline_group.id": "demo",
    "pipeline.id": "ingest",
    "pipeline.uid": "uid-1",
    "core.id": "2",
    "numa_node.id": "0",
    "pipeline_instance.deployment_generation": "0",
  };
  const nodeAttrs = {
    ...instanceAttrs,
    "node.id": "router",
    "node.kind": "receiver",
    "node.urn": "urn:otel:receiver:test",
  };

  for (const [scopeByPipeline, scope] of [
    [false, ""],
    [true, "demo|ingest@@"],
  ]) {
    const graph = attachMetricSets(
      buildEntityGraph(instancesOf(instanceEntities(WIRING)), {
        scopeByPipeline,
        sampleSeconds: 1,
      }),
      sets
    );

    assert.deepEqual(
      graph.nodes.map((node) => node.id),
      ["filter_a", "filter_b", "router", "sink"].map((id) => `${scope}${id}`)
    );
    assert.deepEqual(graph.nodes[2], {
      id: `${scope}router`,
      displayId: "router",
      attrs: { ...nodeAttrs, "ui.pipeline.key": "demo|ingest" },
      displayAttrs: nodeAttrs,
      metricSets: [
        { name: "node.input", attrs: nodeAttrs, metrics: [counter("consumed", 5)] },
      ],
      outPorts: ["logs"],
    });
    assert.equal(graph.edges.length, 4);
    assert.deepEqual(findEdge(graph, `${scope}router`, `${scope}filter_a`), {
      id: `${scope}hyperedge:1::${scope}router::${scope}filter_a::logs`,
      channelId: `${scope}hyperedge:1`,
      channelDisplayId: "hyperedge:1",
      source: `${scope}router`,
      target: `${scope}filter_a`,
      sourceDisplayId: "router",
      targetDisplayId: "filter_a",
      port: "logs",
      data: {
        id: `${scope}hyperedge:1`,
        displayId: "hyperedge:1",
        kind: "pdata",
        attrs: {
          ...instanceAttrs,
          "channel.id": "hyperedge:1",
          "channel.kind": "pdata",
          "channel.mode": "local",
          "channel.type": "mpsc",
          "channel.impl": "internal",
        },
        metrics: sets.find((set) => set.name === "channel").metrics,
        sender: {
          nodeId: `${scope}router`,
          displayNodeId: "router",
          pipelineKey: "demo|ingest",
          metrics: sets.find((set) => set.name === "channel.sender").metrics,
          port: "logs",
        },
        receiver: {
          nodeId: `${scope}filter_a`,
          displayNodeId: "filter_a",
          pipelineKey: "demo|ingest",
          metrics: sets.find((set) => set.name === "channel.receiver").metrics,
          port: "input",
        },
        multiSender: false,
        multiReceiver: true,
      },
    });
    assert.deepEqual(graph.meta, { pipelines: ["ingest"], channelCount: 2, sampleSeconds: 1 });
  }
});

// Scenario: Two instances of one generation overlap on a core, and only one has traffic.
// Guarantees: The merged graph adds up both, while the graph of each instance has only its
// own traffic although all attributes of the two are equal.
test("attachMetricSets joins overlapping instances by uid", () => {
  const instances = instancesOf(
    instanceEntities({ ...WIRING, run: 0 }),
    instanceEntities({ ...WIRING, run: 1 })
  );
  const sets = [...trafficSets({ run: 0 }, 5), ...trafficSets({ run: 1 }, 2)];
  const sent = (selected, options) => {
    const graph = attachMetricSets(buildEntityGraph(selected, options), sets);
    assert.equal(graph.nodes.length, 4);
    assert.equal(graph.edges.length, 4);
    assert.equal(total(findEdge(graph, "filter_b", "sink").data.sender.metrics), 0);
    return total(findEdge(graph, "router", "filter_a").data.sender.metrics);
  };

  assert.equal(sent(instances), 7);
  assert.equal(sent(instances, { aggregate: true }), 7);
  assert.deepEqual(instances.map((instance) => sent([instance])).sort(), [2, 5]);
});

// Scenario: A pipeline runs on two cores, and all cores are selected.
// Guarantees: Counters are added up and queue gauges averaged into one value each, nodes
// have one block per metric set, and no node claims to be on a single core.
test("aggregate merges the values of all cores", () => {
  const graph = attachMetricSets(
    buildEntityGraph(
      instancesOf(
        instanceEntities({ ...WIRING, core: 2 }),
        instanceEntities({ ...WIRING, core: 3 })
      ),
      { aggregate: true }
    ),
    [...trafficSets({ core: 2 }, 5, 10), ...trafficSets({ core: 3 }, 7, 20)]
  );

  const { data } = findEdge(graph, "filter_a", "sink");
  assert.deepEqual(data.sender.metrics.map((metric) => metric.value), [12]);
  assert.deepEqual(
    data.metrics.map((metric) => [metric.name, metric.value]),
    [
      ["queue.depth", 15],
      ["capacity", 128],
    ]
  );
  for (const node of graph.nodes) {
    assert.equal(node.metricSets.length, 1);
    assert.equal(node.metricSets[0].metrics[0].value, 12);
    assert.equal("core.id" in node.attrs, false);
    assert.equal("numa_node.id" in node.displayAttrs, false);
  }
});

// Scenario: Values arrive for an unlisted instance and for a port that the channel does
// not have, next to values of the shown instance.
// Guarantees: They are skipped without an error and do not change the graph.
test("attachMetricSets skips what it cannot join", () => {
  const graph = attachMetricSets(buildEntityGraph(instancesOf(instanceEntities(WIRING))), [
    ...trafficSets({}, 5),
    ...trafficSets({ generation: 9 }, 100),
    ...channelSets({
      id: "hyperedge:1",
      senders: [["router", "other", 100]],
      receivers: [],
    }),
    { name: "legacy", attributes: {}, metrics: [counter("messages", 100)] },
  ]);

  assert.equal(graph.edges.length, 4);
  assert.equal(total(findEdge(graph, "router", "filter_a").data.sender.metrics), 5);
});

// Scenario: A node and an extension have the same name, and both control channels report.
// Guarantees: The node's channel is an edge from the node to itself with its own traffic,
// and the extension's channel is no edge.
test("control channels belong to the node that they are connected to", () => {
  const graph = attachMetricSets(
    buildEntityGraph(
      instancesOf(instanceEntities({ nodes: [["auth", "processor"]], extensions: ["auth"] })),
      { channelKind: "control" }
    ),
    [...nodeControlSets("auth", 3), ...extensionControlSets("auth", 50)]
  );

  assert.deepEqual(edgeNames(graph), ["auth[default]->auth"]);
  const { data } = graph.edges[0];
  assert.equal(total(data.sender.metrics), 3);
  assert.equal(total(data.receiver.metrics), 3);
  assert.equal(data.metrics.length, 2);
});

// Scenario: One channel endpoint reports its outcomes and failures in several metric sets.
// Guarantees: All its points are on the one sender of one edge, and the queue gauges belong
// to the channel instead of an endpoint.
test("attachMetricSets collects the data points of an endpoint", () => {
  const sets = trafficSets({}, 5, 1);
  const point = { "node.id": "router", "port.id": "logs", signal: "logs" };
  const sender = sets.find((set) => set.name === "channel.sender");
  sets.push(
    { ...sender, metrics: [counter("messages", 1, { ...point, outcome: "refused" })] },
    { ...sender, metrics: [counter("failures", 1, { ...point, "error.type": "full" })] }
  );

  const graph = attachMetricSets(buildEntityGraph(instancesOf(instanceEntities(WIRING))), sets);

  assert.equal(graph.edges.length, 4);
  const { data } = findEdge(graph, "router", "filter_a");
  assert.equal(data.sender.metrics.length, 3);
  assert.equal(data.receiver.metrics.length, 1);
  assert.deepEqual(data.metrics.map((metric) => metric.name), ["queue.depth", "capacity"]);
});

// Scenario: During a rollout, the queue of the old instance is full and the channel of the
// new instance reports an empty queue without a capacity.
// Guarantees: The first depth and capacity of the edge, which are shown, come from the same
// instance and are not averaged over generations.
test("attachMetricSets does not mix the queue gauges of two generations", () => {
  const instances = instancesOf(
    instanceEntities({ ...WIRING, generation: 0 }),
    instanceEntities({ ...WIRING, generation: 1 })
  );
  const queue = (generation, depth, capacity) => ({
    ...trafficSets({ generation }, 0).find((set) => set.name === "channel"),
    metrics: [gauge("queue.depth", depth), gauge("capacity", capacity)],
  });
  const sets = [queue(0, 100, 100), queue(1, 0, 0)];

  for (const aggregate of [false, true]) {
    const graph = attachMetricSets(buildEntityGraph(instances, { aggregate }), sets);
    const { metrics } = findEdge(graph, "router", "filter_a").data;
    const value = (name) => metrics.find((metric) => metric.name === name).value;
    assert.deepEqual([value("queue.depth"), value("capacity")], [100, 100]);
  }
});

// Scenario: The engine restarts between two polls. All uids change and the counters start
// over, already above their previous values.
// Guarantees: The graph is unchanged, the first poll after the restart shows no traffic
// instead of a jump, and the next poll shows only the new messages.
test("an engine restart keeps the graph and does not produce a jump", () => {
  const state = {};
  const poll = (uid, messages, nowMs) => {
    const graph = attachMetricSets(
      buildEntityGraph(instancesOf(instanceEntities({ ...WIRING, uid })), { aggregate: true }),
      deriveClientDeltas(trafficSets({ uid }, messages), state, nowMs)
    );
    assert.equal(graph.edges.length, 4);
    return total(findEdge(graph, "router", "filter_a").data.sender.metrics);
  };

  poll("uid-1", 10, 1_000);
  assert.equal(poll("uid-1", 15, 2_000), 5);
  assert.equal(poll("uid-2", 100, 3_000), 0);
  assert.equal(poll("uid-2", 104, 4_000), 4);
});
