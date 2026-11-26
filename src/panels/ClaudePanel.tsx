// Claude panel (right dock, toggled with C): CLI / login status, settings, quick actions on the current selection,
// a chat box, the streamed transcript of runs on the open trace and the trace's insights. Subscribes only to the
// agent store (state/agent.ts) plus the few app-state slices the quick actions need: agent events re-render the
// transcript items they touch, nothing else.

import { memo, useEffect, useLayoutEffect, useRef, useState, type KeyboardEvent } from "react";
import "./claude.css";
import type { Insight } from "../api/types.ts";
import { useApp, useSlice } from "../state/hooks.ts";
import type { AgentState, Conversation, TranscriptItem } from "../state/agent.ts";
import {
  agent,
  agentPerf,
  canRun,
  cancelRun,
  clearConversation,
  describeRecord,
  describeRun,
  openPastRun,
  insightSpans,
  login,
  passLabelOf,
  refreshStatus,
  runContext,
  saveSettings,
  setInsightFilter,
  setPanelOpen,
  setSettingsOpen,
  setTab,
  sortedInsights,
  startRun,
} from "../state/agent.ts";
import { filterInsights, severityColor, severityCounts, toolDisplayName, toolSummary, type InsightFilter } from "../state/insights.ts";
import { Markdown } from "./Markdown.tsx";
import { InsightCard } from "./InsightCard.tsx";

const useAgent = <T,>(sel: (s: AgentState) => T): T => useSlice(agent, sel);

const EMPTY_ITEMS: TranscriptItem[] = [];
/** Transcript items rendered at most (older ones behind "Show earlier"); each item is also content-visibility: auto. */
export const TRANSCRIPT_WINDOW = 300;

function useConv(): Conversation | null {
  const traceId = useApp((s) => s.traceId);
  return useAgent((s) => (traceId !== null ? (s.convs[traceId] ?? null) : null));
}

const busyOf = (c: Conversation | null) => !!c && (c.activeRunId !== null || c.starting);

// ------------------------------------------------------------------------------------------------ header

const INSTALL_HELP = "Install Claude Code (https://claude.com/claude-code), then log in. If it is installed somewhere unusual, set its path in Settings.";

function StatusLine() {
  const st = useAgent((s) => s.status);
  const loading = useAgent((s) => s.statusLoading);
  const err = useAgent((s) => s.statusError);
  const polling = useAgent((s) => s.loginPolling);
  if (!st) {
    return (
      <div className="cl-status">
        {loading ? (
          <span className="chip dim-chip">
            <span className="spinner small" /> checking Claude Code…
          </span>
        ) : err ? (
          <span className="chip warn ellip-chip" title={err}>
            status failed: {err}
          </span>
        ) : (
          <span className="chip dim-chip">status unknown</span>
        )}
      </div>
    );
  }
  if (!st.cliFound) {
    return (
      <div className="cl-status">
        <span className="chip warn">Claude Code not found</span>
        <button type="button" className="btn tiny" onClick={() => setSettingsOpen(true)}>
          Set path…
        </button>
        <div className="cl-help">{st.error ? `${st.error} ` : ""}{INSTALL_HELP}</div>
      </div>
    );
  }
  const waiting = polling || st.loginInProgress;
  return (
    <div className="cl-status">
      {st.loggedIn ? (
        <span className="chip good" title={`${st.cliPath ?? ""}\n${st.authMethod ?? ""}`}>
          Claude Code {st.version?.split(" ")[0] ?? ""}
          {st.email ? <span className="dim"> · {st.email}</span> : null}
        </span>
      ) : (
        <>
          <span className="chip warn">not logged in</span>
          <button type="button" className="btn tiny primary" disabled={waiting} onClick={() => void login()} title="Opens `claude auth login` in a console window (it opens your browser)">
            {waiting ? "Waiting for login…" : "Log in"}
          </button>
        </>
      )}
      {loading ? <span className="spinner small" /> : null}
    </div>
  );
}

