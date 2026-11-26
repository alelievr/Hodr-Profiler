// Tab strip of the bottom-left area ("Pass stats" | "API calls" | "Breakdown"), shown in place of the panel title.

import { useApp } from "../state/hooks.ts";
import { cycleBottomTab, setBottomTab } from "../state/actions.ts";
import type { BottomTab } from "../state/app.ts";

const TABS: [BottomTab, string][] = [
  ["stats", "Pass stats"],
  ["api", "API calls"],
  ["breakdown", "Breakdown"],
];

export function PanelTabs() {
  const tab = useApp((s) => s.bottomTab);
  return (
    <span className="tabs" role="tablist" aria-label="Bottom panel">
      {TABS.map(([k, label]) => (
        <button
          key={k}
          type="button"
          role="tab"
          aria-selected={tab === k}
          className={`tab${tab === k ? " on" : ""}`}
          onClick={() => setBottomTab(k)}
          title={`${label}  (T switches tabs)`}
        >
          {label}
        </button>
      ))}
    </span>
  );
}

export function toggleBottomTab(): void {
  cycleBottomTab();
}
