import test from "node:test";
import assert from "node:assert/strict";

import { deriveClientDeltas, runMetricsPoll } from "../polling-controller.js";
import { nodeSet } from "./channel-fixtures.mjs";
import { entitiesResponse, instanceEntities } from "./entity-fixtures.mjs";

// Scenario: A cumulative channel outcome bucket is observed across two admin polls.
// Guarantees: The first sample establishes a baseline and the second exposes only its delta.
test("deriveClientDeltas computes per-series deltas and initializes baseline", () => {
  const state = { clientDeltaPrevBySeries: new Map() };
  const set = {
    name: "channel.sender",
    attributes: { "channel.id": "ch1" },
    metrics: [{ name: "messages", value: 10, attributes: { outcome: "success" } }],
  };

  const first = deriveClientDeltas([set], state, 1_000);
  assert.equal(first[0].metrics[0].value, 0);

  const second = deriveClientDeltas(
    [
      {
        ...set,
        metrics: [{ name: "messages", value: 16, attributes: { outcome: "success" } }],
      },
    ],
    state,
    2_000
  );
  assert.equal(second[0].metrics[0].value, 6);
});

// Scenario: A cumulative counter restarts at a lower value between admin polls.
// Guarantees: Reset handling prevents a negative spike and advances the next baseline.
test("deriveClientDeltas handles counter resets without negative spikes", () => {
  const state = { clientDeltaPrevBySeries: new Map() };
  const attrs = { "pipeline.id": "p1", "core.id": "0" };

  deriveClientDeltas(
    [
      {
        name: "pipeline",
        attributes: attrs,
        metrics: [{ name: "memory.allocated.delta", value: 100 }],
      },
    ],
    state,
    1_000
  );

  const afterReset = deriveClientDeltas(
    [
      {
        name: "pipeline",
        attributes: attrs,
        metrics: [{ name: "memory.allocated.delta", value: 5 }],
      },
    ],
    state,
    2_000
  );
  assert.equal(afterReset[0].metrics[0].value, 0);

  const recovered = deriveClientDeltas(
    [
      {
        name: "pipeline",
        attributes: attrs,
        metrics: [{ name: "memory.allocated.delta", value: 13 }],
      },
    ],
    state,
    3_000
  );
  assert.equal(recovered[0].metrics[0].value, 8);
});

// Scenario: A gauge and two signal buckets with identical channel scope arrive together.
// Guarantees: Gauges remain unchanged and datapoint attributes isolate cumulative baselines.
test("deriveClientDeltas leaves gauges unchanged and separates attribute scopes", () => {
  const state = { clientDeltaPrevBySeries: new Map() };

  deriveClientDeltas(
    [
      {
        name: "tokio.runtime",
        attributes: { "pipeline.id": "p1", "core.id": "0" },
        metrics: [{ name: "worker.count", value: 4, instrument: "gauge" }],
      },
      {
        name: "channel.receiver",
        attributes: { "channel.id": "ch1", "core.id": "0" },
        metrics: [{ name: "messages", value: 8, attributes: { signal: "logs" } }],
      },
      {
        name: "channel.receiver",
        attributes: { "channel.id": "ch1", "core.id": "0" },
        metrics: [{ name: "messages", value: 3, attributes: { signal: "traces" } }],
      },
    ],
    state,
    1_000
  );

  const next = deriveClientDeltas(
    [
      {
        name: "tokio.runtime",
        attributes: { "pipeline.id": "p1", "core.id": "0" },
        metrics: [{ name: "worker.count", value: 5, instrument: "gauge" }],
      },
      {
        name: "channel.receiver",
        attributes: { "channel.id": "ch1", "core.id": "0" },
        metrics: [{ name: "messages", value: 11, attributes: { signal: "logs" } }],
      },
      {
        name: "channel.receiver",
        attributes: { "channel.id": "ch1", "core.id": "0" },
        metrics: [{ name: "messages", value: 9, attributes: { signal: "traces" } }],
      },
    ],
    state,
    2_000
  );

  assert.equal(next[0].metrics[0].value, 5);
  assert.equal(next[1].metrics[0].value, 3);
  assert.equal(next[2].metrics[0].value, 6);
});

