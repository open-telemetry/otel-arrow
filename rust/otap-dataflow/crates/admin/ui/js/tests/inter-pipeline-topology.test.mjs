import test from "node:test";
import assert from "node:assert/strict";

import { buildInterPipelineTopology } from "../inter-pipeline-topology.js";
import { gauge, pipelineAttrs } from "./channel-fixtures.mjs";

// Scenario: One pipeline publishes to a topic on two cores and another subscribes to it.
// The topic is named by the data points, not by the metric set.
// Guarantees: The two pipelines are linked once.
test("pipelines are linked through the topic of their data points", () => {
  const topicSet = (name, node, instance) => ({
    name,
    attributes: { ...pipelineAttrs(instance), "node.id": { String: node } },
    metrics: [gauge("tracked.in.flight", 0, { topic: "group::demo::events" })],
  });

  const topology = buildInterPipelineTopology([
    topicSet("exporter.topic", "publish", { core: 2 }),
    topicSet("exporter.topic", "publish", { core: 3 }),
    topicSet("receiver.topic", "subscribe", { pipeline: "consume" }),
  ]);

  assert.equal(topology.edgeCount, 1);
});
