// Memory analysis (roadmap item 5, docs/MEMORY_ANALYSIS.md) as the Breakdown tab shows it, for a pass over the
// frame range and for the Selection block's time span: per memory unit the throughput while active vs the GPU's
// calibrated achievable peak ("when accessed, does it reach full speed?"), latency per read measured vs expected
// with the excess attributed to its likely causes, access-pattern indicators and memory stall cycles.

import type { LatencyCause, LatencyPath, MemoryAnalysis, MemPattern, MemUnit } from "../api/types.ts";
import { fmtBig } from "../state/breakdown.ts";
import { formatDuration } from "./format.ts";

/** Decimal bytes: "9.28 GB", "75.0 MB", "512 B". */
export function fmtBytes(b: number | null): string {
  if (b === null || !Number.isFinite(b)) return "–";
  const a = Math.abs(b);
  const s = (x: number) => (x >= 100 ? x.toFixed(0) : x >= 10 ? x.toFixed(1) : x.toFixed(2));
  if (a >= 1e12) return `${s(b / 1e12)} TB`;
  if (a >= 1e9) return `${s(b / 1e9)} GB`;
  if (a >= 1e6) return `${s(b / 1e6)} MB`;
  if (a >= 1e3) return `${s(b / 1e3)} kB`;
  return `${Math.round(b)} B`;
}

/** GB/s → "10.9 TB/s" / "512 GB/s". */
export function fmtRate(gbs: number | null): string {
  if (gbs === null || !Number.isFinite(gbs)) return "–";
  return gbs >= 1000 ? `${(gbs / 1000).toFixed(gbs >= 10000 ? 1 : 2)} TB/s` : `${gbs >= 100 ? gbs.toFixed(0) : gbs.toFixed(1)} GB/s`;
}

const pctText = (v: number | null): string => (v === null || !Number.isFinite(v) ? "–" : v >= 10 || v === 0 ? `${Math.round(v)}%` : `${v.toFixed(1)}%`);

const VERDICT_TEXT: Record<string, string> = {
  full_speed: "full speed",
  bursts: "full speed in bursts",
  below: "below full speed",
  far_below: "far below full speed",
  idle: "idle",
  no_data: "no data",
};

export const ACTIVE_NOTE = (thr: number): string =>
  `Active: an instance of the pass (or the range) in which the unit's limiting counter, as Nsight reports it over the instance, is at least ${thr}% of Nsight's peak. ` +
  `"% of achievable" is the unit's throughput while active divided by the full speed the calibration measured on this GPU ` +
  `(the counter's % of Nsight's peak / the calibrated full-speed %), time-weighted over the active instances; the whisker marks the p90. ` +
  `A unit only has to be at full speed when accessed: a low share of active time is fine.`;

function UnitRow({ u, thr }: { u: MemUnit; thr: number }) {
  const v = u.pctOfAchievable;
  const width = v !== null ? Math.max(0, Math.min(100, v)) : 0;
  const p90 = u.p90PctOfAchievable;
  const split = u.bytesSplit.filter((x) => x.value > 0).map((x) => `${x.label} ${fmtBytes(x.value)}`);
  const title = [
    u.summary,
    "",
    `${u.what}.`,
    `Bytes moved: ${fmtBytes(u.bytes)}${split.length ? ` (${split.join(", ")})` : ""}`,
    `Active ${pctText(u.activePct)} of the time (${formatDuration(u.activeNs)})`,
    u.gbsWhileActive !== null ? `Throughput while active: ${fmtRate(u.gbsWhileActive)}${u.achievableGbs !== null ? ` of ${fmtRate(u.achievableGbs)} achievable` : ""}` : null,
    u.requestedFullSpeed ? `Calibrated full speed: ${u.requestedFullSpeed}` : null,
    `Limiter: ${u.limiter}`,
    u.nsightPctWhileActive !== null ? `Nsight % of peak while active: ${pctText(u.nsightPctWhileActive)}` : null,
    u.calibrated ? null : "Not calibrated on this GPU: % of Nsight's peak instead.",
    "",
    ACTIVE_NOTE(thr),
  ]
    .filter((x) => x !== null)
    .join("\n");
  return (
    <div className={`mem-unit v-${u.verdict}`} title={title}>
      <div className="bd-bar">
        <span className="bd-bar-label">{u.label}</span>
        <span className="bd-track">
          <span className="bd-fill" style={{ width: `${width}%` }} />
          {p90 !== null ? <span className="mem-p90" style={{ left: `${Math.max(0, Math.min(100, p90))}%` }} /> : null}
          <span className="mem-full" />
        </span>
        <span className="bd-val num">{pctText(v)}</span>
      </div>
      <div className="mem-sub dim">
        <span className="mem-verdict">{VERDICT_TEXT[u.verdict] ?? u.verdict}</span> · active {pctText(u.activePct)} · {fmtBytes(u.bytes)}
        {u.gbsWhileActive !== null ? ` · ${fmtRate(u.gbsWhileActive)} while active` : ""}
        {u.calibrated ? "" : " · uncalibrated"}
      </div>
    </div>
  );
}

