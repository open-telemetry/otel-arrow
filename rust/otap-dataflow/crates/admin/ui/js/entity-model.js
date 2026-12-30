// Entity model from `/api/v1/entities`, the only source of what exists.
// Parses the response, links entities along their relationships, and selects the
// instances, selector entries, and metric sets of a view.
import { makePipelineSelectionKey } from "./pipeline-utils.js";

// What the UI relies on per entity type. `partOf` is the type of the containing entity.
const ENTITY_SHAPES = {
  engine: {},
  numa_node: { attributes: ["id"] },
  core: { partOf: "numa_node", attributes: ["id"] },
  pipeline_group: { partOf: "engine", attributes: ["id"] },
  pipeline: { partOf: "pipeline_group", attributes: ["id"] },
  pipeline_instance: {
    partOf: "pipeline",
    runsOn: "core",
    attributes: ["deployment_generation"],
  },
  node: { partOf: "pipeline_instance", attributes: ["id", "kind"] },
  port: { partOf: "node", attributes: ["id"] },
  channel: { partOf: "pipeline_instance", attributes: ["id", "kind"] },
  flow: { partOf: "pipeline_instance" },
  runtime: { partOf: "pipeline_instance" },
  pipeline_extension: { partOf: "pipeline_instance" },
  controller_extension: { partOf: "engine" },
};

const isObject = (value) =>
  value !== null && typeof value === "object" && !Array.isArray(value);
const isName = (value) => typeof value === "string" && value !== "";

function compareNames(a, b) {
  return String(a).localeCompare(String(b), undefined, {
    numeric: true,
    sensitivity: "base",
  });
}

function parseEntityLine(line, lineNumber) {
  const fail = (reason) => {
    throw new Error(`Invalid entities response, line ${lineNumber}: ${reason}`);
  };
  let entity;
  try {
    entity = JSON.parse(line);
  } catch (err) {
    fail(err.message);
  }
  if (!isObject(entity)) fail("expected a JSON object");
  if (!isName(entity.type)) fail("missing type");
  if (!isName(entity.uid)) fail("missing uid");
  if (!isObject(entity.attributes)) fail("missing attributes");
  if (!Array.isArray(entity.relationships)) fail("missing relationships");
  for (const relationship of entity.relationships) {
    if (!isObject(relationship) || !isName(relationship.type) || !isName(relationship.uid)) {
      fail("malformed relationship");
    }
  }
  return entity;
}

// Parse newline-separated entities into a model. Throws on malformed input.
export function parseEntities(text) {
  const entities = [];
  String(text ?? "")
    .split("\n")
    .forEach((line, index) => {
      if (line.trim()) entities.push(parseEntityLine(line, index + 1));
    });
  return buildEntityModel(entities);
}

