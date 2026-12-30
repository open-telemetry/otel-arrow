// Graph of pipeline instances from entities and their relationships.
// Produces the nodes and edges for the layout and rendering stages, and then attaches
// metric values by entity uid.
import { getGaugeGroups, getScopeAttributes } from "./entity-model.js";
import { buildScopedMetricId } from "./graph-model.js";
import { aggregateMetricSets, isGaugeMetric } from "./metric-filters.js";
import { normalizeAttributes } from "./pipeline-utils.js";

const DEFAULT_PORT = "default";
// Attributes that differ between the instances of a pipeline. They come from entities only.
const INSTANCE_ATTRIBUTES = [
  "pipeline.uid",
  "pipeline_instance.deployment_generation",
  "core.id",
  "numa_node.id",
];

const endpointKey = (nodeId, port) => JSON.stringify([nodeId, port]);

function omitInstanceAttributes(attrs) {
  return Object.fromEntries(
    Object.entries(attrs).filter(([key]) => !INSTANCE_ATTRIBUTES.includes(key))
  );
}

// A node that is drawn once for several instances must not claim to be in one of them.
function dropDifferingInstanceAttributes(target, source) {
  for (const key of INSTANCE_ATTRIBUTES) {
    if (target[key] !== source[key]) delete target[key];
  }
}

function fillAttributes(target, source) {
  for (const [key, value] of Object.entries(omitInstanceAttributes(source))) {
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
// merged over cores. Each channel lists its queue in every generation, or in every instance
// without `aggregate`, also if it has no values yet. `bindings` maps entity uids to the
// parts of the graph that show them.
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

  const members = getGaugeGroups(instances, { aggregate }).flatMap((group) =>
    group.instances.map((instance) => ({ instance, group }))
  );
  for (const { instance, group } of members) {
    const pipelineKey = instance.parent.key;
    const scopedId = (id) => buildScopedMetricId(id, pipelineKey, scopeByPipeline);
    pipelineIds.add(String(instance.parent.attributes.id));

    for (const entity of instance.nodes) {
      const id = scopedId(entity.attributes.id);
      const attrs = displayScope(entity);
      let node = nodes.get(id);
      if (!node) {
        node = {
          id,
          displayId: String(entity.attributes.id),
          attrs: { ...attrs, "ui.pipeline.key": pipelineKey },
          displayAttrs: attrs,
          metricSets: [],
          outPorts: [],
        };
        nodes.set(id, node);
      } else {
        dropDifferingInstanceAttributes(node.attrs, attrs);
        dropDifferingInstanceAttributes(node.displayAttrs, attrs);
      }
      bindings.nodes.set(entity.uid, { node, group });
      entity.ports.forEach((port) => bindings.nodes.set(port.uid, { node, group }));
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
          queues: new Map(),
          senders: new Map(),
          receivers: new Map(),
        };
        channels.set(id, channel);
      }
      if (!channel.queues.has(group)) {
        channel.queues.set(group, { label: group.label, metrics: [] });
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
      bindings.channels.set(entity.uid, { channel, group, senders, receivers });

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
    edge.data.queues = Array.from(channel.queues.values());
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

// Merge the metric sets that one node or endpoint reports in several groups. Traffic is
// added up. Gauges stay separate, in one set per group with the label of the group.
function mergeGroups(setsByGroup, aggregate) {
  const pick = (sets, predicate) =>
    sets
      .map((set) => ({ ...set, metrics: set.metrics.filter(predicate) }))
      .filter((set) => set.metrics.length);
  // Sets of the same name and port are added up even if a rollout changed other attributes.
  const attributesByKey = new Map();
  const traffic = Array.from(setsByGroup.values())
    .flat()
    .map((set) => {
      const attributes = omitInstanceAttributes(normalizeAttributes(set.attributes));
      const key = JSON.stringify([set.name, attributes["port.id"]]);
      if (!attributesByKey.has(key)) attributesByKey.set(key, attributes);
      return { ...set, attributes: attributesByKey.get(key) };
    });
  const merged = aggregateMetricSets(pick(traffic, (metric) => !isGaugeMetric(metric)));
  setsByGroup.forEach((sets, group) => {
    const gauges = pick(sets, isGaugeMetric);
    (aggregate ? aggregateMetricSets(gauges) : gauges).forEach((set) =>
      merged.push({ ...set, label: group.label })
    );
  });
  return merged;
}

// The engine rejects a capacity of 0, so a queue that shows one has not been reported yet.
// Its depth of 0 is not a real value either, and would lower the average over cores.
function isUnreportedQueue(metrics) {
  return metrics.some((metric) => metric.name === "capacity" && metric.value === 0);
}

// Attach metric values to a graph that has none yet, and return it.
// Metric sets are joined by `entity_uid`. Sets of other entities are skipped, and so are
// data points that name no endpoint of their channel.
export function attachMetricSets(graph, metricSets) {
  const setsByTarget = new Map();
  const collect = (target, group, set, metrics) => {
    if (!setsByTarget.has(target)) setsByTarget.set(target, new Map());
    const setsByGroup = setsByTarget.get(target);
    if (!setsByGroup.has(group)) setsByGroup.set(group, []);
    setsByGroup.get(group).push({ name: set.name, attributes: set.attributes, metrics });
  };

  for (const set of metricSets || []) {
    const metrics = set.metrics || [];
    const nodeBinding = graph.bindings.nodes.get(set.entity_uid);
    if (nodeBinding) {
      collect(nodeBinding.node, nodeBinding.group, set, metrics);
      continue;
    }
    const binding = graph.bindings.channels.get(set.entity_uid);
    if (!binding) continue;
    if (set.name === "channel") {
      if (isUnreportedQueue(metrics)) continue;
      collect(binding.channel.queues.get(binding.group), binding.group, set, metrics);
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
    metricsByEndpoint.forEach((points, endpoint) =>
      collect(endpoint, binding.group, set, points)
    );
  }

  const nodes = new Set(graph.nodes);
  setsByTarget.forEach((setsByGroup, target) => {
    const [[firstGroup, firstSets]] = setsByGroup;
    let sets;
    if (firstGroup.label != null) sets = mergeGroups(setsByGroup, graph.aggregate);
    else sets = graph.aggregate ? aggregateMetricSets(firstSets) : firstSets;
    if (!nodes.has(target)) {
      sets.forEach((set) => target.metrics.push(...set.metrics));
      return;
    }
    for (const set of sets) {
      const attrs = normalizeAttributes(set.attributes);
      const labelled = set.label == null ? {} : { label: set.label };
      target.metricSets.push({ name: set.name, attrs, metrics: set.metrics, ...labelled });
      // Custom attributes of a node are only reported with its metrics.
      fillAttributes(target.attrs, attrs);
      fillAttributes(target.displayAttrs, attrs);
    }
  });
  return graph;
}