function RunSettingsLine() {
  const settings = useAgent((s) => s.settings);
  const conv = useConv();
  const lastModel = (() => {
    const items = conv?.items ?? EMPTY_ITEMS;
    for (let i = items.length - 1; i >= 0; i--) {
      const it = items[i];
      if (it.kind === "user" && it.model) return it.model;
    }
    return null;
  })();
  const model = settings?.agentModel || lastModel || "CLI default";
  const budget = settings?.agentMaxBudgetUsd;
  return (
    <div className="cl-run-settings dim" title="Change in Settings (gear)">
      <span>
        model <b>{model}</b>
      </span>
      <span>
        budget <b>{budget !== undefined ? `$${budget.toFixed(2)}` : "–"}</b>/run
      </span>
      {settings?.sourceRepo ? (
        <span title={settings.sourceRepo}>
          read-only · <span className="mono">{settings.sourceRepo.replace(/\\/g, "/").split("/").pop()}</span>
        </span>
      ) : (
        <button type="button" className="btn tiny ghost cl-no-repo" onClick={() => setSettingsOpen(true)} title="Without a source repository Claude works from the trace alone">
          no source repository · set one
        </button>
      )}
    </div>
  );
}

function SettingsPane() {
  const open = useAgent((s) => s.settingsOpen);
  const settings = useAgent((s) => s.settings);
  const err = useAgent((s) => s.settingsError);
  const [draft, setDraft] = useState({ sourceRepo: "", includeDirs: "", agentModel: "", budget: "1", autoTriage: false, claudePath: "" });
  const [saved, setSaved] = useState(false);
  useEffect(() => {
    if (!settings) return;
    setDraft({
      sourceRepo: settings.sourceRepo ?? "",
      includeDirs: (settings.shaderIncludeDirs ?? []).join("; "),
      agentModel: settings.agentModel ?? "",
      budget: String(settings.agentMaxBudgetUsd ?? 1),
      autoTriage: !!settings.autoTriage,
      claudePath: settings.claudePath ?? "",
    });
  }, [settings]);
  if (!open) return null;
  const budget = Number(draft.budget);
  const budgetOk = Number.isFinite(budget) && budget > 0 && budget <= 100;
  const save = async () => {
    const ok = await saveSettings({
      sourceRepo: draft.sourceRepo.trim(),
      shaderIncludeDirs: draft.includeDirs
        .split(/[;\n]/)
        .map((d) => d.trim())
        .filter((d) => d !== ""),
      agentModel: draft.agentModel.trim() || null,
      agentMaxBudgetUsd: budget,
      autoTriage: draft.autoTriage,
      claudePath: draft.claudePath.trim() || null,
    });
    if (ok) {
      setSaved(true);
      setTimeout(() => setSaved(false), 1500);
      void refreshStatus();
    }
  };
  return (
    <form
      className="cl-settings"
      onSubmit={(e) => {
        e.preventDefault();
        if (budgetOk) void save();
      }}
    >
      <label>
        <span>Source repository (read-only)</span>
        <input
          className="text-input mono"
          placeholder="not set: Claude works from the trace alone"
          value={draft.sourceRepo}
          onChange={(e) => setDraft({ ...draft, sourceRepo: e.target.value })}
          spellCheck={false}
        />
      </label>
      <div className="cl-hint dim">The profiled application's source folder. Claude reads it (never writes) and maps passes and shaders to it.</div>
      <label>
        <span>Shader include folders</span>
        <input
          className="text-input mono"
          placeholder="none (relative to the repository, separated by ;)"
          value={draft.includeDirs}
          onChange={(e) => setDraft({ ...draft, includeDirs: e.target.value })}
          spellCheck={false}
          disabled={!draft.sourceRepo.trim()}
        />
      </label>
      <label>
        <span>Model</span>
        <input className="text-input" list="cl-models" placeholder="CLI default" value={draft.agentModel} onChange={(e) => setDraft({ ...draft, agentModel: e.target.value })} />
        <datalist id="cl-models">
          <option value="sonnet" />
          <option value="opus" />
          <option value="haiku" />
        </datalist>
      </label>
      <label>
        <span>Budget per run (USD)</span>
        <input className={`text-input num${budgetOk ? "" : " bad"}`} type="number" min={0.05} max={100} step={0.25} value={draft.budget} onChange={(e) => setDraft({ ...draft, budget: e.target.value })} />
      </label>
      <label className="cl-check">
        <input type="checkbox" checked={draft.autoTriage} onChange={(e) => setDraft({ ...draft, autoTriage: e.target.checked })} />
        <span>Auto-triage after each analysis (runs Claude on the frames; costs a run)</span>
      </label>
      <label>
        <span>claude executable</span>
        <input className="text-input mono" placeholder="auto (PATH, then ~/.local/bin)" value={draft.claudePath} onChange={(e) => setDraft({ ...draft, claudePath: e.target.value })} spellCheck={false} />
      </label>
      {err ? <div className="cl-err">{err}</div> : null}
      <div className="row">
        <button type="submit" className="btn tiny primary" disabled={!budgetOk || !settings}>
          Save
        </button>
        <button type="button" className="btn tiny ghost" onClick={() => setSettingsOpen(false)}>
          Close
        </button>
        {saved ? <span className="dim">saved</span> : null}
      </div>
    </form>
  );
}

