// Entities shaped like the `/api/v1/entities` response of a running engine. Their uids
// match the metric sets of `channel-fixtures.mjs`.
import { instanceUid } from "./channel-fixtures.mjs";

const relate = (type, uids) => uids.map((uid) => ({ type, uid }));

function entity(type, uid, attributes, partOf, others = []) {
  return {
    type,
    uid,
    attributes,
    relationships: [...relate("part_of", partOf ? [partOf] : []), ...others],
  };
}

// `nodes` is a list of [id, kind]. `channels` have `id`, `senders`, and `receivers`, which
// are lists of [node, port]. Every node gets a control channel.
export function instanceEntities({ nodes = [], channels = [], extensions = [], ...instance } = {}) {
  const { core = 2, generation = 0, uid = "uid-1", pipeline = "ingest", group = "demo" } =
    instance;
  const owner = instanceUid(instance);
  const nodeUid = (id) => `${owner}/node/${id}`;
  const portUid = (node, port) => `${nodeUid(node)}/${port}`;
  const channel = (id, kind, destinations) =>
    entity(
      "channel",
      `${owner}/channel/${id}`,
      { id, kind, mode: "local", type: "mpsc", impl: "internal" },
      owner,
      relate("connected_to", destinations)
    );
  return [
    entity("engine", "engine", {}),
    entity("numa_node", "numa-0", { id: 0 }),
    entity("core", `core-${core}`, { id: core }, "numa-0"),
    entity("pipeline_group", `group-${group}`, { id: group }, "engine"),
    entity("pipeline", uid, { id: pipeline }, `group-${group}`),
    entity(
      "pipeline_instance",
      owner,
      { deployment_generation: generation },
      uid,
      relate("runs_on", [`core-${core}`])
    ),
    entity("runtime", `${owner}/runtime`, {}, owner),
    ...nodes.flatMap(([id, kind]) => [
      entity("node", nodeUid(id), { id, urn: `urn:otel:${kind}:test`, kind }, owner),
      channel(`node:${id}:control`, "control", [nodeUid(id)]),
    ]),
    ...extensions.flatMap((id) => [
      entity("pipeline_extension", `${owner}/extension/${id}`, { id, variant: "shared" }, owner),
      channel(`extension:${id}:control`, "control", [`${owner}/extension/${id}`]),
    ]),
    ...channels.flatMap(({ id, senders, receivers }) => [
      channel(
        id,
        "pdata",
        receivers.map(([node, port]) => portUid(node, port))
      ),
      ...senders.map(([node, port]) =>
        entity(
          "port",
          portUid(node, port),
          { id: port },
          nodeUid(node),
          relate("connected_to", [`${owner}/channel/${id}`])
        )
      ),
      ...receivers.map(([node, port]) =>
        entity("port", portUid(node, port), { id: port }, nodeUid(node))
      ),
    ]),
  ];
}

// Response body with each entity once, in reverse, since the order has no meaning.
export function entitiesResponse(...lists) {
  const unique = new Map(lists.flat().map((item) => [item.uid, item]));
  return Array.from(unique.values())
    .reverse()
    .map((item) => `${JSON.stringify(item)}\n`)
    .join("");
}
