// Polling loop primitives for metrics, health probes, and runtime status.
// Enforces single in-flight requests per endpoint family and callback-driven
// state updates.
import { hasUnknownEntities, parseEntities } from "./entity-model.js";
import { fetchMetricsFromCandidates } from "./metrics-api.js";
import { dataPointKey } from "./pipeline-utils.js";

const ENTITIES_URL = "/api/v1/entities";
const DELTA_STATE_RETENTION_MS = 30 * 60 * 1000;
const CHANNEL_SENDER_DELTA_METRICS = new Set([
  "messages",
  "failures",
  "send.count",
  "send.error_full",
  "send.error_closed",
]);
const CHANNEL_RECEIVER_DELTA_METRICS = new Set([
  "messages",
  "recv.count",
  "recv.error_empty",
  "recv.error_closed",
]);

// Cumulative counters shown as rates. Deltas are taken per series, before sets are
// added up.
const RATE_METRICS_BY_SET = {
  pipeline: new Set([
    "context.switches.voluntary",
    "context.switches.involuntary",
    "page.faults.minor",
    "page.faults.major",
  ]),
  "tokio.runtime": new Set([
    "worker.busy.time",
    "worker.park.count",
    "worker.park.unpark.count",
  ]),
};

function nowMs() {
  return typeof performance !== "undefined" && typeof performance.now === "function"
    ? performance.now()
    : Date.now();
}

function buildMetricSeriesKey(set, metric) {
  return `${set.entity_uid}::${set.name}::${metric.name}::${dataPointKey(metric.attributes)}`;
}

function shouldDeriveClientDelta(setName, metricName, metric) {
  if (!metric || !Number.isFinite(metric.value)) return false;
  const name = String(metricName || "");
  const instrument = String(metric.instrument || "").toLowerCase();
  const temporality = String(metric.temporality || "").toLowerCase();
  if (temporality === "delta") return true;
  if (instrument === "delta_counter" || instrument.includes("delta_counter")) return true;
  if (name === "cpu.time" || name.endsWith(".delta")) return true;
  if (RATE_METRICS_BY_SET[setName]?.has(name)) return true;
  if (setName === "channel.sender" && CHANNEL_SENDER_DELTA_METRICS.has(name)) return true;
  if (setName === "channel.receiver" && CHANNEL_RECEIVER_DELTA_METRICS.has(name)) return true;
  return false;
}

function pruneDeltaState(state, nowTsMs) {
  const prevBySeries = state.clientDeltaPrevBySeries;
  if (!(prevBySeries instanceof Map)) return;
  const cutoff = nowTsMs - DELTA_STATE_RETENTION_MS;
  for (const [key, prev] of prevBySeries) {
    if (!prev || !Number.isFinite(prev.tsMs) || prev.tsMs < cutoff) {
      prevBySeries.delete(key);
    }
  }
}

export function deriveClientDeltas(metricSets, state, nowTsMs) {
  if (!(state.clientDeltaPrevBySeries instanceof Map)) {
    state.clientDeltaPrevBySeries = new Map();
  }

  const prevBySeries = state.clientDeltaPrevBySeries;

  // An entity can have several metric sets of one name. If they report the same series,
  // it is the sum of its reports.
  const totals = new Map();
  const seriesKeys = new Map();
  for (const set of metricSets || []) {
    const setName = String(set?.name || "");
    for (const metric of set?.metrics || []) {
      if (!metric?.name || !shouldDeriveClientDelta(setName, metric.name, metric)) continue;
      const key = buildMetricSeriesKey(set, metric);
      seriesKeys.set(metric, key);
      totals.set(key, (totals.get(key) || 0) + metric.value);
    }
  }

  const deltas = new Map();
  for (const [key, value] of totals) {
    const rawDelta = value - prevBySeries.get(key)?.value;
    // The sum drops when a counter restarts or one of the reporting sets ends.
    deltas.set(key, rawDelta > 0 ? rawDelta : 0);
    prevBySeries.set(key, { value, tsMs: nowTsMs });
  }

  const transformed = (metricSets || []).map((set) => ({
    ...set,
    metrics: (set?.metrics || []).map((metric) => {
      const key = seriesKeys.get(metric);
      if (key === undefined) return metric;
      // The first report carries the delta of the whole series.
      const value = deltas.get(key) || 0;
      deltas.delete(key);
      return { ...metric, value };
    }),
  }));

  pruneDeltaState(state, nowTsMs);
  return transformed;
}

