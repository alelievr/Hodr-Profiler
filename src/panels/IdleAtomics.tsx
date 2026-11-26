// GPU idle totals and the atomics analysis (docs/GPU_IDLE_AND_ATOMICS.md) as the panels show them: the "GPU idle"
// line of the Selected range statistics panel, the "GPU idle" and "Atomics" sections of the Breakdown tab (pass and
// frame-range Selection block).

import { scopeOf } from "../state/selRange.ts";
import { useMemo } from "react";
import type { AtomicsAnalysis, AtomUnit } from "../api/types.ts";
import { CPU_SIDE_NOTE, IDLE_OUTLIER_FACTOR } from "../api/types.ts";
import { useApp } from "../state/hooks.ts";
import { zoomToRange } from "../state/actions.ts";
import { fmtBig } from "../state/breakdown.ts";
import { idleTotals, type ActivityScene, type IdleTotals } from "../timeline/activity.ts";
import { formatDuration } from "./format.ts";
import { fmtBytes, fmtRate } from "./MemoryAnalysis.tsx";

const pct = (v: number | null | undefined): string => (v === null || v === undefined || !Number.isFinite(v) ? "–" : v >= 10 || v === 0 ? `${Math.round(v)}%` : v >= 0.1 ? `${v.toFixed(1)}%` : `${v.toFixed(2)}%`);
/** GB/s, small rates in MB/s ("0.02 GB/s" reads as nothing). */
const rate = (gbs: number): string => (gbs > 0 && gbs < 0.1 ? `${(gbs * 1000).toFixed(gbs < 0.01 ? 2 : 1)} MB/s` : fmtRate(gbs));
const plural = (n: number, w: string) => `${n} ${w}${n === 1 ? "" : "s"}`;

/** A bar row (label, fill % of its track, value) with a dim line under it. */
function BarRow({ label, width, value, sub, title, fill }: { label: string; width: number; value: string; sub?: React.ReactNode; title: string; fill?: string }) {
  return (
    <div className="mem-unit" title={title}>
      <div className="bd-bar">
        <span className="bd-bar-label">{label}</span>
        <span className="bd-track">
          <span className={`bd-fill${fill ? ` ${fill}` : ""}`} style={{ width: `${Math.max(0, Math.min(100, width))}%` }} />
        </span>
        <span className="bd-val num">{value}</span>
      </div>
      {sub ? <div className="mem-sub dim">{sub}</div> : null}
    </div>
  );
}

// ------------------------------------------------------------------------------------------------
// GPU idle
// ------------------------------------------------------------------------------------------------

const IDLE_TIP =
  "Idle between submits: no queue submit runs (the GPU waits for the next submission). Idle inside submits: a submit runs " +
  `but no action of it (gaps between draws / dispatches / copies). Outliers: gaps longer than ${IDLE_OUTLIER_FACTOR}× the median ` +
  `inter-submit gap. Outside-app bursts: engine activity where no action of the app runs.\n\n${CPU_SIDE_NOTE}`;

function useIdle(t0: number | null, t1: number | null): { sc: ActivityScene; tot: IdleTotals } | null {
  const sc = useApp((s) => s.gpuActivity);
  return useMemo(() => (sc && t0 !== null && t1 !== null && t1 > t0 ? { sc, tot: idleTotals(sc, t0, t1) } : null), [sc, t0, t1]);
}

const gapDur = (sc: ActivityScene, i: number) => sc.gapEnd[i] - sc.gapStart[i];

function zoomGap(sc: ActivityScene, i: number): void {
  const d = gapDur(sc, i);
  zoomToRange(sc.gapStart[i] - d, sc.gapEnd[i] + d, 0);
}

function longestText(sc: ActivityScene, tot: IdleTotals): string | null {
  if (tot.longest < 0) return null;
  const d = gapDur(sc, tot.longest);
  const med = sc.stats.medianGapNs;
  return `${formatDuration(d)}${med ? ` (${(d / med).toFixed(1)}× median)` : ""}`;
}

