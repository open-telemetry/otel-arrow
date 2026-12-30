import test from "node:test";
import assert from "node:assert/strict";

import { buildGraph } from "../graph-model.js";
import {
  channelSets,
  counter,
  extensionControlSets,
  nodeControlSets,
  nodeSet,
} from "./channel-fixtures.mjs";

const edgeNames = (graph) =>
  graph.edges.map((edge) => `${edge.source}[${edge.port}]->${edge.target}`).sort();
const sentMessages = (edge) =>
  edge.data.sender.metrics.reduce((sum, metric) => sum + metric.value, 0);

// Scenario: One channel endpoint is reported as several data points in several metric sets.
// Guarantees: The points merge into one sender, one receiver, and one graph edge, and the
// queue gauges belong to the channel instead of an endpoint.
test("buildGraph merges the data points of a channel endpoint", () => {
  const sets = channelSets({
    id: "hyperedge:1",
    senders: [["source", "default", 5]],
    receivers: [["target", "input", 4]],
    depth: 1,
  });
  const point = { "node.id": "source", "port.id": "default", signal: "logs" };
  sets.push(
    { ...sets[0], metrics: [counter("messages", 1, { ...point, outcome: "refused" })] },
    { ...sets[0], metrics: [counter("failures", 1, { ...point, "error.type": "full" })] }
  );

  const graph = buildGraph(sets, 1, ["pdata"]);

  assert.deepEqual(edgeNames(graph), ["source[default]->target"]);
  const { data } = graph.edges[0];
  assert.equal(data.sender.metrics.length, 3);
  assert.equal(data.receiver.metrics.length, 1);
  assert.deepEqual(
    data.metrics.map((metric) => [metric.name, metric.value]),
    [
      ["queue.depth", 1],
      ["capacity", 128],
    ]
  );
  assert.equal(data.multiSender, false);
  assert.equal(data.multiReceiver, false);
});

// Scenario: A router feeds two filters through one channel, and both filters send to one
// exporter through another. One filter is idle, and the exporter reports no node metrics.
// Guarantees: Every endpoint named by a data point gets its own edge with its own traffic,
// idle ones included, and the exporter's kind is derived from its channels.
test("buildGraph splits a shared channel by its endpoints", () => {
  const graph = buildGraph(
    [
      nodeSet("router", "processor"),
      nodeSet("filter_a", "processor"),
      nodeSet("filter_b", "processor"),
      ...channelSets({
        id: "hyperedge:in",
        senders: [["router", "logs", 7]],
        receivers: [
          ["filter_a", "input", 7],
          ["filter_b", "input", 0],
        ],
      }),
      ...channelSets({
        id: "hyperedge:out",
        senders: [
          ["filter_a", "default", 7],
          ["filter_b", "default", 0],
        ],
        receivers: [["sink", "input", 7]],
      }),
    ],
    1,
    ["pdata"]
  );

  assert.deepEqual(edgeNames(graph), [
    "filter_a[default]->sink",
    "filter_b[default]->sink",
    "router[logs]->filter_a",
    "router[logs]->filter_b",
  ]);
  const edge = (source) => graph.edges.find((item) => item.source === source);
  assert.equal(sentMessages(edge("filter_a")), 7);
  assert.equal(sentMessages(edge("filter_b")), 0);
  const kinds = Object.fromEntries(
    graph.nodes.map((node) => [node.id, node.attrs["node.kind"]])
  );
  assert.equal(kinds.sink, "exporter");
  assert.equal(kinds.router, "processor");
});

// Scenario: A pipeline has an exporter and an extension that are both named `auth`, each
// with its own control channel.
// Guarantees: The node's control edge carries only the node's messages, and the extension
// adds neither an edge nor a node to the graph.
test("buildGraph keeps a node apart from an extension with the same name", () => {
  const sets = [
    nodeSet("auth", "exporter"),
    ...nodeControlSets("auth", 3),
    ...extensionControlSets("auth", 50),
  ];

  const graph = buildGraph(sets, 1, ["control"]);

  assert.deepEqual(graph.nodes.map((node) => node.id), ["auth"]);
  assert.equal(graph.edges.length, 1);
  assert.equal(graph.edges[0].target, "auth");
  assert.equal(sentMessages(graph.edges[0]), 3);
});