// Scenario: After a quick resize down and up, an idle old instance and a new one report
// channel sets with equal attributes. The old instance then ends.
// Guarantees: Each instance keeps its own traffic, and the end of the old one does not hide
// traffic of the new one.
test("deriveClientDeltas keeps the traffic of overlapping instances apart", () => {
  const state = {};
  const set = (uid, value) => ({
    name: "channel.sender",
    entity_uid: uid,
    attributes: { "channel.id": "ch1", "core.id": "3" },
    metrics: [{ name: "messages", value, attributes: { outcome: "success" } }],
  });
  const polls = [
    [set("old", 1000)],
    [set("old", 1000), set("new", 5)],
    [set("old", 1002), set("new", 10)],
    [set("new", 20)],
  ];

  const deltas = polls.map((sets, index) =>
    deriveClientDeltas(sets, state, (index + 1) * 1_000).map((item) => item.metrics[0].value)
  );

  assert.deepEqual(deltas, [[0], [0, 0], [2, 5], [10]]);
});

// Scenario: Two metric sets of one entity report the same series.
// Guarantees: The reports of one entity are added up, and the delta is counted once.
test("deriveClientDeltas adds up the reports of one entity", () => {
  const state = {};
  const set = (value) => ({
    name: "channel.sender",
    entity_uid: "ch1",
    attributes: {},
    metrics: [{ name: "messages", value, attributes: { outcome: "success" } }],
  });

  deriveClientDeltas([set(10), set(1)], state, 1_000);
  const next = deriveClientDeltas([set(12), set(4)], state, 2_000);

  assert.equal(next[0].metrics[0].value + next[1].metrics[0].value, 5);
});

// Scenario: Two instances report the same gauge in one poll.
// Guarantees: Both values pass through, because only counters are added up.
test("deriveClientDeltas keeps the gauges of overlapping instances", () => {
  const set = (value) => ({
    name: "channel",
    attributes: { "channel.id": "ch1" },
    metrics: [{ name: "queue.depth", value, instrument: "gauge" }],
  });

  const result = deriveClientDeltas([set(3), set(7)], {}, 1_000);

  assert.deepEqual(result.map((item) => item.metrics[0].value), [3, 7]);
});

const WIRING = { nodes: [["gen", "receiver"]] };
const snapshot = (...metricSets) => ({
  timestamp: "2026-01-01T00:00:00Z",
  metric_sets: metricSets,
});

// Run one poll. `entities` has one response per request: a body, or an HTTP status to fail
// with. Returns what the callbacks were given and the number of entity requests.
async function poll(t, { entities, metrics, lastSampleTs = null }) {
  const result = { samples: [], ignored: [], errors: [], connected: null, entityRequests: 0, scheduled: 0 };
  t.mock.method(globalThis, "fetch", async (url) => {
    if (url !== "/api/v1/entities") {
      return metrics
        ? new Response(JSON.stringify(metrics))
        : new Response("", { status: 500 });
    }
    const response = entities[result.entityRequests];
    result.entityRequests += 1;
    return typeof response === "number"
      ? new Response("", { status: response })
      : new Response(response);
  });
  await runMetricsPoll({
    state: { latestFetchRequestId: 0, latestAppliedFetchRequestId: 0 },
    metricsUrlCandidates: ["/api/v1/telemetry/metrics"],
    getLastSampleTs: () => lastSampleTs,
    onConnected: () => (result.connected = true),
    onDisconnected: () => (result.connected = false),
    onHideError: () => {},
    onShowError: (message) => result.errors.push(message),
    onSampleAccepted: (sample) => result.samples.push(sample),
    onSampleIgnored: (sample) => result.ignored.push(sample),
    scheduleNext: () => (result.scheduled += 1),
  });
  return result;
}