// Link entities into records. Each record is the entity plus:
// - `parent`: the record that it is part of, or null
// - pipeline: `key` (selection key), `instances`
// - pipeline_instance: `core`, `nodes`, `channels`
// - node: `ports`
// - port: `channel` that it sends to, or null
// - channel: `senders` (ports) and `destinations` (ports, or a node or extension)
export function buildEntityModel(entities) {
  const byUid = new Map();
  const byType = new Map(Object.keys(ENTITY_SHAPES).map((type) => [type, []]));
  for (const entity of entities) {
    if (byUid.has(entity.uid)) {
      throw new Error(`Invalid entities response: duplicate uid ${entity.uid}`);
    }
    const record = { ...entity, parent: null };
    byUid.set(record.uid, record);
    if (!byType.has(record.type)) byType.set(record.type, []);
    byType.get(record.type).push(record);
  }

  const targets = (record, relationshipType) =>
    record.relationships
      .filter((relationship) => relationship.type === relationshipType)
      .map((relationship) => {
        const target = byUid.get(relationship.uid);
        if (!target) {
          throw new Error(
            `Invalid entities response: ${record.type} ${record.uid} refers to unknown uid ` +
              relationship.uid
          );
        }
        return target;
      });
  const requiredTarget = (record, relationshipType, targetType) => {
    const target = targets(record, relationshipType).find((item) => item.type === targetType);
    if (!target) {
      throw new Error(
        `Invalid entities response: ${record.type} ${record.uid} has no ${relationshipType} ` +
          `relationship to a ${targetType}`
      );
    }
    return target;
  };

  for (const record of byUid.values()) {
    const shape = ENTITY_SHAPES[record.type];
    if (!shape) continue;
    for (const name of shape.attributes || []) {
      if (record.attributes[name] == null) {
        throw new Error(
          `Invalid entities response: ${record.type} ${record.uid} has no attribute ${name}`
        );
      }
    }
    if (shape.partOf) record.parent = requiredTarget(record, "part_of", shape.partOf);
    if (shape.runsOn) record.core = requiredTarget(record, "runs_on", shape.runsOn);
  }

  const ofType = (type) => byType.get(type);
  for (const pipeline of ofType("pipeline")) {
    pipeline.key = makePipelineSelectionKey(
      pipeline.parent.attributes.id,
      pipeline.attributes.id
    );
    pipeline.instances = [];
  }
  for (const instance of ofType("pipeline_instance")) {
    instance.nodes = [];
    instance.channels = [];
    instance.parent.instances.push(instance);
  }
  for (const node of ofType("node")) {
    node.ports = [];
    node.parent.nodes.push(node);
  }
  for (const channel of ofType("channel")) {
    channel.senders = [];
    channel.destinations = targets(channel, "connected_to");
    channel.parent.channels.push(channel);
  }
  for (const port of ofType("port")) {
    port.channel =
      targets(port, "connected_to").find((target) => target.type === "channel") || null;
    port.parent.ports.push(port);
    port.channel?.senders.push(port);
  }

  return {
    byUid,
    groups: ofType("pipeline_group"),
    pipelines: ofType("pipeline"),
    instances: ofType("pipeline_instance"),
  };
}

export function getInstanceCoreId(instance) {
  return String(instance.core.attributes.id);
}

// The pipeline instance that a record is or belongs to, or null.
export function getEntityInstance(record) {
  let current = record || null;
  while (current && current.type !== "pipeline_instance") current = current.parent;
  return current;
}

// Identifies a generation of one pipeline. A pipeline that was deleted and created again
// starts over with its generation numbers, but has another uid.
export function getGenerationKey(instance) {
  return `${instance.parent.uid}/${instance.attributes.deployment_generation}`;
}

const compareValues = (a, b) => (a < b ? -1 : a > b ? 1 : 0);
// The end of a uid is random, while its start is a timestamp.
const shortUid = (uid) => uid.slice(-8);

// Generations of the given instances, sorted by pipeline and number, with their cores in
// numeric order. The label names the pipeline uid only if it is needed to tell apart the
// generations of a pipeline that was deleted and created again.
export function getGenerations(instances) {
  const generations = new Map();
  const uidsByPipelineKey = new Map();
  for (const instance of instances) {
    const pipeline = instance.parent;
    if (!uidsByPipelineKey.has(pipeline.key)) uidsByPipelineKey.set(pipeline.key, new Set());
    uidsByPipelineKey.get(pipeline.key).add(pipeline.uid);
    const key = getGenerationKey(instance);
    if (!generations.has(key)) {
      const number = instance.attributes.deployment_generation;
      generations.set(key, { key, number, pipeline, instances: [] });
    }
    generations.get(key).instances.push(instance);
  }
  return Array.from(generations.values())
    .sort(
      (a, b) =>
        compareValues(a.pipeline.key, b.pipeline.key) ||
        compareValues(a.pipeline.uid, b.pipeline.uid) ||
        Number(a.number) - Number(b.number)
    )
    .map(({ key, number, pipeline, instances: members }) => {
      const recreated = uidsByPipelineKey.get(pipeline.key).size > 1;
      return {
        key,
        pipelineKey: pipeline.key,
        label: `Generation ${number}${recreated ? ` (pipeline ${shortUid(pipeline.uid)})` : ""}`,
        coreIds: listCoreIds(members),
        instances: members.sort((a, b) => compareValues(a.uid, b.uid)),
      };
    });
}

