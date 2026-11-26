// API calls: paged event cache, the selected event ("focus") and the timeline ⇄ list link.
//
// - Events are fetched in pages of 500 (get_api_events) only for the rows the list shows (plus a page of
//   prefetch), cached per trace with LRU eviction; nothing is fetched up front. Page arrivals bump a tiny
//   separate store (`apiPages`) once per animation frame, so only the API list re-renders.
// - Timeline → list: a change of the selected action (from any source) or a range click runs
//   find_api_event (debounced) and focuses the result; the focus also covers the rangeless calls just
//   before it (binds, push constants) back to the previous ranged call.
// - List → timeline lives in actions.ts (selectApiEvent); it focuses the event first, so the selection
//   change it causes is recognised here and does not trigger a find.
// - Filter "search all": scans the whole stream in 5000-event chunks in the background, keeping only the
//   matches (not the pages), so memory stays bounded.

import { api } from "../api/client.ts";
import type { ApiEvent } from "../api/types.ts";
import { app } from "./app.ts";
import type { OpenTrace } from "./app.ts";
import { createStore } from "./store.ts";

export const API_PAGE = 500;
export const FIND_DEBOUNCE_MS = 60;
/** Pages kept per trace (LRU), ~100k events. */
const MAX_PAGES = 200;
/** How far back the focus walks over rangeless calls. */
const WALK_MAX = 64;
const SCAN_CHUNK = 5000;

const errText = (e: unknown): string => (e instanceof Error ? e.message : String(e));
const nextFrame = (cb: () => void): void => {
  if (typeof requestAnimationFrame === "function") requestAnimationFrame(() => cb());
  else setTimeout(cb, 0);
};

export interface ApiPagesState {
  /** Bumped when pages land (coalesced per frame). */
  version: number;
  /** Pages in flight (for a loading hint). */
  loading: number;
  error: string | null;
}

export const apiPages = createStore<ApiPagesState>({ version: 0, loading: 0, error: null });

let cacheTrace: OpenTrace | null = null;
let gen = 0;
/** Insertion order = LRU order (touched pages are re-inserted). */
const pages = new Map<number, ApiEvent[]>();
const inflight = new Map<number, Promise<ApiEvent[] | null>>();
let bumpPending = false;

/** Test/diagnostic counter of get_api_events page requests. */
export const apiStats = { pageRequests: 0, findRequests: 0 };

function bump(): void {
  if (bumpPending) return;
  bumpPending = true;
  nextFrame(() => {
    bumpPending = false;
    apiPages.set((s) => ({ version: s.version + 1, loading: inflight.size }));
  });
}

function syncTrace(): OpenTrace | null {
  const t = app.get().trace;
  if (t !== cacheTrace) {
    cacheTrace = t;
    gen++;
    pages.clear();
    inflight.clear();
    focusEv = null;
    stopScan();
    apiPages.set((s) => ({ version: s.version + 1, loading: 0, error: null }));
  }
  return t;
}

export function apiEventCount(): number {
  return app.get().trace?.detail.apiEventCount ?? 0;
}

/** Cached event, or undefined when its page is not loaded. */
export function getApiEvent(i: number): ApiEvent | undefined {
  if (app.get().trace !== cacheTrace) return undefined;
  const p = pages.get(Math.floor(i / API_PAGE));
  return p ? p[i % API_PAGE] : undefined;
}

/** Loaded pages in ascending page order (for the client-side filter). */
export function loadedPages(): [number, ApiEvent[]][] {
  if (app.get().trace !== cacheTrace) return [];
  return [...pages.entries()].sort((a, b) => a[0] - b[0]);
}

export function loadApiPage(p: number): Promise<ApiEvent[] | null> {
  const t = syncTrace();
  if (!t || p < 0 || p * API_PAGE >= t.detail.apiEventCount) return Promise.resolve(null);
  const hit = pages.get(p);
  if (hit) {
    pages.delete(p);
    pages.set(p, hit);
    return Promise.resolve(hit);
  }
  const running = inflight.get(p);
  if (running) return running;
  const g = gen;
  apiStats.pageRequests++;
  const pr = api.getApiEvents(t.id, p * API_PAGE, API_PAGE).then(
    (page) => {
      if (g !== gen) return null;
      inflight.delete(p);
      pages.set(p, page.events);
      while (pages.size > MAX_PAGES) {
        const oldest = pages.keys().next().value as number;
        pages.delete(oldest);
      }
      if (apiPages.get().error) apiPages.set({ error: null });
      bump();
      return page.events;
    },
    (e) => {
      if (g !== gen) return null;
      inflight.delete(p);
      apiPages.set({ error: errText(e), loading: inflight.size });
      return null;
    },
  );
  inflight.set(p, pr);
  apiPages.set({ loading: inflight.size });
  return pr;
}

