// Metric-set filtering and aggregation for selector-scoped views.
// Handles per-core collapse and metric aggregation semantics.
import {
  dataPointKey,
  getPipelineSelectionKeyFromAttrs,
  normalizeAttributes,
} from "./pipeline-utils.js";

const GENERATION_ATTR = "pipeline_instance.deployment_generation";
const CORE_ATTRS = ["core.id", "numa_node.id", "numa.node.id", "thread.id"];

// Filter and aggregate metric sets for selector-scoped views.
// When "all cores" is selected, aggregation removes per-core/thread dimensions
// so cards/charts represent pipeline-level values.
export function isDeltaCounterMetric(metric) {
  if (!metric) return false;
  if (String(metric.temporality || "").toLowerCase() === "delta") return true;
  if (metric.instrument === "delta_counter") return true;
  if (typeof metric.instrument === "string" && metric.instrument.includes("delta")) {
    return true;
  }
  const name = String(metric.name || "").toLowerCase();
  if (name.endsWith(".delta") || name.endsWith(".count")) return true;
  if (name.startsWith("signals.")) return true;
  return false;
}

function getAggregationMode(metric) {
  const instrument = String(metric.instrument || "").toLowerCase();
  const temporality = String(metric.temporality || "").toLowerCase();
  if (temporality === "delta" || temporality === "cumulative") return "sum";
  if (instrument.includes("counter") || instrument.includes("sum")) return "sum";
  if (instrument.includes("gauge")) return "avg";
  if (isDeltaCounterMetric(metric)) return "sum";
  return "avg";
}

// Percentiles in `details` cannot be merged and are left out.
function mergeDistributions(a, b) {
  if (!b?.count) return a;
  if (!a?.count) return b;
  return {
    min: Math.min(a.min, b.min),
    max: Math.max(a.max, b.max),
    sum: a.sum + b.sum,
    count: a.count + b.count,
  };
}

// Merge sets of the same entity across cores and across pipeline instances, which
// overlap during a rollout. Data points stay separate, because one set name can
// report several channel endpoints, topics or signals.
export function aggregateMetricSets(metricSets, { keepCore = false } = {}) {
  const groups = new Map();
  metricSets.forEach((set) => {
    const attrs = normalizeAttributes(set.attributes || {});
    const mergedAttrs = { ...attrs };
    if (!keepCore) {
      CORE_ATTRS.forEach((name) => delete mergedAttrs[name]);
    }
    const generation = mergedAttrs[GENERATION_ATTR];
    delete mergedAttrs[GENERATION_ATTR];
    const attrEntries = Object.entries(mergedAttrs).sort(([a], [b]) =>
      a.localeCompare(b)
    );
    const key = `${set.name}::${JSON.stringify(attrEntries)}`;
    let group = groups.get(key);
    if (!group) {
      group = {
        name: set.name,
        attributes: mergedAttrs,
        generations: new Set(),
        metrics: new Map(),
      };
      groups.set(key, group);
    }
    if (generation != null) group.generations.add(generation);
    (set.metrics || []).forEach((metric) => {
      const metricName = metric.name;
      if (!metricName) return;
      // The channel of a starting instance shows zero capacity until its first report.
      if (set.name === "channel" && metricName === "capacity" && metric.value === 0) return;
      const metricKey = `${metricName}::${dataPointKey(metric.attributes)}`;
      const existing = group.metrics.get(metricKey);
      if (typeof metric.value !== "number" || !Number.isFinite(metric.value)) {
        if (!existing) {
          group.metrics.set(metricKey, {
            metric: { ...metric },
            sum: 0,
            count: 0,
            mode: getAggregationMode(metric),
            hasNumeric: false,
          });
        } else {
          existing.metric.value = mergeDistributions(existing.metric.value, metric.value);
        }
        return;
      }
      const mode = getAggregationMode(metric);
      const entry =
        existing ||
        {
          metric: { ...metric },
          sum: 0,
          count: 0,
          mode,
          hasNumeric: false,
        };
      entry.sum += metric.value;
      entry.count += 1;
      entry.mode = mode;
      entry.hasNumeric = true;
      group.metrics.set(metricKey, entry);
    });
  });

  const aggregated = [];
  groups.forEach((group) => {
    const metrics = [];
    group.metrics.forEach((entry) => {
      if (!entry.hasNumeric) {
        metrics.push(entry.metric);
        return;
      }
      const value = entry.mode === "avg" ? entry.sum / (entry.count || 1) : entry.sum;
      metrics.push({ ...entry.metric, value });
    });
    const attributes = { ...group.attributes };
    if (group.generations.size) {
      attributes[GENERATION_ATTR] = Array.from(group.generations)
        .sort((a, b) => Number(a) - Number(b))
        .join(", ");
    }
    aggregated.push({
      name: group.name,
      attributes,
      metrics,
    });
  });
  return aggregated;
}

export function filterMetricSets(
  metricSets,
  { selectedPipelineKey = null, selectedCoreId = null, coreAllId = "__all__" } = {}
) {
  const filtered = metricSets.filter((set) => {
    const attrs = normalizeAttributes(set.attributes || {});
    const pipelineKey = getPipelineSelectionKeyFromAttrs(attrs);
    const coreId = attrs["core.id"];
    if (selectedPipelineKey && pipelineKey !== selectedPipelineKey) {
      return false;
    }
    if (selectedCoreId && selectedCoreId !== coreAllId && coreId !== selectedCoreId) {
      return false;
    }
    return true;
  });
  if (selectedCoreId === coreAllId) {
    return aggregateMetricSets(filtered);
  }
  return filtered;
}

export function getDagMetricSets(
  metricSets,
  dagScope,
  { selectedPipelineKey = null, selectedCoreId = null, coreAllId = "__all__" } = {}
) {
  if (dagScope.mode !== "connected" || !(dagScope.pipelineKeys instanceof Set)) {
    const filtered = filterMetricSets(metricSets, {
      selectedPipelineKey,
      selectedCoreId,
      coreAllId,
    });
    return selectedCoreId === coreAllId
      ? filtered
      : aggregateMetricSets(filtered, { keepCore: true });
  }

  const scoped = metricSets.filter((set) => {
    const attrs = normalizeAttributes(set.attributes || {});
    const pipelineKey = getPipelineSelectionKeyFromAttrs(attrs);
    return pipelineKey && dagScope.pipelineKeys.has(pipelineKey);
  });
  return aggregateMetricSets(scoped);
}