function Header() {
  const settingsOpen = useAgent((s) => s.settingsOpen);
  return (
    <header className="cl-header">
      <div className="cl-title-row">
        <span className="cl-title">Claude</span>
        <StatusLine />
        <span className="spacer" />
        <button type="button" className="btn tiny ghost" title="Re-check the CLI and login" onClick={() => void refreshStatus()}>
          ⟳
        </button>
        <button type="button" className={`btn tiny ghost${settingsOpen ? " on" : ""}`} title="Agent settings" aria-pressed={settingsOpen} onClick={() => setSettingsOpen(!settingsOpen)}>
          ⚙
        </button>
        <button type="button" className="btn tiny ghost" title="Close (C)" onClick={() => setPanelOpen(false)}>
          ×
        </button>
      </div>
      <RunSettingsLine />
      <SettingsPane />
    </header>
  );
}

// ------------------------------------------------------------------------------------------------ transcript

const ERROR_TEXT: Record<string, string> = {
  auth: "Claude Code is not logged in (or the login expired).",
  cli_not_found: "Claude Code CLI not found.",
  budget: "The run reached its budget.",
  cancelled: "Stopped.",
  spawn: "Could not start Claude Code (repo folder or run files missing).",
  start: "The run could not start.",
};

function ErrorItem({ it }: { it: Extract<TranscriptItem, { kind: "error" }> }) {
  const budget = useAgent((s) => s.settings?.agentMaxBudgetUsd);
  if (it.errorKind === "cancelled") return <div className="tr-note dim">Stopped{it.costUsd ? ` · $${it.costUsd.toFixed(2)}` : ""}.</div>;
  return (
    <div className="tr-error" role="alert">
      <div className="tr-error-head">{ERROR_TEXT[it.errorKind] ?? "The run failed."}</div>
      {it.text && it.text !== ERROR_TEXT[it.errorKind] ? <pre className="tr-error-msg">{it.text}</pre> : null}
      <div className="row">
        {it.errorKind === "auth" ? (
          <button type="button" className="btn tiny primary" onClick={() => void login()}>
            Log in
          </button>
        ) : null}
        {it.errorKind === "budget" ? (
          <>
            <span className="dim">Budget: ${budget?.toFixed(2) ?? "?"} per run.</span>
            <button type="button" className="btn tiny" onClick={() => setSettingsOpen(true)}>
              Raise budget…
            </button>
          </>
        ) : null}
        {it.errorKind === "cli_not_found" ? (
          <>
            <span className="dim">{INSTALL_HELP}</span>
            <button type="button" className="btn tiny" onClick={() => setSettingsOpen(true)}>
              Settings…
            </button>
          </>
        ) : null}
      </div>
    </div>
  );
}

