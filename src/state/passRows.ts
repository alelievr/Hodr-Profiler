// Pass stats table model: rows from PassStats, sorting and filtering. Pure functions (tested in selftest.ts).

import type { PassStats, Stats } from "../api/types.ts";
import { metricKeyId } from "../api/types.ts";
import { classifyCv } from "../panels/format.ts";
import type { CvVerdict } from "../panels/format.ts";

export interface PassRow {
  key: number;
  label: string;
  /** Lower-cased label for filtering. */
  search: string;
  queueRow: number;
  /** Position in the backend's pass order (trace order). */
  order: number;
  dur: Stats;
  /** Aligned with the column metric ids passed to buildPassRows. */
  metrics: (Stats | null)[];
  /** Per column: instances still waiting for Nsight's exact value (the cell reads "…" while > 0). */
  pending: number[];
  verdicts: CvVerdict[];
  /** Tooltip of a label naming the pass's shaders (where the names come from), else null. */
  labelTip: string | null;
}

export type SortColumn = "order" | "label" | "dur" | "spread" | `m:${string}:median` | `m:${string}:cv`;

export interface SortSpec {
  col: SortColumn;
  dir: 1 | -1;
}

export const LABEL_SEP = " · ";

/**
 * Pass label with the action's display label in place of its bare API call: "#5 vkCmdDispatch" with
 * action label "TAA · vkCmdDispatch" → "#5 TAA · vkCmdDispatch"; "Frame/GBuffer/vkCmdDrawIndexed #2" →
 * "Frame/GBuffer/GBuffer · vkCmdDrawIndexed #2". Unchanged when the action label adds nothing.
 */
export function passDisplayLabel(passLabel: string, actionLabel: string | null | undefined): string {
  if (!actionLabel || !actionLabel.includes(LABEL_SEP) || passLabel.includes(actionLabel)) return passLabel;
  const call = actionLabel.slice(actionLabel.lastIndexOf(LABEL_SEP) + LABEL_SEP.length);
  const at = call ? passLabel.lastIndexOf(call) : -1;
  if (at < 0) return `${passLabel}${LABEL_SEP}${actionLabel.slice(0, actionLabel.lastIndexOf(LABEL_SEP))}`;
  return passLabel.slice(0, at) + actionLabel + passLabel.slice(at + call.length);
}

/** Columns after the PassStats metrics (the metric views' columns): their ids and each pass's values in that order. */
export interface ExtraColumns {
  ids: string[];
  byPass: ReadonlyMap<number, readonly (Stats | null)[]>;
  /** Per pass, per column: instances still waiting for Nsight's exact value (optional). */
  pendingByPass?: ReadonlyMap<number, readonly number[]>;
}

/** `actionLabelOf(passKey)`: display label of the pass's actions (optional). `labelTipOf(passKey)`: tooltip of a derived label (optional).
 *  `extra`: more columns appended after `columnIds` (pass rows' `metrics` = columnIds then extra.ids). */
export function buildPassRows(
  stats: PassStats[],
  columnIds: string[],
  sampleIntervalNs: number | null,
  actionLabelOf?: (passKey: number) => string | null | undefined,
  labelTipOf?: (passKey: number) => string | null | undefined,
  extra?: ExtraColumns | null,
): PassRow[] {
  return stats.map((s, order) => {
    const byId = new Map<string, Stats | null>();
    const pendById = new Map<string, number>();
    s.metrics.forEach(([k, st], i) => {
      byId.set(metricKeyId(k), st);
      pendById.set(metricKeyId(k), s.pending?.[i] ?? 0);
    });
    const metrics = columnIds.map((id) => byId.get(id) ?? null);
    const pending = columnIds.map((id) => pendById.get(id) ?? 0);
    if (extra) {
      const v = extra.byPass.get(s.pass.key);
      const pv = extra.pendingByPass?.get(s.pass.key);
      for (let i = 0; i < extra.ids.length; i++) {
        metrics.push(v?.[i] ?? null);
        // no stats for the view's columns yet (view just switched): pending
        pending.push(pv?.[i] ?? (extra.pendingByPass ? 1 : 0));
      }
    }
    const label = actionLabelOf ? passDisplayLabel(s.pass.label, actionLabelOf(s.pass.key)) : s.pass.label;
    return {
      key: s.pass.key,
      label,
      search: label.toLowerCase(),
      queueRow: s.pass.queueRow,
      order,
      dur: s.durationNs,
      metrics,
      pending,
      verdicts: metrics.map((m) => classifyCv(m ? m.cv : null, s.durationNs.median, sampleIntervalNs)),
      labelTip: labelTipOf?.(s.pass.key) ?? null,
    };
  });
}

/** All whitespace-separated tokens must occur in the label (case-insensitive). */
export function filterPassRows(rows: PassRow[], filter: string): PassRow[] {
  const tokens = filter.toLowerCase().split(/\s+/).filter(Boolean);
  if (tokens.length === 0) return rows;
  return rows.filter((r) => tokens.every((t) => r.search.includes(t)));
}

function sortValue(r: PassRow, col: SortColumn, columnIds: string[]): number | string | null {
  switch (col) {
    case "order":
      return r.order;
    case "label":
      return r.search;
    case "dur":
      return r.dur.median;
    case "spread":
      return r.dur.p95 - r.dur.p5;
    default: {
      const [, id, what] = col.split(":");
      const i = columnIds.indexOf(id.replace("_", ":"));
      const m = i >= 0 ? r.metrics[i] : null;
      if (!m) return null;
      return what === "cv" ? m.cv : m.median;
    }
  }
}

/** Column id for a metric sort: metric ids contain ':' so it is encoded as '_'. */
export const metricSortCol = (metricId: string, what: "median" | "cv"): SortColumn =>
  `m:${metricId.replace(":", "_")}:${what}` as SortColumn;

/** Stable sort; missing values always last regardless of direction; ties broken by trace order. */
export function sortPassRows(rows: PassRow[], sort: SortSpec, columnIds: string[]): PassRow[] {
  const keyed = rows.map((r) => ({ r, v: sortValue(r, sort.col, columnIds) }));
  keyed.sort((a, b) => {
    const av = a.v;
    const bv = b.v;
    const aMissing = av === null || (typeof av === "number" && Number.isNaN(av));
    const bMissing = bv === null || (typeof bv === "number" && Number.isNaN(bv));
    if (aMissing || bMissing) return aMissing === bMissing ? a.r.order - b.r.order : aMissing ? 1 : -1;
    let c = 0;
    if (typeof av === "string" && typeof bv === "string") c = av < bv ? -1 : av > bv ? 1 : 0;
    else c = (av as number) - (bv as number);
    return c !== 0 ? c * sort.dir : a.r.order - b.r.order;
  });
  return keyed.map((k) => k.r);
}
