// Selected pipeline, generation and core, checked against the listed entities.
import {
  getPipelineCoreIds,
  getPipelineEntries,
  getPipelineGenerations,
} from "./entity-model.js";
import { findMostCentralPipelineKey } from "./inter-pipeline-topology.js";
import { resolveSelectedCoreId } from "./pipeline-utils.js";

// Keep the selected pipeline, generation and core if they are still listed, or select
// others. A null generation means all of them, and is the only choice if there are not
// several. The cores are those of the selected generation.
// `changed` tells whether the view shows something else than before. No core and all
// cores are the same view, and so are the only generation and all of them.
export function resolveSelection(
  model,
  topology,
  { pipelineKey, generationKey = null, coreId },
  coreAllId = "__all__"
) {
  const pipelineEntries = getPipelineEntries(model);
  const keys = pipelineEntries.map((entry) => entry.key);
  const nextPipelineKey = keys.includes(pipelineKey)
    ? pipelineKey
    : findMostCentralPipelineKey(topology, keys) || keys[0] || null;
  const generations = getPipelineGenerations(model, nextPipelineKey);
  const nextGenerationKey =
    generations.length > 1 && generations.some((generation) => generation.key === generationKey)
      ? generationKey
      : null;
  const onlyGenerationLeft = generations.length === 1 && generations[0].key === generationKey;
  const coreIds = getPipelineCoreIds(model, nextPipelineKey, nextGenerationKey);
  const nextCoreId = coreIds.length ? resolveSelectedCoreId(coreId, coreIds, coreAllId) : null;
  return {
    pipelineEntries,
    pipelineKey: nextPipelineKey,
    generations,
    generationKey: nextGenerationKey,
    coreIds,
    coreId: nextCoreId,
    changed:
      nextPipelineKey !== (pipelineKey || null) ||
      (nextGenerationKey !== (generationKey || null) && !onlyGenerationLeft) ||
      (nextCoreId || coreAllId) !== (coreId || coreAllId),
  };
}