function ToolItem({ it }: { it: Extract<TranscriptItem, { kind: "tool" }> }) {
  const [open, setOpen] = useState(false);
  const trace = useApp((s) => s.trace);
  const name = toolDisplayName(it.name);
  const summary = toolSummary(name, it.input, (k) => (trace ? passLabelOf(trace, k) : null));
  const state = it.result === null ? "running" : it.isError ? "error" : "ok";
  const builtin = name === "Read" || name === "Grep" || name === "Glob";
  return (
    <div className={`tr-tool ${state}`}>
      <button type="button" className="tr-tool-row" onClick={() => setOpen((o) => !o)} aria-expanded={open} title={it.result === null ? "Waiting for the result" : "Show the result preview"}>
        <span className="tr-tool-ico">{state === "running" ? <span className="spinner small" /> : state === "error" ? "✗" : "✓"}</span>
        <span className={`tr-tool-name${builtin ? " code" : ""}`}>{name}</span>
        <span className="tr-tool-sum ellip">{summary}</span>
        {name === "report_insight" && it.isError ? <span className="badge warn">rejected</span> : null}
      </button>
      {open ? (
        <div className="tr-tool-body">
          {it.input ? <pre className="tr-pre dim">{JSON.stringify(it.input, null, 1)}</pre> : null}
          {it.result !== null ? <pre className={`tr-pre${it.isError ? " err" : ""}`}>{it.result || "(empty)"}</pre> : <div className="dim">running…</div>}
        </div>
      ) : null}
    </div>
  );
}

function InsightItem({ it }: { it: Extract<TranscriptItem, { kind: "insight" }> }) {
  const ins = useAgent((s) => s.insightsById.get(it.insightId) ?? null);
  if (!ins) return <div className="tr-note dim">Insight #{it.insightId}: {it.title} (not in the list any more)</div>;
  return <InsightCard insight={ins} compact />;
}

const fmtSecs = (ms: number | null) => (ms === null ? "" : ms >= 60_000 ? `${Math.floor(ms / 60_000)} min ${Math.round((ms % 60_000) / 1000)} s` : `${(ms / 1000).toFixed(1)} s`);

const MODE_TAG: Record<string, string> = { why_slow: "investigate", triage_frame: "triage", explain_selection: "explain", chat: "chat" };

const Item = memo(function Item({ it }: { it: TranscriptItem }) {
  agentPerf.itemRenders++;
  switch (it.kind) {
    case "user":
      return (
        <div className="tr-user">
          <div className="tr-user-head">
            <span className="badge">{MODE_TAG[it.mode] ?? it.mode}</span>
            {it.context ? <span className="dim">{it.context}</span> : null}
            <span className="spacer" />
            {it.model ? <span className="dim small">{it.model}</span> : null}
          </div>
          <div className="tr-user-text">{it.text}</div>
        </div>
      );
    case "text":
      return (
        <div className="tr-text">
          <Markdown text={it.text} />
        </div>
      );
    case "thinking":
      return (
        <details className="tr-thinking">
          <summary>Thinking</summary>
          <div className="tr-thinking-body">{it.text}</div>
        </details>
      );
    case "tool":
      return <ToolItem it={it} />;
    case "insight":
      return <InsightItem it={it} />;
    case "done":
      return (
        <div className="tr-done">
          Done{it.costUsd !== null ? ` · $${it.costUsd.toFixed(2)}` : ""}
          {it.durationMs !== null ? ` · ${fmtSecs(it.durationMs)}` : ""}
          {it.numTurns !== null ? ` · ${it.numTurns} turns` : ""}
        </div>
      );
    case "error":
      return <ErrorItem it={it} />;
    default:
      return null;
  }
});

