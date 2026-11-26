// In-app Claude (docs/AGENT.md "Agent runner"): CLI status / login, runs and their streamed transcripts, the
// open trace's insights and their timeline annotations. A store of its own, separate from the app store, so agent
// events never re-render the timeline or the other panels: incoming events are queued and applied at most once
// per animation frame, and only the transcript items they touch get new identities. The timeline sees only the
// annotations object, which changes when the insight list changes (rare).

import { api, events } from "../api/client.ts";
import type { AgentEvent, AgentMode, AgentRunRecord, AgentRunRequest, AgentStatus, Insight, Settings, TraceId } from "../api/types.ts";
import type { TimelineAnnotations } from "../timeline/types.ts";
import { app, type OpenTrace } from "./app.ts";
import { createStore } from "./store.ts";
import { insightAnnotations, scopeSpans, framesTime, evidenceTarget, sortInsights, type InsightFilter } from "./insights.ts";
import type { Evidence, InsightScope } from "../api/types.ts";
import { pushMcpSelectionNow } from "./mcpSelection.ts";
import { revealAction, selectAction, selectPass, setFrameRange, setTimeRange, zoomToRange } from "./actions.ts";
import { timeRangeText } from "./selRange.ts";
import { frameOf, passActionLabel } from "./traceIndex.ts";
import { passDisplayLabel } from "./passRows.ts";

const errText = (e: unknown): string => (e instanceof Error ? e.message : String(e));

// ---------------------------------------------------------------------------------------------------------
// State

export type TranscriptItem =
  | { kind: "user"; id: number; runId: string | null; mode: AgentMode; text: string; context: string; at: number; model: string | null }
  | { kind: "text"; id: number; runId: string; text: string }
  | { kind: "thinking"; id: number; runId: string; text: string }
  | { kind: "tool"; id: number; runId: string; toolUseId: string; name: string; input: Record<string, unknown> | null; result: string | null; isError: boolean }
  | { kind: "insight"; id: number; runId: string; insightId: number; title: string }
  | { kind: "done"; id: number; runId: string; costUsd: number | null; durationMs: number | null; numTurns: number | null }
  | { kind: "error"; id: number; runId: string | null; errorKind: string; text: string; costUsd: number | null; durationMs: number | null };

export interface Conversation {
  traceId: TraceId;
  /** Append-only per flush; a changed item gets a new object, unchanged ones keep their identity. */
  items: TranscriptItem[];
  /** Session to resume for follow-ups (from init / done). */
  sessionId: string | null;
  /** Run in progress (null when idle). */
  activeRunId: string | null;
  /** agent_run sent, id not back yet. */
  starting: boolean;
}

export type AgentTab = "run" | "insights";

export interface AgentState {
  panelOpen: boolean;
  tab: AgentTab;
  status: AgentStatus | null;
  statusLoading: boolean;
  statusError: string | null;
  /** True while polling agent_status after agent_login. */
  loginPolling: boolean;
  settings: Settings | null;
  settingsError: string | null;
  settingsOpen: boolean;
  convs: Readonly<Record<number, Conversation>>;
  /** Insights of the open trace (oldest first, as list_insights returns them). */
  insights: Insight[];
  insightsById: ReadonlyMap<number, Insight>;
  insightsTraceId: TraceId | null;
  insightsError: string | null;
  /** Timeline annotation row of the open trace (null while no trace). Same object until the insights change. */
  annotations: TimelineAnnotations | null;
  /** Insight selected in the panel / timeline. */
  selectedInsightId: number | null;
  /** Metric whose lane / category is highlighted in the timeline (evidence chip click), or null. */
  highlightMetric: string | null;
  filter: InsightFilter;
  /** Stored runs of the open trace (list_agent_runs, newest first). */
  runs: AgentRunRecord[];
  runsTraceId: TraceId | null;
  runsError: string | null;
  /** Past run being restored (get_agent_run_events in flight). */
  openingRunId: string | null;
  /** Past run whose conversation was restored last. */
  restoredRunId: string | null;
}

const PREFS_KEY = "hodr-profiler.claude.v1";
interface Prefs {
  open?: boolean;
  tab?: AgentTab;
  filter?: InsightFilter;
}
function loadPrefs(): Prefs {
  try {
    if (typeof localStorage === "undefined") return {};
    return JSON.parse(localStorage.getItem(PREFS_KEY) ?? "{}") as Prefs;
  } catch {
    return {};
  }
}
function savePrefs(): void {
  try {
    if (typeof localStorage === "undefined") return;
    const s = agent.get();
    localStorage.setItem(PREFS_KEY, JSON.stringify({ open: s.panelOpen, tab: s.tab, filter: s.filter } satisfies Prefs));
  } catch {
    /* storage unavailable */
  }
}

