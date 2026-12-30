import test from "node:test";
import assert from "node:assert/strict";

import {
  getPipelineGenerations,
  parseEntities,
  selectInstances,
  selectMetricSets,
} from "../entity-model.js";
import { extractPipelineSummary } from "../pipeline-metrics.js";
import { makePipelineSelectionKey } from "../pipeline-utils.js";
import { gauge, instanceUid, pipelineAttrs } from "./channel-fixtures.mjs";
import { entitiesResponse, instanceEntities } from "./entity-fixtures.mjs";

const PIPELINE_KEY = makePipelineSelectionKey("demo", "ingest");
const cpu = (value) => [gauge("cpu.utilization", value)];

// `reports` is a list of [instance, metrics]. Without metrics the instance has no set.
function setup(reports) {
  const model = parseEntities(
    entitiesResponse(...reports.map(([instance]) => instanceEntities(instance)))
  );
  const metricSets = reports
    .filter(([, metrics]) => metrics)
    .map(([instance, metrics]) => ({
      name: "pipeline",
      entity_type: "pipeline_instance",
      entity_uid: instanceUid(instance),
      attributes: pipelineAttrs(instance),
      metrics,
    }));
  const summarize = (selection = {}) => {
    const instances = selectInstances(model, { pipelineKeys: [PIPELINE_KEY], ...selection });
    return extractPipelineSummary(instances, selectMetricSets(model, metricSets, instances));
  };
  return { model, summarize };
}

function assertCpu(summary, { instances, sum, average }) {
  assert.equal(summary.instanceCount, instances);
  assert.equal(summary.cpuUtilSum, sum);
  assert.equal(summary.cpuUtilSum / summary.cpuUtilCount, average);
}

// Scenario: All cores of a pipeline with one generation on two cores are selected.
// Guarantees: The CPU cores in use are the sum of both instances, the utilization is their
// average, and the uptime is that of the longest running instance.
test("all cores add up the CPU use of one generation", () => {
  const { summarize } = setup([
    [{ core: 2 }, [...cpu(0.25), gauge("uptime", 10)]],
    [{ core: 3 }, [...cpu(0.75), gauge("uptime", 30)]],
  ]);

  const summary = summarize();

  assertCpu(summary, { instances: 2, sum: 1, average: 0.5 });
  assert.equal(summary.uptimeSeconds, 30);
});

// Scenario: During a rollout the old generation runs on three cores and the new one on one
// of them.
// Guarantees: Every instance has the same weight in the average, not every generation, and
// a selected generation gives the values of its own instances.
test("several generations weigh every instance equally", () => {
  const { model, summarize } = setup([
    [{ core: 2, generation: 0 }, cpu(0.25)],
    [{ core: 3, generation: 0 }, cpu(0.25)],
    [{ core: 4, generation: 0 }, cpu(0.25)],
    [{ core: 2, generation: 1 }, cpu(0.75)],
  ]);
  const [oldKey, newKey] = getPipelineGenerations(model, PIPELINE_KEY).map(({ key }) => key);

  assertCpu(summarize(), { instances: 4, sum: 1.5, average: 0.375 });
  assertCpu(summarize({ generationKey: oldKey }), { instances: 3, sum: 0.75, average: 0.25 });
  assertCpu(summarize({ generationKey: newKey }), { instances: 1, sum: 0.75, average: 0.75 });
});

// Scenario: One core of a pipeline that runs on two cores is selected.
// Guarantees: The summary has the values of the instance on that core only.
test("a selected core shows its own CPU use", () => {
  const { summarize } = setup([
    [{ core: 2 }, cpu(0.25)],
    [{ core: 3 }, cpu(0.75)],
  ]);

  assertCpu(summarize({ selectedCoreId: "3" }), { instances: 1, sum: 0.75, average: 0.75 });
});

// Scenario: An instance has no metric set yet, or a set without the CPU utilization, next to
// an instance that reports it or alone.
// Guarantees: The instance is counted, but its missing value is not a zero in the average,
// and no value at all is told apart from a utilization of zero.
test("an instance without the metric does not lower the average", () => {
  for (const metrics of [null, [gauge("uptime", 1)]]) {
    const { summarize } = setup([
      [{ core: 2 }, cpu(0.5)],
      [{ core: 3 }, metrics],
    ]);

    assertCpu(summarize(), { instances: 2, sum: 0.5, average: 0.5 });
    const missing = summarize({ selectedCoreId: "3" });
    assert.equal(missing.instanceCount, 1);
    assert.equal(missing.cpuUtilCount, 0);
  }
});
