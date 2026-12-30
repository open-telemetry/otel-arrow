// Graph model builder from telemetry snapshots.
// Produces normalized nodes/channels/edges for layout and rendering stages.
import {
  getPipelineSelectionKeyFromAttrs,
  normalizeAttributes,
} from "./pipeline-utils.js";
const DEFAULT_SCOPED_ID_SEPARATOR = "@@";

export function buildScopedMetricId(
  baseId,
  pipelineKey,
  scopeByPipeline,
  scopedIdSeparator = DEFAULT_SCOPED_ID_SEPARATOR
) {
  if (!baseId) return "";
  if (!scopeByPipeline || !pipelineKey) {
    return String(baseId);
  }
  return `${pipelineKey}${scopedIdSeparator}${baseId}`;
}

export function resolveScopedNodeId(
  attrs,
  scopeByPipeline,
  scopedIdSeparator = DEFAULT_SCOPED_ID_SEPARATOR
) {
  const nodeId = attrs["node.id"];
  if (!nodeId) return "";
  const pipelineKey = getPipelineSelectionKeyFromAttrs(attrs);
  return buildScopedMetricId(nodeId, pipelineKey, scopeByPipeline, scopedIdSeparator);
}

export function resolveScopedChannelId(
  attrs,
  scopeByPipeline,
  scopedIdSeparator = DEFAULT_SCOPED_ID_SEPARATOR
) {
  const channelId = attrs["channel.id"];
  if (!channelId) return "";
  const pipelineKey = getPipelineSelectionKeyFromAttrs(attrs);
  return buildScopedMetricId(channelId, pipelineKey, scopeByPipeline, scopedIdSeparator);
}

function mergeAttributes(target, source) {
  for (const [key, value] of Object.entries(source)) {
    if (value == null || value === "") continue;
    if (!(key in target) || target[key] === "") {
      target[key] = value;
    }
  }
}

function pipelineAttributes(channelAttrs) {
  return Object.fromEntries(
    Object.entries(channelAttrs).filter(([key]) => !key.startsWith("channel."))
  );
}

const NODE_CONTROL_CHANNEL_ID = /^node:(.+):control$/;

// The id is the only link between a control channel and its node. Channels of an
// extension have another prefix and belong to no node.
function resolveControlNodeId(channelId) {
  return NODE_CONTROL_CHANNEL_ID.exec(channelId)?.[1] ?? "";
}

// Only receivers have no pdata input and only exporters have no pdata output. Used
// for nodes that report no metrics of their own, since channels name just the node id.
function inferNodeKind(nodeId, channels) {
  let sends = false;
  let receives = false;
  for (const channel of channels) {
    if (channel.kind !== "pdata") continue;
    sends = sends || channel.senders.some((sender) => sender.nodeId === nodeId);
    receives = receives || channel.receivers.some((receiver) => receiver.nodeId === nodeId);
  }
  if (sends === receives) return sends ? "processor" : "";
  return sends ? "receiver" : "exporter";
}

