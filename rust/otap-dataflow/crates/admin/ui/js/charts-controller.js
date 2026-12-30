// Time-series helpers for channel/edge activity views.
// This module only transforms metric samples and does not read or mutate DOM.
// Callers inject scoping and lookup functions to keep behavior deterministic.

export function getSeriesWindow(points, startMs, endMs) {
  const list = Array.isArray(points) ? points : [];
  return list.filter(
    (point) => point && Number.isFinite(point.ts) && point.ts >= startMs && point.ts <= endMs
  );
}

export function getPointAtTime(points, ts) {
  if (!Array.isArray(points) || !points.length) return null;
  let chosen = null;
  for (const point of points) {
    if (!point || !Number.isFinite(point.ts)) continue;
    if (point.ts <= ts) {
      chosen = point;
    } else {
      break;
    }
  }
  return chosen || points[0] || null;
}

export function getChannelPoint({
  channelSeries,
  channelId,
  ts,
  endMs,
  windowMs,
  displayTimeMs,
  getSeriesWindowFn = getSeriesWindow,
  getPointAtTimeFn = getPointAtTime,
}) {
  if (!channelSeries || !channelId) return null;
  const series = channelSeries.get(channelId);
  if (!series || !Array.isArray(series.points) || !series.points.length) return null;
  const startMs = endMs - windowMs;
  const points = getSeriesWindowFn(series.points, startMs, endMs);
  if (!points.length) return null;
  const targetTs = Number.isFinite(ts) ? ts : displayTimeMs;
  return getPointAtTimeFn(points, targetTs) || points[points.length - 1];
}

// Add a point and drop those before `cutoff`. A series without values in a poll gets a
// point of nulls, which is a gap in its chart, and is removed once only gaps are left.
function appendPoint(seriesByKey, key, point, cutoff) {
  const points = [...(seriesByKey.get(key)?.points || []), point].filter(
    (item) => item.ts >= cutoff
  );
  const hasValue = points.some((item) =>
    Object.entries(item).some(([name, value]) => name !== "ts" && value != null)
  );
  if (hasValue) {
    seriesByKey.set(key, { points });
  } else {
    seriesByKey.delete(key);
  }
}

export function updateNodeSeries({
  metricSets,
  sampleSeconds,
  ts,
  dagScope = null,
  nodeSeries,
  maxWindowMs,
  shouldShowNodeRate,
  resolveScopedNodeId,
  normalizeAttributes,
  buildNodeMetricKey,
  perfStart = null,
  perfEnd = null,
}) {
  const perfMs = typeof perfStart === "function" ? perfStart() : null;
  try {
    if (!Number.isFinite(sampleSeconds) || sampleSeconds <= 0) return;
    if (!ts || typeof ts.getTime !== "function") return;
    const nowMs = ts.getTime();
    const cutoff = nowMs - maxWindowMs;
    const scopeByPipeline = dagScope?.scopeByPipeline === true;

    // Several instances of a pipeline can report the same node.
    const totalsByNode = new Map();
    (metricSets || []).forEach((set) => {
      const attrs = normalizeAttributes(set.attributes || {});
      const nodeId = resolveScopedNodeId(attrs, scopeByPipeline);
      if (!nodeId) return;
      if (!totalsByNode.has(nodeId)) totalsByNode.set(nodeId, new Map());
      const totals = totalsByNode.get(nodeId);
      (set.metrics || []).forEach((metric) => {
        if (!shouldShowNodeRate(metric)) return;
        if (!Number.isFinite(metric.value)) return;
        const metricKey = buildNodeMetricKey(set.name, metric);
        totals.set(metricKey, (totals.get(metricKey) || 0) + metric.value);
      });
    });

    totalsByNode.forEach((totals, nodeId) => {
      const entry = nodeSeries.get(nodeId) || { metrics: new Map() };
      totals.forEach((total, metricKey) => {
        appendPoint(entry.metrics, metricKey, { ts: nowMs, value: total / sampleSeconds }, cutoff);
      });
      nodeSeries.set(nodeId, entry);
    });
    nodeSeries.forEach((entry, nodeId) => {
      const totals = totalsByNode.get(nodeId);
      for (const metricKey of [...entry.metrics.keys()]) {
        if (totals?.has(metricKey)) continue;
        appendPoint(entry.metrics, metricKey, { ts: nowMs, value: null }, cutoff);
      }
      if (!entry.metrics.size) nodeSeries.delete(nodeId);
    });
  } finally {
    if (typeof perfEnd === "function") {
      perfEnd("updateNodeSeries", perfMs, { sets: metricSets?.length || 0 });
    }
  }
}