export function scheduleNextTimer(timerId, delayMs, callback) {
  if (timerId != null) {
    window.clearTimeout(timerId);
  }
  return window.setTimeout(() => {
    void callback();
  }, delayMs);
}

export function parseSnapshotTimestamp(value) {
  if (value == null) return null;
  const ts = new Date(value);
  if (!Number.isFinite(ts.getTime())) {
    return null;
  }
  return ts;
}

async function fetchMetricsSnapshot(state, metricsUrlCandidates, signal) {
  const { data, resolvedUrl } = await fetchMetricsFromCandidates(
    metricsUrlCandidates,
    state.resolvedMetricsUrl,
    { signal }
  );
  state.resolvedMetricsUrl = resolvedUrl;
  return data;
}

async function fetchEntityModel(signal) {
  try {
    const response = await fetch(ENTITIES_URL, { cache: "no-store", signal });
    if (!response.ok) {
      throw new Error(`HTTP ${response.status} ${response.statusText}`);
    }
    return parseEntities(await response.text());
  } catch (err) {
    throw new Error(`${ENTITIES_URL}: ${err?.message || String(err)}`);
  }
}

// One poll reads the entities and the metrics. Either failing fails the poll. A metrics
// snapshot with an unusable timestamp is ignored, but the entities still apply.
export async function runMetricsPoll({
  state,
  metricsUrlCandidates,
  getLastSampleTs,
  onConnected,
  onDisconnected,
  onHideError,
  onShowError,
  onSampleAccepted,
  onSampleIgnored,
  scheduleNext,
}) {
  if (state.fetchInFlight) return;
  state.fetchInFlight = true;
  const requestId = ++state.latestFetchRequestId;
  const controller = new AbortController();
  state.activeFetchController = controller;
  try {
    const [data, firstModel] = await Promise.all([
      fetchMetricsSnapshot(state, metricsUrlCandidates, controller.signal),
      fetchEntityModel(controller.signal),
    ]);
    // The metrics can be newer than the entities.
    const entityModel = hasUnknownEntities(firstModel, data.metric_sets)
      ? await fetchEntityModel(controller.signal)
      : firstModel;
    if (requestId < state.latestAppliedFetchRequestId) {
      return;
    }
    state.latestAppliedFetchRequestId = requestId;
    onConnected();
    onHideError();

    const ts = parseSnapshotTimestamp(data.timestamp);
    if (!ts) {
      onShowError("Received metrics snapshot with invalid timestamp; sample ignored.");
      onSampleIgnored({ entityModel });
      return;
    }

    const tsMs = ts.getTime();
    const prevTs = getLastSampleTs();
    const prevTsMs = prevTs ? prevTs.getTime() : null;
    if (prevTsMs != null && tsMs <= prevTsMs) {
      onSampleIgnored({ entityModel });
      return;
    }

    const sampleSeconds = prevTsMs == null ? null : (tsMs - prevTsMs) / 1000;
    const metricSets = deriveClientDeltas(data.metric_sets || [], state, tsMs);
    onSampleAccepted({
      ts,
      sampleSeconds,
      entityModel,
      metricSets,
    });
  } catch (error) {
    if (error?.name === "AbortError") {
      return;
    }
    // The other request can still be running.
    controller.abort();
    onDisconnected();
    onShowError(error?.message || "Failed to load metrics.");
  } finally {
    if (state.activeFetchController === controller) {
      state.activeFetchController = null;
    }
    state.fetchInFlight = false;
    scheduleNext();
  }
}

