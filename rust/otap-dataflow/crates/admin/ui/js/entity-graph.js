// Graph of pipeline instances from entities and their relationships.
// Produces the nodes and edges for the layout and rendering stages, and then attaches
// metric values by entity uid.
import { getScopeAttributes } from "./entity-model.js";
import { buildScopedMetricId } from "./graph-model.js";
import { aggregateMetricSets } from "./metric-filters.js";
import { normalizeAttributes } from "./pipeline-utils.js";

const DEFAULT_PORT = "default";

const endpointKey = (nodeId, port) => JSON.stringify([nodeId, port]);

function fillAttributes(target, source) {
  for (const [key, value] of Object.entries(source)) {
    if (value !== "" && (target[key] == null || target[key] === "")) target[key] = value;
  }
}

// Endpoints of one channel as [node, port id] pairs. A control channel has a single
// endpoint, its node, or none if it belongs to an extension.
function channelEndpoints(channel) {
  if (channel.attributes.kind === "control") {
    const nodes = channel.destinations
      .filter((destination) => destination.type === "node")
      .map((node) => [node, DEFAULT_PORT]);
    return { senders: nodes, receivers: nodes };
  }
  const fromPort = (port) => [port.parent, String(port.attributes.id)];
  return {
    senders: channel.senders.map(fromPort),
    receivers: channel.destinations
      .filter((destination) => destination.type === "port")
      .map(fromPort),
  };
}

// Build the graph of a set of instances, without values.
// Nodes and channels with the same id in several instances of a pipeline are drawn once.
// `aggregate` is for views of all cores: core attributes are left out, and values are
// merged over cores. `bindings` maps entity uids to the parts of the graph that show them.
export function buildEntityGraph(
  instances,
  { channelKind = "pdata", scopeByPipeline = false, aggregate = false, sampleSeconds = null } = {}
) {
  const nodes = new Map();
  const channels = new Map();
  const edges = new Map();
  const pipelineIds = new Set();
  const bindings = { nodes: new Map(), channels: new Map() };

  const displayScope = (record) => {
    const attrs = getScopeAttributes(record);
    if (aggregate) {
      delete attrs["core.id"];
      delete attrs["numa_node.id"];
    }
    return attrs;
  };

  for (const instance of instances) {
    const pipelineKey = instance.parent.key;
    const scopedId = (id) => buildScopedMetricId(id, pipelineKey, scopeByPipeline);
    pipelineIds.add(String(instance.parent.attributes.id));

    for (const entity of instance.nodes) {
      const id = scopedId(entity.attributes.id);
      let node = nodes.get(id);
      if (!node) {
        const attrs = displayScope(entity);
        node = {
          id,
          displayId: String(entity.attributes.id),
          attrs: { ...attrs, "ui.pipeline.key": pipelineKey },
          displayAttrs: attrs,
          metricSets: [],
          outPorts: [],
        };
        nodes.set(id, node);
      }
      bindings.nodes.set(entity.uid, node);
      entity.ports.forEach((port) => bindings.nodes.set(port.uid, node));
    }

    for (const entity of instance.channels) {
      if (entity.attributes.kind !== channelKind) continue;
      const id = scopedId(entity.attributes.id);
      let channel = channels.get(id);
      if (!channel) {
        channel = {
          id,
          displayId: String(entity.attributes.id),
          kind: entity.attributes.kind,
          attrs: displayScope(entity),
          metrics: [],
          senders: new Map(),
          receivers: new Map(),
        };
        channels.set(id, channel);
      }

      const bindEndpoints = (endpoints, merged) => {
        const bound = new Map();
        for (const [node, port] of endpoints) {
          const displayNodeId = String(node.attributes.id);
          const key = endpointKey(displayNodeId, port);
          if (!merged.has(key)) {
            merged.set(key, {
              nodeId: scopedId(displayNodeId),
              displayNodeId,
              pipelineKey,
              metrics: [],
              port,
            });
          }
          bound.set(key, merged.get(key));
        }
        return bound;
      };
      const endpoints = channelEndpoints(entity);
      const senders = bindEndpoints(endpoints.senders, channel.senders);
      const receivers = bindEndpoints(endpoints.receivers, channel.receivers);
      bindings.channels.set(entity.uid, { channel, senders, receivers });

      for (const sender of senders.values()) {
        for (const receiver of receivers.values()) {
          const edgeId = `${id}::${sender.nodeId}::${receiver.nodeId}::${sender.port}`;
          if (edges.has(edgeId)) continue;
          edges.set(edgeId, {
            id: edgeId,
            channelId: id,
            channelDisplayId: channel.displayId,
            source: sender.nodeId,
            target: receiver.nodeId,
            sourceDisplayId: sender.displayNodeId,
            targetDisplayId: receiver.displayNodeId,
            port: sender.port,
            data: {
              id,
              displayId: channel.displayId,
              kind: channel.kind,
              attrs: channel.attrs,
              metrics: channel.metrics,
              sender,
              receiver,
            },
          });
        }
      }
    }
  }

  // Known only once the channels of all instances are merged.
  for (const edge of edges.values()) {
    const channel = channels.get(edge.channelId);
    edge.data.multiSender = channel.senders.size > 1;
    edge.data.multiReceiver = channel.receivers.size > 1;
    const { outPorts } = nodes.get(edge.source);
    if (!outPorts.includes(edge.port)) outPorts.push(edge.port);
  }

  const nodeList = Array.from(nodes.values()).sort((a, b) =>
    a.displayId.localeCompare(b.displayId, undefined, {
      numeric: true,
      sensitivity: "base",
    })
  );
  nodeList.forEach((node) => node.outPorts.sort());

  return {
    nodes: nodeList,
    edges: Array.from(edges.values()),
    meta: {
      pipelines: Array.from(pipelineIds).sort(),
      channelCount: channels.size,
      sampleSeconds,
    },
    aggregate,
    bindings,
  };
}

