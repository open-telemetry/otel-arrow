import test from "node:test";
import assert from "node:assert/strict";

import { parseEntities } from "../entity-model.js";
import { buildInterPipelineTopology } from "../inter-pipeline-topology.js";
import { gauge, instanceUid, pipelineAttrs } from "./channel-fixtures.mjs";
import { entitiesResponse, instanceEntities } from "./entity-fixtures.mjs";

const CONSUME = { pipeline: "consume", uid: "uid-2" };
const modelOf = (...instances) =>
  parseEntities(entitiesResponse(...instances.map((instance) => instanceEntities(instance))));
const topicSet = (name, node, instance) => ({
  name,
  entity_uid: instanceUid(instance),
  attributes: { ...pipelineAttrs(instance), "node.id": { String: node } },
  metrics: [gauge("tracked.in.flight", 0, { topic: "group::demo::events" })],
});
const TOPIC_SETS = [
  topicSet("exporter.topic", "publish", { core: 2 }),
  topicSet("exporter.topic", "publish", { core: 3 }),
  topicSet("receiver.topic", "subscribe", CONSUME),
];

// Scenario: One pipeline publishes to a topic on two cores and another subscribes to it.
// The topic is named by the data points, not by the metric set.
// Guarantees: The two pipelines are linked once.
test("pipelines are linked through the topic of their data points", () => {
  const model = modelOf({ core: 2 }, { core: 3 }, CONSUME);

  assert.equal(buildInterPipelineTopology(model, TOPIC_SETS).edgeCount, 1);
});

// Scenario: The metrics still name a subscribing pipeline that the entities do not list.
// Guarantees: The topology has neither that pipeline nor a link to it.
test("topic metrics do not bring in an unlisted pipeline", () => {
  const topology = buildInterPipelineTopology(modelOf({ core: 2 }, { core: 3 }), TOPIC_SETS);

  assert.equal(topology.edgeCount, 0);
  assert.deepEqual([...topology.pipelineByKey.keys()], ["demo|ingest"]);
});