/** Make sure the pages covering events [first, last) are loaded or loading (and mark them recently used). */
export function ensureApiRange(first: number, last: number): void {
  const total = apiEventCount();
  if (total === 0) return;
  const a = Math.max(0, Math.floor(first / API_PAGE));
  const b = Math.min(Math.ceil(total / API_PAGE) - 1, Math.floor(Math.max(first, last - 1) / API_PAGE));
  for (let p = a; p <= b; p++) void loadApiPage(p);
}

export function retryApiPages(): void {
  apiPages.set({ error: null });
  bump();
}

// ---------------------------------------------------------------------------------------------------------
// Focus

/** Rangeless call (descriptor binds, push constants…): no GPU time, no linked action or range. */
export function isRangeless(ev: ApiEvent): boolean {
  return (
    ev.startNs === null &&
    ev.action === null &&
    ev.range === null &&
    ev.callType !== "begin_marker" &&
    ev.callType !== "end_marker" &&
    ev.callType !== "submit"
  );
}

/** Start of the rangeless run just before `index`, from the cache; null if a needed page is missing. */
export function walkBackFrom(index: number, get: (i: number) => ApiEvent | undefined = getApiEvent): number | null {
  const target = get(index);
  if (!target) return null;
  if (isRangeless(target)) return index;
  let from = index;
  for (let i = index - 1; i >= Math.max(0, index - WALK_MAX); i--) {
    const ev = get(i);
    if (!ev) return null;
    if (!isRangeless(ev) || ev.queueRow !== target.queueRow) break;
    from = i;
  }
  return from;
}

/** The focused event object (kept so the selection change it causes can be recognised). */
let focusEv: ApiEvent | null = null;
/** What the focus follows: a timeline action, a timeline range, or a click in the list. */
let focusSource: "action" | "range" | "list" | null = null;
let focusGen = 0;

/** Focus an event in the list (immediately), then extend the focus back over its rangeless calls. */
export function focusApiEvent(index: number, ev?: ApiEvent, source: "action" | "range" | "list" = "list"): void {
  syncTrace();
  focusEv = ev ?? getApiEvent(index) ?? null;
  focusSource = source;
  const g = ++focusGen;
  const sync = walkBackFrom(index);
  app.set({ apiFocus: { index, from: sync ?? index } });
  if (sync !== null) return;
  const lo = Math.max(0, index - WALK_MAX);
  const ps: Promise<unknown>[] = [];
  for (let p = Math.floor(lo / API_PAGE); p <= Math.floor(index / API_PAGE); p++) ps.push(loadApiPage(p));
  void Promise.all(ps).then(() => {
    if (g !== focusGen) return;
    focusEv = focusEv ?? getApiEvent(index) ?? null;
    const from = walkBackFrom(index);
    const cur = app.get().apiFocus;
    if (from !== null && cur && cur.index === index && cur.from !== from) app.set({ apiFocus: { index, from } });
  });
}

export function clearApiFocus(): void {
  focusGen++;
  focusEv = null;
  focusSource = null;
  app.set({ apiFocus: null });
}

// ---------------------------------------------------------------------------------------------------------
// Timeline → list

type FindTarget = { actionId: number } | { rangeId: number };
let findTimer: ReturnType<typeof setTimeout> | undefined;
let findPending: FindTarget | null = null;
let findGen = 0;

function scheduleFind(target: FindTarget): void {
  clearTimeout(findTimer);
  findPending = target;
  const g = ++findGen;
  findTimer = setTimeout(() => void runFind(target, g), FIND_DEBOUNCE_MS);
}

function cancelFind(): void {
  clearTimeout(findTimer);
  findPending = null;
  findGen++;
}