function RunningLine({ conv }: { conv: Conversation }) {
  const [t0] = useState(() => Date.now());
  const [now, setNow] = useState(t0);
  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, []);
  const tools = conv.items.filter((x) => x.kind === "tool" && x.runId === conv.activeRunId).length;
  return (
    <div className="tr-running">
      <span className="spinner small" />
      <span>{conv.starting ? "Starting Claude Code…" : `Working · ${tools} tool call${tools === 1 ? "" : "s"} · ${Math.round((now - t0) / 1000)} s`}</span>
      <span className="spacer" />
      {conv.activeRunId ? (
        <button type="button" className="btn tiny danger" onClick={() => void cancelRun(conv.traceId)}>
          Stop
        </button>
      ) : null}
    </div>
  );
}

const STATUS_TEXT: Record<string, string> = { done: "done", error: "failed", cancelled: "stopped", interrupted: "interrupted", running: "running" };

function when(ms: number): string {
  const d = new Date(ms);
  const today = new Date();
  const hm = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  return d.toDateString() === today.toDateString() ? hm : `${d.toLocaleDateString([], { month: "short", day: "numeric" })} ${hm}`;
}

/** Stored runs of the open trace (collapsed); "Open" restores a run's conversation (its session chain) for follow-ups. */
function PastRuns({ conv }: { conv: Conversation | null }) {
  const runs = useAgent((s) => s.runs);
  const runsTrace = useAgent((s) => s.runsTraceId);
  const opening = useAgent((s) => s.openingRunId);
  const err = useAgent((s) => s.runsError);
  const trace = useApp((s) => s.trace);
  const busy = busyOf(conv);
  if (!trace || runsTrace !== trace.id || (runs.length === 0 && !err)) return null;
  const shownRuns = new Set((conv?.items ?? EMPTY_ITEMS).map((i) => i.runId).filter((x): x is string => !!x));
  const past = runs.filter((r) => r.status !== "running" || !shownRuns.has(r.runId));
  return (
    <details className="cl-past">
      <summary>
        Past runs <b>{past.length}</b>
        <span className="dim"> · reopen one to read it or ask a follow-up</span>
      </summary>
      {err ? <div className="cl-err">{err}</div> : null}
      <ul className="cl-past-list">
        {past.map((r) => {
          const d = describeRecord(r, trace);
          const current = shownRuns.has(r.runId);
          return (
            <li key={r.runId} className={`cl-past-row${current ? " current" : ""}`} title={`${r.runId}${r.sessionId ? `\nsession ${r.sessionId}` : ""}`}>
              <span className="badge">{MODE_TAG[r.mode] ?? r.mode}</span>
              <span className="cl-past-text">{d.text || "(no prompt)"}</span>
              <button
                type="button"
                className="btn tiny"
                disabled={busy || opening !== null || r.status === "running"}
                onClick={() => void openPastRun(r.runId)}
                title={current ? "Shown in the conversation; reopen to show only its session" : "Restore this run's transcript (and its follow-ups); a new message continues its session"}
              >
                {opening === r.runId ? <span className="spinner small" /> : current ? "Shown" : "Open"}
              </button>
              <span className="cl-past-meta">
                {when(r.startedAtMs)}
                {d.context ? ` · ${d.context}` : ""}
                {" · "}
                <span className={`st-${r.status}`}>{STATUS_TEXT[r.status] ?? r.status}</span>
                {r.costUsd !== undefined && r.costUsd !== null ? ` · $${r.costUsd.toFixed(2)}` : ""}
                {r.durationMs !== undefined && r.durationMs !== null ? ` · ${fmtSecs(r.durationMs)}` : ""}
                {r.insights ? ` · ${r.insights} insight${r.insights === 1 ? "" : "s"}` : ""}
                {r.resumedSession ? " · follow-up" : ""}
              </span>
            </li>
          );
        })}
      </ul>
    </details>
  );
}

