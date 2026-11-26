import { useEffect, useRef, useState, type ReactNode } from "react";
import "./styles/theme.css";
import "./App.css";
import { TopBar } from "./panels/TopBar.tsx";
import { TimelinePane } from "./panels/TimelinePane.tsx";
import { BottomLeft } from "./panels/BottomTabs.tsx";
import { toggleBottomTab } from "./panels/PanelTabs.tsx";
import { PassDetail } from "./panels/PassDetail.tsx";
import { Dialogs } from "./panels/Dialogs.tsx";
import { StatusBar } from "./panels/StatusBar.tsx";
import { Splitter } from "./panels/Splitter.tsx";
import { app } from "./state/app.ts";
import { clearSelection, closeDialog, openDialog } from "./state/actions.ts";
import { ClaudePanel } from "./panels/ClaudePanel.tsx";
import { agent, togglePanel } from "./state/agent.ts";
import { useSlice } from "./state/hooks.ts";

function isTyping(t: EventTarget | null): boolean {
  if (!(t instanceof HTMLElement)) return false;
  if (t.isContentEditable) return true;
  const tag = t.tagName;
  if (tag === "TEXTAREA" || tag === "SELECT") return true;
  if (tag === "INPUT") {
    const type = (t as HTMLInputElement).type;
    return type !== "checkbox" && type !== "radio" && type !== "button";
  }
  return false;
}

const SHORTCUTS: [string, string][] = [
  ["Ctrl+O", "Import a trace"],
  ["Ctrl+Shift+L", "Collect a trace"],
  ["M", "Metric lanes / columns"],
  ["/", "Filter passes / API calls"],
  ["T", "Switch Pass stats / API calls / Breakdown"],
  ["C", "Claude panel (explain, investigate, triage, insights)"],
  ["↑ ↓ PgUp PgDn Home End", "Move through passes / API calls (list focused)"],
  ["Enter / double-click row", "Zoom the timeline to the selected instance"],
  ["Esc", "Close dialog / clear selection (and the selected time range)"],
  ["Drag (timeline)", "Select a precise time range"],
  ["Shift-drag / Alt-drag", "Pan the timeline (also scrolls the rows)"],
  ["Wheel, WASD / arrows", "Zoom and pan the timeline"],
  ["Double-click a marker / action / frame", "Select its exact time range"],
  ["Double-click empty space, 0, Home", "Fit the timeline"],
  ["Shift-drag (sparkline)", "Select a frame range"],
  ["Click a metric lane", "Chart it in Selected range statistics"],
  ["?", "This help"],
];

function Help({ onClose }: { onClose: () => void }) {
  return (
    <div className="modal-backdrop" onMouseDown={onClose}>
      <div className="modal help" role="dialog" aria-label="Keyboard shortcuts">
        <div className="modal-title">Keyboard shortcuts</div>
        <table className="numbers">
          <tbody>
            {SHORTCUTS.map(([k, v]) => (
              <tr key={k}>
                <th>
                  <kbd>{k}</kbd>
                </th>
                <td className="left">{v}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}

/** Main area + the Claude dock. Re-renders only when the dock opens / closes (children are App's elements). */
function Workspace({ children }: { children: ReactNode }) {
  const ref = useRef<HTMLDivElement>(null);
  const open = useSlice(agent, (s) => s.panelOpen);
  return (
    <div className={`workspace${open ? " claude-open" : ""}`} ref={ref}>
      {children}
      {open ? (
        <>
          <Splitter container={ref} cssVar="--claude-w" axis="x" min={320} keep={480} storageKey="hodr-profiler.layout.claude" label="Resize Claude panel" />
          <ClaudePanel />
        </>
      ) : null}
    </div>
  );
}

export default function App() {
  const mainRef = useRef<HTMLDivElement>(null);
  const bottomRef = useRef<HTMLDivElement>(null);
  const [help, setHelp] = useState(false);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const k = e.key.toLowerCase();
      if (e.ctrlKey && !e.shiftKey && !e.altKey && k === "o") {
        e.preventDefault();
        openDialog("import");
        return;
      }
      if (e.ctrlKey && e.shiftKey && !e.altKey && k === "l") {
        e.preventDefault();
        openDialog("collect");
        return;
      }
      if (e.key === "Escape") {
        if (help) setHelp(false);
        else if (app.get().dialog) closeDialog();
        else if (isTyping(e.target)) (e.target as HTMLElement).blur();
        else clearSelection();
        return;
      }
      if (e.ctrlKey || e.altKey || e.metaKey || isTyping(e.target) || app.get().dialog) return;
      if (e.key === "/") {
        e.preventDefault();
        const f = document.getElementById(app.get().bottomTab === "api" ? "api-filter" : "pass-filter") as HTMLInputElement | null;
        f?.focus();
        f?.select();
      } else if (k === "t" && !e.shiftKey) {
        e.preventDefault();
        toggleBottomTab();
      } else if (e.key === "?") {
        e.preventDefault();
        setHelp((h) => !h);
      } else if (k === "m" && !e.shiftKey) {
        e.preventDefault();
        document.getElementById("metric-picker-btn")?.click();
      } else if (k === "c" && !e.shiftKey) {
        e.preventDefault();
        togglePanel();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [help]);

  return (
    <div className="app">
      <TopBar />
      <Workspace>
        <div className="main" ref={mainRef}>
          <TimelinePane />
          <Splitter container={mainRef} cssVar="--bottom-h" axis="y" min={120} keep={140} storageKey="hodr-profiler.layout.bottom" label="Resize timeline / tables" />
          <div className="bottom" ref={bottomRef}>
            <BottomLeft />
            <Splitter container={bottomRef} cssVar="--detail-w" axis="x" min={280} keep={360} storageKey="hodr-profiler.layout.detail" label="Resize table / detail" />
            <PassDetail />
          </div>
        </div>
      </Workspace>
      <StatusBar />
      <Dialogs />
      {help ? <Help onClose={() => setHelp(false)} /> : null}
    </div>
  );
}
