// Selected pipeline and core, checked against the listed entities.
import { getPipelineCoreIds, getPipelineEntries } from "./entity-model.js";
import { findMostCentralPipelineKey } from "./inter-pipeline-topology.js";
import { resolveSelectedCoreId } from "./pipeline-utils.js";

// Keep the selected pipeline and core if they are still listed, or select others.
// `changed` tells whether the view shows something else than before. No core and all
// cores are the same view.
export function resolveSelection(model, topology, { pipelineKey, coreId }, coreAllId = "__all__") {
  const pipelineEntries = getPipelineEntries(model);
  const keys = pipelineEntries.map((entry) => entry.key);
  const nextPipelineKey = keys.includes(pipelineKey)
    ? pipelineKey
    : findMostCentralPipelineKey(topology, keys) || keys[0] || null;
  const coreIds = getPipelineCoreIds(model, nextPipelineKey);
  const nextCoreId = coreIds.length ? resolveSelectedCoreId(coreId, coreIds, coreAllId) : null;
  return {
    pipelineEntries,
    pipelineKey: nextPipelineKey,
    coreIds,
    coreId: nextCoreId,
    changed:
      nextPipelineKey !== (pipelineKey || null) ||
      (nextCoreId || coreAllId) !== (coreId || coreAllId),
  };
}
