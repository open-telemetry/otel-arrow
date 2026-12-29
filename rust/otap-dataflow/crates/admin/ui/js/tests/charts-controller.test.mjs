import test from 'node:test';
import assert from 'node:assert/strict';

import {
  computeEdgeRates,
  updateChannelSeries,
  updateNodeSeries,
} from '../charts-controller.js';
import { resolveScopedNodeId } from '../graph-model.js';
import { isDeltaCounterMetric } from '../metric-filters.js';
import { normalizeAttributes } from '../pipeline-utils.js';
import { channelSets, counter, gauge, nodeSet } from './channel-fixtures.mjs';

// Scenario: Channel snapshots contain bounded sender outcome, failure, and receiver signal buckets.
// Guarantees: Only successful sends become throughput and actionable send failures remain classified.
test('updateChannelSeries aggregates sender/receiver rates per channel', () => {
  const channelSeries = new Map();
  const metricSets = [
    {
      name: 'channel.sender',
      attributes: { 'channel.id': 'ch1' },
      metrics: [
        { name: 'messages', value: 20, attributes: { signal: 'logs', outcome: 'success' } },
        { name: 'messages', value: 2, attributes: { signal: 'logs', outcome: 'refused' } },
        { name: 'messages', value: 1, attributes: { signal: 'logs', outcome: 'failure' } },
        { name: 'failures', value: 2, attributes: { signal: 'logs', 'error.type': 'full' } },
        { name: 'failures', value: 1, attributes: { signal: 'logs', 'error.type': 'closed' } },
      ],
    },
    {
      name: 'channel.receiver',
      attributes: { 'channel.id': 'ch1' },
      metrics: [
        { name: 'messages', value: 10, attributes: { signal: 'logs' } },
      ],
    },
  ];

  updateChannelSeries({
    metricSets,
    sampleSeconds: 2,
    ts: new Date(1_000),
    channelSeries,
    maxWindowMs: 60_000,
    resolveScopedChannelId: (attrs) => attrs['channel.id'] || '',
    normalizeAttributes: (attrs) => attrs,
  });

  const points = channelSeries.get('ch1')?.points || [];
  assert.equal(points.length, 1);
  assert.deepEqual(points[0], {
    ts: 1_000,
    sendRate: 10,
    recvRate: 5,
    sendErrorFullRate: 1,
    sendErrorClosedRate: 0.5,
  });
});

// Scenario: An edge has both a sampled channel-series point and raw bounded metric buckets.
// Guarantees: Edge rendering prefers the sample and reports no synthetic receiver errors.
test('computeEdgeRates uses channel series point when available', () => {
  const channelSeries = new Map([
    [
      'ch1',
      {
        points: [
          {
            ts: 2_000,
            sendRate: 8,
            recvRate: 7,
            sendErrorFullRate: 0.25,
            sendErrorClosedRate: 0.75,
          },
        ],
      },
    ],
  ]);

  const edge = {
    id: 'edge-1',
    channelId: 'ch1',
    data: {
      sender: {
        metrics: [
          { name: 'messages', value: 100, attributes: { outcome: 'success' } },
        ],
      },
      receiver: { metrics: [{ name: 'messages', value: 100 }] },
    },
  };

  const rates = computeEdgeRates({
    edges: [edge],
    displayTimeMs: 2_000,
    sampleSeconds: 10,
    channelSeries,
    getWindowEndMs: () => 2_000,
    getWindowMs: () => 60_000,
    getDisplayTimeMs: () => 2_000,
    calcRate: (value, sampleSeconds) => value / sampleSeconds,
  });

  assert.deepEqual(rates.get('edge-1'), {
    sendRate: 8,
    recvRate: 7,
    sendErrorRate: 1,
    recvErrorRate: 0,
    errorRate: 1,
    active: true,
    errorActive: true,
  });
});

