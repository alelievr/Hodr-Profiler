// Mock of the in-app Claude runner (docs/AGENT.md "Agent runner"): agent_status / agent_login / agent_run /
// agent_cancel / list_insights / delete_insight and the "agent-event" / "insights-changed" events. A run replays
// the recorded live run (mockAgentData.ts) with realistic delays, retargeted at the requested pass; its insights
// are stored like the app's report_insight would. Pure TS (no DOM), used by mock.ts and the self-test.

import type { AgentEvent, AgentRunRecord, AgentRunRequest, AgentStatus, Evidence, Insight, InsightsChanged, TraceId } from "./types.ts";
import { RECORDED_EVENTS, RECORDED_INSIGHTS } from "./mockAgentData.ts";

/** What the mock agent needs to know about a mock trace. */
export interface MockAgentTrace {
  id: TraceId;
  durationNs: number;
  /** Frame start / end ns, frame order. */
  frames: { startNs: number; endNs: number }[];
  passLabel(passKey: number): string | null;
  /** The pass with the largest median GPU time (the "slow pass" of the seeded insights). */
  heaviestPass(): number;
  /** A GPU-idle interval between two frames, or null. */
  idleGap(): [number, number] | null;
}

type Emit = (event: "agent-event" | "insights-changed", payload: AgentEvent | InsightsChanged) => void;

const status: AgentStatus = {
  cliFound: true,
  cliPath: "C:/Users/me/.local/bin/claude.exe",
  version: "2.1.319 (Claude Code)",
  loggedIn: true,
  email: "dev@example.com",
  authMethod: "claude.ai",
  loginInProgress: false,
  error: null,
};

/** Test / demo hook: change the CLI state (e.g. logged out, CLI missing). */
export function setMockAgentStatus(patch: Partial<AgentStatus>): void {
  Object.assign(status, patch);
}

let speed = 1;
/** Test hook: delay multiplier for replayed runs (0 = as fast as timers allow). */
export function setMockAgentSpeed(k: number): void {
  speed = Math.max(0, k);
}

const insights = new Map<TraceId, Insight[]>();
const seeded = new Set<TraceId>();
let nextInsightId = 1;

interface MockRun {
  id: string;
  traceId: TraceId;
  seq: number;
  timers: ReturnType<typeof setTimeout>[];
  done: boolean;
}
const runs = new Map<string, MockRun>();
let nextRun = 1;
/** Every run's record and emitted events (list_agent_runs / get_agent_run_events). */
const records = new Map<string, AgentRunRecord>();
const runEvents = new Map<string, AgentEvent[]>();


function retarget(ins: Insight, tr: MockAgentTrace, passKey: number, frames: { start: number; end: number }): Insight {
  const label = tr.passLabel(passKey) ?? `pass ${passKey}`;
  const ev = (e: Evidence): Evidence => ({ ...e, passKey, frames: { ...frames } });
  return {
    ...ins,
    title: ins.title.replace(/LockColor/g, label),
    finding: ins.finding.replace(/Pass 2\b/g, `Pass ${passKey} (${label})`),
    scope: { traceId: tr.id, passKey, frameRange: { ...frames } },
    evidence: ins.evidence.map(ev),
    fixCandidates: [...ins.fixCandidates],
    sourceRefs: ins.sourceRefs.map((r) => ({ ...r })),
    headroom: ins.headroom ? { ...ins.headroom } : undefined,
  };
}

function framesOf(tr: MockAgentTrace, req?: { frameStart?: number; frameEnd?: number }): { start: number; end: number } {
  const n = tr.frames.length;
  if (req && req.frameStart !== undefined && req.frameEnd !== undefined) return { start: req.frameStart, end: req.frameEnd };
  return { start: 0, end: Math.max(0, Math.min(2, n - 1)) };
}

/** Seed the first mock trace with the recorded insights (retargeted) plus an idle-gap insight. */
function seed(tr: MockAgentTrace): void {
  if (seeded.has(tr.id)) return;
  seeded.add(tr.id);
  if (tr.id !== 1) return;
  const pk = tr.heaviestPass();
  const fr = framesOf(tr);
  const list = insights.get(tr.id) ?? [];
  const now = Date.now();
  RECORDED_INSIGHTS.forEach((r, i) => list.push({ ...retarget(r, tr, pk, fr), id: nextInsightId++, runId: "run-seed", createdAtMs: now - 3_600_000 + i * 9000 }));
  // source refs as report_insight stores them: a hot line of a shader embedded in the trace, a repo file
  if (list[0]) {
    list[0].sourceRefs = [
      { file: "oitSpinlock.frag.glsl", line: 87, note: "spin-lock loop: the hottest line", origin: "trace", lineText: "if(old == 0u)" },
      { file: "shaders/transparency/render.hlsl", line: 12, note: "engine OIT pass (example reference)", origin: "repo" },
    ];
  }
  const gap = tr.idleGap();
  if (gap) {
    const us = (gap[1] - gap[0]) / 1000;
    list.push({
      id: nextInsightId++,
      runId: "run-seed",
      createdAtMs: now - 3_500_000,
      title: `GPU idle for ${us.toFixed(1)} µs between frames 1 and 2`,
      finding: `No queue has work for ${us.toFixed(1)} µs before frame 2 starts: the frame is CPU / present bound here, not GPU bound. Shaving GPU passes will not shorten this frame.`,
      category: "idle_gap",
      severity: "medium",
      scope: { traceId: tr.id, frameRange: { start: 1, end: 2 }, timeRange: { t0Ns: gap[0], t1Ns: gap[1] } },
      evidence: [{ kind: "gap", t0Ns: gap[0], t1Ns: gap[1], value: Math.round(us * 100) / 100, unit: "us", actual: Math.round(us * 100) / 100, tolerance: 1 }],
      confidence: "high",
      fixCandidates: ["Check the CPU timeline of the submit thread around this gap (frame pacing / fence waits)", "Submit the next frame's early passes before waiting on the previous present"],
      sourceRefs: [{ file: "src/renderer/frame_graph.cpp", line: 412, note: "submit + present loop (example reference)", origin: "unresolved" }],
      docCitation: "NVIDIA P3 triage: frame-level idle time",
    });
  }
  insights.set(tr.id, list);
}

