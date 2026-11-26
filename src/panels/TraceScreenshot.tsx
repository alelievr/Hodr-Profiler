// The screenshot Nsight stored in the trace (trace-level: Nsight reports no frame or time for it) and "Show in folder"
// for the trace file. Screenshots of traces imported before they were stored are read once from the .ngfx-gputrace
// (ensure_trace_screenshots); results and image URLs are cached per trace for the session.

import { useEffect, useState } from "react";
import { api } from "../api/client.ts";
import type { TraceId, TraceScreenshots } from "../api/types.ts";

const shotsCache = new Map<TraceId, Promise<TraceScreenshots>>();
const urlCache = new Map<string, Promise<string>>();

/** The trace's screenshots (null while loading). A failed read is not cached: reopening the panel retries. */
export function useTraceScreenshots(traceId: TraceId | null): TraceScreenshots | null {
  const [v, setV] = useState<TraceScreenshots | null>(null);
  useEffect(() => {
    setV(null);
    if (traceId === null) return;
    let live = true;
    let p = shotsCache.get(traceId);
    if (!p) {
      p = api.ensureTraceScreenshots(traceId).catch(
        (e): TraceScreenshots => ({ count: null, screenshots: [], fileMissing: false, error: e instanceof Error ? e.message : String(e) }),
      );
      shotsCache.set(traceId, p);
    }
    void p.then((r) => {
      if (r.error || r.count === null) shotsCache.delete(traceId);
      if (live) setV(r);
    });
    return () => {
      live = false;
    };
  }, [traceId]);
  return v;
}

/** Object URL of a screenshot's PNG (thumbnail or full), or null while loading / on error. */
export function useScreenshotUrl(traceId: TraceId, index: number, thumb: boolean): { url: string | null; error: string | null } {
  const [st, setSt] = useState<{ url: string | null; error: string | null }>({ url: null, error: null });
  useEffect(() => {
    const key = `${traceId}:${index}:${thumb ? "t" : "f"}`;
    let p = urlCache.get(key);
    if (!p) {
      p = api.getTraceScreenshot(traceId, index, thumb).then((b) => URL.createObjectURL(new Blob([b], { type: "image/png" })));
      urlCache.set(key, p);
    }
    let live = true;
    p.then(
      (url) => live && setSt({ url, error: null }),
      (e) => {
        urlCache.delete(key);
        if (live) setSt({ url: null, error: e instanceof Error ? e.message : String(e) });
      },
    );
    return () => {
      live = false;
    };
  }, [traceId, index, thumb]);
  return st;
}

/** "Show in folder": Explorer with the .ngfx-gputrace selected; when the file is gone, its nearest existing folder
 *  (and a note saying so). */
export function ShowInFolderButton({ traceId, compact = false }: { traceId: TraceId; compact?: boolean }) {
  const [note, setNote] = useState<{ text: string; warn: boolean } | null>(null);
  useEffect(() => {
    if (!note) return;
    const t = setTimeout(() => setNote(null), 6000);
    return () => clearTimeout(t);
  }, [note]);
  const run = () => {
    api.showTraceInFolder(traceId).then(
      (r) => setNote(r.fileFound ? null : { text: `Trace file missing: opened ${r.path}`, warn: true }),
      (e) => setNote({ text: e instanceof Error ? e.message : String(e), warn: true }),
    );
  };
  return (
    <>
      <button type="button" className="btn tiny" onClick={run} title="Open the folder of the original Nsight .ngfx-gputrace with the file selected">
        {compact ? "Folder" : "Show in folder"}
      </button>
      {note ? (
        <span className={note.warn ? "ti-warn shot-note" : "dim shot-note"} title={note.text}>
          {note.text}
        </span>
      ) : null}
    </>
  );
}

function Lightbox({ traceId, index, width, height, onClose }: { traceId: TraceId; index: number; width: number; height: number; onClose: () => void }) {
  const { url, error } = useScreenshotUrl(traceId, index, false);
  const [actual, setActual] = useState(false);
  useEffect(() => {
    const esc = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", esc, true);
    return () => window.removeEventListener("keydown", esc, true);
  }, [onClose]);
  return (
    <div className="shot-lb" role="dialog" aria-label="Trace screenshot" onClick={onClose}>
      <div className="shot-lb-bar" onClick={(e) => e.stopPropagation()}>
        <span>
          Screenshot {width}×{height} · captured by Nsight at the end of the capture (frame not reported) · {actual ? "1:1" : "fit to window"}
        </span>
        <button type="button" className="btn tiny" onClick={() => setActual((a) => !a)}>
          {actual ? "Fit" : "1:1"}
        </button>
        <button type="button" className="btn tiny" onClick={onClose} title="Close (Esc)">
          Close
        </button>
      </div>
      <div className={`shot-lb-body${actual ? " actual" : ""}`}>
        {url ? (
          <img
            src={url}
            alt="Trace screenshot"
            className={actual ? "actual" : "fit"}
            title={actual ? "Click: fit to window" : "Click: actual size (1:1)"}
            onClick={(e) => {
              e.stopPropagation();
              setActual((a) => !a);
            }}
          />
        ) : error ? (
          <span className="err-inline">{error}</span>
        ) : (
          <span className="spinner" />
        )}
      </div>
    </div>
  );
}

function Thumb({ traceId, index, width, height }: { traceId: TraceId; index: number; width: number; height: number }) {
  const { url, error } = useScreenshotUrl(traceId, index, true);
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" className="shot-thumb" onClick={() => setOpen(true)} title={`Open the screenshot (${width}×${height})`} disabled={!url}>
        {url ? <img src={url} alt={`Trace screenshot ${index}`} /> : error ? <span className="err-inline">{error}</span> : <span className="spinner small" />}
      </button>
      {open ? <Lightbox traceId={traceId} index={index} width={width} height={height} onClose={() => setOpen(false)} /> : null}
    </>
  );
}

/** Trace info's screenshot block: thumbnail(s) + caption, or why there is none. */
export function TraceScreenshotBlock({ traceId }: { traceId: TraceId }) {
  const s = useTraceScreenshots(traceId);
  if (!s) {
    return (
      <span className="dim">
        <span className="spinner small" /> reading…
      </span>
    );
  }
  if (s.fileMissing) return <span className="ti-warn">The trace file is no longer at its recorded path: its screenshot cannot be read.</span>;
  if (s.error) return <span className="ti-warn" title={s.error}>Could not read the screenshot: {s.error}</span>;
  if (!s.screenshots.length) return <span className="dim">No screenshot: the app did not present a frame during the capture.</span>;
  return (
    <span className="shot-block">
      <span className="shot-thumbs">
        {s.screenshots.map((x) => (
          <Thumb key={x.index} traceId={traceId} index={x.index} width={x.width} height={x.height} />
        ))}
      </span>
      <span className="dim shot-caption">Captured by Nsight at the end of the capture (frame not reported). Includes the app's own UI.</span>
    </span>
  );
}