// Scenario: Two overlapping instances of a pipeline report the same node in two polls.
// Guarantees: Each poll adds one point with the rate of both instances, under the scoped
// node id, and gauges are neither added up nor charted.
test('updateNodeSeries adds up overlapping instances into one point per poll', () => {
  const nodeSeries = new Map();
  const poll = (seconds, oldValue, newValue) =>
    updateNodeSeries({
      metricSets: [
        nodeSet('sink', 'exporter', { run: 0 }, [counter('consumed', oldValue), gauge('open', 3)]),
        nodeSet('sink', 'exporter', { run: 1 }, [counter('consumed', newValue), gauge('open', 4)]),
      ],
      sampleSeconds: 2,
      ts: new Date(seconds * 1_000),
      dagScope: { scopeByPipeline: true },
      nodeSeries,
      maxWindowMs: 60_000,
      shouldShowNodeRate: isDeltaCounterMetric,
      resolveScopedNodeId,
      normalizeAttributes,
      buildNodeMetricKey: (setName, metric) => `${setName}::${metric.name}`,
    });

  poll(2, 10, 4);
  poll(4, 0, 6);

  assert.deepEqual([...nodeSeries.keys()], ['demo|ingest@@sink']);
  const { metrics } = nodeSeries.get('demo|ingest@@sink');
  assert.deepEqual([...metrics.keys()], ['node.input::consumed']);
  assert.deepEqual(metrics.get('node.input::consumed').points, [
    { ts: 2_000, value: 7 },
    { ts: 4_000, value: 3 },
  ]);
});

const pollChannels = (channelSeries, seconds, metricSets, maxWindowMs = 60_000) =>
  updateChannelSeries({
    metricSets,
    sampleSeconds: 2,
    ts: new Date(seconds * 1_000),
    channelSeries,
    maxWindowMs,
    resolveScopedChannelId: (attrs) => attrs['channel.id'],
    normalizeAttributes,
  });

// Scenario: A channel with traffic reports no metric sets in the next polls, and its edge is
// still in the graph.
// Guarantees: The edge is idle at once instead of showing the old rate, the earlier rate can
// still be looked up, and the series is removed once its last value leaves the window.
test('a channel without metric sets in a poll becomes idle', () => {
  const channelSeries = new Map();
  const sets = channelSets({
    id: 'ch1',
    senders: [['gen', 'default', 10]],
    receivers: [['sink', 'input', 10]],
  });
  const edge = { id: 'edge-1', channelId: 'ch1', data: { sender: null, receiver: null } };
  const rateAt = (displayTimeMs) =>
    computeEdgeRates({
      edges: [edge],
      displayTimeMs,
      sampleSeconds: 2,
      channelSeries,
      getWindowEndMs: () => 4_000,
      getWindowMs: () => 60_000,
      getDisplayTimeMs: () => displayTimeMs,
      calcRate: (value, sampleSeconds) => value / sampleSeconds,
    }).get('edge-1');

  pollChannels(channelSeries, 2, sets);
  pollChannels(channelSeries, 4, []);

  assert.deepEqual(channelSeries.get('ch1').points[1], {
    ts: 4_000,
    sendRate: null,
    recvRate: null,
    sendErrorFullRate: null,
    sendErrorClosedRate: null,
  });
  assert.deepEqual([rateAt(4_000).active, rateAt(4_000).sendRate, rateAt(4_000).recvRate], [
    false, 0, 0,
  ]);
  assert.deepEqual([rateAt(2_000).active, rateAt(2_000).sendRate], [true, 5]);

  pollChannels(channelSeries, 6, [], 3_000);
  assert.equal(channelSeries.size, 0);
});

// Scenario: A node reports two metrics, then only one of them, then nothing.
// Guarantees: A metric that is missing in a poll gets a gap instead of ending at its last
// rate, and the node is removed once all its values have left the window.
test('updateNodeSeries records a gap for metrics missing in a poll', () => {
  const nodeSeries = new Map();
  const poll = (seconds, metricSets, maxWindowMs = 60_000) =>
    updateNodeSeries({
      metricSets,
      sampleSeconds: 2,
      ts: new Date(seconds * 1_000),
      nodeSeries,
      maxWindowMs,
      shouldShowNodeRate: isDeltaCounterMetric,
      resolveScopedNodeId,
      normalizeAttributes,
      buildNodeMetricKey: (setName, metric) => metric.name,
    });
  const values = (name) =>
    nodeSeries.get('sink').metrics.get(name).points.map((point) => point.value);

  poll(2, [nodeSet('sink', 'exporter', {}, [counter('consumed', 4), counter('failed', 2)])]);
  poll(4, [nodeSet('sink', 'exporter', {}, [counter('consumed', 6)])]);
  poll(6, []);

  assert.deepEqual(values('consumed'), [2, 3, null]);
  assert.deepEqual(values('failed'), [1, null, null]);

  poll(8, [], 3_000);
  assert.equal(nodeSeries.size, 0);
});