function normalizeDataPointAttributes(attrs) {
  const out = {};
  for (const [key, value] of Object.entries(attrs || {})) {
    if (value == null) continue;
    if (typeof value === "object") {
      const entry = Object.entries(value)[0];
      if (entry) out[key] = String(entry[1]);
    } else {
      out[key] = String(value);
    }
  }
  return out;
}

export function summarizeChannelSenderMetrics(metrics) {
  let send = 0;
  let sendErrorFull = 0;
  let sendErrorClosed = 0;
  for (const metric of metrics || []) {
    if (!metric || typeof metric.name !== "string") continue;
    const value = Number.isFinite(metric.value) ? metric.value : 0;
    const attrs = normalizeDataPointAttributes(metric.attributes);
    switch (metric.name) {
      case "messages":
        if (attrs.outcome === "success") send += value;
        break;
      case "failures":
        if (attrs["error.type"] === "full") sendErrorFull += value;
        if (attrs["error.type"] === "closed") sendErrorClosed += value;
        break;
      case "send.count":
        send += value;
        break;
      case "send.error_full":
        sendErrorFull += value;
        break;
      case "send.error_closed":
        sendErrorClosed += value;
        break;
      default:
        break;
    }
  }
  return { send, sendErrorFull, sendErrorClosed };
}

export function summarizeChannelReceiverMetrics(metrics) {
  let recv = 0;
  for (const metric of metrics || []) {
    if (!metric || typeof metric.name !== "string") continue;
    const value = Number.isFinite(metric.value) ? metric.value : 0;
    switch (metric.name) {
      case "messages":
        recv += value;
        break;
      case "recv.count":
        recv += value;
        break;
      default:
        break;
    }
  }
  return { recv };
}

export function updateChannelSeries({
  metricSets,
  sampleSeconds,
  ts,
  dagScope = null,
  channelSeries,
  maxWindowMs,
  resolveScopedChannelId,
  normalizeAttributes,
  perfStart = null,
  perfEnd = null,
}) {
  const perfMs = typeof perfStart === "function" ? perfStart() : null;
  try {
    if (!Number.isFinite(sampleSeconds) || sampleSeconds <= 0) return;
    if (!ts || typeof ts.getTime !== "function") return;
    const scopeByPipeline = dagScope?.scopeByPipeline === true;

    const perChannel = new Map();
    const ensureChannel = (id) => {
      if (!perChannel.has(id)) {
        perChannel.set(id, {
          send: 0,
          recv: 0,
          sendErrorFull: 0,
          sendErrorClosed: 0,
        });
      }
      return perChannel.get(id);
    };

    (metricSets || []).forEach((set) => {
      if (set.name !== "channel.sender" && set.name !== "channel.receiver") {
        return;
      }
      const attrs = normalizeAttributes(set.attributes || {});
      const channelId = resolveScopedChannelId(attrs, scopeByPipeline);
      if (!channelId) return;

      const channelEntry = ensureChannel(channelId);
      if (set.name === "channel.sender") {
        const sender = summarizeChannelSenderMetrics(set.metrics || []);
        channelEntry.send += sender.send;
        channelEntry.sendErrorFull += sender.sendErrorFull;
        channelEntry.sendErrorClosed += sender.sendErrorClosed;
      } else {
        const receiver = summarizeChannelReceiverMetrics(set.metrics || []);
        channelEntry.recv += receiver.recv;
      }
    });

    const nowMs = ts.getTime();
    const cutoff = nowMs - maxWindowMs;

    perChannel.forEach((counts, channelId) => {
      const sendRate = counts.send / sampleSeconds;
      const recvRate = counts.recv / sampleSeconds;
      const sendErrorFullRate = counts.sendErrorFull / sampleSeconds;
      const sendErrorClosedRate = counts.sendErrorClosed / sampleSeconds;
      appendPoint(
        channelSeries,
        channelId,
        { ts: nowMs, sendRate, recvRate, sendErrorFullRate, sendErrorClosedRate },
        cutoff
      );
    });
    for (const channelId of [...channelSeries.keys()]) {
      if (perChannel.has(channelId)) continue;
      appendPoint(
        channelSeries,
        channelId,
        {
          ts: nowMs,
          sendRate: null,
          recvRate: null,
          sendErrorFullRate: null,
          sendErrorClosedRate: null,
        },
        cutoff
      );
    }
  } finally {
    if (typeof perfEnd === "function") {
      perfEnd("updateChannelSeries", perfMs, { sets: metricSets?.length || 0 });
    }
  }
}

