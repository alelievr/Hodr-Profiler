// Tiny dependency-free external store (no React import, so it is testable in plain Node). Components read
// slices with `useSlice(store, selector)` from ./hooks.ts; a component
// re-renders only when its selected value changes (Object.is), so selectors must return stored references
// or primitives, never freshly built objects.

export interface Store<S> {
  get(): S;
  /** Shallow-merge a patch; listeners are notified only if some key actually changed. */
  set(patch: Partial<S> | ((s: S) => Partial<S>)): void;
  subscribe(listener: () => void): () => void;
}

export function createStore<S extends object>(initial: S): Store<S> {
  let state = initial;
  const listeners = new Set<() => void>();
  return {
    get: () => state,
    set(patch) {
      const p = typeof patch === "function" ? patch(state) : patch;
      let changed = false;
      for (const k in p) {
        if (!Object.is(p[k], state[k])) {
          changed = true;
          break;
        }
      }
      if (!changed) return;
      state = { ...state, ...p };
      for (const l of [...listeners]) l();
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}
