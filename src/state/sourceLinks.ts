// Source locations of shader lines (Nsight's file names) for display and "open in VS Code".
// Shaders built with debug info (e.g. DXC -Zi -Qembed_debug, glslc -g) report the application's shader files by
// absolute path, often with mixed separators from DXC's include handling ("C:\\…\\shaders/lib/x.hlsl"); shaders
// without debug info report SPIR-V / DXIL modules ("comp.10000.spv (…)") or Nsight's placeholder "hlsl.hlsl",
// which are not files on disk.

/** Is this Nsight file name a real source file (not a SPIR-V / DXIL module or the "hlsl.hlsl" placeholder)? */
export function isSourceFile(file: string | null | undefined): boolean {
  const f = (file ?? "").trim();
  if (!f) return false;
  if (/\.(spv|dxil|dxbc|sass)\b/i.test(f) || /\(.*\)\s*$/.test(f)) return false;
  const base = baseName(f);
  if (/^(hlsl|glsl|slang)\.(hlsl|glsl|slang)$/i.test(base)) return false;
  return /\.[A-Za-z0-9]+$/.test(base);
}

/** "/" separators, no doubled separators, "." and "x/.." segments resolved. */
export function normalizeSourcePath(file: string): string {
  const raw = file.trim().replace(/\\/g, "/");
  const lead = raw.startsWith("/") ? "/" : "";
  const out: string[] = [];
  for (const seg of raw.split("/")) {
    if (seg === "" || seg === ".") continue;
    if (seg === ".." && out.length && out[out.length - 1] !== "..") out.pop();
    else out.push(seg);
  }
  return lead + out.join("/");
}

export function baseName(file: string): string {
  const n = file.replace(/\\/g, "/");
  return n.slice(n.lastIndexOf("/") + 1);
}

const isAbsolute = (p: string): boolean => /^[A-Za-z]:\//.test(p) || p.startsWith("/");

/** Absolute normalised path of a source file: as given when absolute, else joined to the engine repo (null
 *  without a repo, or for a file that is not a source file). */
export function absoluteSourcePath(file: string | null | undefined, repo: string | null | undefined): string | null {
  if (!file || !isSourceFile(file)) return null;
  const p = normalizeSourcePath(file);
  if (isAbsolute(p)) return p;
  return repo ? normalizeSourcePath(`${repo}/${p}`) : null;
}

/** Repo-relative path when the file is inside the engine repo (case-insensitive, Windows paths), else the
 *  normalised path. */
export function shortSourcePath(file: string, repo: string | null | undefined): string {
  const p = normalizeSourcePath(file);
  if (!repo) return p;
  const r = normalizeSourcePath(repo).replace(/\/+$/, "");
  return p.toLowerCase().startsWith(`${r.toLowerCase()}/`) ? p.slice(r.length + 1) : p;
}
