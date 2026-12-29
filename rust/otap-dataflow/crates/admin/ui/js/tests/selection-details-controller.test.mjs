import test from 'node:test';
import assert from 'node:assert/strict';

import { escapeHtml } from '../dom-safety.js';
import { createSelectionDetailsController, summarizeQueue } from '../selection-details-controller.js';

// Minimal classList shim for headless tests.
function createClassList() {
  const set = new Set();
  return {
    add: (...items) => items.forEach((item) => set.add(item)),
    remove: (...items) => items.forEach((item) => set.delete(item)),
    contains: (item) => set.has(item),
  };
}

// Scenario: The admin selection is cleared while a channel chart and legend are active.
// Guarantees: The panel, chart state, legend, and node charts all return to their empty state.
test('renderSelectionNone resets detail panel and clears chart', () => {
  const previousDocument = globalThis.document;

  const legend = {
    classList: createClassList(),
    innerHTML: '',
  };

  globalThis.document = {
    getElementById: (id) => (id === 'channelChartLegend' ? legend : null),
  };

  try {
    const selectionTitle = { textContent: '' };
    const edgeDetailMeta = { textContent: '' };
    const edgeDetailBody = { innerHTML: '' };

    let chartDestroyed = false;
    let chartRef = {
      _legendHandlers: {
        move: () => {},
        leave: () => {},
      },
      canvas: {
        removeEventListener: () => {},
      },
      destroy: () => {
        chartDestroyed = true;
      },
    };
    let chartIdRef = 'ch1';
    let nodeChartsDestroyed = false;

    const controller = createSelectionDetailsController({
      selectionTitle,
      edgeDetailMeta,
      edgeDetailBody,
      channelSeries: new Map(),
      pipelineHoverPlugin: {},
      getChartThemeColors: () => ({ tick: '#000', grid: '#111' }),
      getWindowEndMs: () => 0,
      getWindowMs: () => 1000,
      getSeriesWindow: () => [],
      getPointAtTime: () => null,
      getDisplayTimeMs: () => 0,
      getChannelPoint: () => null,
      getFreezeActive: () => false,
      formatRate: () => 'n/a',
      formatRateWithUnit: () => 'n/a',
      formatWindowLabel: () => '5m',
      formatValueWithUnit: () => 'n/a',
      renderAttributes: () => '',
      renderMetricTable: () => '',
      renderNodeMetricTable: () => '',
      calcRate: () => 0,
      buildNodeSummary: () => ({ inRate: 0, outRate: 0, errorRate: 0 }),
      escapeHtml: (value) => String(value),
      setGlobalHover: () => {},
      destroyNodeCharts: () => {
        nodeChartsDestroyed = true;
      },
      initNodeRateCharts: () => {},
      getLastSampleSeconds: () => 1,
      getLastEdgeRates: () => new Map(),
      getGlobalHoverTs: () => null,
      getChannelChart: () => chartRef,
      setChannelChart: (next) => {
        chartRef = next;
      },
      getChannelChartId: () => chartIdRef,
      setChannelChartId: (next) => {
        chartIdRef = next;
      },
    });

    controller.renderSelectionNone();

    assert.equal(selectionTitle.textContent, 'Selection Details');
    assert.equal(edgeDetailMeta.textContent, 'None selected');
    assert.equal(edgeDetailBody.innerHTML, 'Click a node or edge to show details.');
    assert.equal(chartDestroyed, true);
    assert.equal(chartRef, null);
    assert.equal(chartIdRef, null);
    assert.equal(nodeChartsDestroyed, true);
    assert.equal(legend.innerHTML, '');
    assert.equal(legend.classList.contains('hidden'), true);
  } finally {
    globalThis.document = previousDocument;
  }
});

const noChannelRates = {
  ts: 2000,
  sendRate: null,
  recvRate: null,
  sendErrorFullRate: null,
  sendErrorClosedRate: null,
};

function renderEdge(data, overrides = {}) {
  const previousDocument = globalThis.document;
  globalThis.document = { getElementById: () => null };
  const edgeDetailBody = { innerHTML: '' };
  try {
    createSelectionDetailsController({
      selectionTitle: { textContent: '' },
      edgeDetailMeta: { textContent: '' },
      edgeDetailBody,
      getChannelPoint: () => noChannelRates,
      getDisplayTimeMs: () => 2000,
      formatRateWithUnit: (rate) => (rate == null ? 'n/a' : `rate=${rate}`),
      formatWindowLabel: () => '5m',
      formatValueWithUnit: (value) => String(value),
      renderAttributes: () => '',
      renderMetricTable: () => '',
      calcRate: () => 100,
      escapeHtml,
      destroyNodeCharts: () => {},
      getLastSampleSeconds: () => 1,
      getLastEdgeRates: () => new Map(),
      getNodeKind: () => 'processor',
      ...overrides,
    }).renderEdgeDetails({
      id: 'e',
      channelId: 'ch',
      source: 'a',
      target: 'b',
      data: { id: 'ch', kind: 'pdata', attrs: {}, queues: [], ...data },
    });
  } finally {
    globalThis.document = previousDocument;
  }
  return edgeDetailBody.innerHTML;
}

// Scenario: A channel stops reporting, so its newest point has no rates, while the rates of
// the previous frame are still cached.
// Guarantees: The edge details show no rate instead of the cached one.
test('renderEdgeDetails does not fill a poll without values with older rates', () => {
  const html = renderEdge(
    {},
    {
      getLastEdgeRates: () =>
        new Map([['e', { sendRate: 100, recvRate: 100, sendErrorRate: 100 }]]),
    }
  );

  assert.match(html, /n\/a/);
  assert.doesNotMatch(html, /rate=/);
});

// Scenario: A channel has a queue in two generations, one of which has not reported yet, and
// a label holds markup.
// Guarantees: Each queue is shown below its escaped label with its own values, and the
// silent one without values.
test('renderEdgeDetails shows each queue separately', () => {
  const html = renderEdge({
    queues: [
      {
        label: 'Generation <0>',
        metrics: [
          { name: 'queue.depth', value: 32 },
          { name: 'capacity', value: 128 },
        ],
      },
      { label: 'Generation 1', metrics: [] },
    ],
  });

  const [, first, second] = html.split('channel-queue-label');
  assert.match(first, /Generation &lt;0&gt;/);
  assert.match(first, /25% \(32 \/ 128\)/);
  assert.match(second, /Generation 1/);
  assert.doesNotMatch(second, /\d%? \(/);
  assert.match(second, /n\/a/);
});

// Scenario: Queues are empty, over their capacity, without capacity, or silent.
// Guarantees: The used share stays between 0 and 1, and is unknown without a capacity.
test('summarizeQueue derives the used share', () => {
  const ratio = (depth, capacity) =>
    summarizeQueue([
      { name: 'queue.depth', value: depth },
      { name: 'capacity', value: capacity },
    ]).ratio;

  assert.deepEqual([ratio(0, 10), ratio(5, 10), ratio(20, 10), ratio(5, 0)], [0, 0.5, 1, null]);
  assert.equal(summarizeQueue([]).ratio, null);
});
