import test from "node:test";
import assert from "node:assert/strict";

import {
  getEngineCounts,
  getEntityInstance,
  getGenerationKey,
  getPipelineCoreIds,
  getPipelineEntries,
  getPipelineGenerations,
  getScopeAttributes,
  hasUnknownEntities,
  parseEntities,
  selectInstances,
  selectListedMetricSets,
  selectMetricSets,
} from "../entity-model.js";
import { makePipelineSelectionKey, normalizeAttributes } from "../pipeline-utils.js";
import { nodeSet } from "./channel-fixtures.mjs";
import { entitiesResponse, instanceEntities } from "./entity-fixtures.mjs";

const INGEST = makePipelineSelectionKey("demo", "ingest");
const WIRING = {
  nodes: [
    ["gen", "receiver"],
    ["sink", "exporter"],
  ],
  channels: [{ id: "hyperedge:1", senders: [["gen", "default"]], receivers: [["sink", "input"]] }],
};

const parse = (...lists) => parseEntities(entitiesResponse(...lists));

// Scenario: The response lists every entity before the entities that it refers to.
// Guarantees: Instances, nodes, ports and channels are linked to each other whatever the
// order.
test("parseEntities links entities along their relationships", () => {
  const model = parse(instanceEntities({ ...WIRING, generation: 4 }));

  const [instance] = model.instances;
  assert.deepEqual(model.groups.map((group) => group.attributes.id), ["demo"]);
  assert.equal(instance.parent, model.pipelines[0]);
  assert.equal(instance.core.attributes.id, 2);
  assert.equal(instance.attributes.deployment_generation, 4);

  const node = (id) => instance.nodes.find((item) => item.attributes.id === id);
  const channel = instance.channels.find((item) => item.attributes.kind === "pdata");
  assert.equal(node("gen").ports[0].channel, channel);
  assert.deepEqual(channel.senders, node("gen").ports);
  assert.deepEqual(channel.destinations, node("sink").ports);
  assert.equal(getEntityInstance(node("sink").ports[0]), instance);
  assert.equal(getEntityInstance(model.groups[0]), null);
});

// Scenario: Responses are cut off, have a wrong shape, or refer to a missing entity.
// Guarantees: Each one throws an error that says what is wrong and where, while an empty
// response and an entity type unknown to the UI are accepted.
test("parseEntities reports malformed input", () => {
  const line = (fields) =>
    JSON.stringify({ type: "engine", uid: "e", attributes: {}, relationships: [], ...fields });
  const partOf = (uid) => [{ type: "part_of", uid }];

  for (const [text, message] of [
    [`${line()}\n{"type":"core"`, /line 2: /],
    ["[]", /line 1: expected a JSON object/],
    [line({ type: undefined }), /line 1: missing type/],
    [line({ uid: "" }), /line 1: missing uid/],
    [line({ attributes: null }), /line 1: missing attributes/],
    [line({ relationships: {} }), /line 1: missing relationships/],
    [line({ relationships: [{ type: "part_of" }] }), /line 1: malformed relationship/],
    [`${line()}\n${line()}`, /duplicate uid e/],
    [line({ type: "numa_node" }), /numa_node e has no attribute id/],
    [
      line({ type: "pipeline_group", attributes: { id: "g" } }),
      /pipeline_group e has no part_of relationship to a engine/,
    ],
    [
      line({ type: "pipeline_group", attributes: { id: "g" }, relationships: partOf("gone") }),
      /pipeline_group e refers to unknown uid gone/,
    ],
  ]) {
    assert.throws(() => parseEntities(text), message);
  }
  assert.deepEqual(parseEntities("").pipelines, []);
  assert.equal(parseEntities(line({ type: "future" })).byUid.size, 1);
});

// Scenario: Two generations overlap on a core, a pipeline was deleted and created again,
// and another group uses the same pipeline id. No metrics are involved.
// Guarantees: The selectors list each pipeline and core once in natural order. The engine
// cards count a pipeline id once, and an overlapped core once per pipeline.
test("selectors and engine counts come from entities", () => {
  const model = parse(
    instanceEntities({ core: 10 }),
    instanceEntities({ core: 2, generation: 0 }),
    instanceEntities({ core: 2, generation: 1 }),
    instanceEntities({ core: 2, uid: "uid-2" }),
    instanceEntities({ core: 2, uid: "uid-3", group: "alpha" })
  );

  assert.deepEqual(
    getPipelineEntries(model).map((entry) => [entry.groupId, entry.pipelineId]),
    [
      ["alpha", "ingest"],
      ["demo", "ingest"],
    ]
  );
  assert.deepEqual(getPipelineCoreIds(model, INGEST), ["2", "10"]);
  assert.deepEqual(getEngineCounts(model), { groupCount: 2, pipelineCount: 1, coreCount: 3 });
  assert.equal(selectInstances(model, { pipelineKeys: [INGEST] }).length, 4);
  assert.equal(selectInstances(model, { pipelineKeys: [INGEST], selectedCoreId: "2" }).length, 3);
});

