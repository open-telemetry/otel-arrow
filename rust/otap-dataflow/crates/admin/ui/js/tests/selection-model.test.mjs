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