function Transcript() {
  agentPerf.transcriptRenders++;
  const conv = useConv();
  const items = conv?.items ?? EMPTY_ITEMS;
  const [showAll, setShowAll] = useState(false);
  const scroller = useRef<HTMLDivElement>(null);
  const atBottom = useRef(true);
  const userScrollAt = useRef(-1e9);
  const busy = busyOf(conv);
  const repoSet = useAgent((s) => !!s.settings?.sourceRepo);
  const last = items[items.length - 1];
  useLayoutEffect(() => {
    const el = scroller.current;
    if (!el || !atBottom.current) return;
    el.scrollTop = el.scrollHeight;
    // off-screen items are content-visibility: auto (estimated heights): settle once they have laid out
    const id = requestAnimationFrame(() => {
      if (atBottom.current) el.scrollTop = el.scrollHeight;
    });
    return () => cancelAnimationFrame(id);
  }, [items.length, last, busy]);
  const hidden = showAll ? 0 : Math.max(0, items.length - TRANSCRIPT_WINDOW);
  const shown = hidden ? items.slice(hidden) : items;
  return (
    <div
      className="cl-transcript"
      ref={scroller}
      onScroll={(e) => {
        // stick to the bottom unless the user scrolled away (layout shifts of content-visibility items fire
        // scroll events too: only user input may unstick)
        const el = e.currentTarget;
        const near = el.scrollHeight - el.scrollTop - el.clientHeight < 60;
        if (near) atBottom.current = true;
        else if (performance.now() - userScrollAt.current < 600) atBottom.current = false;
      }}
      onWheel={() => (userScrollAt.current = performance.now())}
      onPointerDown={() => (userScrollAt.current = performance.now())}
      onKeyDown={() => (userScrollAt.current = performance.now())}
    >
      <PastRuns conv={conv} />
      {items.length === 0 ? (
        <div className="cl-empty">
          <p>Ask Claude about this trace. It reads the profile (passes, metrics, stall samples, shader hot lines) and the source repository, read-only, and records each finding as an evidence-checked insight.</p>
          {!repoSet ? (
            <p className="cl-no-repo-note">
              No source repository is set: Claude works from the trace alone.{" "}
              <button type="button" className="btn tiny ghost" onClick={() => setSettingsOpen(true)}>
                Set the source repository
              </button>{" "}
              to map passes and shaders to your code.
            </p>
          ) : null}
          <ul>
            <li>
              <b>Investigate</b> a pass: select it (timeline or table) first.
            </li>
            <li>
              <b>Explain selection</b> an action, a pass or a time range (drag on the timeline, or double-click a marker).
            </li>
            <li>
              <b>Triage</b> the frame range (or every frame): heaviest passes and idle gaps.
            </li>
          </ul>
        </div>
      ) : null}
      {hidden > 0 ? (
        <button type="button" className="btn tiny ghost cl-earlier" onClick={() => setShowAll(true)}>
          Show {hidden} earlier items
        </button>
      ) : null}
      {shown.map((it) => (
        <div key={it.id} className="tr-item">
          <Item it={it} />
        </div>
      ))}
      {conv && busy ? <RunningLine key={conv.activeRunId ?? "starting"} conv={conv} /> : null}
      {conv && !busy && items.length > 0 ? (
        <div className="cl-clear">
          <button type="button" className="linkish small" onClick={() => clearConversation(conv.traceId)}>
            Clear conversation
          </button>
          {conv.sessionId ? <span className="dim small"> · follow-ups continue this session</span> : null}
        </div>
      ) : null}
    </div>
  );
}

// ------------------------------------------------------------------------------------------------ insights tab

const FILTERS: [InsightFilter, string, string][] = [
  ["all", "All", "Every insight of this trace"],
  ["pass", "Selected pass", "Insights about the selected pass"],
  ["view", "In view", "Insights whose scope is in the visible part of the timeline"],
];