const EMPTY_MAP: ReadonlyMap<number, Insight> = new Map();

function initialAgentState(): AgentState {
  const p = loadPrefs();
  return {
    panelOpen: p.open ?? false,
    tab: p.tab === "insights" ? "insights" : "run",
    status: null,
    statusLoading: false,
    statusError: null,
    loginPolling: false,
    settings: null,
    settingsError: null,
    settingsOpen: false,
    convs: {},
    insights: [],
    insightsById: EMPTY_MAP,
    insightsTraceId: null,
    insightsError: null,
    annotations: null,
    selectedInsightId: null,
    highlightMetric: null,
    filter: p.filter === "pass" || p.filter === "view" ? p.filter : "all",
    runs: [],
    runsTraceId: null,
    runsError: null,
    openingRunId: null,
    restoredRunId: null,
  };
}

export const agent = createStore<AgentState>(initialAgentState());

/** Cost counters for the self-test and the CDP harness (window.__agentPerf). */
export const agentPerf = {
  events: 0,
  flushes: 0,
  flushMsTotal: 0,
  flushMsMax: 0,
  /** Render counts, bumped by the components themselves. */
  panelRenders: 0,
  transcriptRenders: 0,
  itemRenders: 0,
  timelineHostRenders: 0,
  reset(): void {
    this.events = this.flushes = this.flushMsTotal = this.flushMsMax = 0;
    this.panelRenders = this.transcriptRenders = this.itemRenders = this.timelineHostRenders = 0;
  },
};

let nextItemId = 1;

// ---------------------------------------------------------------------------------------------------------
// Panel

export function setPanelOpen(open: boolean): void {
  if (agent.get().panelOpen === open) return;
  agent.set({ panelOpen: open });
  savePrefs();
  if (open) onPanelOpened();
}

export function togglePanel(): void {
  setPanelOpen(!agent.get().panelOpen);
}

export function setTab(tab: AgentTab): void {
  if (agent.get().tab === tab) return;
  agent.set({ tab });
  savePrefs();
}

export function setSettingsOpen(open: boolean): void {
  agent.set({ settingsOpen: open });
  if (open && !agent.get().panelOpen) setPanelOpen(true);
  if (open) void loadSettings();
}

export function setInsightFilter(filter: InsightFilter): void {
  agent.set({ filter });
  savePrefs();
}

let openedOnce = false;
function onPanelOpened(): void {
  if (openedOnce) return;
  openedOnce = true;
  void refreshStatus();
  void loadSettings();
}

// ---------------------------------------------------------------------------------------------------------
// CLI status + login

let statusGen = 0;
export async function refreshStatus(): Promise<AgentStatus | null> {
  const gen = ++statusGen;
  agent.set({ statusLoading: true });
  try {
    const st = await api.agentStatus();
    if (gen === statusGen) agent.set({ status: st, statusLoading: false, statusError: null });
    return st;
  } catch (e) {
    if (gen === statusGen) agent.set({ statusLoading: false, statusError: errText(e) });
    return null;
  }
}

export const LOGIN_POLL_MS = 2000;
const LOGIN_TIMEOUT_MS = 5 * 60_000;
let pollTimer: ReturnType<typeof setTimeout> | undefined;

/** agent_login, then poll agent_status every 2 s until logged in (or the login process ends / 5 min). */
export async function login(pollMs = LOGIN_POLL_MS): Promise<void> {
  try {
    await api.agentLogin();
  } catch (e) {
    agent.set({ statusError: errText(e) });
    return;
  }
  clearTimeout(pollTimer);
  agent.set({ loginPolling: true });
  const t0 = Date.now();
  let sawProcess = false;
  const poll = async () => {
    const st = await refreshStatus();
    if (st?.loginInProgress) sawProcess = true;
    const finished = !!st && (st.loggedIn || (sawProcess && !st.loginInProgress));
    if (finished || Date.now() - t0 > LOGIN_TIMEOUT_MS) {
      agent.set({ loginPolling: false });
      return;
    }
    pollTimer = setTimeout(() => void poll(), pollMs);
  };
  pollTimer = setTimeout(() => void poll(), Math.min(pollMs, 500));
}

// ---------------------------------------------------------------------------------------------------------
// Settings

export async function loadSettings(): Promise<void> {
  try {
    agent.set({ settings: await api.getSettings(), settingsError: null });
  } catch (e) {
    agent.set({ settingsError: errText(e) });
  }
}

export async function saveSettings(patch: Partial<Settings>): Promise<boolean> {
  const cur = agent.get().settings ?? (await api.getSettings().catch(() => null));
  if (!cur) return false;
  try {
    agent.set({ settings: await api.setSettings({ ...cur, ...patch }), settingsError: null });
    return true;
  } catch (e) {
    agent.set({ settingsError: errText(e) });
    return false;
  }
}

