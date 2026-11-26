// Column widths of the data tables, resized by dragging a header's right edge (panels/ColResize.tsx). Widths are
// CSS px per table id and column key, persisted in localStorage (per-viewer convenience; missing storage = defaults).
// Pure (no React): tables read their widths with useColWidths (panels/ColResize.tsx).

import { createStore } from "./store.ts";

export const COL_WIDTHS_KEY = "hodr-profiler.colwidths.v1";
/** Smallest width a drag can give a column (CSS px). */
export const MIN_COL_PX = 28;
/** Largest width an auto-fit gives a column (a drag may go further). */
export const MAX_FIT_PX = 900;

export type ColWidths = Readonly<Record<string, number>>;
type All = Readonly<Record<string, ColWidths>>;

export const EMPTY_WIDTHS: ColWidths = Object.freeze({});

function load(): All {
  try {
    if (typeof localStorage === "undefined") return {};
    const raw = JSON.parse(localStorage.getItem(COL_WIDTHS_KEY) ?? "{}") as unknown;
    if (!raw || typeof raw !== "object") return {};
    const out: Record<string, ColWidths> = {};
    for (const [t, cols] of Object.entries(raw as Record<string, unknown>)) {
      if (!cols || typeof cols !== "object") continue;
      const c: Record<string, number> = {};
      for (const [k, v] of Object.entries(cols as Record<string, unknown>)) if (typeof v === "number" && Number.isFinite(v) && v > 0) c[k] = Math.round(v);
      out[t] = c;
    }
    return out;
  } catch {
    return {};
  }
}

export const colWidths = createStore<{ widths: All }>({ widths: load() });

function save(): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.setItem(COL_WIDTHS_KEY, JSON.stringify(colWidths.get().widths));
  } catch {
    /* storage unavailable: widths last for the session */
  }
}

/** Widths of a table (stable object until one of them changes). */
export function tableWidths(table: string): ColWidths {
  return colWidths.get().widths[table] ?? EMPTY_WIDTHS;
}

/** Set some columns' widths (px, clamped to MIN_COL_PX); `persist` writes them to storage (end of a drag). */
export function setColWidths(table: string, patch: Record<string, number>, persist = true): void {
  const cur = tableWidths(table);
  let changed = false;
  const next: Record<string, number> = { ...cur };
  for (const [k, v] of Object.entries(patch)) {
    if (!Number.isFinite(v)) continue;
    const w = Math.max(MIN_COL_PX, Math.round(v));
    if (next[k] !== w) {
      next[k] = w;
      changed = true;
    }
  }
  if (changed) colWidths.set((s) => ({ widths: { ...s.widths, [table]: next } }));
  if (persist) save();
}

/** Forget a table's widths (back to the defaults). */
export function resetColWidths(table: string): void {
  if (!colWidths.get().widths[table]) return;
  colWidths.set((s) => {
    const w = { ...s.widths };
    delete w[table];
    return { widths: w };
  });
  save();
}

/** Grid track of a column: its width in px when resized, else the default track (e.g. "minmax(220px, 1fr)"). */
export function colTrack(w: ColWidths, key: string, dflt: string): string {
  const v = w[key];
  return v ? `${v}px` : dflt;
}

/** Width used for a grid's min-width sum: the resized width, else the default minimum. */
export function colMin(w: ColWidths, key: string, dflt: number): number {
  return w[key] ?? dflt;
}