// Groups of instances whose gauges are shown as one value: with `aggregate` each
// generation, otherwise each instance, since several instances of a generation can overlap
// on a core. `label` is null if the pipeline has only one group.
export function getGaugeGroups(instances, { aggregate = false } = {}) {
  const groups = getGenerations(instances).flatMap((generation) => {
    const { pipelineKey, label, instances: members } = generation;
    if (aggregate || members.length === 1) return [{ pipelineKey, label, instances: members }];
    return members.map((instance) => ({
      pipelineKey,
      label: `${label}, instance ${shortUid(instance.uid)}`,
      instances: [instance],
    }));
  });
  return groups.map((group) => {
    const single = groups.filter((item) => item.pipelineKey === group.pipelineKey).length === 1;
    return { label: single ? null : group.label, instances: group.instances };
  });
}

// Attributes of a record and everything it is part of or runs on, named and formatted
// like the attributes of its metric sets.
export function getScopeAttributes(record) {
  const attrs = {};
  if (record.parent) Object.assign(attrs, getScopeAttributes(record.parent));
  if (record.core) Object.assign(attrs, getScopeAttributes(record.core));
  for (const [name, value] of Object.entries(record.attributes)) {
    if (value != null) attrs[`${record.type}.${name}`] = String(value);
  }
  if (record.type === "pipeline") attrs["pipeline.uid"] = record.uid;
  return attrs;
}

// Pipeline selector entries, sorted by group and pipeline id. A pipeline that was deleted
// and created again has two entities for a short time, but one entry.
export function getPipelineEntries(model) {
  const entries = new Map();
  for (const pipeline of model.pipelines) {
    entries.set(pipeline.key, {
      key: pipeline.key,
      groupId: String(pipeline.parent.attributes.id),
      pipelineId: String(pipeline.attributes.id),
    });
  }
  return Array.from(entries.values()).sort(
    (a, b) => compareNames(a.groupId, b.groupId) || compareNames(a.pipelineId, b.pipelineId)
  );
}

// Instances of the given pipelines, of one generation or of all, on one core or on all.
export function selectInstances(
  model,
  { pipelineKeys, generationKey = null, selectedCoreId = null, coreAllId = "__all__" }
) {
  const keys = new Set(pipelineKeys);
  const anyCore = !selectedCoreId || selectedCoreId === coreAllId;
  return model.instances.filter(
    (instance) =>
      keys.has(instance.parent.key) &&
      (!generationKey || getGenerationKey(instance) === generationKey) &&
      (anyCore || getInstanceCoreId(instance) === selectedCoreId)
  );
}

function listCoreIds(instances) {
  return Array.from(new Set(instances.map(getInstanceCoreId))).sort(
    (a, b) => Number(a) - Number(b)
  );
}

// Core selector entries of a pipeline or of one of its generations, in numeric order.
export function getPipelineCoreIds(model, pipelineKey, generationKey = null) {
  return listCoreIds(selectInstances(model, { pipelineKeys: [pipelineKey], generationKey }));
}

// Generation selector entries of a pipeline.
export function getPipelineGenerations(model, pipelineKey) {
  return getGenerations(selectInstances(model, { pipelineKeys: [pipelineKey] }));
}

// Counts for the engine cards. Pipelines are counted by id, whatever their group. A core
// counts once per pipeline that runs on it, however many instances overlap there.
export function getEngineCounts(model) {
  const pipelineCores = new Set(
    model.instances.map((instance) => `${instance.parent.key}::${getInstanceCoreId(instance)}`)
  );
  return {
    groupCount: new Set(model.groups.map((group) => group.attributes.id)).size,
    pipelineCount: new Set(model.pipelines.map((pipeline) => pipeline.attributes.id)).size,
    coreCount: pipelineCores.size,
  };
}

// Whether a metric set belongs to an entity that the model does not have yet, so that the
// entities must be fetched again.
export function hasUnknownEntities(model, metricSets) {
  return (metricSets || []).some((set) => set.entity_uid && !model.byUid.has(set.entity_uid));
}

// Metric sets of the given instances and everything in them. Sets of unknown entities are
// left out.
export function selectMetricSets(model, metricSets, instances) {
  const uids = new Set(instances.map((instance) => instance.uid));
  return (metricSets || []).filter((set) =>
    uids.has(getEntityInstance(model.byUid.get(set.entity_uid))?.uid)
  );
}

// Metric sets of all listed entities, including the engine.
export function selectListedMetricSets(model, metricSets) {
  return (metricSets || []).filter((set) => model.byUid.has(set.entity_uid));
}