function Units({ ma }: { ma: MemoryAnalysis }) {
  const thr = ma.activeThresholdPct;
  const busy = ma.units.filter((u) => u.verdict !== "idle" && u.verdict !== "no_data");
  const idle = ma.units.filter((u) => u.verdict === "idle");
  const none = ma.units.filter((u) => u.verdict === "no_data");
  return (
    <section className="bd-section breakable">
      <h3 title={ACTIVE_NOTE(thr)}>
        Units <span className="dim bd-note">% of achievable while active · whisker p90</span>
      </h3>
      {busy.length ? busy.map((u) => <UnitRow key={u.id} u={u} thr={thr} />) : <div className="dim bd-pad">No unit was active.</div>}
      {idle.length ? (
        <div className="dim mem-idle" title={idle.map((u) => u.summary).join("\n")}>
          Idle (active &lt; 1% of the time): {idle.map((u) => `${u.label} (${fmtBytes(u.bytes)})`).join(", ")}
        </div>
      ) : null}
      {none.length ? (
        <div className="dim mem-idle" title={none.map((u) => u.summary).join("\n")}>
          No data: {none.map((u) => u.label).join(", ")}
        </div>
      ) : null}
    </section>
  );
}

const CAUSE_COLORS: Record<string, string> = {
  l1_pipeline: "#d9a441",
  l2_queue: "#c46bd6",
  vram_queue: "#e0605a",
  links: "#5aa9e6",
  bank_conflicts: "#e08a3c",
  filtering: "#7cc576",
};

function causeTip(c: LatencyCause): string {
  return `${c.label}${c.cycles !== null ? `: ≈ ${c.cycles.toFixed(1)} cycles per read${c.sharePct !== null ? ` (${Math.round(c.sharePct)}% of the excess)` : ""}` : ""}${c.estimate ? " (estimate)" : ""}\n${c.evidence}`;
}

