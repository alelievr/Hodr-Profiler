// "file.hlsl:139 ↗": a shader line's source location, opening the file at that line in VS Code (the app's
// open_source_location command) when it is a real source file; plain ":139" otherwise (SPIR-V lines).
import { api } from "../api/client.ts";
import { useSlice } from "../state/hooks.ts";
import { agent } from "../state/agent.ts";
import { absoluteSourcePath, baseName, shortSourcePath } from "../state/sourceLinks.ts";

export function SourceLineLink({ file, line, className }: { file: string | null | undefined; line: number | null; className?: string }) {
  const repo = useSlice(agent, (s) => s.settings?.sourceRepo ?? null);
  const abs = absoluteSourcePath(file, repo);
  const lineTxt = line !== null && line > 0 ? `:${line}` : "";
  if (!abs || !file) return <span className={`dim num ${className ?? ""}`}>{lineTxt}</span>;
  const short = shortSourcePath(abs, repo);
  return (
    <button
      type="button"
      className={`linkish mono src-line-link ${className ?? ""}`}
      title={`Open ${short}${lineTxt} in VS Code`}
      onClick={(e) => {
        e.stopPropagation();
        void api.openSourceLocation(abs, line).catch(() => undefined);
      }}
    >
      {baseName(abs)}
      {lineTxt} ↗
    </button>
  );
}
