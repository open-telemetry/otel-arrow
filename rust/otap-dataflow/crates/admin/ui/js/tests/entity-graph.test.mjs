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
  assert.ok(graph.edges.every((edge) => edge.data.queues[0].metrics.length === 0));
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
        queues: [{ label: null, metrics: sets.find((set) => set.name === "channel").metrics }],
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
    data.queues.map((queue) => queue.metrics.map((metric) => [metric.name, metric.value])),
    [
      [
        ["queue.depth", 15],
        ["capacity", 128],
      ],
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
  assert.equal(data.queues[0].metrics.length, 2);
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
  assert.deepEqual(data.queues[0].metrics.map((metric) => metric.name), ["queue.depth", "capacity"]);
});

const queuesOf = (graph) =>
  findEdge(graph, "router", "filter_a").data.queues.map((queue) => [
    queue.label,
    queue.metrics.find((metric) => metric.name === "queue.depth")?.value ?? null,
  ]);

const sentOf = (graph) =>
  findEdge(graph, "router", "filter_a").data.sender.metrics.map((metric) => metric.value);

// Scenario: Generation 0 runs on two cores and generation 1 on one of them, all with
// traffic and queued messages. Generation 2 has not reported yet.
// Guarantees: Over all cores, traffic is added up, each generation has its own queue depth,
// averaged over its own cores only, and the silent one is listed without a value.
test("each generation has its own queue", () => {
  const list = [
    { core: 2, generation: 0 },
    { core: 3, generation: 0 },
    { core: 2, generation: 1 },
    { core: 3, generation: 2 },
  ];
  const instances = instancesOf(
    ...list.map((instance) => instanceEntities({ ...WIRING, ...instance }))
  );
  const sets = [
    ...trafficSets(list[0], 1, 10),
    ...trafficSets(list[1], 2, 30),
    ...trafficSets(list[2], 4, 100),
  ];

  const graph = attachMetricSets(buildEntityGraph(instances, { aggregate: true }), sets);
  assert.deepEqual(queuesOf(graph), [
    ["Generation 0", 20],
    ["Generation 1", 100],
    ["Generation 2", null],
  ]);
  const { data } = findEdge(graph, "router", "filter_a");
  assert.deepEqual(data.sender.metrics.map((metric) => metric.value), [7]);

  const onCore2 = instances.filter((instance) => instance.core.attributes.id === 2);
  assert.deepEqual(queuesOf(attachMetricSets(buildEntityGraph(onCore2), sets)), [
    ["Generation 0", 10],
    ["Generation 1", 100],
  ]);
});

// Scenario: Two instances of one generation overlap on the selected core.
// Guarantees: Their queues are listed separately with exact values and different labels,
// while their traffic is added up.
test("overlapping instances of one generation have separate queues", () => {
  const instances = instancesOf(
    instanceEntities({ ...WIRING, run: "aaaaaaaa" }),
    instanceEntities({ ...WIRING, run: "bbbbbbbb" })
  );
  const sets = [
    ...trafficSets({ run: "aaaaaaaa" }, 3, 10),
    ...trafficSets({ run: "bbbbbbbb" }, 4, 30),
  ];

  const graph = attachMetricSets(buildEntityGraph(instances), sets);
  assert.deepEqual(queuesOf(graph), [
    ["Generation 0, instance aaaaaaaa", 10],
    ["Generation 0, instance bbbbbbbb", 30],
  ]);
  assert.deepEqual(sentOf(graph), [7]);
});

// Scenario: A pipeline was deleted and created again. Both have a generation 0 with queued
// messages and traffic, and the old one is still listed.
// Guarantees: Their queues are not averaged together and have different labels, while their
// traffic is added up.
test("a recreated pipeline has its own queue", () => {
  const list = [{ uid: "old-aaaaaaaa" }, { uid: "new-bbbbbbbb", core: 3 }];
  const instances = instancesOf(
    ...list.map((instance) => instanceEntities({ ...WIRING, ...instance }))
  );
  const sets = [...trafficSets(list[0], 3, 10), ...trafficSets(list[1], 4, 30)];

  const graph = attachMetricSets(buildEntityGraph(instances, { aggregate: true }), sets);
  assert.deepEqual(queuesOf(graph), [
    ["Generation 0 (pipeline bbbbbbbb)", 30],
    ["Generation 0 (pipeline aaaaaaaa)", 10],
  ]);
  assert.deepEqual(sentOf(graph), [7]);
});

