// Bottom-left area: "Pass stats", "API calls" and "Breakdown" tabs. Both panels stay mounted (the inactive one is
// display:none) so switching keeps scroll, sort and filter state and costs no refetch.

import { useApp } from "../state/hooks.ts";
import { PassStatsTable } from "./PassStatsTable.tsx";
import { ApiCallsPanel } from "./ApiCallsPanel.tsx";
import { BreakdownPanel } from "./BreakdownPanel.tsx";

export function BottomLeft() {
  const tab = useApp((s) => s.bottomTab);
  return (
    <div className="bottom-left">
      <div className={`tab-page${tab === "stats" ? " active" : ""}`} role="tabpanel" aria-label="Pass stats">
        <PassStatsTable />
      </div>
      <div className={`tab-page${tab === "api" ? " active" : ""}`} role="tabpanel" aria-label="API calls">
        <ApiCallsPanel active={tab === "api"} />
      </div>
      <div className={`tab-page${tab === "breakdown" ? " active" : ""}`} role="tabpanel" aria-label="Breakdown">
        <BreakdownPanel active={tab === "breakdown"} />
      </div>
    </div>
  );
}