/** One line for the Selected range statistics panel: GPU idle totals over [t0, t1]. */
export function IdleLine({ t0, t1 }: { t0: number | null; t1: number | null }) {
  const r = useIdle(t0, t1);
  if (!r) return null;
  const { sc, tot } = r;
  const span = tot.spanNs;
  const longest = longestText(sc, tot);
  const isOutlier = tot.longest >= 0 && sc.gapOutlier[tot.longest] === 1;
  return (
    <div className="idle-line" title={IDLE_TIP} data-testid="idle-line">
      <b>GPU idle</b>
      <span>
        between submits <span className="num">{formatDuration(tot.betweenNs)}</span>
        <span className="dim"> ({pct((tot.betweenNs / span) * 100)}, {plural(tot.betweenCount, "gap")})</span>
      </span>
      <span>
        inside submits <span className="num">{formatDuration(tot.insideNs)}</span>
        <span className="dim"> ({plural(tot.insideCount, "gap")})</span>
      </span>
      {longest ? (
        <span>
          longest{" "}
          <button type="button" className={`link num${isOutlier ? " idle-outlier" : ""}`} title="Zoom the timeline to this gap" onClick={() => zoomGap(sc, tot.longest)}>
            {longest}
          </button>
        </span>
      ) : null}
      {tot.outliers.length ? (
        <span className="idle-outlier">
          {plural(tot.outliers.length, "outlier")} &gt; {IDLE_OUTLIER_FACTOR}× median
        </span>
      ) : null}
      {tot.bursts ? (
        <span className="dim">
          · outside app {plural(tot.bursts, "burst")}
          {tot.burstsElsewhere ? `, ${tot.burstsElsewhere} away from submits` : ""}
          {tot.preemptSpans ? ` · preemption ${tot.preemptSpans}` : ""}
        </span>
      ) : null}
    </div>
  );
}

/** "GPU idle" section of the Breakdown Selection block. */
export function IdleSection({ t0, t1 }: { t0: number | null; t1: number | null }) {
  const r = useIdle(t0, t1);
  if (!r) return null;
  const { sc, tot } = r;
  const span = tot.spanNs;
  const longest = longestText(sc, tot);
  const bar = (label: string, ns: number, n: number, tip: string) => (
    <BarRow label={label} width={(ns / span) * 100} value={formatDuration(ns)} fill="idle-fill" title={tip} sub={`${pct((ns / span) * 100)} of the span · ${plural(n, "gap")}`} />
  );
  return (
    <section className="bd-section idle-section" data-testid="idle-section">
      <h3 title={IDLE_TIP}>
        GPU idle <span className="dim bd-note">of {formatDuration(span)} · no CPU-side data</span>
      </h3>
      {bar("Between submits", tot.betweenNs, tot.betweenCount, "No queue submit runs: the GPU waits for the next submission")}
      {bar("Inside submits", tot.insideNs, tot.insideCount, "A submit runs but none of its actions (between draws / dispatches / copies)")}
      {longest ? (
        <div className="bd-kv">
          <span>Longest gap</span>
          <button type="button" className={`link num${sc.gapOutlier[tot.longest] ? " idle-outlier" : ""}`} title="Zoom the timeline to this gap" onClick={() => zoomGap(sc, tot.longest)}>
            {longest}
          </button>
        </div>
      ) : null}
      {sc.stats.outlierThresholdNs !== null ? (
        <div className="bd-kv" title={`Gaps longer than ${IDLE_OUTLIER_FACTOR}× the trace's median inter-submit gap (${formatDuration(sc.stats.medianGapNs ?? 0)}); hatched in orange on the queue rows.`}>
          <span>Outliers &gt; {formatDuration(sc.stats.outlierThresholdNs)}</span>
          <span className={`num${tot.outliers.length ? " idle-outlier" : ""}`}>
            {tot.outliers.length
              ? tot.outliers
                  .slice(0, 4)
                  .map((i) => formatDuration(gapDur(sc, i)))
                  .join(", ") + (tot.outliers.length > 4 ? ` +${tot.outliers.length - 4}` : "")
              : "none"}
          </span>
        </div>
      ) : null}
      {tot.bursts || tot.preemptSpans ? (
        <div className="bd-kv" title="Engine activity where none of the app's actions run (row &quot;GPU outside app&quot; under the queues)">
          <span>Outside-app activity</span>
          <span className="num">
            {plural(tot.bursts, "burst")} · {formatDuration(tot.burstNs)}
            {tot.burstsElsewhere ? ` · ${tot.burstsElsewhere} away from submits` : ""}
            {tot.burstsPeriodic ? ` · ${tot.burstsPeriodic} periodic` : ""}
            {tot.preemptSpans ? ` · ${tot.preemptSpans} preemption` : ""}
          </span>
        </div>
      ) : null}
      <div className="idle-note">{CPU_SIDE_NOTE}</div>
    </section>
  );
}

// ------------------------------------------------------------------------------------------------
// Atomics
// ------------------------------------------------------------------------------------------------

/** The zero rule (model::atom_zero): bytes / cycles < 0.5, percentages < 0.05 show as 0 and are not listed. */
export function atomZero(x: number | null | undefined, unit: "bytes" | "cycles" | "%"): boolean {
  if (x === null || x === undefined || !Number.isFinite(x)) return true;
  return Math.abs(x) < (unit === "%" ? 0.05 : 0.5);
}

