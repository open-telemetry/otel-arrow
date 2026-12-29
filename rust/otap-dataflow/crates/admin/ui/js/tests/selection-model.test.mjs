import test from "node:test";
import assert from "node:assert/strict";

import { parseEntities } from "../entity-model.js";
import { buildInterPipelineTopology } from "../inter-pipeline-topology.js";
import { makePipelineSelectionKey } from "../pipeline-utils.js";
import { resolveSelection } from "../selection-model.js";
import { entitiesResponse, instanceEntities } from "./entity-fixtures.mjs";

const ALL = "__all__";
const INGEST = makePipelineSelectionKey("demo", "ingest");
const OTHER = makePipelineSelectionKey("demo", "other");
const other = instanceEntities({ core: 4, pipeline: "other", uid: "uid-2" });

function resolve(lists, pipelineKey, coreId) {
  const model = parseEntities(entitiesResponse(...lists));
  const selection = resolveSelection(model, buildInterPipelineTopology(model, []), {
    pipelineKey,
    coreId,
  });
  return [selection.pipelineKey, selection.coreId, selection.changed];
}

// Scenario: The selected pipeline is no longer listed, or it no longer runs on the selected
// core.
// Guarantees: Another pipeline, or all cores, is selected and reported as a change, so that
// the histories of the old view are dropped.
test("resolveSelection reports an automatic change", () => {
  const ingest = instanceEntities({ core: 2 });
  const stopped = ingest.filter((item) =>
    ["engine", "pipeline_group", "pipeline"].includes(item.type)
  );

  assert.deepEqual(resolve([other], INGEST, ALL), [OTHER, ALL, true]);
  assert.deepEqual(resolve([ingest, other], INGEST, "3"), [INGEST, ALL, true]);
  assert.deepEqual(resolve([stopped], INGEST, "2"), [INGEST, null, true]);
  assert.deepEqual(resolve([], INGEST, ALL), [null, null, true]);
});

// Scenario: The selected pipeline and core are still listed, the user just chose a pipeline
// without a core, the instances of the selected pipeline stop, or nothing is listed at all.
// Guarantees: The selection stays and no change is reported, so histories are kept.
test("resolveSelection does not report a change when the view stays the same", () => {
  const ingest = instanceEntities({ core: 2 });
  const rolledOut = instanceEntities({ core: 2, generation: 1 });
  const stopped = ingest.filter((item) =>
    ["engine", "pipeline_group", "pipeline"].includes(item.type)
  );

  assert.deepEqual(resolve([ingest, other], INGEST, "2"), [INGEST, "2", false]);
  assert.deepEqual(resolve([rolledOut, other], INGEST, "2"), [INGEST, "2", false]);
  assert.deepEqual(resolve([ingest, other], INGEST, null), [INGEST, ALL, false]);
  assert.deepEqual(resolve([stopped], INGEST, ALL), [INGEST, null, false]);
  assert.deepEqual(resolve([], null, null), [null, null, false]);
});

function resolveGeneration(lists, generationKey, coreId = ALL) {
  const model = parseEntities(entitiesResponse(...lists));
  const selection = resolveSelection(model, buildInterPipelineTopology(model, []), {
    pipelineKey: INGEST,
    generationKey,
    coreId,
  });
  return [selection.generationKey, selection.coreId, selection.coreIds, selection.changed];
}

// Scenario: Generation 0 runs on cores 2 and 3 and generation 1 on core 2. A generation is
// selected with a core that it runs on or not.
// Guarantees: Only cores of the selected generation are listed, another core falls back to
// all cores, and a pair that fits is kept without a change on every poll.
test("resolveSelection keeps the core and generation consistent", () => {
  const lists = [
    instanceEntities({ core: 2, generation: 0 }),
    instanceEntities({ core: 3, generation: 0 }),
    instanceEntities({ core: 2, generation: 1 }),
  ];

  assert.deepEqual(resolveGeneration(lists, null, "3"), [null, "3", ["2", "3"], false]);
  assert.deepEqual(resolveGeneration(lists, "uid-1/0", "3"), ["uid-1/0", "3", ["2", "3"], false]);
  assert.deepEqual(resolveGeneration(lists, "uid-1/1", "2"), ["uid-1/1", "2", ["2"], false]);
  assert.deepEqual(resolveGeneration(lists, "uid-1/1", "3"), ["uid-1/1", ALL, ["2"], true]);
});

// Scenario: The selected generation stops, or the pipeline is created again with the same
// generation number.
// Guarantees: All generations are selected and a change is reported, so histories of the
// old generation are dropped.
test("resolveSelection falls back to all generations", () => {
  const next = [1, 2].map((generation) => instanceEntities({ generation }));
  const recreated = [0, 1].map((generation) => instanceEntities({ generation, uid: "uid-9" }));

  assert.deepEqual(resolveGeneration(next, "uid-1/0"), [null, ALL, ["2"], true]);
  assert.deepEqual(resolveGeneration([next[0]], "uid-1/0"), [null, ALL, ["2"], true]);
  assert.deepEqual(resolveGeneration(recreated, "uid-1/0"), [null, ALL, ["2"], true]);
});

// Scenario: The other generations stop, so only the selected one is left. Or generations
// come and go while all are selected.
// Guarantees: All generations are selected without a change, since the view shows the same
// instances as before or still adds up all of them.
test("resolveSelection keeps histories if the view stays the same", () => {
  const lists = [0, 1].map((generation) => instanceEntities({ generation }));

  assert.deepEqual(resolveGeneration([lists[1]], "uid-1/1"), [null, ALL, ["2"], false]);
  assert.deepEqual(resolveGeneration(lists, null), [null, ALL, ["2"], false]);
  assert.deepEqual(resolveGeneration([lists[1]], null), [null, ALL, ["2"], false]);
});