// ---------------------------------------------------------------------------------------------------------
// Conversations

function emptyConv(traceId: TraceId): Conversation {
  return { traceId, items: [], sessionId: null, activeRunId: null, starting: false };
}

function patchConv(traceId: TraceId, f: (c: Conversation) => Conversation): void {
  const convs = agent.get().convs;
  const cur = convs[traceId] ?? emptyConv(traceId);
  const next = f(cur);
  if (next !== cur) agent.set({ convs: { ...convs, [traceId]: next } });
}

export function clearConversation(traceId: TraceId): void {
  const c = agent.get().convs[traceId];
  if (!c || c.activeRunId || c.starting) return;
  patchConv(traceId, () => emptyConv(traceId));
  agent.set({ restoredRunId: null });
}

/** Run id → trace id, for the runs this UI started (and background runs, once attributed). */
const runTrace = new Map<string, TraceId>();
/** toolUseId → item index, per trace. */
const toolIndex = new Map<string, number>();
/** Last applied seq per run (drops duplicates). */
const lastSeq = new Map<string, number>();

export interface RunContext {
  passKey: number | null;
  passLabel: string | null;
  frames: [number, number] | null;
  /** A precise time selection (not whole frames), or null: `frames` are then the frames containing it. The agent
   *  reads the exact range through get_selection (pushed before every run). */
  precise?: { startNs: number; endNs: number } | null;
  actionId: number | null;
  actionLabel: string | null;
  frameCount: number;
}

/** Marker-path pass labels ("Frame/Main Render Pass/LockColor/InterlockColor · vkCmdDraw #0") → the last two parts. */
export function shortPassLabel(label: string): string {
  const parts = label.split("/");
  return parts.length > 2 ? parts.slice(-2).join("/") : label;
}

/** Short display label of a pass: the last two marker-path parts, with the pipeline name when it has one. */
export function passLabelOf(t: OpenTrace, passKey: number): string {
  const p = t.index.passByKey.get(passKey);
  if (!p) return `pass ${passKey}`;
  return shortPassLabel(passDisplayLabel(p.label, passActionLabel(t.index, t.detail.actionNames, passKey)));
}

/** What the quick actions act on, from the app state. */
export function runContext(): RunContext | null {
  const s = app.get();
  const t = s.trace;
  if (!t) return null;
  const pk = s.selection.passKey;
  const act = s.selection.actionId;
  return {
    passKey: pk,
    passLabel: pk !== null ? passLabelOf(t, pk) : null,
    frames: s.frameRange,
    precise: s.timeRange && !s.timeRange.wholeFrames ? { startNs: s.timeRange.startNs, endNs: s.timeRange.endNs } : null,
    actionId: act,
    actionLabel: act !== null && act < t.index.count ? (t.detail.actionNames[t.index.nameIdx[act]] ?? null) : null,
    frameCount: t.detail.frames.length,
  };
}

const framesText = (f: [number, number] | null, n: number) => (f ? (f[0] === f[1] ? `frame ${f[0]}` : `frames ${f[0]}–${f[1]}`) : `all ${n} frames`);

/** User-facing line of a run request. */
export function describeRun(mode: AgentMode, ctx: RunContext, prompt?: string): { text: string; context: string } {
  const fr = ctx.precise ? timeRangeText(ctx.precise) : framesText(ctx.frames, ctx.frameCount);
  switch (mode) {
    case "why_slow":
      return { text: `Investigate ${ctx.passLabel ?? "this pass"}`, context: fr };
    case "triage_frame":
      // the triage runs over whole frames: those containing a precise selection
      return { text: `Triage ${framesText(ctx.frames, ctx.frameCount)}`, context: ctx.precise && ctx.frames ? "frames containing the selection" : "" };
    case "explain_selection": {
      const what = ctx.actionLabel ? `${ctx.actionLabel}${ctx.passLabel ? ` (${ctx.passLabel})` : ""}` : ctx.frames || ctx.precise ? fr : "the selection";
      return { text: prompt?.trim() ? prompt.trim() : `Explain ${what}`, context: ctx.actionLabel ? fr : "" };
    }
    default:
      return { text: prompt ?? "", context: [ctx.passLabel, ctx.frames || ctx.precise ? fr : ""].filter(Boolean).join(" · ") };
  }
}

/** Whether a quick action applies to the current selection. */
export function canRun(mode: AgentMode, ctx: RunContext | null): boolean {
  if (!ctx) return false;
  if (mode === "why_slow") return ctx.passKey !== null;
  if (mode === "explain_selection") return ctx.actionId !== null || ctx.passKey !== null || ctx.frames !== null || !!ctx.precise || app.get().highlightRangeId !== null;
  return true;
}