// Build DAG nodes/edges from metric snapshots with optional per-pipeline ID
// scoping.
export function buildGraph(
  metricSets,
  sampleSeconds,
  allowedKinds,
  dagScope = null,
  scopedIdSeparator = DEFAULT_SCOPED_ID_SEPARATOR
) {
  const channels = new Map();
  const nodes = new Map();
  const pipelineIds = new Set();
  const channelNodes = new Set();
  const kindFilter = allowedKinds ? new Set(allowedKinds) : null;
  const scopeByPipeline = dagScope?.scopeByPipeline === true;

  const ensureNode = (nodeId, displayId) => {
    if (!nodes.has(nodeId)) {
      nodes.set(nodeId, {
        id: nodeId,
        displayId: displayId || nodeId,
        attrs: {},
        displayAttrs: {},
        metricSets: [],
        outPorts: [],
      });
    }
    return nodes.get(nodeId);
  };

  for (const set of metricSets) {
    const attrs = normalizeAttributes(set.attributes || {});
    const nodeId = attrs["node.id"];
    const pipelineKey = getPipelineSelectionKeyFromAttrs(attrs);
    const scopedNodeId = resolveScopedNodeId(attrs, scopeByPipeline, scopedIdSeparator);
    const scopedChannelId = resolveScopedChannelId(attrs, scopeByPipeline, scopedIdSeparator);
    const pipelineId = attrs["pipeline.id"];
    if (pipelineId) pipelineIds.add(pipelineId);

    if (
      set.name === "channel" ||
      set.name === "channel.sender" ||
      set.name === "channel.receiver"
    ) {
      if (kindFilter && !kindFilter.has(attrs["channel.kind"])) continue;
      const channelId = attrs["channel.id"];
      if (!channelId || !scopedChannelId) continue;
      let channel = channels.get(scopedChannelId);
      if (!channel) {
        channel = {
          id: scopedChannelId,
          displayId: String(channelId),
          kind: attrs["channel.kind"],
          attrs,
          metrics: [],
          senders: [],
          receivers: [],
        };
        channels.set(scopedChannelId, channel);
      }
      const metrics = set.metrics || [];
      if (set.name === "channel") {
        channel.metrics.push(...metrics);
        continue;
      }
      const endpoints = set.name === "channel.sender" ? channel.senders : channel.receivers;
      const controlNodeId =
        channel.kind === "control" ? resolveControlNodeId(channelId) : "";
      for (const metric of metrics) {
        const pointAttrs = normalizeAttributes(metric.attributes);
        const endpointId = pointAttrs["node.id"] || controlNodeId;
        if (!endpointId) continue;
        const port = pointAttrs["port.id"] || "default";
        const endpointNodeId = buildScopedMetricId(
          endpointId,
          pipelineKey,
          scopeByPipeline,
          scopedIdSeparator
        );
        let endpoint = endpoints.find(
          (candidate) =>
            candidate.nodeId === endpointNodeId &&
            candidate.port === port &&
            candidate.pipelineKey === (pipelineKey || "")
        );
        if (!endpoint) {
          endpoint = {
            nodeId: endpointNodeId,
            displayNodeId: endpointId,
            pipelineKey: pipelineKey || "",
            metrics: [],
            port,
          };
          endpoints.push(endpoint);
        }
        endpoint.metrics.push(metric);
      }
      continue;
    }

    if (!nodeId || !scopedNodeId) continue;
    const node = ensureNode(scopedNodeId, String(nodeId));
    node.metricSets.push({
      name: set.name,
      attrs,
      metrics: set.metrics || [],
    });
    mergeAttributes(node.attrs, attrs);
    mergeAttributes(node.displayAttrs, attrs);
    if (pipelineKey) {
      node.attrs["ui.pipeline.key"] = pipelineKey;
    }
  }

  for (const channel of channels.values()) {
    [...channel.senders, ...channel.receivers].forEach((endpoint) => {
      channelNodes.add(endpoint.nodeId);
      const node = ensureNode(endpoint.nodeId, endpoint.displayNodeId);
      mergeAttributes(node.attrs, {
        ...pipelineAttributes(channel.attrs),
        "node.id": endpoint.displayNodeId,
      });
      if (endpoint.pipelineKey) {
        node.attrs["ui.pipeline.key"] = endpoint.pipelineKey;
      }
    });
  }

  nodes.forEach((node) => {
    if (node.attrs["node.kind"] || !channelNodes.has(node.id)) return;
    const kind = inferNodeKind(node.id, channels.values());
    if (kind) node.attrs["node.kind"] = kind;
  });

  nodes.forEach((node) => {
    if (!node.displayAttrs) node.displayAttrs = {};
    if (node.attrs["node.id"]) node.displayId = node.attrs["node.id"];
    if (node.attrs["node.id"]) {
      node.displayAttrs["node.id"] = node.displayAttrs["node.id"] || node.attrs["node.id"];
    }
    if (node.attrs["node.kind"]) {
      node.displayAttrs["node.kind"] =
        node.displayAttrs["node.kind"] || node.attrs["node.kind"];
    }
    if (node.attrs["node.urn"]) {
      node.displayAttrs["node.urn"] = node.displayAttrs["node.urn"] || node.attrs["node.urn"];
    }
  });

  for (const nodeId of nodes.keys()) {
    if (!channelNodes.has(nodeId)) {
      nodes.delete(nodeId);
    }
  }

  const edges = [];
  for (const channel of channels.values()) {
    const senders = channel.senders || [];
    const receivers = channel.receivers || [];
    if (!senders.length || !receivers.length) continue;
    senders.forEach((sender) => {
      receivers.forEach((receiver) => {
        if (!sender?.nodeId || !receiver?.nodeId) return;
        if (
          scopeByPipeline &&
          sender.pipelineKey &&
          receiver.pipelineKey &&
          sender.pipelineKey !== receiver.pipelineKey
        ) {
          return;
        }
        const port = sender.port || "default";
        const edgeId = `${channel.id}::${sender.nodeId}::${receiver.nodeId}::${port}`;
        edges.push({
          id: edgeId,
          channelId: channel.id,
          channelDisplayId: channel.displayId || channel.id,
          source: sender.nodeId,
          target: receiver.nodeId,
          sourceDisplayId: sender.displayNodeId || sender.nodeId,
          targetDisplayId: receiver.displayNodeId || receiver.nodeId,
          port,
          data: {
            id: channel.id,
            displayId: channel.displayId || channel.id,
            kind: channel.kind,
            attrs: channel.attrs,
            metrics: channel.metrics,
            sender,
            receiver,
            multiSender: senders.length > 1,
            multiReceiver: receivers.length > 1,
          },
        });
      });
    });
  }

  for (const edge of edges) {
    const node = nodes.get(edge.source);
    if (!node) continue;
    if (!node.outPorts.includes(edge.port)) {
      node.outPorts.push(edge.port);
    }
  }

  const nodeList = Array.from(nodes.values());
  nodeList.sort((a, b) =>
    (a.displayId || a.id).localeCompare(b.displayId || b.id, undefined, {
      numeric: true,
      sensitivity: "base",
    })
  );
  nodeList.forEach((node) => node.outPorts.sort());

  return {
    nodes: nodeList,
    edges,
    meta: {
      pipelines: Array.from(pipelineIds.values()).sort(),
      channelCount: channels.size,
      sampleSeconds,
    },
  };
}
