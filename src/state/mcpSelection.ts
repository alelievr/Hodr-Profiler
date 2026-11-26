// Push the UI selection to the agent's MCP server (set_mcp_selection → its get_selection tool), debounced, never
// blocking the UI: the call is fire-and-forget and failures (server off, older backend) are ignored.

import { api } from "../api/client.ts";
import type { McpSelection } from "../api/types.ts";
import { app } from "./app.ts";
import type { AppState, BottomTab } from "./app.ts";

export const MCP_SELECTION_DEBOUNCE_MS = 150;

const VIEW_NAMES: Record<BottomTab, string> = { stats: "Pass stats", api: "API calls", breakdown: "Breakdown" };

/** The selection payload for a state (null when no trace is open). */
export function selectionOf(s: AppState): McpSelection | null {
  const t = s.trace;
  if (!t || s.traceId === null) return null;
  // the stats panel's metric: a lane clicked in the timeline, else the imported metric
  const metric = s.detailLane
    ? { metricIndex: s.detailLane.lane.metricIndex, subIndex: s.detailLane.lane.subIndex }
    : s.detailMetricId
      ? t.index.metricById.get(s.detailMetricId)?.key ?? null
      : null;
  const v = s.visibleRange;
  const r = s.timeRange;
  return {
    traceId: t.id,
    // the selection: its time range (precise, or the selected frames' span) and the frames containing it
    frameStart: s.frameRange ? s.frameRange[0] : null,
    frameEnd: s.frameRange ? s.frameRange[1] : null,
    t0Ns: r ? r.startNs : null,
    t1Ns: r ? r.endNs : null,
    rangePrecise: r ? !r.wholeFrames : null,
    viewT0Ns: v ? Math.max(0, v.startNs) : null,
    viewT1Ns: v ? Math.min(t.detail.meta.durationNs, v.endNs) : null,
    actionId: s.selection.actionId,
    passKey: s.selection.passKey,
    rangeId: s.highlightRangeId,
    apiEvent: s.apiFocus ? s.apiFocus.index : null,
    metric: metric ? { ...metric } : null,
    view: VIEW_NAMES[s.bottomTab],
  };
}

let timer: ReturnType<typeof setTimeout> | undefined;
let lastSent = "";
export const mcpSelectionStats = { sent: 0, failed: 0 };

function flush(): void {
  timer = undefined;
  const sel = selectionOf(app.get());
  const key = JSON.stringify(sel);
  if (key === lastSent) return;
  lastSent = key;
  mcpSelectionStats.sent++;
  api.setMcpSelection(sel).catch(() => {
    mcpSelectionStats.failed++;
  });
}

/** Push the current selection now (before an agent run reads it); resolves when the backend has it. */
export async function pushMcpSelectionNow(): Promise<void> {
  clearTimeout(timer);
  timer = undefined;
  const sel = selectionOf(app.get());
  const key = JSON.stringify(sel);
  if (key === lastSent) return;
  lastSent = key;
  mcpSelectionStats.sent++;
  try {
    await api.setMcpSelection(sel);
  } catch {
    mcpSelectionStats.failed++;
  }
}

let inited = false;
export function initMcpSelection(): void {
  if (inited) return;
  inited = true;
  let prev = app.get();
  app.subscribe(() => {
    const s = app.get();
    if (
      s.trace !== prev.trace ||
      s.selection !== prev.selection ||
      s.frameRange !== prev.frameRange ||
      s.timeRange !== prev.timeRange ||
      s.visibleRange !== prev.visibleRange ||
      s.highlightRangeId !== prev.highlightRangeId ||
      s.apiFocus !== prev.apiFocus ||
      s.detailMetricId !== prev.detailMetricId ||
      s.detailLane !== prev.detailLane ||
      s.bottomTab !== prev.bottomTab
    ) {
      clearTimeout(timer);
      timer = setTimeout(flush, MCP_SELECTION_DEBOUNCE_MS);
    }
    prev = s;
  });
}
