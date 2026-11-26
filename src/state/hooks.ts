import { useMemo, useSyncExternalStore } from "react";
import type { MetricLane } from "../timeline/types.ts";
import { app } from "./app.ts";
import type { AppState } from "./app.ts";
import type { Store } from "./store.ts";

export function useSlice<S, T>(store: Store<S>, selector: (s: S) => T): T {
  const get = () => selector(store.get());
  return useSyncExternalStore(store.subscribe, get, get);
}

/** Read one slice of the app state; the component re-renders only when that slice changes. */
export function useApp<T>(selector: (s: AppState) => T): T {
  return useSlice(app, selector);
}

/** Timeline lanes derived from lane ids + envelopes; a new array only when one of those changes. */
export function useLanes(): MetricLane[] {
  const laneIds = useApp((s) => s.laneIds);
  const envelopes = useApp((s) => s.envelopes);
  const index = useApp((s) => s.trace?.index ?? null);
  return useMemo(() => {
    if (!index) return [];
    const out: MetricLane[] = [];
    for (const id of laneIds) {
      const m = index.metricById.get(id);
      if (!m || !m.hasSeries) continue;
      const env = envelopes[id] ?? null;
      let maxValue = m.maxValue ?? 0;
      if (!(maxValue > 0) && env) for (const v of env.max) if (v > maxValue) maxValue = v;
      out.push({ key: m.key, name: m.name, maxValue: maxValue > 0 ? maxValue : 1, envelope: env });
    }
    return out;
  }, [laneIds, envelopes, index]);
}