// Attach metric values to a graph that has none yet, and return it.
// Metric sets are joined by `entity_uid`. Sets of other entities are skipped, and so are
// data points that name no endpoint of their channel.
export function attachMetricSets(graph, metricSets) {
  const setsByTarget = new Map();
  const collect = (target, set, metrics) => {
    if (!setsByTarget.has(target)) setsByTarget.set(target, []);
    setsByTarget.get(target).push({ name: set.name, attributes: set.attributes, metrics });
  };

  for (const set of metricSets || []) {
    const metrics = set.metrics || [];
    const node = graph.bindings.nodes.get(set.entity_uid);
    if (node) {
      collect(node, set, metrics);
      continue;
    }
    const binding = graph.bindings.channels.get(set.entity_uid);
    if (!binding) continue;
    if (set.name === "channel") {
      collect(binding.channel, set, metrics);
      continue;
    }
    if (set.name !== "channel.sender" && set.name !== "channel.receiver") continue;
    const endpoints = set.name === "channel.sender" ? binding.senders : binding.receivers;
    const metricsByEndpoint = new Map();
    for (const metric of metrics) {
      const attrs = normalizeAttributes(metric.attributes);
      // Points of a control channel name no node, because it has only one.
      const endpoint =
        binding.channel.kind === "control"
          ? endpoints.values().next().value
          : endpoints.get(endpointKey(attrs["node.id"], attrs["port.id"]));
      if (!endpoint) continue;
      if (!metricsByEndpoint.has(endpoint)) metricsByEndpoint.set(endpoint, []);
      metricsByEndpoint.get(endpoint).push(metric);
    }
    metricsByEndpoint.forEach((points, endpoint) => collect(endpoint, set, points));
  }

  const nodes = new Set(graph.nodes);
  setsByTarget.forEach((collected, target) => {
    const sets = graph.aggregate ? aggregateMetricSets(collected) : collected;
    if (!nodes.has(target)) {
      sets.forEach((set) => target.metrics.push(...set.metrics));
      return;
    }
    for (const set of sets) {
      const attrs = normalizeAttributes(set.attributes);
      target.metricSets.push({ name: set.name, attrs, metrics: set.metrics });
      // Custom attributes of a node are only reported with its metrics.
      fillAttributes(target.attrs, attrs);
      fillAttributes(target.displayAttrs, attrs);
    }
  });
  return graph;
}