const UNIT_VERDICT: Record<string, string> = {
  saturated: "saturated while active",
  bursts: "saturated in bursts",
  busy: "busy",
  light: "light",
  idle: "idle",
  no_data: "no data",
};

const ATOM_TIP =
  "Global / surface atomics and reductions leave L1TEX for L2 and are resolved in L2's atomic unit; shared-memory " +
  "atomics run in the SM's shared-memory data stage (bank conflicts replay wavefronts). Stall cycles are all warps " +
  "stalled for that reason in the scope, atomics among them.";

function UnitBar({ u }: { u: AtomUnit }) {
  const w = u.busyPct ?? 0;
  return (
    <div className={`mem-unit atom-u-${u.verdict}`} title={`${u.label}: the L2 atomic stage is active ${pct(u.busyPct)} of the L2 cycles in the scope (time-weighted); while active (samples ≥ 5%) ${pct(u.whileActivePct)}, p90 ${pct(u.p90WhileActivePct)}.`}>
      <div className="bd-bar">
        <span className="bd-bar-label">{u.label}</span>
        <span className="bd-track">
          <span className="bd-fill" style={{ width: `${Math.max(0, Math.min(100, w))}%` }} />
          {u.p90WhileActivePct !== null ? <span className="mem-p90" style={{ left: `${Math.max(0, Math.min(100, u.p90WhileActivePct))}%` }} /> : null}
        </span>
        <span className="bd-val num">{pct(u.busyPct)}</span>
      </div>
      <div className="mem-sub dim">
        <span className="mem-verdict">{UNIT_VERDICT[u.verdict] ?? u.verdict}</span> · % of L2 cycles busy
        {u.whileActivePct !== null ? ` · ${pct(u.whileActivePct)} while active (${pct(u.activePct)} of the time)` : ""}
      </div>
    </div>
  );
}

function AtomicsBody({ an, note }: { an: AtomicsAnalysis; note: string }) {
  const traffic = an.traffic.filter((t) => !atomZero(t.bytes, "bytes"));
  const units = an.l2.filter((u) => !atomZero(u.busyPct, "%"));
  const stalls = an.stalls.filter((s) => !atomZero(s.cycles, "cycles"));
  const sh = an.shared;
  const showShared = sh !== null && !atomZero(sh.requestedBytes, "bytes");
  const hits = [
    ["video memory", an.vidl2HitPct],
    ["system memory", an.sysl2HitPct],
  ].filter((x): x is [string, number] => x[1] !== null && !atomZero(x[1] as number, "%"));
  const stallMax = Math.max(1, ...stalls.map((s) => s.cycles));
  return (
    <section className={`bd-section atom-section atom-${an.verdictKind}`} data-testid="atomics-section">
      <h3 title={ATOM_TIP}>
        Atomics <span className="dim bd-note">{note}</span>
      </h3>
      <div className="bd-context">
        <b>{an.verdict}</b>
      </div>
      {traffic.length ? (
        <div className="bd-subhead">
          Traffic · {fmtBytes(an.totalBytes)}
          {an.globalIncludesSurface ? " (the global counter includes the surface atomics)" : ""}
        </div>
      ) : null}
      {traffic.map((t) => (
        <BarRow
          key={t.id}
          label={t.label}
          width={t.sharePct}
          value={fmtBytes(t.bytes)}
          title={`${t.label}: ${fmtBytes(t.bytes)}, ${rate(t.gbps)} over the scope; traffic in ${pct(t.activePct)} of the samples`}
          sub={`${pct(t.sharePct)} of the atomic bytes · ${rate(t.gbps)} · in ${pct(t.activePct)} of the samples`}
        />
      ))}
      {units.length ? <div className="bd-subhead">L2 atomic unit · % of L2 cycles busy</div> : null}
      {units.map((u) => (
        <UnitBar key={u.id} u={u} />
      ))}
      {hits.map(([what, v]) => (
        <div key={what} className="bd-kv" title="Share of the L2 sector lookups from L1TEX atomics / reductions that hit">
          <span>L2 hit rate for atomics ({what})</span>
          <span className="num">{pct(v)}</span>
        </div>
      ))}
      {showShared ? (
        <>
          <div className="bd-subhead">Shared-memory atomics · {fmtBytes(sh.requestedBytes)} requested</div>
          {sh.conflictsPerRequest !== null ? (
            <div className="bd-kv" title="Shared-memory bank conflicts per ATOMS request (each conflict replays a data-stage wavefront); ≥ 0.25 costs throughput, ≥ 1 is heavy">
              <span>Bank conflicts per request</span>
              <span className={`num${sh.conflictsPerRequest >= 0.25 ? " idle-outlier" : ""}`}>{sh.conflictsPerRequest < 0.0005 ? "0" : sh.conflictsPerRequest.toPrecision(sh.conflictsPerRequest >= 10 ? 3 : 2)}</span>
            </div>
          ) : null}
          {sh.overheadPct !== null && !atomZero(sh.overheadPct, "%") ? (
            <BarRow
              label="Overhead"
              width={sh.overheadPct}
              value={pct(sh.overheadPct)}
              title={`Data-stage bytes beyond the requested ones (whole 128-byte wavefronts for partial / single-lane requests, plus conflict replays): ${fmtBytes(sh.overheadBytes)} of ${fmtBytes(sh.dataStageBytes)}`}
              sub={`of the data-stage bytes (${fmtBytes(sh.dataStageBytes)})${sh.conflictSharePct !== null && !atomZero(sh.conflictSharePct, "%") ? ` · bank conflicts ${pct(sh.conflictSharePct)}` : ""}`}
            />
          ) : null}
          {sh.dataStagePct !== null && !atomZero(sh.dataStagePct, "%") ? (
            <div className="bd-kv" title="Share of the shared-memory data stage's peak used by atomics (time-weighted; while active = samples with atomic traffic)">
              <span>Data stage busy with atomics</span>
              <span className="num">
                {pct(sh.dataStagePct)}
                {sh.dataStageWhileActivePct !== null ? ` · ${pct(sh.dataStageWhileActivePct)} while active` : ""}
              </span>
            </div>
          ) : null}
        </>
      ) : null}
      {stalls.length ? <div className="bd-subhead">Stall cycles · all causes in the scope</div> : null}
      {stalls.map((s) => (
        <div key={s.metric} className="bd-bar" title={`${s.metric}: ${s.meaning}`}>
          <span className="bd-bar-label">{s.label}</span>
          <span className="bd-track">
            <span className="bd-fill atom-stall" style={{ width: `${(s.cycles / stallMax) * 100}%` }} />
          </span>
          <span className="bd-val num">{fmtBig(s.cycles)}</span>
        </div>
      ))}
      {an.notes
        .filter((n) => !n.startsWith("Global / surface atomics are counted") && !n.startsWith("Only ") && !n.includes("includes surface atomics"))
        .map((n) => (
          <div key={n} className="dim bd-hint">
            {n}
          </div>
        ))}
      <div className="dim bd-hint" title="Inputs: Nsight's value of each metric over each instance (pass) or over the range; never estimated from PM samples. Busy / while-active shares are per instance with traffic.">
        From Nsight's values per {an.scope.kind === "pass" ? "instance" : "range"}
      </div>
    </section>
  );
}