export interface StartOptions {
  prompt?: string;
  /** Resume the conversation's session (default: chat resumes, quick actions start fresh). */
  resume?: boolean;
}

/** Start a run on the open trace. Resolves with the run id, or null when it could not start. */
export async function startRun(mode: AgentMode, opts: StartOptions = {}): Promise<string | null> {
  const s = app.get();
  const t = s.trace;
  const ctx = runContext();
  if (!t || !ctx) return null;
  const traceId = t.id;
  const conv = agent.get().convs[traceId] ?? emptyConv(traceId);
  if (conv.activeRunId || conv.starting) return null;
  const prompt = opts.prompt?.trim() || undefined;
  if (mode === "chat" && !prompt) return null;
  if (mode === "why_slow" && ctx.passKey === null) return null;
  const d = describeRun(mode, ctx, prompt);
  const userItem: TranscriptItem = { kind: "user", id: nextItemId++, runId: null, mode, text: d.text, context: d.context, at: Date.now(), model: null };
  patchConv(traceId, (c) => ({ ...c, items: [...c.items, userItem], starting: true }));
  if (agent.get().tab !== "run") setTab("run");
  if (!agent.get().panelOpen) setPanelOpen(true);

  const fail = (errorKind: string, text: string) => {
    patchConv(traceId, (c) => ({ ...c, starting: false, items: [...c.items, { kind: "error", id: nextItemId++, runId: null, errorKind, text, costUsd: null, durationMs: null }] }));
    return null;
  };
  const st = agent.get().status;
  if (st && !st.cliFound) return fail("cli_not_found", st.error ?? "Claude Code CLI not found.");
  if (st && !st.loggedIn && !st.loginInProgress) return fail("auth", "Claude Code is not logged in.");

  const resume = opts.resume ?? mode === "chat";
  const req: AgentRunRequest = { traceId, mode };
  if (prompt) req.prompt = prompt;
  if (mode === "why_slow" || (mode === "explain_selection" && ctx.passKey !== null)) req.passKey = ctx.passKey ?? undefined;
  if (ctx.frames) {
    req.frameStart = ctx.frames[0];
    req.frameEnd = ctx.frames[1];
  }
  if (resume && conv.sessionId) req.sessionId = conv.sessionId;
  await pushMcpSelectionNow();
  let runId: string;
  try {
    runId = await api.agentRun(req);
  } catch (e) {
    return fail("start", errText(e));
  }
  runTrace.set(runId, traceId);
  patchConv(traceId, (c) => ({
    ...c,
    starting: false,
    activeRunId: lastSeq.get(`${runId}:end`) !== undefined ? null : runId,
    items: c.items.map((it) => (it.kind === "user" && it.id === userItem.id ? { ...it, runId } : it)),
  }));
  return runId;
}

export async function cancelRun(traceId?: TraceId): Promise<void> {
  const id = traceId ?? app.get().traceId;
  if (id === null || id === undefined) return;
  const runId = agent.get().convs[id]?.activeRunId;
  if (!runId) return;
  try {
    await api.agentCancel(runId);
  } catch {
    /* the run's error event (or its absence) tells the rest */
  }
}

// ---------------------------------------------------------------------------------------------------------
// Event ingestion: queued, applied once per animation frame

let pending: AgentEvent[] = [];
let scheduled = false;

const nextFrame = (cb: () => void): void => {
  if (typeof requestAnimationFrame === "function" && typeof document !== "undefined" && document.visibilityState !== "hidden") requestAnimationFrame(() => cb());
  else setTimeout(cb, 16);
};

function schedule(): void {
  if (!scheduled) {
    scheduled = true;
    nextFrame(flushAgentEvents);
  }
}

export function onAgentEvent(e: AgentEvent): void {
  agentPerf.events++;
  pending.push(e);
  schedule();
}

const BACKGROUND_TEXT: Record<string, string> = {
  triage_frame: "Background run (auto-triage)",
  why_slow: "Background run (investigate)",
  explain_selection: "Background run (explain)",
  chat: "Background run (chat)",
};

/**
 * The trace of an event's run: known runs (started here) first, else the event's own traceId (every event of a
 * current backend carries it), else the open trace (older backends). Runs started elsewhere (auto-triage after an
 * analysis, another window) get a header item when their first event arrives; while this UI's own agent_run is
 * still pending on that trace, the run is taken as that one (its init event attaches to the pending user item).
 */
