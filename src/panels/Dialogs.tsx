// Import and Collect dialogs. Submitting closes the dialog immediately; the job shows in the top bar.

import { useEffect, useRef, useState } from "react";
import type { ReactNode } from "react";
import { DEFAULT_METRICS } from "../api/client.ts";
import { PRESETS } from "../state/capture.ts";
import type { CollectPreset, CollectRequest, ImportOptions } from "../api/types.ts";
import { useApp } from "../state/hooks.ts";
import { closeDialog, startCollect, startImport } from "../state/actions.ts";
import { parseArgs } from "./format.ts";

function remember<T>(key: string, fallback: T): T {
  try {
    const raw = localStorage.getItem(key);
    return raw ? { ...fallback, ...(JSON.parse(raw) as Partial<T>) } : fallback;
  } catch {
    return fallback;
  }
}
function store(key: string, v: unknown): void {
  try {
    localStorage.setItem(key, JSON.stringify(v));
  } catch {
    /* storage unavailable */
  }
}

function Modal({ title, children, onSubmit, submitLabel, canSubmit }: { title: string; children: ReactNode; onSubmit: () => void; submitLabel: string; canSubmit: boolean }) {
  const prevFocus = useRef<Element | null>(null);
  useEffect(() => {
    prevFocus.current = document.activeElement;
    return () => {
      if (prevFocus.current instanceof HTMLElement) prevFocus.current.focus();
    };
  }, []);
  return (
    <div className="modal-backdrop" onMouseDown={(e) => e.target === e.currentTarget && closeDialog()}>
      <form
        className="modal"
        role="dialog"
        aria-modal="true"
        aria-label={title}
        onSubmit={(e) => {
          e.preventDefault();
          if (canSubmit) onSubmit();
        }}
        onKeyDown={(e) => {
          if (e.key === "Escape") {
            e.stopPropagation();
            closeDialog();
          }
        }}
      >
        <div className="modal-title">{title}</div>
        <div className="modal-body">{children}</div>
        <div className="modal-foot">
          <span className="dim">Enter to start · Esc to close</span>
          <span className="spacer" />
          <button type="button" className="btn" onClick={closeDialog}>
            Cancel
          </button>
          <button type="submit" className="btn primary" disabled={!canSubmit}>
            {submitLabel}
          </button>
        </div>
      </form>
    </div>
  );
}

interface OptionsState {
  metrics: string[];
  exactValues: boolean;
  maxValueFrames: number;
}

const DEFAULT_OPTIONS: OptionsState = { metrics: [...DEFAULT_METRICS], exactValues: true, maxValueFrames: 200 };

function ImportOptionsFields({ value, onChange }: { value: OptionsState; onChange: (v: OptionsState) => void }) {
  const toggle = (m: string) =>
    onChange({ ...value, metrics: value.metrics.includes(m) ? value.metrics.filter((x) => x !== m) : [...value.metrics, m] });
  return (
    <fieldset className="fields">
      <legend>Metrics to import</legend>
      <div className="checks">
        {DEFAULT_METRICS.map((m) => (
          <label key={m} className="check">
            <input type="checkbox" checked={value.metrics.includes(m)} onChange={() => toggle(m)} />
            {m}
          </label>
        ))}
      </div>
      <div className="row">
        <button type="button" className="btn tiny" onClick={() => onChange({ ...value, metrics: [...DEFAULT_METRICS] })}>
          All
        </button>
        <button type="button" className="btn tiny" onClick={() => onChange({ ...value, metrics: [] })}>
          None
        </button>
        {value.metrics.length === 0 ? <span className="warn-text">Pick at least one metric.</span> : null}
      </div>
      <label className="check">
        <input type="checkbox" checked={value.exactValues} onChange={(e) => onChange({ ...value, exactValues: e.target.checked })} />
        Exact per-action values
        <span className="dim"> — Nsight's own value per action (≈0.6 ms per action per metric); off = derived from the series, faster, close but not identical</span>
      </label>
      <label className="field inline">
        <span>Max frames with values</span>
        <input
          className="num-input wide"
          type="number"
          min={1}
          max={100000}
          value={value.maxValueFrames}
          onChange={(e) => onChange({ ...value, maxValueFrames: Math.max(1, parseInt(e.target.value, 10) || 1) })}
        />
      </label>
    </fieldset>
  );
}

const toOptions = (o: OptionsState): ImportOptions => ({ metrics: o.metrics, exactValues: o.exactValues, maxValueFrames: o.maxValueFrames });

const IMPORT_KEY = "hodr-profiler.import.v1";

export function ImportDialog() {
  const [state, setState] = useState(() => remember(IMPORT_KEY, { path: "", options: DEFAULT_OPTIONS }));
  const fileRef = useRef<HTMLInputElement>(null);
  const [hint, setHint] = useState<string | null>(null);
  const path = state.path.trim().replace(/^"(.*)"$/, "$1");
  const canSubmit = path.length > 0 && state.options.metrics.length > 0;
  return (
    <Modal
      title="Import GPU Trace"
      submitLabel="Import"
      canSubmit={canSubmit}
      onSubmit={() => {
        store(IMPORT_KEY, state);
        closeDialog();
        void startImport(path, toOptions(state.options));
      }}
    >
      <label className="field">
        <span>Trace file (.ngfx-gputrace)</span>
        <span className="row">
          <input
            className="text-input grow"
            value={state.path}
            onChange={(e) => setState({ ...state, path: e.target.value })}
            placeholder="C:\path\to\capture.ngfx-gputrace"
            autoFocus
            spellCheck={false}
          />
          <button type="button" className="btn" onClick={() => fileRef.current?.click()}>
            Browse…
          </button>
          <input
            ref={fileRef}
            type="file"
            accept=".ngfx-gputrace"
            hidden
            onChange={(e) => {
              const f = e.target.files?.[0];
              if (!f) return;
              const full = (f as File & { path?: string }).path;
              if (full) {
                setState({ ...state, path: full });
                setHint(null);
              } else {
                const dir = state.path.match(/^(.*[\\/])/)?.[1] ?? "";
                setState({ ...state, path: dir + f.name });
                setHint("The webview does not expose full paths: check the folder, or paste the full path.");
              }
              e.target.value = "";
            }}
          />
        </span>
        {hint ? <span className="warn-text">{hint}</span> : null}
      </label>
      <ImportOptionsFields value={state.options} onChange={(options) => setState({ ...state, options })} />
    </Modal>
  );
}

