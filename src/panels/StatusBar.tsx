// Bottom status line: hover / selection text, the stats range and view, then the trace's facts (Trace info) and
// warnings. Only <HoverText> subscribes to hover (high-frequency) state; the other parts re-render on their own slices.

import { selectionText } from "../state/selRange.ts";
import { NO_FRAME } from "../api/types.ts";
import { useApp } from "../state/hooks.ts";
import { formatDuration, formatUs } from "./format.ts";
import type { AppState } from "../state/app.ts";
import { TraceInfoButton, WarningsButton } from "./TraceInfo.tsx";

function describe(s: AppState["trace"], id: number | null): string | null {
  if (!s || id === null || id < 0 || id >= s.index.count) return null;
  const ix = s.index;
  const name = s.detail.actionNames[ix.nameIdx[id]] ?? "?";
  const pass = ix.passByKey.get(ix.pass[id])?.label ?? `pass ${ix.pass[id]}`;
  const f = ix.frame[id];
  return `${name} · ${pass} · ${f === NO_FRAME ? "no frame" : `frame ${f}`} · ${formatUs(ix.end[id] - ix.start[id])} µs @ ${formatDuration(ix.start[id])}`;
}

function HoverText() {
  const trace = useApp((s) => s.trace);
  const hover = useApp((s) => s.hoverActionId);
  const actionId = useApp((s) => s.selection.actionId);
  const hoverText = describe(trace, hover);
  const selText = describe(trace, actionId);
  return (
    <span className="ellip grow" title={hoverText ?? selText ?? ""}>
      {hoverText ? (
        hoverText
      ) : selText ? (
        <>selected: {selText}</>
      ) : (
        <span className="dim">Click an action or a row to select its pass · click a metric lane to chart it · drag to select a time range · shift/alt-drag to pan · ? for shortcuts</span>
      )}
    </span>
  );
}

function RangeText() {
  const frames = useApp((s) => s.trace?.detail.frames.length ?? null);
  const range = useApp((s) => s.frameRange);
  const timeRange = useApp((s) => s.timeRange);
  const view = useApp((s) => s.visibleRange);
  return (
    <>
      {frames !== null ? <span className="dim">selection: {selectionText({ timeRange, frameRange: range }, frames)}</span> : null}
      {frames !== null && view ? (
        <span className="dim">
          view {formatDuration(view.startNs)} – {formatDuration(view.endNs)}
        </span>
      ) : null}
    </>
  );
}

export function StatusBar() {
  return (
    <footer className="statusbar">
      <HoverText />
      <RangeText />
      <TraceInfoButton />
      <WarningsButton />
    </footer>
  );
}