function attribute(e: AgentEvent, convs: Record<number, Conversation>, copied: Set<number>): TraceId | null {
  const known = runTrace.get(e.runId);
  if (known !== undefined) return known;
  const traceId = e.traceId ?? app.get().traceId;
  if (traceId === null || traceId === undefined) return null;
  runTrace.set(e.runId, traceId);
  const cur = convs[traceId] ?? emptyConv(traceId);
  if (cur.starting) return traceId;
  const mode = (e.mode ?? "triage_frame") as AgentMode;
  const c = copied.has(traceId) ? cur : { ...cur, items: cur.items.slice() };
  c.items.push({ kind: "user", id: nextItemId++, runId: e.runId, mode, text: BACKGROUND_TEXT[mode] ?? "Background run", context: "", at: Date.now(), model: null });
  if (!c.activeRunId) c.activeRunId = e.runId;
  convs[traceId] = c;
  copied.add(traceId);
  return traceId;
}

/** Apply one event to a conversation (items already copied by the caller). Returns an insight it carries. */
function applyEvent(c: Conversation, e: AgentEvent, traceId: TraceId): Insight | null {
  const items = c.items;
  if (e.sessionId) c.sessionId = e.sessionId;
  switch (e.kind) {
    case "init": {
      const model = typeof e.text === "string" ? e.text : ((e.detail?.model as string | undefined) ?? null);
      for (let i = items.length - 1; i >= 0; i--) {
        const it = items[i];
        if (it.kind === "user" && (it.runId === e.runId || it.runId === null)) {
          items[i] = { ...it, runId: e.runId, model };
          break;
        }
      }
      break;
    }
    case "text":
    case "thinking": {
      const text = e.text ?? "";
      const prev = items[items.length - 1];
      // consecutive chunks of the same kind (partial messages) extend the last item
      if (prev && prev.kind === e.kind && prev.runId === e.runId && e.detail?.partial) items[items.length - 1] = { ...prev, text: prev.text + text };
      else items.push({ kind: e.kind, id: nextItemId++, runId: e.runId, text });
      break;
    }
    case "tool_use": {
      const name = e.toolName ?? "tool";
      items.push({ kind: "tool", id: nextItemId++, runId: e.runId, toolUseId: e.toolUseId ?? "", name, input: (e.toolInput as Record<string, unknown>) ?? null, result: null, isError: false });
      if (e.toolUseId) toolIndex.set(`${traceId}:${e.toolUseId}`, items.length - 1);
      break;
    }
    case "tool_result": {
      const at = e.toolUseId ? toolIndex.get(`${traceId}:${e.toolUseId}`) : undefined;
      const it = at !== undefined ? items[at] : undefined;
      if (it && it.kind === "tool") items[at as number] = { ...it, result: e.resultPreview ?? "", isError: !!e.isError };
      break;
    }
    case "insight": {
      if (e.insight) {
        items.push({ kind: "insight", id: nextItemId++, runId: e.runId, insightId: e.insight.id, title: e.insight.title });
        return e.insight;
      }
      break;
    }
    case "done": {
      // the final answer repeats the last text block: show it only when it differs
      const lastText = [...items].reverse().find((x) => x.runId === e.runId && x.kind === "text");
      if (e.text && (!lastText || lastText.kind !== "text" || lastText.text.trim() !== e.text.trim())) items.push({ kind: "text", id: nextItemId++, runId: e.runId, text: e.text });
      items.push({ kind: "done", id: nextItemId++, runId: e.runId, costUsd: e.costUsd ?? null, durationMs: e.durationMs ?? null, numTurns: e.numTurns ?? null });
      if (c.activeRunId === e.runId) c.activeRunId = null;
      lastSeq.set(`${e.runId}:end`, e.seq);
      break;
    }
    case "error": {
      items.push({ kind: "error", id: nextItemId++, runId: e.runId, errorKind: e.errorKind ?? "cli", text: e.text ?? "The run failed.", costUsd: e.costUsd ?? null, durationMs: e.durationMs ?? null });
      if (c.activeRunId === e.runId) c.activeRunId = null;
      lastSeq.set(`${e.runId}:end`, e.seq);
      break;
    }
    default:
      break;
  }
  return null;
}