// Scenario: A node has both an entity and a metric set.
// Guarantees: The attributes built from entities equal those of the metric set, so views
// look the same whether or not the node reports metrics.
test("getScopeAttributes matches the attributes of metric sets", () => {
  const model = parse(instanceEntities({ ...WIRING, generation: 3 }));
  const set = nodeSet("gen", "receiver", { generation: 3 });

  assert.deepEqual(
    getScopeAttributes(model.byUid.get(set.entity_uid)),
    normalizeAttributes(set.attributes)
  );
});

// Scenario: Metric sets of the selected instance arrive with sets of another instance, of
// an entity that is not listed yet, and of no entity.
// Guarantees: Only the unlisted uid asks for new entities, only the sets of the selected
// instance are returned, and the engine cards get no set of an unlisted entity.
test("metric sets of unknown entities are reported and skipped", () => {
  const model = parse(
    instanceEntities({ ...WIRING, core: 2 }),
    instanceEntities({ ...WIRING, core: 3 })
  );
  const known = [
    nodeSet("gen", "receiver", { core: 2 }),
    nodeSet("gen", "receiver", { core: 3 }),
    { name: "legacy", attributes: {}, metrics: [] },
  ];
  const all = [...known, nodeSet("gen", "receiver", { core: 4 })];
  const instances = selectInstances(model, { pipelineKeys: [INGEST], selectedCoreId: "2" });

  assert.equal(hasUnknownEntities(model, known), false);
  assert.equal(hasUnknownEntities(model, all), true);
  assert.deepEqual(selectMetricSets(model, all, instances), [known[0]]);
  assert.deepEqual(selectListedMetricSets(model, all), known.slice(0, 2));
});

// Scenario: Two generations share a core, and one of them also runs on two others.
// Guarantees: Each generation is listed once in numeric order with its own cores, and
// selecting it leaves out the instances and cores of the other.
test("getPipelineGenerations lists the cores of each generation", () => {
  const model = parse(
    instanceEntities({ core: 10, generation: 10 }),
    instanceEntities({ core: 3, generation: 9 }),
    instanceEntities({ core: 10, generation: 9 }),
    instanceEntities({ core: 2, generation: 9 }),
    instanceEntities({ core: 2, generation: 9, run: 1 }),
    instanceEntities({ core: 4, pipeline: "other", uid: "uid-2" })
  );
  const generations = getPipelineGenerations(model, INGEST);

  assert.deepEqual(
    generations.map((generation) => [generation.label, generation.coreIds]),
    [
      ["Generation 9", ["2", "3", "10"]],
      ["Generation 10", ["10"]],
    ]
  );
  const generationKey = generations[1].key;
  assert.deepEqual(getPipelineCoreIds(model, INGEST, generationKey), ["10"]);
  assert.equal(selectInstances(model, { pipelineKeys: [INGEST], generationKey }).length, 1);
});

// Scenario: A pipeline was deleted and created again, and both have a generation 0.
// Guarantees: The two generations are separate entries with different labels, and selecting
// one leaves out the other.
test("generations of a recreated pipeline are not mixed", () => {
  const model = parse(
    instanceEntities({ core: 2, uid: "old-aaaaaaaa" }),
    instanceEntities({ core: 3, uid: "new-bbbbbbbb" })
  );
  const generations = getPipelineGenerations(model, INGEST);

  assert.deepEqual(
    generations.map((generation) => [generation.label, generation.coreIds]),
    [
      ["Generation 0 (pipeline bbbbbbbb)", ["3"]],
      ["Generation 0 (pipeline aaaaaaaa)", ["2"]],
    ]
  );
  const selected = selectInstances(model, {
    pipelineKeys: [INGEST],
    generationKey: generations[0].key,
  });
  assert.deepEqual(selected.map(getGenerationKey), [generations[0].key]);
});
