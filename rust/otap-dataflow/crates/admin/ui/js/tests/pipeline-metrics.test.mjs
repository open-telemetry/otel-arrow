import test from "node:test";
import assert from "node:assert/strict";

import { parseEntities, selectInstances } from "../entity-model.js";
import { aggregateMetricSets } from "../metric-filters.js";
import { extractPipelineSummary } from "../pipeline-metrics.js";
import { makePipelineSelectionKey } from "../pipeline-utils.js";
import { gauge, pipelineAttrs } from "./channel-fixtures.mjs";
import { entitiesResponse, instanceEntities } from "./entity-fixtures.mjs";

// Scenario: A pipeline runs on two cores. Its instances report no metrics, one set each, or
// sets that are merged into one for all cores.
// Guarantees: Two instances are shown in every case, and the average CPU utilization is the
// average of the two cores.
test("the number of instances comes from entities", () => {
  const model = parseEntities(
    entitiesResponse(instanceEntities({ core: 2 }), instanceEntities({ core: 3 }))
  );
  const instances = selectInstances(model, {
    pipelineKeys: [makePipelineSelectionKey("demo", "ingest")],
  });
  const sets = [
    [2, 0.2],
    [3, 0.6],
  ].map(([core, value]) => ({
    name: "pipeline",
    attributes: pipelineAttrs({ core }),
    metrics: [gauge("cpu.utilization", value)],
  }));

  for (const [metricSets, setCount] of [
    [[], 0],
    [sets, 2],
    [aggregateMetricSets(sets), 1],
  ]) {
    const summary = extractPipelineSummary(instances, metricSets);

    assert.equal(summary.instanceCount, 2);
    assert.equal(summary.setCount, setCount);
    if (setCount) assert.equal(summary.cpuUtilSum / summary.setCount, 0.4);
  }
});