/** Apply every queued event (one store update). Exported for the self-test. */
export function flushAgentEvents(): void {
  scheduled = false;
  const t0 = typeof performance !== "undefined" ? performance.now() : Date.now();
  const batch = pending;
  pending = [];
  if (!batch.length) return;
  const st = agent.get();
  const convs: Record<number, Conversation> = { ...st.convs };
  /** Traces whose conversation in `convs` is this flush's own copy (mutable). */
  const copied = new Set<number>();
  const ended = new Set<number>();
  let newInsights: Insight[] | null = null;
  // per run in seq order, runs in arrival order
  const firstAt = new Map<string, number>();
  batch.forEach((e, i) => {
    if (!firstAt.has(e.runId)) firstAt.set(e.runId, i);
  });
  batch.sort((a, b) => (firstAt.get(a.runId)! - firstAt.get(b.runId)!) || a.seq - b.seq);
  for (const e of batch) {
    const traceId = attribute(e, convs, copied);
    if (traceId === null) continue;
    const last = lastSeq.get(e.runId);
    if (last !== undefined && e.seq <= last) continue;
    lastSeq.set(e.runId, e.seq);
    let c = convs[traceId] ?? emptyConv(traceId);
    if (!copied.has(traceId)) {
      c = { ...c, items: c.items.slice() };
      copied.add(traceId);
    }
    const ins = applyEvent(c, e, traceId);
    if (ins && traceId === st.insightsTraceId) {
      const base: Insight[] = newInsights ?? st.insights;
      if (!base.some((x) => x.id === ins.id)) newInsights = [...base, ins];
    }
    if (e.kind === "done" || e.kind === "error") ended.add(traceId);
    convs[traceId] = c;
  }
  const patch: Partial<AgentState> = {};
  if (copied.size) patch.convs = convs;
  if (newInsights) Object.assign(patch, insightsPatch(newInsights, app.get().trace));
  agent.set(patch);
  // a finished run is in the store's run list now
  if (st.runsTraceId !== null && ended.has(st.runsTraceId)) scheduleRunsReload();
  const dt = (typeof performance !== "undefined" ? performance.now() : Date.now()) - t0;
  agentPerf.flushes++;
  agentPerf.flushMsTotal += dt;
  if (dt > agentPerf.flushMsMax) agentPerf.flushMsMax = dt;
}

// ---------------------------------------------------------------------------------------------------------
// Past runs of the open trace (list_agent_runs) and reopening one (get_agent_run_events)

let runsGen = 0;
let runsTimer: ReturnType<typeof setTimeout> | undefined;

function scheduleRunsReload(): void {
  clearTimeout(runsTimer);
  runsTimer = setTimeout(() => void loadRuns(), 150);
}

export async function loadRuns(): Promise<void> {
  const t = app.get().trace;
  const gen = ++runsGen;
  if (!t) {
    agent.set({ runs: [], runsTraceId: null, runsError: null });
    return;
  }
  try {
    const runs = await api.listAgentRuns(t.id);
    if (gen !== runsGen || app.get().trace !== t) return;
    agent.set({ runs, runsTraceId: t.id, runsError: null });
  } catch (e) {
    if (gen !== runsGen) return;
    agent.set({ runs: [], runsTraceId: t.id, runsError: errText(e) });
  }
}

/** Runs of the same conversation as `runId` (sessions chained through follow-ups), oldest first. */
export function sessionChain(runs: readonly AgentRunRecord[], runId: string): AgentRunRecord[] {
  const start = runs.find((r) => r.runId === runId);
  if (!start) return [];
  const sessions = new Set<string>();
  if (start.sessionId) sessions.add(start.sessionId);
  if (start.resumedSession) sessions.add(start.resumedSession);
  const chain = new Set<AgentRunRecord>([start]);
  for (let grew = true; grew; ) {
    grew = false;
    for (const r of runs) {
      if (chain.has(r)) continue;
      if ((r.sessionId && sessions.has(r.sessionId)) || (r.resumedSession && sessions.has(r.resumedSession))) {
        chain.add(r);
        if (r.sessionId) sessions.add(r.sessionId);
        if (r.resumedSession) sessions.add(r.resumedSession);
        grew = true;
      }
    }
  }
  return [...chain].sort((a, b) => a.startedAtMs - b.startedAtMs);
}

/** The user line of a stored run, as describeRun words a live one. */
export function describeRecord(r: AgentRunRecord, t: OpenTrace | null): { text: string; context: string } {
  const pass = r.passKey !== undefined && r.passKey !== null ? (t ? passLabelOf(t, r.passKey) : (r.passLabel ? shortPassLabel(r.passLabel) : `pass ${r.passKey}`)) : null;
  const frames: [number, number] | null = r.frameStart !== undefined && r.frameEnd !== undefined ? [r.frameStart, r.frameEnd] : null;
  const ctx: RunContext = { passKey: r.passKey ?? null, passLabel: pass, frames, actionId: null, actionLabel: null, frameCount: t?.detail.frames.length ?? 0 };
  return describeRun((r.mode as AgentMode) ?? "chat", ctx, r.prompt);
}

/**
 * Restore a past run's conversation (every run of its session chain) into the open trace's transcript, replacing
 * what is shown; a follow-up then resumes its session. Resolves false when it could not (a run is active, or the
 * events could not be read).
 */