function InsightsTab() {
  const list = useAgent((s) => s.insights);
  const filter = useAgent((s) => s.filter);
  const err = useAgent((s) => s.insightsError);
  const passKey = useApp((s) => (filter === "pass" ? s.selection.passKey : null));
  const view = useApp((s) => (filter === "view" ? s.visibleRange : null));
  const shown: Insight[] = sortedInsights(filterInsights(list, filter, { passKey, view, spansOf: insightSpans }));
  return (
    <div className="cl-insights">
      <div className="cl-filter">
        <span className="seg" role="group" aria-label="Filter insights">
          {FILTERS.map(([k, label, title]) => (
            <button key={k} type="button" className={filter === k ? "on" : ""} aria-pressed={filter === k} title={title} onClick={() => setInsightFilter(k)}>
              {label}
            </button>
          ))}
        </span>
        <span className="dim small">
          {shown.length} of {list.length}
        </span>
      </div>
      {err ? <div className="cl-err">{err}</div> : null}
      {list.length === 0 ? <div className="cl-empty">No insights for this trace yet. Run “Investigate” on a pass or “Triage”.</div> : null}
      {list.length > 0 && shown.length === 0 ? <div className="cl-empty">{filter === "pass" && passKey === null ? "Select a pass to see its insights." : "No insight matches the filter."}</div> : null}
      {shown.map((ins) => (
        <InsightCard key={ins.id} insight={ins} />
      ))}
    </div>
  );
}

function Tabs() {
  const tab = useAgent((s) => s.tab);
  const counts = useAgent((s) => severityCounts(s.insights).map(([k, n]) => `${k}:${n}`).join(","));
  const total = useAgent((s) => s.insights.length);
  return (
    <div className="cl-tabs" role="tablist">
      <button type="button" role="tab" aria-selected={tab === "run"} className={`tab${tab === "run" ? " on" : ""}`} onClick={() => setTab("run")}>
        Conversation
      </button>
      <button type="button" role="tab" aria-selected={tab === "insights"} className={`tab${tab === "insights" ? " on" : ""}`} onClick={() => setTab("insights")}>
        Insights <b>{total}</b>
        {counts
          ? counts.split(",").map((c) => {
              const [k] = c.split(":");
              return <span key={k} className="sev-dot" style={{ background: severityColor(k) }} title={c.replace(":", ": ")} />;
            })
          : null}
      </button>
    </div>
  );
}

// ------------------------------------------------------------------------------------------------ actions + chat

const clip = (s: string, n: number) => (s.length > n ? `${s.slice(0, n - 1)}…` : s);
/** "LockColor/InterlockColor · vkCmdDrawIndexed #0" → "InterlockColor" (pipeline name, else the last path part). */
const buttonName = (label: string) => {
  const last = label.split("/").pop() ?? label;
  const head = last.split(" · ")[0];
  return head && !/^vkCmd/.test(head) ? head : last;
};

function QuickActions() {
  // subscribe to exactly what the labels need
  useApp((s) => s.selection);
  useApp((s) => s.frameRange);
  useApp((s) => s.timeRange);
  useApp((s) => s.highlightRangeId);
  useApp((s) => s.trace);
  const conv = useConv();
  const busy = busyOf(conv);
  const ctx = runContext();
  if (!ctx) return null;
  const why = describeRun("why_slow", ctx);
  const explain = describeRun("explain_selection", ctx);
  const triage = describeRun("triage_frame", ctx);
  const canWhy = canRun("why_slow", ctx);
  const canExplain = canRun("explain_selection", ctx);
  return (
    <div className="cl-actions">
      <button type="button" className="btn tiny" disabled={busy || !canExplain} onClick={() => void startRun("explain_selection")} title={canExplain ? explain.text : "Select an action, a pass or a time range (drag on the timeline) first"}>
        Explain selection
      </button>
      <button type="button" className="btn tiny primary" disabled={busy || !canWhy} onClick={() => void startRun("why_slow")} title={canWhy ? `${why.text} (${why.context})` : "Select a pass first (timeline or Pass stats)"}>
        {canWhy ? `Investigate ${clip(buttonName(ctx.passLabel ?? ""), 26)}` : "Investigate a pass"}
      </button>
      <button type="button" className="btn tiny" disabled={busy} onClick={() => void startRun("triage_frame")} title={triage.text}>
        {ctx.frames ? triage.text : "Triage all frames"}
      </button>
    </div>
  );
}