// Edges are sender x receiver pairs, so a channel shared by several nodes has several
// edges that repeat the rate of the same endpoint. Returns one edge per endpoint.
export function getNodeEndpointEdges(edges, nodeId) {
  const outgoing = new Map();
  const incoming = new Map();
  for (const edge of edges || []) {
    const key = `${edge.channelId}::${edge.port}`;
    if (edge.source === nodeId && !outgoing.has(key)) outgoing.set(key, edge);
    if (edge.target === nodeId && !incoming.has(edge.channelId)) {
      incoming.set(edge.channelId, edge);
    }
  }
  return { outgoing: [...outgoing.values()], incoming: [...incoming.values()] };
}

export function computeEdgeRates({
  edges,
  displayTimeMs,
  sampleSeconds,
  channelSeries,
  getWindowEndMs,
  getWindowMs,
  getDisplayTimeMs,
  calcRate,
  getSeriesWindowFn = getSeriesWindow,
  getPointAtTimeFn = getPointAtTime,
}) {
  const rates = new Map();
  const endMs = getWindowEndMs();
  const windowMs = getWindowMs();
  const fallbackDisplayTimeMs = getDisplayTimeMs();

  (edges || []).forEach((edge) => {
    const senderMetrics = summarizeChannelSenderMetrics(edge.data.sender?.metrics || []);
    const receiverMetrics = summarizeChannelReceiverMetrics(edge.data.receiver?.metrics || []);
    const channelId = edge.channelId || edge.data?.id || edge.id;
    const useChannelSeries = !(edge.data?.multiSender || edge.data?.multiReceiver);
    const point = useChannelSeries
      ? getChannelPoint({
          channelSeries,
          channelId,
          ts: displayTimeMs,
          endMs,
          windowMs,
          displayTimeMs: fallbackDisplayTimeMs,
          getSeriesWindowFn,
          getPointAtTimeFn,
        })
      : null;

    const fallbackSendRate = calcRate(senderMetrics.send, sampleSeconds) ?? 0;
    const fallbackRecvRate = calcRate(receiverMetrics.recv, sampleSeconds) ?? 0;
    const fallbackSendErrRate =
      calcRate(
        senderMetrics.sendErrorFull + senderMetrics.sendErrorClosed,
        sampleSeconds
      ) ?? 0;

    const sendRate = point ? (point.sendRate ?? 0) : fallbackSendRate;
    const recvRate = point ? (point.recvRate ?? 0) : fallbackRecvRate;
    const sendErrorRate =
      point == null
        ? fallbackSendErrRate
        : (point.sendErrorFullRate || 0) + (point.sendErrorClosedRate || 0);
    const recvErrorRate = 0;

    const errorRate = sendErrorRate + recvErrorRate;
    rates.set(edge.id, {
      sendRate,
      recvRate,
      sendErrorRate,
      recvErrorRate,
      errorRate,
      active: sendRate > 0 || recvRate > 0,
      errorActive: errorRate > 0,
    });
  });

  return rates;
}