export async function openPastRun(runId: string): Promise<boolean> {
  const t = app.get().trace;
  if (!t) return false;
  const traceId = t.id;
  const conv = agent.get().convs[traceId] ?? emptyConv(traceId);
  if (conv.activeRunId || conv.starting) return false;
  const chain = sessionChain(agent.get().runs, runId);
  if (!chain.length) return false;
  agent.set({ openingRunId: runId, runsError: null });
  let lists: AgentEvent[][];
  try {
    lists = await Promise.all(chain.map((r) => api.getAgentRunEvents(r.runId)));
  } catch (e) {
    agent.set({ openingRunId: null, runsError: errText(e) });
    return false;
  }
  if (app.get().trace !== t || agent.get().convs[traceId]?.activeRunId) {
    agent.set({ openingRunId: null });
    return false;
  }
  const c: Conversation = { ...emptyConv(traceId), items: [] };
  for (const [k, r] of chain.entries()) {
    const d = describeRecord(r, t);
    c.items.push({ kind: "user", id: nextItemId++, runId: r.runId, mode: (r.mode as AgentMode) ?? "chat", text: d.text, context: d.context, at: r.startedAtMs, model: r.model ?? null });
    runTrace.set(r.runId, traceId);
    for (const e of [...lists[k]].sort((a, b) => a.seq - b.seq)) {
      lastSeq.set(e.runId, e.seq);
      applyEvent(c, e, traceId);
    }
    if (r.sessionId) c.sessionId = r.sessionId;
  }
  c.activeRunId = null;
  patchConv(traceId, () => c);
  agent.set({ openingRunId: null, restoredRunId: runId });
  if (agent.get().tab !== "run") setTab("run");
  return true;
}

// ---------------------------------------------------------------------------------------------------------
// Insights of the open trace

/** Content key of an insight list (a reload that returns the same insights changes nothing downstream). */
const listKey = (list: readonly Insight[]) => JSON.stringify(list);

function insightsPatch(list: Insight[], t: OpenTrace | null): Partial<AgentState> {
  const cur = agent.get();
  // same content and same trace: keep every derived object (no timeline / card re-render)
  if (cur.annotations && t && cur.insightsTraceId === t.id && cur.insights.length === list.length && listKey(cur.insights) === listKey(list)) return {};
  const byId = new Map<number, Insight>();
  for (const i of list) byId.set(i.id, cur.insightsById.get(i.id) && listKey([cur.insightsById.get(i.id)!]) === listKey([i]) ? cur.insightsById.get(i.id)! : i);
  const kept = list.map((i) => byId.get(i.id)!);
  const sel = cur.selectedInsightId;
  return {
    insights: kept,
    insightsById: byId,
    annotations: t ? insightAnnotations(kept, { index: t.index, frames: t.detail.frames, durationNs: t.detail.meta.durationNs }) : null,
    selectedInsightId: sel !== null && byId.has(sel) ? sel : null,
  };
}

let insightsGen = 0;
export async function loadInsights(): Promise<void> {
  const t = app.get().trace;
  const gen = ++insightsGen;
  if (!t) {
    agent.set({ insights: [], insightsById: EMPTY_MAP, insightsTraceId: null, annotations: null, selectedInsightId: null });
    return;
  }
  try {
    const list = await api.listInsights(t.id);
    if (gen !== insightsGen || app.get().trace !== t) return;
    agent.set({ ...insightsPatch(list, t), insightsTraceId: t.id, insightsError: null });
  } catch (e) {
    if (gen !== insightsGen) return;
    agent.set({ insightsError: errText(e) });
  }
}

export async function deleteInsight(id: number): Promise<void> {
  const s = agent.get();
  try {
    await api.deleteInsight(id);
  } catch (e) {
    agent.set({ insightsError: errText(e) });
  }
  if (agent.get().insights === s.insights) {
    const list = s.insights.filter((i) => i.id !== id);
    agent.set(insightsPatch(list, app.get().trace));
  }
  void loadInsights();
}

/** Flat spans of an insight in the open trace (cached per insight object). */
const spanCache = new WeakMap<Insight, number[]>();
export function insightSpans(ins: Insight): number[] {
  let v = spanCache.get(ins);
  if (!v) {
    const t = app.get().trace;
    v = t ? scopeSpans(ins.scope, { index: t.index, frames: t.detail.frames, durationNs: t.detail.meta.durationNs }) : [];
    spanCache.set(ins, v);
  }
  return v;
}

export function sortedInsights(list: readonly Insight[]): Insight[] {
  return sortInsights(list);
}

// ---------------------------------------------------------------------------------------------------------
// Insight / evidence → selection and timeline

const ZOOM_PAD = 0.15;

function zoomFrames(fr: [number, number]): void {
  const t = app.get().trace;
  const r = t ? framesTime(t.detail.frames, fr[0], fr[1]) : null;
  if (r) zoomToRange(r[0], r[1], 0.03);
}