export function mockAgentStatus(): AgentStatus {
  return { ...status };
}

export function mockAgentLogin(): void {
  if (status.loginInProgress || !status.cliFound) return;
  status.loginInProgress = true;
  setTimeout(() => {
    status.loginInProgress = false;
    status.loggedIn = true;
  }, 1500 * Math.max(0.01, speed));
}

export function mockListInsights(tr: MockAgentTrace): Insight[] {
  seed(tr);
  return (insights.get(tr.id) ?? []).map((i) => structuredClone(i));
}

/** Delete an insight; returns its trace (the caller emits insights-changed). */
export function mockDeleteInsight(id: number): TraceId {
  for (const [traceId, list] of insights) {
    const k = list.findIndex((i) => i.id === id);
    if (k >= 0) {
      list.splice(k, 1);
      return traceId;
    }
  }
  throw new Error(`No insight ${id}.`);
}

/** list_agent_runs: newest first ("running" runs that are not active any more are "interrupted"). */
export function mockListAgentRuns(traceId: TraceId): AgentRunRecord[] {
  return [...records.values()]
    .filter((r) => r.traceId === traceId)
    .sort((a, b) => b.startedAtMs - a.startedAtMs || (b.runId > a.runId ? 1 : -1))
    .map((r) => ({ ...r, status: r.status === "running" && !runs.has(r.runId) ? "interrupted" : r.status }));
}

/** get_agent_run_events: the run's events as emitted. */
export function mockAgentRunEvents(runId: string): AgentEvent[] {
  const ev = runEvents.get(runId);
  if (!ev) throw new Error(`No agent run ${runId}.`);
  return ev.map((e) => structuredClone(e));
}

