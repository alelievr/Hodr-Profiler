// Resizable splitter. Dragging writes a CSS custom property on the container directly (no React render per
// pointer move); the size is persisted on release. Arrow keys resize, double-click resets.

import { useEffect } from "react";
import type { RefObject } from "react";

export interface SplitterProps {
  container: RefObject<HTMLElement | null>;
  /** CSS custom property holding the size of the pane after the splitter (e.g. "--bottom-h"). */
  cssVar: string;
  axis: "x" | "y";
  min: number;
  /** Space always left for the pane before the splitter. */
  keep: number;
  storageKey: string;
  label: string;
}

function clamp(v: number, lo: number, hi: number): number {
  return Math.max(lo, Math.min(hi, v));
}

export function Splitter({ container, cssVar, axis, min, keep, storageKey, label }: SplitterProps) {
  useEffect(() => {
    try {
      const v = localStorage.getItem(storageKey);
      if (v && container.current) container.current.style.setProperty(cssVar, `${parseFloat(v)}px`);
    } catch {
      /* storage unavailable */
    }
  }, [container, cssVar, storageKey]);

  const apply = (size: number) => {
    const el = container.current;
    if (!el) return 0;
    const r = el.getBoundingClientRect();
    const total = axis === "y" ? r.height : r.width;
    const s = clamp(size, min, Math.max(min, total - keep));
    el.style.setProperty(cssVar, `${s}px`);
    return s;
  };
  const current = (): number => {
    const el = container.current;
    if (!el) return min;
    const v = parseFloat(el.style.getPropertyValue(cssVar));
    if (Number.isFinite(v)) return v;
    const pane = el.lastElementChild as HTMLElement | null;
    return pane ? (axis === "y" ? pane.getBoundingClientRect().height : pane.getBoundingClientRect().width) : min;
  };
  const save = (s: number) => {
    try {
      localStorage.setItem(storageKey, String(Math.round(s)));
    } catch {
      /* storage unavailable */
    }
  };

  return (
    <div
      className={`splitter splitter-${axis}`}
      role="separator"
      aria-orientation={axis === "y" ? "horizontal" : "vertical"}
      aria-label={label}
      tabIndex={0}
      onPointerDown={(e) => {
        const el = container.current;
        if (!el || e.button !== 0) return;
        e.preventDefault();
        const target = e.currentTarget;
        target.setPointerCapture(e.pointerId);
        target.classList.add("dragging");
        const r = el.getBoundingClientRect();
        let last = current();
        const move = (ev: PointerEvent) => {
          last = apply(axis === "y" ? r.bottom - ev.clientY : r.right - ev.clientX);
        };
        const up = () => {
          target.classList.remove("dragging");
          target.removeEventListener("pointermove", move);
          target.removeEventListener("pointerup", up);
          target.removeEventListener("pointercancel", up);
          save(last);
        };
        target.addEventListener("pointermove", move);
        target.addEventListener("pointerup", up);
        target.addEventListener("pointercancel", up);
      }}
      onDoubleClick={() => {
        container.current?.style.removeProperty(cssVar);
        try {
          localStorage.removeItem(storageKey);
        } catch {
          /* storage unavailable */
        }
      }}
      onKeyDown={(e) => {
        const grow = axis === "y" ? e.key === "ArrowUp" : e.key === "ArrowLeft";
        const shrink = axis === "y" ? e.key === "ArrowDown" : e.key === "ArrowRight";
        if (!grow && !shrink) return;
        e.preventDefault();
        save(apply(current() + (grow ? 24 : -24) * (e.shiftKey ? 4 : 1)));
      }}
    />
  );
}