/** The atomics section of a scope: hidden without atomic traffic (and while the first result loads). */
export function AtomicsState({ an, fresh, status, error, note }: { an: AtomicsAnalysis | null; fresh: boolean; status: string; error: string | null; note: string }) {
  if (status === "error" && !fresh) return <div className="err-inline bd-pad">Atomics analysis failed: {error}</div>;
  if (an && fresh && (an.scope.pending ?? 0) > 0)
    return (
      <div className="dim bd-pad pending" title="Atomics need Nsight's value of each input over each instance; no estimate is shown meanwhile.">
        Atomics: … Nsight values loading ({pct(an.scope.storedPct)} stored)
      </div>
    );
  if (!an || !fresh || !an.hasTraffic) return null;
  return <AtomicsBody an={an} note={note} />;
}

/** The selected pass's atomics over the frame range. */
export function PassAtomics({ passKey }: { passKey: number }) {
  const timeRange = useApp((s) => s.timeRange);
  const frameRange = useApp((s) => s.frameRange);
  const scope = scopeOf({ timeRange, frameRange });
  const range = scope?.frames ?? null;
  const an = useApp((s) => s.atomPass);
  const status = useApp((s) => s.atomPassStatus);
  const error = useApp((s) => s.atomPassError);
  const sc = an?.scope;
  const fresh = !!sc && sc.kind === "pass" && sc.passKey === passKey && sc.frameStart === (range?.[0] ?? null) && sc.frameEnd === (range?.[1] ?? null);
  const note = `this pass over ${scope?.window ? "its instances overlapping the selection" : scope ? "the selected frames" : "all frames"}`;
  return <AtomicsState an={an} fresh={fresh} status={status} error={error} note={note} />;
}

/** The frame range span's atomics (Selection block). */
export function RangeAtomics({ span }: { span: [number, number] | null }) {
  const an = useApp((s) => s.atomRange);
  const status = useApp((s) => s.atomRangeStatus);
  const error = useApp((s) => s.atomRangeError);
  const fresh = an !== null && span !== null && an.scope.kind === "range" && an.scope.t0Ns === span[0] && an.scope.t1Ns === span[1];
  return <AtomicsState an={an} fresh={fresh} status={status} error={error} note="all work in the span" />;
}