async function runFind(target: FindTarget, g: number): Promise<void> {
  const t = syncTrace();
  findPending = null;
  if (!t || t.detail.apiEventCount === 0) return;
  apiStats.findRequests++;
  try {
    const idx = await api.findApiEvent(t.id, target);
    if (g !== findGen || app.get().trace !== t) return;
    if (idx === null || idx < 0) {
      clearApiFocus();
      return;
    }
    focusApiEvent(idx, undefined, "actionId" in target ? "action" : "range");
  } catch {
    /* no API event for it: leave the list as is */
  }
}

/** Selected action changed (any source). Called from the store subscription. */
function onActionSelected(actionId: number | null): void {
  if (actionId === null) {
    if (findPending && "actionId" in findPending) cancelFind();
    if (focusSource === "action" || (focusEv && focusEv.action !== null)) clearApiFocus();
    return;
  }
  // Selection caused by a click in the list: the focus already points at it.
  if (focusEv && focusEv.action === actionId) return;
  app.set({ highlightRangeId: null });
  scheduleFind({ actionId });
}

/** Timeline range click: highlight it and follow it in the list (null = clear the range highlight). */
export function followRange(rangeId: number | null): void {
  syncTrace();
  if (rangeId === null) {
    if (findPending && "rangeId" in findPending) cancelFind();
    app.set({ highlightRangeId: null });
    if (focusSource === "range" || (focusEv && focusEv.range !== null)) clearApiFocus();
    return;
  }
  app.set({ highlightRangeId: rangeId });
  if (focusEv && focusEv.range === rangeId) return;
  scheduleFind({ rangeId });
}

let linked = false;
let lastAction: number | null = null;

/** Subscribe the list to selection changes (once). */
export function initApiLink(): void {
  if (linked) return;
  linked = true;
  lastAction = app.get().selection.actionId;
  app.subscribe(() => {
    const s = app.get();
    if (s.trace !== cacheTrace) {
      syncTrace();
      cancelFind();
      lastAction = s.selection.actionId;
      return;
    }
    const a = s.selection.actionId;
    if (a === lastAction) return;
    lastAction = a;
    onActionSelected(a);
  });
}

// ---------------------------------------------------------------------------------------------------------
// Filter: full scan on demand

export interface ApiScanState {
  query: string;
  /** Matching events found by the scan, ascending index. */
  hits: ApiEvent[];
  scanned: number;
  total: number;
  running: boolean;
  done: boolean;
  error: string | null;
}

const NO_SCAN: ApiScanState = Object.freeze({ query: "", hits: [], scanned: 0, total: 0, running: false, done: false, error: null }) as ApiScanState;
export const apiScan = createStore<{ scan: ApiScanState }>({ scan: NO_SCAN });
let scanGen = 0;

export function stopScan(): void {
  scanGen++;
  if (apiScan.get().scan !== NO_SCAN) apiScan.set({ scan: NO_SCAN });
}

/** Scan all events for `match` (one 5000-event request at a time, yielding between chunks). */
export async function startScan(query: string, match: (ev: ApiEvent) => boolean): Promise<void> {
  const t = syncTrace();
  const g = ++scanGen;
  if (!t) return;
  const total = t.detail.apiEventCount;
  let hits: ApiEvent[] = [];
  apiScan.set({ scan: { query, hits, scanned: 0, total, running: true, done: false, error: null } });
  for (let off = 0; off < total; off += SCAN_CHUNK) {
    let events: ApiEvent[];
    try {
      events = (await api.getApiEvents(t.id, off, SCAN_CHUNK)).events;
    } catch (e) {
      if (g !== scanGen) return;
      apiScan.set((s) => ({ scan: { ...s.scan, running: false, error: errText(e) } }));
      return;
    }
    if (g !== scanGen || app.get().trace !== t) return;
    const found = events.filter(match);
    if (found.length) hits = hits.concat(found);
    const scanned = Math.min(total, off + events.length);
    apiScan.set({ scan: { query, hits, scanned, total, running: scanned < total, done: scanned >= total, error: null } });
    if (events.length === 0) break;
  }
  if (g === scanGen) apiScan.set((s) => ({ scan: { ...s.scan, running: false, done: true } }));
}