function LatencyRow({ p }: { p: LatencyPath }) {
  const m = p.measured;
  const e = p.expected;
  if (p.verdict === "no_reads" || m === null) {
    return (
      <div className="mem-lat" title={p.summary}>
        <div className="bd-kv">
          <span>{p.label}</span>
          <span className="dim">no reads</span>
        </div>
      </div>
    );
  }
  const scale = Math.max(m, e ?? 0) || 1;
  const w = (x: number) => `${Math.max(0, (x / scale) * 100)}%`;
  const inLat = p.causes.filter((c) => c.cycles !== null && c.cycles > 0);
  const outLat = p.causes.filter((c) => c.cycles === null);
  const served = p.served.filter((x) => x.value >= 0.05).map((x) => `${x.label} ${pctText(x.value)}`);
  const levels = p.levels.map((x) => `${x.label} ${Math.round(x.value)}`).join(" / ");
  const head =
    e !== null
      ? `${Math.round(m)} vs ${Math.round(e)}${p.excess !== null && Math.abs(p.excess) >= 0.5 ? ` (${p.excess > 0 ? "+" : ""}${Math.round(p.excess)}, ×${(p.ratio ?? 1).toFixed(2)})` : ""}`
      : `${Math.round(m)}`;
  const title = [
    p.summary,
    "",
    `Measured: Nsight "SM Inst. Latency per … Read", weighted by the read bytes of each sample (${fmtBytes(p.readBytes)}).`,
    e !== null ? `Expected: the calibrated unloaded latency per level (${levels} cycles), weighted by where the reads were served (${served.join(", ")}).` : null,
    p.filteredPct !== null ? `Filtered (bilinear) reads ≈ ${pctText(p.filteredPct)} (estimate from the filter / data stage ratio).` : null,
    ...p.notes,
  ]
    .filter((x) => x !== null)
    .join("\n");
  return (
    <div className={`mem-lat v-${p.verdict}`}>
      <div className="bd-kv" title={title}>
        <span>{p.label}</span>
        <span className="num">
          {head} <span className="dim">cyc</span>
        </span>
      </div>
      {e !== null ? (
        <div className="mem-latbar" title={title}>
          <span className="mem-seg exp" style={{ width: w(Math.min(e, m)) }} title={`Expected ${e.toFixed(1)} cycles`} />
          {inLat.map((c) => (
            <span key={c.id} className="mem-seg" style={{ width: w(c.cycles!), background: CAUSE_COLORS[c.id] ?? "var(--muted)" }} title={causeTip(c)} />
          ))}
          {p.unexplained !== null && p.unexplained >= 0.5 ? <span className="mem-seg unexpl" style={{ width: w(p.unexplained) }} title={`Unexplained: ${p.unexplained.toFixed(1)} cycles per read (no measured cause accounts for it)`} /> : null}
        </div>
      ) : null}
      <div className="mem-sub dim">
        {served.length ? `served ${served.join(" · ")}` : ""}
        {p.filteredPct !== null ? ` · ≈ ${pctText(p.filteredPct)} filtered` : ""}
      </div>
      {inLat.map((c) => (
        <div key={c.id} className="mem-cause" title={causeTip(c)}>
          <i style={{ background: CAUSE_COLORS[c.id] ?? "var(--muted)" }} />
          <span className="ellip">{c.label}</span>
          <span className="num">
            {c.estimate ? "≈ " : ""}
            {c.cycles!.toFixed(c.cycles! >= 10 ? 0 : 1)}
          </span>
        </div>
      ))}
      {p.unexplained !== null && p.unexplained >= 0.5 && inLat.length ? (
        <div className="mem-cause dim" title="Extra cycles no measured cause accounts for">
          <i className="unexpl" />
          <span className="ellip">Unexplained</span>
          <span className="num">{p.unexplained.toFixed(p.unexplained >= 10 ? 0 : 1)}</span>
        </div>
      ) : null}
      {outLat
        .filter((c) => !c.evidence.startsWith("0 warp-cycles"))
        .map((c) => (
          <div key={c.id} className="mem-cause dim" title={causeTip(c)}>
            <i className="out" />
            <span className="ellip">{c.label}</span>
            <span className="num">before issue</span>
          </div>
        ))}
    </div>
  );
}

function Latency({ ma }: { ma: MemoryAnalysis }) {
  return (
    <section className="bd-section breakable">
      <h3 title="Latency per read in SM cycles, measured vs the calibrated expectation. Bar: expected (grey), then the excess split over its likely causes (≈ = estimate), hatched = unexplained.">
        Latency per read <span className="dim bd-note">measured vs expected · ≈ estimate</span>
      </h3>
      {ma.latency.map((p) => (
        <LatencyRow key={p.id} p={p} />
      ))}
    </section>
  );
}

const STATUS_TEXT: Record<string, string> = { ok: "ok", warn: "check", bad: "poor", info: "", no_traffic: "no traffic", not_measurable: "not measurable" };

/** The value and its unit, apart (the unit renders dim and small). */
function patternValue(p: MemPattern): [string, string] {
  if (p.value === null || !Number.isFinite(p.value)) return ["", ""];
  const v = p.value;
  if (p.unit === "bytes") return [fmtBytes(v), ""];
  const s = Math.abs(v) >= 100 ? v.toFixed(0) : Math.abs(v) >= 10 ? v.toFixed(1) : v.toFixed(2);
  if (p.unit.startsWith("%")) return [`${s}%`, p.unit.slice(1).trim()];
  return [s, p.unit];
}

