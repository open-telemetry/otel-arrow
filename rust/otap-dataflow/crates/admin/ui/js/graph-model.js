// Node and channel ids of the graph, optionally scoped by pipeline.
import { getPipelineSelectionKeyFromAttrs } from "./pipeline-utils.js";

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
