// Metric sets shaped like the admin API responses of a running engine.
const text = (value) => ({ String: value });

export function pipelineAttrs({ core = 2, generation = 0, uid = "uid-1", pipeline = "ingest" } = {}) {
  return {
    "pipeline_group.id": text("demo"),
    "pipeline.id": text(pipeline),
    "pipeline.uid": text(uid),
    "core.id": { UInt: core },
    "numa_node.id": { UInt: 0 },
    "pipeline_instance.deployment_generation": { UInt: generation },
  };
}

// `run` tells apart instances that share the pipeline, core and generation.
export function instanceUid({ core = 2, generation = 0, uid = "uid-1", run = 0 } = {}) {
  return [uid, core, generation, run].join("/");
}

export function counter(name, value, attributes = {}) {
  return {
    name,
    value,
    instrument: "counter",
    temporality: "delta",
    attributes: Object.fromEntries(
      Object.entries(attributes).map(([key, item]) => [key, text(item)])
    ),
  };
}

export function gauge(name, value, attributes = {}) {
  return { ...counter(name, value, attributes), instrument: "gauge", temporality: undefined };
}

export function nodeSet(id, kind, instance, metrics = []) {
  return {
    name: "node.input",
    entity_type: "node",
    entity_uid: `${instanceUid(instance)}/node/${id}`,
    attributes: {
      ...pipelineAttrs(instance),
      "node.id": text(id),
      "node.kind": text(kind),
      "node.urn": text(`urn:otel:${kind}:test`),
    },
    metrics,
  };
}

// `senders` and `receivers` are lists of [node, port, messages].
export function channelSets({ id, kind = "pdata", senders, receivers, depth = 0, instance }) {
  const attributes = {
    ...pipelineAttrs(instance),
    "channel.id": text(id),
    "channel.kind": text(kind),
    "channel.mode": text("local"),
    "channel.type": text("mpsc"),
    "channel.impl": text("internal"),
  };
  const entity = {
    entity_type: "channel",
    entity_uid: `${instanceUid(instance)}/channel/${id}`,
  };
  const endpoint = ([node, port]) => ({ "node.id": node, "port.id": port });
  return [
    ...senders.map((sender) => ({
      name: "channel.sender",
      ...entity,
      attributes,
      metrics: [
        counter("messages", sender[2], {
          ...endpoint(sender),
          outcome: "success",
          signal: "logs",
        }),
      ],
    })),
    ...receivers.map((receiver) => ({
      name: "channel.receiver",
      ...entity,
      attributes,
      metrics: [counter("messages", receiver[2], { ...endpoint(receiver), signal: "logs" })],
    })),
    {
      name: "channel",
      ...entity,
      attributes,
      metrics: [gauge("queue.depth", depth), gauge("capacity", 128)],
    },
  ];
}

export function nodeControlSets(node, messages, instance) {
  return controlSets(`node:${node}:control`, messages, {}, instance);
}

export function extensionControlSets(extension, messages, instance) {
  return controlSets(
    `extension:${extension}:control`,
    messages,
    { "pipeline_extension.id": extension, "pipeline_extension.variant": "shared" },
    instance
  );
}

function controlSets(id, messages, pointAttrs, instance) {
  const attributes = {
    ...pipelineAttrs(instance),
    "channel.id": text(id),
    "channel.kind": text("control"),
    "channel.mode": text("shared"),
    "channel.type": text("mpsc"),
    "channel.impl": text("tokio"),
  };
  const entity = {
    entity_type: "channel",
    entity_uid: `${instanceUid(instance)}/channel/${id}`,
  };
  return [
    {
      name: "channel.sender",
      ...entity,
      attributes,
      metrics: [counter("messages", messages, { ...pointAttrs, outcome: "success" })],
    },
    {
      name: "channel.receiver",
      ...entity,
      attributes,
      metrics: [counter("messages", messages, pointAttrs)],
    },
    {
      name: "channel",
      ...entity,
      attributes,
      metrics: [gauge("queue.depth", 0, pointAttrs), gauge("capacity", 256, pointAttrs)],
    },
  ];
}