/** Select an insight's scope; zoom the timeline to it when `zoom`. */
export function applyScope(scope: InsightScope, zoom: boolean): void {
  const t = app.get().trace;
  if (!t || scope.traceId !== t.id) return;
  if (scope.frameRange) setFrameRange([scope.frameRange.start, scope.frameRange.end]);
  else if (scope.timeRange && (scope.actionId === undefined || scope.actionId === null)) setTimeRange([scope.timeRange.t0Ns, scope.timeRange.t1Ns]);
  if (scope.actionId !== undefined && scope.actionId !== null) {
    selectAction(scope.actionId);
    if (zoom) {
      const a = scope.actionId;
      if (a >= 0 && a < t.index.count) zoomToRange(t.index.start[a], t.index.end[a], ZOOM_PAD);
    } else revealAction(scope.actionId);
  } else if (scope.passKey !== undefined && scope.passKey !== null) selectPass(scope.passKey);
  if (!zoom) return;
  if (scope.timeRange) zoomToRange(scope.timeRange.t0Ns, scope.timeRange.t1Ns, ZOOM_PAD);
  else if (scope.frameRange && (scope.actionId === undefined || scope.actionId === null)) zoomFrames([scope.frameRange.start, scope.frameRange.end]);
}

/** Card click / timeline click: select the insight (panel + timeline) and its scope. */
export function selectInsight(id: number | null, opts: { zoom?: boolean; reveal?: boolean } = {}): void {
  if (id === null) {
    agent.set({ selectedInsightId: null });
    return;
  }
  const ins = agent.get().insightsById.get(id);
  if (!ins) return;
  agent.set({ selectedInsightId: id });
  if (opts.reveal) {
    if (!agent.get().panelOpen) setPanelOpen(true);
    if (agent.get().tab !== "insights") setTab("insights");
  }
  applyScope(ins.scope, opts.zoom ?? false);
}

/** Timeline click on the insights row. */
export function onTimelineInsight(id: number | null): void {
  if (id === null) {
    agent.set({ selectedInsightId: null });
    return;
  }
  selectInsight(id, { reveal: true, zoom: false });
}

const HIGHLIGHT_MS = 6000;
let highlightTimer: ReturnType<typeof setTimeout> | undefined;

/** Evidence chip click: select its pass / action, zoom to its time range (or frames / action), flash its metric. */
export function focusEvidence(ev: Evidence, ins: Insight): void {
  const t = app.get().trace;
  if (!t || ins.scope.traceId !== t.id) return;
  const tg = evidenceTarget(ev, ins.scope);
  agent.set({ selectedInsightId: ins.id });
  if (tg.frames) setFrameRange(tg.frames);
  if (tg.actionId !== null && tg.actionId < t.index.count) selectAction(tg.actionId);
  else if (tg.passKey !== null) selectPass(tg.passKey);
  if (tg.timeRange) zoomToRange(tg.timeRange[0], tg.timeRange[1], ZOOM_PAD);
  else if (tg.actionId !== null && tg.actionId < t.index.count) zoomToRange(t.index.start[tg.actionId], t.index.end[tg.actionId], ZOOM_PAD);
  else if (tg.passKey !== null) {
    // a pass statistic (median over frames): show the selected instance, the frames stay the stats range
    const a = app.get().selection.actionId;
    if (a !== null) zoomToRange(t.index.start[a], t.index.end[a], 0.6);
    else if (tg.frames) zoomFrames(tg.frames);
  } else if (tg.frames) zoomFrames(tg.frames);
  clearTimeout(highlightTimer);
  agent.set({ highlightMetric: tg.metric });
  if (tg.metric) highlightTimer = setTimeout(() => agent.set({ highlightMetric: null }), HIGHLIGHT_MS);
}

/** Frame of the selected action (for labels), or null. */
export function selectedFrame(): number | null {
  const s = app.get();
  return s.trace && s.selection.actionId !== null ? frameOf(s.trace.index, s.selection.actionId) : null;
}

// ---------------------------------------------------------------------------------------------------------
// Init

let inited = false;
let reloadTimer: ReturnType<typeof setTimeout> | undefined;

export function initAgent(): void {
  if (inited) return;
  inited = true;
  events.onAgentEvent(onAgentEvent);
  events.onInsightsChanged((p) => {
    if (p.traceId !== app.get().traceId) return;
    clearTimeout(reloadTimer);
    reloadTimer = setTimeout(() => void loadInsights(), 120);
  });
  let prevTrace = app.get().trace;
  app.subscribe(() => {
    const t = app.get().trace;
    if (t === prevTrace) return;
    prevTrace = t;
    agent.set({ insights: [], insightsById: EMPTY_MAP, insightsTraceId: null, annotations: t ? insightAnnotations([], { index: t.index, frames: t.detail.frames, durationNs: t.detail.meta.durationNs }) : null, selectedInsightId: null, highlightMetric: null, runs: [], runsTraceId: null, runsError: null, restoredRunId: null });
    void loadInsights();
    void loadRuns();
  });
  if (agent.get().panelOpen) onPanelOpened();
}