const COLLECT_KEY = "hodr-profiler.collect.v1";

interface CollectForm {
  executable: string;
  args: string;
  workingDir: string;
  triggerType: CollectRequest["triggerType"];
  triggerValue: number;
  limitKind: "frames" | "submits";
  limitValue: number;
  preset: CollectPreset;
  options: OptionsState;
}

const COLLECT_DEFAULTS: CollectForm = {
  executable: "",
  args: "",
  workingDir: "",
  triggerType: "frame",
  triggerValue: 100,
  limitKind: "frames",
  limitValue: 3,
  preset: "metrics",
  options: DEFAULT_OPTIONS,
};

const TRIGGER_LABEL: Record<CollectRequest["triggerType"], string> = { frame: "at frame", submit: "at submit", timer: "after ms" };

export function CollectDialog() {
  const [f, setF] = useState<CollectForm>(() => remember(COLLECT_KEY, COLLECT_DEFAULTS));
  const set = (p: Partial<CollectForm>) => setF((x) => ({ ...x, ...p }));
  const exe = f.executable.trim().replace(/^"(.*)"$/, "$1");
  const valid = exe.length > 0 && f.triggerValue >= 0 && f.limitValue >= 1 && f.options.metrics.length > 0;
  return (
    <Modal
      title="Collect GPU Trace"
      submitLabel="Collect"
      canSubmit={valid}
      onSubmit={() => {
        store(COLLECT_KEY, f);
        const req: CollectRequest = {
          executable: exe,
          arguments: parseArgs(f.args),
          workingDir: f.workingDir.trim() || null,
          triggerType: f.triggerType,
          triggerValue: Math.max(0, Math.round(f.triggerValue)),
          limitFrames: f.limitKind === "frames" ? Math.round(f.limitValue) : null,
          limitSubmits: f.limitKind === "submits" ? Math.round(f.limitValue) : null,
          preset: f.preset,
        };
        closeDialog();
        void startCollect(req, toOptions(f.options));
      }}
    >
      <label className="field">
        <span>Executable</span>
        <input className="text-input" value={f.executable} onChange={(e) => set({ executable: e.target.value })} placeholder="C:\path\to\app.exe" autoFocus spellCheck={false} />
      </label>
      <label className="field">
        <span>Arguments</span>
        <input className="text-input" value={f.args} onChange={(e) => set({ args: e.target.value })} placeholder='--scene "C:\scenes\a b.json"' spellCheck={false} />
      </label>
      <label className="field">
        <span>Working directory</span>
        <input className="text-input" value={f.workingDir} onChange={(e) => set({ workingDir: e.target.value })} placeholder="(executable's folder)" spellCheck={false} />
      </label>
      <div className="row wrap">
        <label className="field inline">
          <span>Trigger</span>
          <select className="select" value={f.triggerType} onChange={(e) => set({ triggerType: e.target.value as CollectRequest["triggerType"] })}>
            <option value="frame">Frame</option>
            <option value="submit">Submit</option>
            <option value="timer">Timer</option>
          </select>
          <span className="dim">{TRIGGER_LABEL[f.triggerType]}</span>
          <input className="num-input wide" type="number" min={0} value={f.triggerValue} onChange={(e) => set({ triggerValue: parseInt(e.target.value, 10) || 0 })} />
        </label>
        <label className="field inline">
          <span>Limit</span>
          <input className="num-input wide" type="number" min={1} value={f.limitValue} onChange={(e) => set({ limitValue: Math.max(1, parseInt(e.target.value, 10) || 1) })} />
          <select className="select" value={f.limitKind} onChange={(e) => set({ limitKind: e.target.value as CollectForm["limitKind"] })}>
            <option value="frames">frames (presenting apps)</option>
            <option value="submits">submits (headless apps)</option>
          </select>
        </label>
      </div>
      <fieldset className="fields">
        <legend>Preset</legend>
        <div className="presets" role="radiogroup">
          {PRESETS.map((p) => (
            <label key={p.id} className={`preset${f.preset === p.id ? " on" : ""}`}>
              <input type="radio" name="preset" checked={f.preset === p.id} onChange={() => set({ preset: p.id })} />
              <b>{p.title}</b> <span className="mono">{p.mb.toLocaleString("en-US")} MB/s</span>
              <span className="dim block">{p.text}</span>
            </label>
          ))}
        </div>
        <span className="dim">32,000 MB/s is never used: unstable (some runs add ~7.5 µs to most passes without a warning). Collection takes 40–60 s, about 30 s more when the driver refuses the 4 GiB metric buffer (retried with 2 then 1 GiB, noted on the trace).</span>
      </fieldset>
      <ImportOptionsFields value={f.options} onChange={(options) => set({ options })} />
    </Modal>
  );
}

export function Dialogs() {
  const dialog = useApp((s) => s.dialog);
  if (dialog === "import") return <ImportDialog />;
  if (dialog === "collect") return <CollectDialog />;
  return null;
}