// Scenario: Every metric set names a listed entity, or there are no metric sets at all.
// Guarantees: Each poll requests the entities once and hands them over with the metrics.
test("runMetricsPoll reads the entities with the metrics", async (t) => {
  const entities = [entitiesResponse(instanceEntities(WIRING))];
  for (const metrics of [snapshot(nodeSet("gen", "receiver")), snapshot()]) {
    const result = await poll(t, { entities, metrics });

    assert.equal(result.entityRequests, 1);
    assert.equal(result.connected, true);
    assert.equal(result.samples[0].entityModel.instances.length, 1);
    assert.equal(result.samples[0].metricSets.length, metrics.metric_sets.length);
  }
});

// Scenario: An instance starts between the entity request and the metrics request. The
// second response lists it, or still does not.
// Guarantees: The entities are requested exactly once more, the newer list is used, and a
// set that stays unknown does not fail the poll.
test("runMetricsPoll reads the entities again for an unknown uid", async (t) => {
  const before = instanceEntities(WIRING);
  const after = instanceEntities({ ...WIRING, generation: 1 });
  const metrics = snapshot(nodeSet("gen", "receiver", { generation: 1 }));

  for (const [second, instances] of [
    [entitiesResponse(before, after), 2],
    [entitiesResponse(before), 1],
  ]) {
    const result = await poll(t, { entities: [entitiesResponse(before), second], metrics });

    assert.equal(result.entityRequests, 2);
    assert.deepEqual(result.errors, []);
    assert.equal(result.samples[0].entityModel.instances.length, instances);
  }
});

// Scenario: The metrics request, the first or second entity request, or the parsing of the
// entities fails.
// Guarantees: Every case is shown as an error and a lost connection, delivers no sample, and
// still schedules the next poll.
test("runMetricsPoll reports a failed entity request like a failed metrics request", async (t) => {
  const listed = entitiesResponse(instanceEntities(WIRING));
  const metrics = snapshot(nodeSet("gen", "receiver"));
  const unknown = snapshot(nodeSet("gen", "receiver", { generation: 1 }));

  for (const [responses, message] of [
    [{ entities: [listed], metrics: null }, /telemetry\/metrics: HTTP 500/],
    [{ entities: [503], metrics }, /api\/v1\/entities: HTTP 503/],
    [{ entities: [listed, 503], metrics: unknown }, /api\/v1\/entities: HTTP 503/],
    [{ entities: ["not json"], metrics }, /Invalid entities response, line 1/],
  ]) {
    const result = await poll(t, responses);

    assert.equal(result.connected, false);
    assert.equal(result.errors.length, 1);
    assert.match(result.errors[0], message);
    assert.equal(result.samples.length, 0);
    assert.equal(result.scheduled, 1);
  }
});

// Scenario: An instance was added, but the metrics snapshot is as old as the last one, older,
// or has no valid timestamp.
// Guarantees: The new entities are handed over without the metrics, so the UI still shows
// what exists.
test("runMetricsPoll applies the entities of an ignored metrics snapshot", async (t) => {
  const entities = [
    entitiesResponse(instanceEntities(WIRING), instanceEntities({ ...WIRING, core: 3 })),
  ];
  for (const [timestamp, errors] of [
    ["2026-01-01T00:00:00Z", 0],
    ["2025-12-31T23:59:59Z", 0],
    ["invalid", 1],
  ]) {
    const result = await poll(t, {
      entities,
      metrics: { ...snapshot(), timestamp },
      lastSampleTs: new Date("2026-01-01T00:00:00Z"),
    });

    assert.equal(result.samples.length, 0);
    assert.equal(result.errors.length, errors);
    assert.equal(result.ignored.length, 1);
    assert.equal(result.ignored[0].entityModel.instances.length, 2);
  }
});
