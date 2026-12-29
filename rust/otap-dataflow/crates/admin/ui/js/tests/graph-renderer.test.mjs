import test from 'node:test';
import assert from 'node:assert/strict';

import { renderGraphFrame } from '../graph-renderer.js';

// Reuses the same hashing logic shape used by structure signatures so this test
// can emulate a "render reuse" frame transition.
function hashString32(hash, value) {
  const text = String(value == null ? '' : value);
  let next = hash >>> 0;
  for (let i = 0; i < text.length; i += 1) {
    next ^= text.charCodeAt(i);
    next = Math.imul(next, 16777619);
  }
  return next >>> 0;
}

// Build an empty-graph signature that matches the renderer's reuse fast-path.
function emptySignature() {
  let hash = 2166136261;
  hash = hashString32(hash, 'single');
  hash = hashString32(hash, '0');
  return `0:0:0:${hash.toString(16)}`;
}

// Render one frame with stubbed layout and DOM.
function renderFrame(options) {
  return renderGraphFrame({
    dataGraph: { nodes: [], edges: [], meta: {} },
    controlGraph: { nodes: [], edges: [], meta: {} },
    perfStart: () => 0,
    perfEnd: () => {},
    metricMode: 'throughput',
    hideZeroActivity: false,
    dagSearchQuery: '',
    showControlChannels: false,
    selectedEdgeId: null,
    selectedEdgeData: null,
    selectedNodeId: null,
    lastRenderedStructureSignature: null,
    getDisplayTimeMs: () => 0,
    computeEdgeRates: () => new Map(),
    filterGraphByQuery: (nodes, edges) => ({ nodes, edges }),
    getDagRenderScope: () => ({ mode: 'single' }),
    updateTopologyForHover: () => {},
    layoutGraph: () => ({ width: 100, height: 100, lanes: [], columnWidth: 210 }),
    collectPipelineDagAnchors: () => [],
    computePipelineDagNavLayout: () => ({ leftGutter: 0, rightGutter: 0 }),
    applyDefaultOverviewZoom: () => {},
    applyZoom: () => {},
    ensureDagEdgeDefs: () => {},
    buildFocusSets: () => null,
    pruneRemovedDagNodes: () => {},
    upsertDagNodeElement: () => {},
    pruneRemovedDagEdges: () => {},
    upsertDagEdgeElement: () => {},
    clearDagNavigationOverlayElements: () => {},
    renderConnectedTopicNavigation: () => {},
    renderPipelineDagNavigation: () => {},
    renderEdgeDetails: () => {},
    renderNodeDetails: () => {},
    renderSelectionNone: () => {},
    dagCanvas: { style: {} },
    dagEdges: {
      childElementCount: 0,
      setAttribute: () => {},
    },
    dagNodes: {
      childElementCount: 1,
      style: {},
    },
    dagLanes: {
      childElementCount: 0,
      style: {},
    },
    dagEmpty: {
      classList: {
        toggle: () => {},
      },
    },
    layoutSize: null,
    NODE_WIDTH: 210,
    MARGIN: 48,
    LEVEL_GAP: 140,
    ...options,
  });
}

// Verifies the reuse path never returns a null layout size, which protects
// downstream zoom code that reads width/height unconditionally.
test('renderGraphFrame reuse path keeps a non-null layout size', () => {
  const result = renderFrame({ lastRenderedStructureSignature: emptySignature() });

  assert.deepEqual(result.layoutSize, { width: 0, height: 0 });
});

const testNode = (id) => ({ id, attrs: {}, outPorts: ['out'] });
const testEdge = {
  id: 'edge-1',
  channelId: 'ch1',
  source: 'gen',
  target: 'sink',
  port: 'out',
  data: {},
};

// Scenario: The selected node or edge is no longer in the graph, although its details from
// the previous frame are still known.
// Guarantees: The selection is cleared and the details panel is emptied instead of showing
// the last details.
test('renderGraphFrame clears a selection that left the graph', () => {
  for (const selected of [
    { selectedNodeId: 'gone', selectedNodeData: testNode('gone') },
    { selectedEdgeId: 'gone', selectedEdgeData: { ...testEdge, id: 'gone' } },
  ]) {
    const shown = [];
    const result = renderFrame({
      dataGraph: { nodes: [testNode('gen'), testNode('sink')], edges: [testEdge], meta: {} },
      ...selected,
      renderNodeDetails: (node) => shown.push(node),
      renderEdgeDetails: (edge) => shown.push(edge),
      renderSelectionNone: () => shown.push('none'),
    });

    assert.equal(result.selectedNodeId, null);
    assert.equal(result.selectedEdgeId, null);
    assert.equal(result.selectedEdgeData, null);
    assert.deepEqual(shown, ['none']);
  }
});

// Scenario: The selected node or edge is still in the graph, with new data.
// Guarantees: It stays selected and its details are drawn from the new data.
test('renderGraphFrame refreshes the details of the selection', () => {
  const sink = testNode('sink');
  for (const [selected, expected] of [
    [{ selectedNodeId: 'sink' }, sink],
    [{ selectedEdgeId: 'edge-1', selectedEdgeData: { ...testEdge } }, testEdge],
  ]) {
    const shown = [];
    const result = renderFrame({
      dataGraph: { nodes: [testNode('gen'), sink], edges: [testEdge], meta: {} },
      ...selected,
      renderNodeDetails: (node) => shown.push(node),
      renderEdgeDetails: (edge) => shown.push(edge),
      renderSelectionNone: () => shown.push('none'),
    });

    assert.equal(shown.length, 1);
    assert.equal(shown[0], expected);
    assert.equal(result.selectedNodeId, selected.selectedNodeId ?? null);
    assert.equal(result.selectedEdgeData, selected.selectedEdgeId ? testEdge : null);
  }
});

// Scenario: A graph has no nodes, or one node without any channel.
// Guarantees: The "No pdata channels found." message covers only the graph without nodes.
test('renderGraphFrame shows the empty message only without nodes', () => {
  for (const nodes of [[], [testNode('gen')]]) {
    let hidden = null;
    const result = renderFrame({
      dataGraph: { nodes, edges: [], meta: {} },
      dagEmpty: { classList: { toggle: (_, on) => (hidden = on) } },
    });

    assert.equal(hidden, nodes.length > 0);
    assert.equal(result.lastRenderedNodes.length, nodes.length);
  }
});