function Composer() {
  const conv = useConv();
  const hasTrace = useApp((s) => s.trace !== null);
  const busy = busyOf(conv);
  const [text, setText] = useState("");
  const send = () => {
    const p = text.trim();
    if (!p || busy || !hasTrace) return;
    setText("");
    void startRun("chat", { prompt: p });
  };
  const onKey = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
      e.preventDefault();
      send();
    }
  };
  return (
    <div className="cl-composer">
      <textarea
        className="text-input"
        rows={2}
        value={text}
        placeholder={hasTrace ? (conv?.sessionId ? "Follow-up… (Enter to send, Shift+Enter for a new line)" : "Ask about this trace… (Enter to send)") : "Open a trace first"}
        disabled={!hasTrace}
        onChange={(e) => setText(e.target.value)}
        onKeyDown={onKey}
        aria-label="Message to Claude"
      />
      {busy && conv?.activeRunId ? (
        <button type="button" className="btn danger" onClick={() => void cancelRun(conv.traceId)} title="Stop the run (kills the CLI)">
          Stop
        </button>
      ) : (
        <button type="button" className="btn primary" disabled={busy || !text.trim() || !hasTrace} onClick={send}>
          Send
        </button>
      )}
    </div>
  );
}

function Body() {
  const tab = useAgent((s) => s.tab);
  return tab === "insights" ? <InsightsTab /> : <Transcript />;
}

export function ClaudePanel() {
  agentPerf.panelRenders++;
  return (
    <aside className="claude-panel" aria-label="Claude">
      <Header />
      <Tabs />
      <Body />
      <div className="cl-footer">
        <QuickActions />
        <Composer />
      </div>
    </aside>
  );
}

/** Top-bar toggle: open state + a spinner while a run is active on the open trace. */
export function ClaudeToggle() {
  const open = useAgent((s) => s.panelOpen);
  const traceId = useApp((s) => s.traceId);
  const busy = useAgent((s) => (traceId !== null ? busyOf(s.convs[traceId] ?? null) : false));
  return (
    <button type="button" className={`btn claude-toggle${open ? " on" : ""}`} aria-pressed={open} onClick={() => setPanelOpen(!open)} title="Claude: explain, find why a pass is slow, triage (C)">
      {busy ? <span className="spinner small" /> : <span className="claude-mark">✳</span>} Claude
    </button>
  );
}

/** Top-bar chip (next to Claude): insight count by severity; click opens the Insights tab. */
export function InsightsChip() {
  const key = useAgent((s) => severityCounts(s.insights).map(([k, n]) => `${k}:${n}`).join(","));
  const total = useAgent((s) => s.insights.length);
  if (!total) return null;
  return (
    <button
      type="button"
      className="chip insights-chip"
      title="Insights recorded by Claude for this trace (click to list them)"
      onClick={() => {
        setPanelOpen(true);
        setTab("insights");
      }}
    >
      Insights <b>{total}</b>
      {key.split(",").map((c) => {
        const [k, n] = c.split(":");
        return (
          <span key={k} className="sev-count" title={k}>
            <span className="sev-dot" style={{ background: severityColor(k) }} />
            {n}
          </span>
        );
      })}
    </button>
  );
}

/** "Ask Claude to investigate" the selected pass (on the pass title row of Selected range statistics). */
export function AskInvestigate() {
  const passKey = useApp((s) => s.selection.passKey);
  const traceId = useApp((s) => s.traceId);
  const busy = useAgent((s) => (traceId !== null ? busyOf(s.convs[traceId] ?? null) : false));
  if (passKey === null) return null;
  return (
    <button type="button" className="btn tiny claude-ask" disabled={busy} onClick={() => void startRun("why_slow")} title="Ask Claude to investigate this pass: where its time goes and why, over the frame range, using every metric (opens the Claude panel; one run ≈ $0.3–0.5)">
      <span className="claude-mark">✳</span> Investigate
    </button>
  );
}