/** Start a run: validates like agent_run, then replays the recorded events (retargeted) through `emit`. */
export function mockAgentRun(req: AgentRunRequest, tr: MockAgentTrace, emit: Emit): string {
  seed(tr);
  if (!req || typeof req.traceId !== "number") throw new Error("agent_run: traceId required");
  if (req.mode === "why_slow" && req.passKey === undefined) throw new Error("why_slow needs a passKey.");
  if (req.mode === "chat" && !req.prompt?.trim()) throw new Error("chat needs a prompt.");
  for (const r of runs.values()) if (r.traceId === req.traceId && !r.done) throw new Error(`A run is already active on trace ${req.traceId}.`);
  const run: MockRun = { id: `run-mock-${nextRun++}`, traceId: tr.id, seq: 0, timers: [], done: false };
  runs.set(run.id, run);
  const sessionId = req.sessionId ?? `mock-session-${run.id}`;
  const rec: AgentRunRecord = {
    runId: run.id,
    traceId: tr.id,
    mode: req.mode,
    prompt: req.prompt?.trim() || undefined,
    passKey: req.passKey,
    passLabel: req.passKey !== undefined ? (tr.passLabel(req.passKey) ?? undefined) : undefined,
    frameStart: req.frameStart,
    frameEnd: req.frameEnd,
    resumedSession: req.sessionId,
    startedAtMs: Date.now(),
    status: "running",
    insights: 0,
  };
  records.set(run.id, rec);
  runEvents.set(run.id, []);
  const send = (e: Omit<AgentEvent, "runId" | "seq">) => {
    if (run.done) return;
    const ev = { ...e, runId: run.id, seq: run.seq++, traceId: tr.id, mode: req.mode, passKey: req.passKey, sessionId: e.sessionId ?? sessionId } as AgentEvent;
    runEvents.get(run.id)?.push(structuredClone(ev));
    rec.sessionId = ev.sessionId;
    if (e.kind === "insight") rec.insights++;
    if (e.kind === "init") rec.model = typeof e.text === "string" ? e.text : undefined;
    emit("agent-event", ev);
    if (e.kind === "done" || e.kind === "error") {
      run.done = true;
      runs.delete(run.id);
      Object.assign(rec, { status: e.kind === "done" ? "done" : e.errorKind === "cancelled" ? "cancelled" : "error", endedAtMs: Date.now(), costUsd: e.costUsd, durationMs: e.durationMs ?? Date.now() - rec.startedAtMs, numTurns: e.numTurns, errorKind: e.errorKind });
    }
  };
  const at = (ms: number, fn: () => void) => run.timers.push(setTimeout(fn, ms * speed));

  if (!status.cliFound) {
    at(10, () => send({ kind: "error", errorKind: "cli_not_found", text: "Claude Code CLI not found. Install it or set claudePath in Settings." }));
    return run.id;
  }
  if (!status.loggedIn) {
    at(300, () => send({ kind: "error", errorKind: "auth", text: "Not logged in · Please run /login" }));
    return run.id;
  }
  const passKey = req.passKey ?? tr.heaviestPass();
  const frames = framesOf(tr, req);
  const label = tr.passLabel(passKey) ?? `pass ${passKey}`;
  let t = 120;
  const step = (ms: number, fn: () => void) => {
    t += ms;
    at(t, fn);
  };
  const init = RECORDED_EVENTS[0];
  step(0, () => send({ ...init, detail: init.detail ? structuredClone(init.detail) : undefined }));
  step(500, () => send({ kind: "thinking", text: `The user asks about ${label}. Start with pass_stats over frames ${frames.start}–${frames.end}, then the breakdown, the occupancy limiter and the shader hotspots.` }));

  if (req.mode === "chat") {
    step(900, () => send({ kind: "tool_use", toolName: "get_selection", toolUseId: "toolu_mock_sel", toolInput: {} }));
    step(250, () => send({ kind: "tool_result", toolUseId: "toolu_mock_sel", resultPreview: `{"trace":${tr.id},"frames":{"start":${frames.start},"end":${frames.end}},"pass":{"key":${passKey},"label":"${label}"}}` }));
    const answer = `You asked: *${req.prompt}*\n\nIn this mock backend I can only replay a recorded run. With the real CLI, I would answer from the profile store (pass **${label}**, frames ${frames.start}–${frames.end}) and cite the values I used:\n\n- \`pass_stats\` for the GPU time\n- \`pass_breakdown\` for the stall mix\n- \`shader_hotspots\` for the hot lines`;
    step(700, () => send({ kind: "text", text: answer }));
    step(200, () => send({ kind: "done", text: answer, costUsd: 0.031, durationMs: Math.round(t), numTurns: 2, detail: { subtype: "success", stopReason: "end_turn" } }));
    return run.id;
  }

  const delay: Record<string, number> = { tool_use: 650, tool_result: 380, insight: 160, text: 900, done: 250 };
  for (const e0 of RECORDED_EVENTS.slice(1)) {
    const e = structuredClone(e0) as Omit<AgentEvent, "runId" | "seq">;
    if (e.toolInput && typeof e.toolInput === "object") {
      const ti = e.toolInput as Record<string, unknown>;
      if ("pass_key" in ti) ti.pass_key = passKey;
      if ("trace" in ti) ti.trace = tr.id;
      if ("frame_start" in ti) ti.frame_start = frames.start;
      if ("frame_end" in ti) ti.frame_end = frames.end;
    }
    if (e.kind === "insight" && e.insight) {
      const src = e.insight;
      step(delay.insight, () => {
        const ins: Insight = { ...retarget(src, tr, passKey, frames), id: nextInsightId++, runId: run.id, createdAtMs: Date.now() };
        const list = insights.get(tr.id) ?? [];
        list.push(ins);
        insights.set(tr.id, list);
        send({ kind: "insight", text: ins.title, insight: structuredClone(ins) });
        emit("insights-changed", { traceId: tr.id });
      });
      continue;
    }
    if (e.kind === "done") e.durationMs = Math.round(t * speed);
    if (e.kind === "text" || e.kind === "done") e.text = (e.text ?? "").replace(/Pass 2\b/g, `Pass ${passKey} (${label})`);
    step(delay[e.kind] ?? 300, () => send(e));
  }
  return run.id;
}

export function mockAgentCancel(runId: string, emit: Emit): void {
  const run = runs.get(runId);
  if (!run || run.done) return;
  for (const t of run.timers) clearTimeout(t);
  const rec = records.get(run.id);
  const ev: AgentEvent = { runId: run.id, seq: run.seq++, traceId: run.traceId, mode: rec?.mode, passKey: rec?.passKey, kind: "error", errorKind: "cancelled", text: "Run cancelled." };
  runEvents.get(run.id)?.push(structuredClone(ev));
  emit("agent-event", ev);
  run.done = true;
  runs.delete(run.id);
  if (rec) Object.assign(rec, { status: "cancelled", errorKind: "cancelled", endedAtMs: Date.now(), durationMs: Date.now() - rec.startedAtMs });
}

/** Test hook: ids of the runs still active. */
export function mockActiveRuns(): string[] {
  return [...runs.keys()];
}
