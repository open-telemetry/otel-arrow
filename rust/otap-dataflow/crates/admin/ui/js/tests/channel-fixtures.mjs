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
