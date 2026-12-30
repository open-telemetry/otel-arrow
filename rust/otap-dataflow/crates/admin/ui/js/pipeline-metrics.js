// Pipeline-level metrics summarization for the pipeline cards.

// `instances` are the selected instances and `metricSets` their sets, which can be missing
// but must not be aggregated: that averages gauges, so their sum over instances is lost.
// The average CPU utilization is over the `cpuUtilCount` instances that report it.
export function extractPipelineSummary(instances, metricSets) {
  const pipelineSets = metricSets.filter((ms) => ms.name === "pipeline");
  const summary = {
    instanceCount: instances.length,
    setCount: pipelineSets.length,
    cpuUtilSum: 0,
    cpuUtilCount: 0,
    memoryUsageBytes: 0,
    uptimeSeconds: null,
    deltas: {},
    counters: {},
  };

  pipelineSets.forEach((set) => {
    (set.metrics || []).forEach((metric) => {
      if (typeof metric.value !== "number" || !Number.isFinite(metric.value)) {
        return;
      }

      if (metric.name === "cpu.utilization") {
        summary.cpuUtilSum += metric.value;
        summary.cpuUtilCount += 1;
        return;
      }
      if (metric.name === "memory.usage") {
        summary.memoryUsageBytes += metric.value;
        return;
      }
      if (metric.name === "uptime") {
        summary.uptimeSeconds =
          summary.uptimeSeconds == null
            ? metric.value
            : Math.max(summary.uptimeSeconds, metric.value);
        return;
      }

      const isDeltaCounter =
        metric.instrument === "delta_counter" ||
        (typeof metric.instrument === "string" && metric.instrument.includes("delta")) ||
        (typeof metric.name === "string" && metric.name.endsWith(".delta")) ||
        metric.name === "cpu.time";

      if (isDeltaCounter) {
        summary.deltas[metric.name] = (summary.deltas[metric.name] || 0) + metric.value;
        return;
      }

      if (
        metric.name === "context.switches.voluntary" ||
        metric.name === "context.switches.involuntary" ||
        metric.name === "page.faults.minor" ||
        metric.name === "page.faults.major"
      ) {
        summary.counters[metric.name] =
          (summary.counters[metric.name] || 0) + metric.value;
      }
    });
  });

  return summary;
}
