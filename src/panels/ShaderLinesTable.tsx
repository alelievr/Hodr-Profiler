// Every line with data of one shader over the analysis window (get_shader_lines): samples, top stall and, in
// shader-profiling captures, Nsight's SASS counters per line (executed instructions, active threads per warp =
// divergence). Values are Nsight's; the one derived column says so. Fetched on open, sortable; not virtualised (a
// shader has at most a few hundred lines with data).

import { ColResize, fixedTable, useColWidths } from "./ColResize.tsx";
import { useEffect, useState } from "react";
import { api } from "../api/client.ts";
import { predOnThreadsPerWarp, type SassCounters, type ShaderLineSort, type ShaderLines, type StallType, type TraceId } from "../api/types.ts";
import { formatCount } from "./format.ts";
import { SourceLineLink } from "./SourceLineLink.tsx";

/** Lines fetched per shader (sorted server-side). */
export const SHADER_LINES_SHOWN = 500;
/** Active threads per warp under this many reads as divergent (32-thread warps). */
export const DIVERGENT_THREADS = 16;

const SORTS: { id: ShaderLineSort; label: string; tip: string }[] = [
  { id: "samples", label: "samples", tip: "Most shader-profiler samples first" },
  { id: "inst_executed", label: "executed", tip: "Most executed warp instructions first (Nsight inst_executed)" },
  { id: "divergence", label: "divergence", tip: "Fewest active threads per warp first (Nsight active_threads_per_warp)" },
  { id: "line", label: "line", tip: "In code order" },
];

const SL_TABLE = "shaderLines";
const SL_KEYS = ["line", "code", "samples", "stall", "executed", "active", "pred"];
const rsSl = (col: string, label?: string) => <ColResize table={SL_TABLE} col={col} label={label} />;

export function formatSassShort(s: SassCounters): string {
  return `${formatCount(s.instExecuted)} warp instr · ${s.activeThreadsPerWarp.toFixed(1)} active thr/warp`;
}

export function ShaderLinesTable({ traceId, shaderIndex, types }: { traceId: TraceId; shaderIndex: number; types: readonly StallType[] }) {
  const [sort, setSort] = useState<ShaderLineSort>("samples");
  const widths = useColWidths(SL_TABLE);
  const [data, setData] = useState<ShaderLines | null>(null);
  const [status, setStatus] = useState<"loading" | "ready" | "error" | "none">("loading");
  const [error, setError] = useState<string>("");
  useEffect(() => {
    let live = true;
    setStatus("loading");
    api
      .getShaderLines(traceId, shaderIndex, sort, 0, SHADER_LINES_SHOWN)
      .then((d) => {
        if (!live) return;
        setData(d);
        setStatus(d ? "ready" : "none");
      })
      .catch((e: unknown) => {
        if (!live) return;
        setError(String(e instanceof Error ? e.message : e));
        setStatus("error");
      });
    return () => {
      live = false;
    };
  }, [traceId, shaderIndex, sort]);

  if (status === "error") return <div className="err-inline bd-pad">Shader lines failed: {error}</div>;
  if (status === "none") return <div className="dim bd-pad">No per-line data stored for this shader (re-run the analysis).</div>;
  if (!data) return <div className="dim bd-pad">Loading…</div>;
  const hasSass = data.sass !== null || data.lines.some((l) => l.sass !== null);
  const fx = fixedTable(widths, hasSass ? SL_KEYS : SL_KEYS.slice(0, 4));
  const name = (i: number) => types.find((t) => t.index === i)?.name ?? `type ${i}`;
  return (
    <div className="sl-wrap">
      <div className="sl-head">
        <span className="dim">
          {formatCount(data.total)} of {formatCount(data.codeLines)} {data.sourceType === "intermediate" ? "SPIR-V lines (no debug info in the trace)" : "source lines"} have data
          {data.sass ? ` · shader: ${formatSassShort(data.sass)}` : ""}
          {status === "loading" ? " · …" : ""}
        </span>
        <span className="spacer" />
        <span className="seg" role="radiogroup" aria-label="Sort lines">
          {SORTS.filter((s) => hasSass || (s.id !== "inst_executed" && s.id !== "divergence")).map((s) => (
            <button key={s.id} type="button" className={`seg-btn${sort === s.id ? " on" : ""}`} title={s.tip} aria-pressed={sort === s.id} onClick={() => setSort(s.id)}>
              {s.label}
            </button>
          ))}
        </span>
      </div>
      {!hasSass ? <div className="dim sl-note">No SASS counters in this trace: executed instructions and active threads per line need a Shader profiling capture.</div> : null}
      <div className="sl-scroll" data-colroot="tbody > tr">
        <table className="sl-table" style={fx.table}>
          <thead>
            <tr>
              <th title="Line in Nsight's code file" style={fx.col("line")}>
                line{rsSl("line")}
              </th>
              <th style={fx.col("code")}>code{rsSl("code")}</th>
              <th className="num" title="Share of the shader's profiler samples in the analysis window" style={fx.col("samples")}>
                samples{rsSl("samples")}
              </th>
              <th title="Largest stall reason on the line, % of the line's samples" style={fx.col("stall")}>
                top stall{rsSl("stall", "top stall")}
              </th>
              {hasSass ? (
                <>
                  <th className="num" title="Warp-level SASS instructions executed (Nsight inst_executed)" style={fx.col("executed")}>
                    executed{rsSl("executed")}
                  </th>
                  <th className="num" title="Average active threads per warp (Nsight active_threads_per_warp); under 16 of 32 is marked divergent" style={fx.col("active")}>
                    active thr/warp{rsSl("active", "active threads per warp")}
                  </th>
                  <th className="num" title="Derived, not an Nsight value: thread_inst_executed_pred_on / inst_executed" style={fx.col("pred")}>
                    pred-on/warp (derived){rsSl("pred", "predicated-on threads per warp")}
                  </th>
                </>
              ) : null}
            </tr>
          </thead>
          <tbody>
            {data.lines.map((l) => {
              const top = l.stalls[0];
              const pred = l.sass ? predOnThreadsPerWarp(l.sass) : null;
              return (
                <tr key={`${l.fileIndex}:${l.line}`} title={`${l.file}:${l.line}\n${formatCount(l.samples)} samples${l.stalls.map((s) => `\n${name(s.typeIndex)} ${s.pct.toFixed(1)}%`).join("")}`}>
                  <td className="num dim sl-line">
                    <SourceLineLink file={l.file} line={l.line} />
                  </td>
                  <td className="mono ellip sl-code">{l.text?.trim() ?? ""}</td>
                  <td className="num">{l.samples > 0 ? `${l.pctOfShader.toFixed(1)}%` : <span className="dim">0</span>}</td>
                  <td className="ellip">{top ? `${name(top.typeIndex)} ${top.pct.toFixed(0)}%` : ""}</td>
                  {hasSass ? (
                    <>
                      <td className="num">{l.sass ? formatCount(l.sass.instExecuted) : "–"}</td>
                      <td className={`num${l.sass && l.sass.instExecuted > 0 && l.sass.activeThreadsPerWarp < DIVERGENT_THREADS ? " ti-warn" : ""}`}>
                        {l.sass && l.sass.instExecuted > 0 ? l.sass.activeThreadsPerWarp.toFixed(1) : "–"}
                      </td>
                      <td className="num dim">{pred !== null ? pred.toFixed(1) : "–"}</td>
                    </>
                  ) : null}
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
      {data.total > data.lines.length ? <div className="dim sl-note">First {data.lines.length} of {formatCount(data.total)} lines by this sort.</div> : null}
    </div>
  );
}
