// localStorage keys were renamed with the app (gpu-profiler.* → hodr-profiler.*). Each old value is
// copied to its new key once (when the new key is not set yet) and the old key removed, before any
// module reads its preferences: `main.tsx` imports this module first.

export const LEGACY_PREFIX = "gpu-profiler.";
export const PREFIX = "hodr-profiler.";

type KeyStorage = Pick<Storage, "length" | "key" | "getItem" | "setItem" | "removeItem">;

/** Copy every `gpu-profiler.*` value to `hodr-profiler.*` once. Returns how many values were copied;
 *  storage that is missing or throws (private mode, quota) leaves the defaults. */
export function migrateLegacyStorage(ls?: KeyStorage): number {
  let copied = 0;
  try {
    const s = ls ?? (typeof localStorage !== "undefined" ? localStorage : undefined);
    if (!s) return 0;
    const old: string[] = [];
    for (let i = 0; i < s.length; i++) {
      const k = s.key(i);
      if (k !== null && k.startsWith(LEGACY_PREFIX)) old.push(k);
    }
    for (const k of old) {
      const nk = PREFIX + k.slice(LEGACY_PREFIX.length);
      const v = s.getItem(k);
      if (v !== null && s.getItem(nk) === null) {
        s.setItem(nk, v);
        copied++;
      }
      s.removeItem(k);
    }
  } catch {
    // storage unavailable: nothing to migrate
  }
  return copied;
}

if (typeof window !== "undefined") migrateLegacyStorage();