export async function probeHealthEndpoint(path, timeoutMs) {
  const controller = new AbortController();
  const started = nowMs();
  const timeoutId = window.setTimeout(() => {
    controller.abort();
  }, timeoutMs);
  try {
    const response = await fetch(path, {
      method: "GET",
      cache: "no-store",
      signal: controller.signal,
    });
    const ended = nowMs();
    return {
      state: response.ok ? "up" : "down",
      status: response.status,
      latencyMs: ended - started,
    };
  } catch (error) {
    const ended = nowMs();
    return {
      state: "unknown",
      latencyMs: ended - started,
      error:
        error?.name === "AbortError"
          ? `timeout>${timeoutMs}ms`
          : error?.message || "request failed",
    };
  } finally {
    window.clearTimeout(timeoutId);
  }
}

export async function runHealthPoll({
  state,
  healthRequestTimeoutMs,
  onProbeResult,
  scheduleNext,
}) {
  if (state.healthFetchInFlight) return;
  state.healthFetchInFlight = true;
  const checkedAt = Date.now();
  try {
    const [livezProbe, readyzProbe] = await Promise.all([
      probeHealthEndpoint("/api/v1/livez", healthRequestTimeoutMs),
      probeHealthEndpoint("/api/v1/readyz", healthRequestTimeoutMs),
    ]);
    livezProbe.checkedAt = checkedAt;
    readyzProbe.checkedAt = checkedAt;
    onProbeResult(livezProbe, readyzProbe);
  } finally {
    state.healthFetchInFlight = false;
    scheduleNext();
  }
}

export async function runStatusPoll({
  state,
  statusRequestTimeoutMs,
  buildStatusSnapshot,
  onSnapshotReady,
  onProbeUpdate,
  onRefreshDecorations,
  isOverlayOpen,
  renderOverlay,
  scheduleNext,
}) {
  if (state.statusFetchInFlight) return;
  state.statusFetchInFlight = true;
  const checkedAt = Date.now();
  const controller = new AbortController();
  const started = nowMs();
  const timeoutId = window.setTimeout(() => {
    controller.abort();
  }, statusRequestTimeoutMs);

  try {
    const response = await fetch("/api/v1/status", {
      method: "GET",
      cache: "no-store",
      signal: controller.signal,
    });
    const ended = nowMs();
    const probe = {
      status: response.status,
      latencyMs: ended - started,
      checkedAt,
    };

    if (!response.ok) {
      state.statusLastProbe = {
        ...probe,
        error: `status endpoint returned HTTP ${response.status}`,
      };
      onProbeUpdate(state.statusLastProbe);
      onRefreshDecorations();
      if (isOverlayOpen()) {
        renderOverlay();
      }
      return;
    }

    const payload = await response.json();
    const snapshot = buildStatusSnapshot(payload);
    state.statusLastCheckedAtMs = checkedAt;
    state.statusLastProbe = probe;
    onSnapshotReady(snapshot);
    onProbeUpdate(probe);
    onRefreshDecorations();
    if (isOverlayOpen()) {
      renderOverlay();
    }
  } catch (error) {
    const ended = nowMs();
    state.statusLastProbe = {
      latencyMs: ended - started,
      checkedAt,
      error:
        error?.name === "AbortError"
          ? `timeout>${statusRequestTimeoutMs}ms`
          : error?.message || "status request failed",
    };
    onProbeUpdate(state.statusLastProbe);
    onRefreshDecorations();
    if (isOverlayOpen()) {
      renderOverlay();
    }
  } finally {
    window.clearTimeout(timeoutId);
    state.statusFetchInFlight = false;
    scheduleNext();
  }
}
