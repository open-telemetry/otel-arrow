import test from "node:test";
import assert from "node:assert/strict";

import { aggregateMetricSets } from "../metric-filters.js";
import { pipelineAttrs } from "./channel-fixtures.mjs";

// Scenario: Two cores report a duration distribution, one of them with percentiles.
// Guarantees: The merged distribution covers both cores, and percentiles that hold for
// only one core are left out.
test("aggregateMetricSets merges distributions across cores", () => {
  const set = (core, value) => ({
    name: "node.completion",
    attributes: pipelineAttrs({ core }),
    metrics: [{ name: "duration", instrument: "exponential_histogram", value }],
  });

  const [merged] = aggregateMetricSets([
    set(2, { min: 2, max: 5, sum: 9, count: 3, details: { p50: 2 } }),
    set(3, { min: 1, max: 4, sum: 5, count: 2 }),
  ]);

  assert.deepEqual(merged.metrics[0].value, { min: 1, max: 5, sum: 14, count: 5 });
});
