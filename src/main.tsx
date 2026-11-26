// first: renamed localStorage keys are migrated before any module reads its preferences
import "./state/storageMigration.ts";
import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { initApp } from "./state/actions.ts";
import { app } from "./state/app.ts";
import { agent, agentPerf, initAgent } from "./state/agent.ts";

// Event subscriptions and the first loads start once, outside React (StrictMode double effects don't apply).
initApp();
initAgent();
// Cost counters of the Claude panel (render counts, event flushes): read by the CDP harness.
(window as unknown as { __agentPerf: unknown }).__agentPerf = agentPerf;

// Dev builds only: state handle for browser automation / debugging (tree-shaken from production).
if (import.meta.env.DEV) (window as unknown as { __hodrProfiler: unknown }).__hodrProfiler = { app, agent };

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>,
);
