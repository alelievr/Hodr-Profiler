// Resizable table columns: a handle on a header cell's right edge. Drag = resize (min MIN_COL_PX, persisted per
// table id + column key, state/colWidths.ts); double-click = fit the column to its content (header + the rendered
// rows, so virtualised tables measure only what is on screen). The handle swallows its clicks, so a sortable header
// never sorts from a resize.
//
// Tables opt in with:
// - `data-colroot="<row selector>"` on an ancestor of the header and the rows (default "tr"): the auto-fit reads the
//   cells at the header cell's index in those rows;
// - a <ColResize table col /> as the last child of each resizable header cell;
// - widths from useColWidths(table): grid tables put them in their grid-template-columns (colTrack), HTML tables use
//   fixedTable() (table-layout: fixed once a column was resized; the first drag freezes every column's current
//   width so the others keep theirs).

import { useCallback, useRef } from "react";
import type { CSSProperties } from "react";
import { useSlice } from "../state/hooks.ts";
import { EMPTY_WIDTHS, MAX_FIT_PX, MIN_COL_PX, colWidths, setColWidths, tableWidths, type ColWidths } from "../state/colWidths.ts";

export function useColWidths(table: string): ColWidths {
  return useSlice(colWidths, (s) => s.widths[table] ?? EMPTY_WIDTHS);
}

/** Style of an HTML table and of its header cells once some column was resized (fixed layout), else undefined. */
export function fixedTable(w: ColWidths, keys: readonly string[], fallbackPx = 80): { table?: CSSProperties; col: (key: string) => CSSProperties | undefined } {
  if (!keys.some((k) => w[k])) return { table: undefined, col: () => undefined };
  const total = keys.reduce((s, k) => s + (w[k] ?? fallbackPx), 0);
  return { table: { tableLayout: "fixed", width: total, minWidth: total }, col: (k) => ({ width: w[k] ?? fallbackPx }) };
}

/** Natural (max-content) width of some cells, measured on hidden clones next to them (same fonts). */
function naturalWidth(cells: HTMLElement[], host: HTMLElement): number {
  const box = document.createElement("div");
  box.style.cssText = "position:absolute;left:-100000px;top:0;visibility:hidden;pointer-events:none;contain:layout style;";
  host.appendChild(box);
  let max = 0;
  try {
    for (const c of cells) {
      const k = c.cloneNode(true) as HTMLElement;
      const cs = getComputedStyle(c);
      k.style.position = "static";
      k.style.transform = "none";
      k.style.width = "max-content";
      k.style.minWidth = "0";
      k.style.maxWidth = "none";
      if (cs.display.startsWith("table")) k.style.display = "block";
      // a resize handle inside the clone takes no room
      for (const h of k.querySelectorAll<HTMLElement>(".col-resize")) h.remove();
      box.appendChild(k);
      max = Math.max(max, k.getBoundingClientRect().width);
    }
  } finally {
    box.remove();
  }
  return Math.ceil(max) + 2;
}

/** The header cell that owns a handle. */
const cellOf = (h: HTMLElement): HTMLElement | null => h.parentElement;

export function ColResize({ table, col, min = MIN_COL_PX, label }: { table: string; col: string; min?: number; label?: string }) {
  const drag = useRef<{ x0: number; w0: number; id: number; raf: number; w: number } | null>(null);

  const onPointerDown = useCallback(
    (e: React.PointerEvent<HTMLSpanElement>) => {
      if (e.button !== 0) return;
      e.preventDefault();
      e.stopPropagation();
      const h = e.currentTarget;
      const cell = cellOf(h);
      if (!cell) return;
      // HTML tables switch to a fixed layout on the first resize: freeze every resizable column's current width
      if (cell.tagName === "TH" && cell.parentElement) {
        const cur = tableWidths(table);
        const freeze: Record<string, number> = {};
        for (const th of Array.from(cell.parentElement.children) as HTMLElement[]) {
          const hk = th.querySelector<HTMLElement>(":scope > .col-resize")?.dataset.col;
          if (hk && !cur[hk]) freeze[hk] = th.getBoundingClientRect().width;
        }
        if (Object.keys(freeze).length) setColWidths(table, freeze, false);
      }
      const w0 = cell.getBoundingClientRect().width;
      drag.current = { x0: e.clientX, w0, id: e.pointerId, raf: 0, w: w0 };
      h.classList.add("active");
      document.body.classList.add("col-resizing");
      try {
        h.setPointerCapture(e.pointerId);
      } catch {
        /* ignore */
      }
    },
    [table],
  );

  const onPointerMove = useCallback(
    (e: React.PointerEvent<HTMLSpanElement>) => {
      const d = drag.current;
      if (!d) return;
      d.w = Math.max(min, d.w0 + (e.clientX - d.x0));
      if (d.raf) return;
      // one width update per frame (the table re-lays out once per frame at most)
      d.raf = requestAnimationFrame(() => {
        d.raf = 0;
        setColWidths(table, { [col]: d.w }, false);
      });
    },
    [table, col, min],
  );

  const end = useCallback(
    (e: React.PointerEvent<HTMLSpanElement>) => {
      const d = drag.current;
      if (!d) return;
      drag.current = null;
      if (d.raf) cancelAnimationFrame(d.raf);
      const moved = Math.abs(e.clientX - d.x0) > 1;
      if (moved) setColWidths(table, { [col]: d.w }, true);
      else setColWidths(table, {}, true); // persist a freeze
      e.currentTarget.classList.remove("active");
      document.body.classList.remove("col-resizing");
      try {
        e.currentTarget.releasePointerCapture(d.id);
      } catch {
        /* ignore */
      }
      if (moved) {
        // the click that ends a drag must not reach a sortable header
        const stop = (ev: MouseEvent) => {
          ev.stopPropagation();
          ev.preventDefault();
        };
        window.addEventListener("click", stop, { capture: true, once: true });
        setTimeout(() => window.removeEventListener("click", stop, { capture: true }), 0);
      }
    },
    [table, col],
  );

  const onDoubleClick = useCallback(
    (e: React.MouseEvent<HTMLSpanElement>) => {
      e.preventDefault();
      e.stopPropagation();
      const cell = cellOf(e.currentTarget);
      const row = cell?.parentElement;
      if (!cell || !row) return;
      const idx = Array.prototype.indexOf.call(row.children, cell);
      const root = (cell.closest("[data-colroot]") as HTMLElement | null) ?? row.parentElement;
      if (!root) return;
      const sel = root.dataset.colroot || "tr";
      const cells: HTMLElement[] = [cell];
      for (const r of Array.from(root.querySelectorAll<HTMLElement>(sel))) {
        if (r === row) continue;
        const c = r.children[idx] as HTMLElement | undefined;
        if (c) cells.push(c);
      }
      const w = Math.min(MAX_FIT_PX, Math.max(min, naturalWidth(cells, root)));
      setColWidths(table, { [col]: w }, true);
    },
    [table, col, min],
  );

  return (
    <span
      className="col-resize"
      data-col={col}
      role="separator"
      aria-orientation="vertical"
      aria-label={`Resize ${label ?? col} column`}
      title="Drag to resize · double-click to fit"
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={end}
      onPointerCancel={end}
      onClick={(e) => {
        e.stopPropagation();
        e.preventDefault();
      }}
      onDoubleClick={onDoubleClick}
    />
  );
}