function Patterns({ ma }: { ma: MemoryAnalysis }) {
  const stalls = ma.stalls.filter((s) => s.cycles > 0);
  return (
    <section className="bd-section breakable">
      <h3>
        Access patterns <span className="dim bd-note">hover for the evidence</span>
      </h3>
      {ma.patterns.map((p) => {
        const [v, unit] = patternValue(p);
        return (
          <div key={p.id} className={`mem-pat s-${p.status}`} title={`${p.label}\n${p.text}`}>
            <span className="ellip">{p.label}</span>
            <span className="mem-pat-val">
              <span className="num">{v}</span>
              {unit ? <span className="dim mem-pat-unit"> {unit}</span> : null}
            </span>
            <span className="mem-badge">{STATUS_TEXT[p.status] ?? p.status}</span>
          </div>
        );
      })}
      {stalls.length ? (
        <>
          <div className="bd-subhead" title="Warp-cycles in each memory-related warp state over the scope (PM warps × SM clock × SMs). Throttle states are waits before the instruction issues, so they are not inside the latency per read.">
            Memory stall cycles
          </div>
          {stalls.map((s) => (
            <div key={s.metric} className="bd-kv" title={`${s.metric}: ${s.meaning}`}>
              <span>{s.label}</span>
              <span className="num">{fmtBig(s.cycles)}</span>
            </div>
          ))}
        </>
      ) : null}
    </section>
  );
}

/** The analysis as blocks of the Breakdown's column flow: a head (`title`, verdict line, calibration), then units /
 *  latency / patterns, each its own block. */
export function MemoryBody({ ma, title }: { ma: MemoryAnalysis; title?: React.ReactNode }) {
  const c = ma.calibration;
  const sc = ma.scope;
  const calText = c
    ? `Calibrated: ${c.gpu} (${c.created}${c.gpcMhz ? `, GPC ${Math.round(c.gpcMhz)} MHz` : ""}${c.vramMhz ? `, VRAM ${Math.round(c.vramMhz)} MHz` : ""})`
    : null;
  const calTip = c
    ? `Calibration ${c.source}\n${c.fullSpeed.map((x) => `${x.label}: ${x.value}`).join("\n")}\n\nUnloaded latency (cycles):\n${c.latency
        .filter((l) => l.cycles !== null)
        .map((l) => `${l.access} ${l.level}: ${l.cycles!.toFixed(1)}`)
        .join("\n")}`
    : "";
  return (
    <>
      <div className="bd-section mem-head">
        {title ? <h3>{title}</h3> : null}
        <div className="bd-context">
          <b>{ma.verdict}</b>
        </div>
      <div className="mem-meta dim">
        {calText ? <span title={calTip}>{calText}</span> : <span className="mem-nocal">{ma.calibrationNote ?? "No memory calibration applies."}</span>}
        {ma.clocks.gpcMhz ? <span> · scope at GPC {Math.round(ma.clocks.gpcMhz)} MHz</span> : null}
        <span>
          {" "}
          · {sc.kind === "pass" ? `${sc.instances} instance${sc.instances === 1 ? "" : "s"}, ` : ""}
          {formatDuration(sc.durationNs)}
        </span>
        <span title={EXACT_INPUT_TIP}> · from Nsight's values per {sc.kind === "pass" ? "instance" : "range"}</span>
      </div>
        {ma.notes.length ? <div className="dim mem-notes">{ma.notes.join(" · ")}</div> : null}
      </div>
      <Units ma={ma} />
      <Latency ma={ma} />
      <Patterns ma={ma} />
    </>
  );
}

/** Where the analysis's inputs come from (docs/ALL_METRICS.md "Nsight-exact values"). */
export const EXACT_INPUT_TIP =
  "Inputs: Nsight's value of each metric over each instance (pass) or over the range, never estimated from PM samples. \"Active\" / \"while active\" are per instance with traffic. Calibrated % of achievable, expected latency and the latency split are this app's model on top of Nsight's values.";

/** Loading / error / empty states around MemoryBody. */
export function MemoryState({ ma, fresh, status, error, title }: { ma: MemoryAnalysis | null; fresh: boolean; status: string; error: string | null; title?: React.ReactNode }) {
  if (ma && fresh && (ma.scope.pending ?? 0) > 0)
    return (
      <div className="bd-section mem-head">
        {title ? <h3>{title}</h3> : null}
        <div className="dim bd-pad pending" title={EXACT_INPUT_TIP}>
          … Nsight values loading ({pctText(ma.scope.storedPct)} of {ma.scope.samples} instance{ma.scope.samples === 1 ? "" : "s"} × inputs stored)
        </div>
      </div>
    );
  if (ma && fresh) return <MemoryBody ma={ma} title={title} />;
  const msg = status === "error" ? <div className="err-inline bd-pad">Memory analysis failed: {error}</div> : <div className="dim bd-pad">{status === "loading" ? "Loading the memory analysis…" : ""}</div>;
  return (
    <div className="bd-section mem-head">
      {title ? <h3>{title}</h3> : null}
      {msg}
    </div>
  );
}