// Scenario: One core reports its queues, and another still exports a depth and capacity of 0
// because it has not reported them yet. Then no core has reported.
// Guarantees: The average covers only the core that reported, and without any the queue is
// listed without values instead of a depth of 0.
test("queues that have not been reported yet have no values", () => {
  const cores = [{ core: 2 }, { core: 3 }];
  const instances = instancesOf(
    ...cores.map((instance) => instanceEntities({ ...WIRING, ...instance }))
  );
  const unreported = (sets) =>
    sets.map((set) =>
      set.name === "channel"
        ? { ...set, metrics: set.metrics.map((metric) => ({ ...metric, value: 0 })) }
        : set
    );
  const valuesOf = (...sets) =>
    findEdge(
      attachMetricSets(buildEntityGraph(instances, { aggregate: true }), sets.flat()),
      "router",
      "filter_a"
    ).data.queues.map((queue) => queue.metrics.map((metric) => [metric.name, metric.value]));

  const [first, second] = cores.map((instance) => trafficSets(instance, 1, 20));
  assert.deepEqual(valuesOf(first, unreported(second)), [
    [
      ["queue.depth", 20],
      ["capacity", 128],
    ],
  ]);
  assert.deepEqual(valuesOf(unreported(first), unreported(second)), [[]]);
});

// Scenario: Two pipelines with one generation each are drawn in the connected view, and one
// of them then gets a second generation.
// Guarantees: Only the queues of the pipeline with several generations are labelled.
test("queues are labelled only for a pipeline with several generations", () => {
  const labels = (...lists) => {
    const graph = buildEntityGraph(instancesOf(...lists), {
      scopeByPipeline: true,
      aggregate: true,
    });
    return ["demo|ingest", "demo|other"].map((key) =>
      graph.edges
        .find((edge) => edge.data.sender.pipelineKey === key)
        .data.queues.map((queue) => queue.label)
    );
  };
  const lists = [
    instanceEntities(WIRING),
    instanceEntities({ ...WIRING, pipeline: "other", uid: "uid-2" }),
  ];

  assert.deepEqual(labels(...lists), [[null], [null]]);
  assert.deepEqual(labels(...lists, instanceEntities({ ...WIRING, generation: 1 })), [
    ["Generation 0", "Generation 1"],
    [null],
  ]);
});

// Scenario: A node reports a counter and a gauge in two generations, and the rollout changed
// one of its attributes.
// Guarantees: The counter is shown once as a sum. The gauge is shown per generation, and
// the node does not claim to belong to one generation.
test("node gauges stay separate per generation", () => {
  const lists = [0, 1].map((generation) => instanceEntities({ ...WIRING, generation }));
  const sets = [0, 1].map((generation) => {
    const set = nodeSet("router", "receiver", { generation }, [
      counter("consumed", 5),
      gauge("pending", 10 * (generation + 1)),
    ]);
    set.attributes["node.urn"] = { String: `urn:v${generation}` };
    return set;
  });

  for (const aggregate of [false, true]) {
    const graph = attachMetricSets(buildEntityGraph(instancesOf(...lists), { aggregate }), sets);
    const node = graph.nodes.find((item) => item.id === "router");
    assert.deepEqual(
      node.metricSets.map((set) => [set.label, set.metrics.map((metric) => metric.value)]),
      [
        [undefined, [10]],
        ["Generation 0", [10]],
        ["Generation 1", [20]],
      ]
    );
    assert.equal("pipeline_instance.deployment_generation" in node.displayAttrs, false);
    assert.equal(node.displayAttrs["pipeline.uid"], "uid-1");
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
