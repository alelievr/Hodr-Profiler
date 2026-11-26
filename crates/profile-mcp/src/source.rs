//! The source repository (Settings `sourceRepo`): checks the `sourceRefs` of `report_insight`
//! (origin "repo" / "trace" / "unresolved"), and maps a trace shader to its source
//! (`find_shader_source`) by entry point, stage and the resource / type names its SPIR-V hot lines
//! mention. Shaders built without debug info carry no source in GPU traces, so the mapping is by entry
//! point, not line-exact; shaders built with debug info name their source files, which are mapped onto
//! the repo by path.
//!
//! Two cached indexes per repo root, both rebuilt lazily: every file name of the repo (for "did you
//! mean" candidates; re-listed after `FILE_INDEX_TTL` or when the root's mtime changes) and the shader
//! sources (every file with a shader extension: lines, identifiers, includes; a file is re-read when its
//! mtime changes). Includes resolve next to the including file, then in the configured include folders
//! (Settings `shaderIncludeDirs`), then at the repo root.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use duckdb::{Connection, params};
use model::{SOURCE_ORIGIN_REPO, SOURCE_ORIGIN_TRACE, SOURCE_ORIGIN_UNRESOLVED, SourceRef, TraceId};
use serde_json::{Value, json};

use crate::analysis::{is_intermediate_file, shader_catalog};
use crate::db::{ToolError, ToolResult, has_table, rows};

/// Where the source repo is (the app reads its settings on every call; `None` = not configured).
pub type RepoFn = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;
/// The shader include folders (the app reads its settings on every call).
pub type IncludeDirsFn = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// Extensions of shader sources: HLSL, GLSL (by stage too), ray tracing stages, Slang, WGSL, Metal, and
/// engine-style compute / ray tracing / effect files.
const SHADER_EXTS: &[&str] = &[
    "hlsl", "hlsli", "fx", "fxh", "glsl", "vert", "frag", "comp", "geom", "tesc", "tese", "mesh", "task", "rgen", "rchit", "rmiss", "rahit", "rint",
    "rcall", "slang", "slangh", "wgsl", "metal", "compute", "raytrace", "shader", "usf", "ush", "graphics",
];
/// Directories never listed (build output, VCS, caches).
const SKIP_DIRS: &[&str] = &["build", "output", "cmakefiles", "node_modules", "target", "__pycache__", "_site", "dataset", "out"];
/// Most files listed per repo (a large engine repo has ~5k outside the skipped directories).
const MAX_FILES: usize = 60_000;
/// The repo file list is re-listed after this long.
const FILE_INDEX_TTL: Duration = Duration::from_secs(30);

fn lower(s: &str) -> String {
    s.to_ascii_lowercase()
}

fn base_name(p: &str) -> &str {
    p.rsplit(['/', '\\']).next().unwrap_or(p)
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

// ------------------------------------------------------------------------------------------------
// repo file list (for candidates)
// ------------------------------------------------------------------------------------------------

struct FileIndex {
    built: Instant,
    root_mtime: Option<SystemTime>,
    /// Repo-relative, "/" separators.
    files: Arc<Vec<String>>,
}

static FILES: LazyLock<Mutex<HashMap<PathBuf, FileIndex>>> = LazyLock::new(Default::default);

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>, filter: &dyn Fn(&str) -> bool) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if out.len() >= MAX_FILES {
            return;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if name.starts_with('.') || SKIP_DIRS.contains(&lower(&name).as_str()) {
                continue;
            }
            walk(root, &e.path(), out, filter);
        } else if ft.is_file() && filter(&name) {
            if let Ok(rel) = e.path().strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

/// Every file of the repo (cached).
fn repo_files(root: &Path) -> Arc<Vec<String>> {
    let rm = mtime(root);
    let mut cache = FILES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ix) = cache.get(root) {
        if ix.built.elapsed() < FILE_INDEX_TTL && ix.root_mtime == rm {
            return Arc::clone(&ix.files);
        }
    }
    let t = Instant::now();
    let mut files = Vec::new();
    walk(root, root, &mut files, &|_| true);
    files.sort();
    log::debug!("source: listed {} files of {} in {:.1} ms", files.len(), root.display(), t.elapsed().as_secs_f64() * 1e3);
    let files = Arc::new(files);
    cache.insert(root.to_path_buf(), FileIndex { built: Instant::now(), root_mtime: rm, files: Arc::clone(&files) });
    files
}

/// Repo files whose name resembles `rel`'s (same file name first, the longest matching path suffix
/// first; then names containing the stem). At most `n`.
pub fn similar_files(root: &Path, rel: &str, n: usize) -> Vec<String> {
    let files = repo_files(root);
    let want = lower(base_name(rel));
    let stem = want.split('.').next().unwrap_or(&want).to_string();
    let rel_l = lower(rel);
    let suffix_len = |f: &str| -> usize {
        let (a, b) = (lower(f), rel_l.clone());
        a.bytes().rev().zip(b.bytes().rev()).take_while(|(x, y)| x == y).count()
    };
    let mut same: Vec<(usize, &String)> = files.iter().filter(|f| lower(base_name(f)) == want).map(|f| (suffix_len(f), f)).collect();
    same.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    let mut out: Vec<String> = same.into_iter().map(|x| x.1.clone()).take(n).collect();
    if out.len() < n && stem.len() >= 3 {
        for f in files.iter() {
            if out.len() >= n {
                break;
            }
            let b = lower(base_name(f));
            if b != want && b.contains(&stem) && !out.contains(f) {
                out.push(f.clone());
            }
        }
    }
    out
}

/// Result of looking a reference up in the repo.
#[derive(Debug, Clone, PartialEq)]
pub enum RepoCheck {
    /// The file exists (and the line, if any, is inside it).
    Found,
    LineOutOfRange { lines: usize },
    Missing,
}

fn line_count(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let n = bytes.iter().filter(|&&b| b == b'\n').count();
    if bytes.last() == Some(&b'\n') { n } else { n + 1 }
}

/// Does `root/rel` exist, with `line` (1-based) inside it?
pub fn check_repo_file(root: &Path, rel: &str, line: Option<u32>) -> RepoCheck {
    let p = root.join(rel);
    if !p.is_file() {
        return RepoCheck::Missing;
    }
    match line {
        None => RepoCheck::Found,
        Some(l) => {
            let lines = std::fs::read(&p).map(|b| line_count(&b)).unwrap_or(0);
            if l >= 1 && (l as usize) <= lines { RepoCheck::Found } else { RepoCheck::LineOutOfRange { lines } }
        }
    }
}

// ------------------------------------------------------------------------------------------------
// trace-side references (shader files and hot lines the trace knows)
// ------------------------------------------------------------------------------------------------

/// Shader files the trace knows: Nsight `main_filename`s and hotspot files.
fn trace_files(conn: &Connection, trace: TraceId) -> ToolResult<Vec<String>> {
    let mut v: Vec<String> = Vec::new();
    if has_table(conn, "shaders") {
        v.extend(rows(conn, "SELECT DISTINCT file FROM shaders WHERE trace_id = ? AND file <> ''", params![trace], |r| r.get::<_, String>(0))?);
    }
    if has_table(conn, "shader_hotspots") {
        v.extend(rows(conn, "SELECT DISTINCT file FROM shader_hotspots WHERE trace_id = ? AND file <> ''", params![trace], |r| r.get::<_, String>(0))?);
    }
    v.sort();
    v.dedup();
    Ok(v)
}

/// Same file? The reference may be the bare name ("oitSpinlock.frag.glsl"), a path ending in it, or a
/// module name ("comp.10000.spv (faa5e3917b3fc3e4)").
fn same_trace_file(reference: &str, trace_file: &str) -> bool {
    let (r, t) = (lower(reference.trim()), lower(trace_file.trim()));
    if r == t {
        return true;
    }
    let tb = lower(base_name(&t));
    let rb = lower(base_name(&r));
    !rb.is_empty() && rb == tb
}

/// The trace file a reference names, with its hot lines `(line, text)`.
fn trace_match(conn: &Connection, trace: TraceId, file: &str) -> ToolResult<Option<(String, Vec<(u32, Option<String>)>)>> {
    let Some(tf) = trace_files(conn, trace)?.into_iter().find(|t| same_trace_file(file, t)) else { return Ok(None) };
    let lines = if has_table(conn, "shader_hotspots") {
        rows(
            conn,
            "SELECT line, any_value(line_text) FROM shader_hotspots WHERE trace_id = ? AND file = ? AND line IS NOT NULL GROUP BY line ORDER BY line",
            params![trace, tf],
            |r| Ok((r.get::<_, u32>(0)?, r.get::<_, Option<String>>(1)?)),
        )?
    } else {
        Vec::new()
    };
    Ok(Some((tf, lines)))
}

/// Display name(s) of the shader(s) whose main file, or hot-line file, is `trace_file` ("gather_far" for
/// "comp.10000.spv (faa5e3917b3fc3e4)"); `None` when no shader has it.
fn shader_of_file(conn: &Connection, trace: TraceId, trace_file: &str) -> Option<String> {
    let cat = shader_catalog(conn, trace).ok()?;
    let mut idx: Vec<u32> = cat.iter().filter(|(_, c)| c.2 == trace_file).map(|(i, _)| *i).collect();
    if idx.is_empty() && has_table(conn, "shader_hotspots") {
        idx = rows(conn, "SELECT DISTINCT shader_index FROM shader_hotspots WHERE trace_id = ? AND file = ?", params![trace, trace_file], |r| {
            r.get::<_, u32>(0)
        })
        .ok()?;
    }
    idx.sort_unstable();
    let mut names: Vec<&str> = idx.iter().filter_map(|i| cat.get(i).map(|c| c.0.as_str())).filter(|n| *n != trace_file).collect();
    names.dedup();
    (!names.is_empty()).then(|| names.join(" / "))
}

/// Outcome of checking one reference.
pub enum RefCheck {
    Ok(SourceRef),
    /// Rejected: the problem text.
    Bad(String),
}

fn clip(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= n { t.to_string() } else { format!("{}…", t.chars().take(n).collect::<String>()) }
}

/// Check a reference (already repo-relative): origin "repo" when `root/file` exists with the line
/// inside it, "trace" when it names a shader file of the trace (and, with a line, one of its stored hot
/// lines), else rejected with candidates. Without a configured repo, an unknown file is "unresolved".
pub fn check_source_ref(conn: &Connection, trace: TraceId, root: Option<&Path>, r: SourceRef) -> ToolResult<RefCheck> {
    let mut r = r;
    if let Some(root) = root {
        match check_repo_file(root, &r.file, r.line) {
            RepoCheck::Found => {
                r.origin = SOURCE_ORIGIN_REPO.into();
                r.line_text = None;
                return Ok(RefCheck::Ok(r));
            }
            RepoCheck::LineOutOfRange { lines } => {
                return Ok(RefCheck::Bad(format!("{} has {lines} lines in the source repo; line {} is outside it", r.file, r.line.unwrap_or(0))));
            }
            RepoCheck::Missing => {}
        }
    }
    if let Some((tf, hot)) = trace_match(conn, trace, &r.file)? {
        r.shader = shader_of_file(conn, trace, &tf);
        match r.line {
            None => {
                r.origin = SOURCE_ORIGIN_TRACE.into();
                r.file = tf;
                return Ok(RefCheck::Ok(r));
            }
            Some(l) => {
                if let Some((_, text)) = hot.iter().find(|h| h.0 == l) {
                    r.origin = SOURCE_ORIGIN_TRACE.into();
                    r.line_text = text.as_deref().map(|t| clip(t, 200));
                    r.file = tf;
                    return Ok(RefCheck::Ok(r));
                }
                let list: Vec<String> = hot.iter().take(20).map(|h| h.0.to_string()).collect();
                return Ok(RefCheck::Bad(format!(
                    "{} is a shader file of the trace (not in the source repo), but line {l} is not one of its stored hot lines{}; \
                     cite a line from shader_hotspots, or the repo file found with find_shader_source",
                    tf,
                    if list.is_empty() { String::new() } else { format!(" ({})", list.join(", ")) }
                )));
            }
        }
    }
    let Some(root) = root else {
        r.origin = SOURCE_ORIGIN_UNRESOLVED.into();
        return Ok(RefCheck::Ok(r));
    };
    let mut cands = similar_files(root, &r.file, 6);
    let tf: Vec<String> = trace_files(conn, trace)?.into_iter().filter(|t| lower(base_name(t)).contains(lower(base_name(&r.file)).split('.').next().unwrap_or("~"))).take(3).collect();
    cands.extend(tf.into_iter().map(|t| format!("{t} (trace)")));
    Ok(RefCheck::Bad(format!(
        "{} is neither in the source repo ({}) nor a shader file of trace {trace}; {}",
        r.file,
        root.display(),
        if cands.is_empty() { "no similar file names found: drop the reference or locate the file with Glob".to_string() } else { format!("similar files: {}", cands.join(", ")) }
    )))
}

/// Fill `origin` (and `lineText`) of references stored before the check, never rejecting: "repo" when
/// the file exists in the repo, "trace" when it names a shader file of the trace, else "unresolved".
/// Returns whether anything changed.
pub fn resolve_source_refs(conn: &Connection, trace: TraceId, root: Option<&Path>, refs: &mut [SourceRef]) -> bool {
    let mut changed = false;
    // trace references stored before shader names: name their shader
    for r in refs.iter_mut().filter(|r| r.origin == SOURCE_ORIGIN_TRACE && r.shader.is_none()) {
        if let Some(n) = shader_of_file(conn, trace, &r.file) {
            r.shader = Some(n);
            changed = true;
        }
    }
    for r in refs.iter_mut().filter(|r| r.origin.is_empty()) {
        changed = true;
        if let Some(root) = root {
            if check_repo_file(root, &r.file, r.line) == RepoCheck::Found {
                r.origin = SOURCE_ORIGIN_REPO.into();
                continue;
            }
        }
        match trace_match(conn, trace, &r.file) {
            Ok(Some((tf, hot))) => {
                r.origin = SOURCE_ORIGIN_TRACE.into();
                r.shader = shader_of_file(conn, trace, &tf);
                r.line_text = r.line.and_then(|l| hot.iter().find(|h| h.0 == l)).and_then(|h| h.1.as_deref()).map(|t| clip(t, 200));
            }
            _ => r.origin = SOURCE_ORIGIN_UNRESOLVED.into(),
        }
    }
    changed
}

// ------------------------------------------------------------------------------------------------
// shader index: every shader source of the repo (lines, identifiers, includes)
// ------------------------------------------------------------------------------------------------

struct ShaderFile {
    mtime: Option<SystemTime>,
    lines: Vec<String>,
    /// Identifiers of this file.
    idents: HashSet<String>,
    /// `#include`d files, repo-relative.
    includes: Vec<String>,
}

#[derive(Default)]
struct ShaderIndex {
    files: HashMap<String, ShaderFile>,
    /// Include folders the includes were resolved against (a change re-reads every file).
    include_dirs: Vec<String>,
}

static SHADERS: LazyLock<Mutex<HashMap<PathBuf, ShaderIndex>>> = LazyLock::new(Default::default);

/// A shader source, by extension (also `x.frag.glsl` style double extensions).
pub fn is_shader_file(name: &str) -> bool {
    let l = lower(base_name(name));
    l.rsplit_once('.').is_some_and(|(_, ext)| SHADER_EXTS.contains(&ext))
}

fn identifiers(text: &str) -> HashSet<String> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| w.len() >= 2 && !w.as_bytes()[0].is_ascii_digit())
        .map(str::to_string)
        .collect()
}

/// `dir` + `rel` as a normalised repo-relative path ("/" separators, `.` and `..` folded); `None` when
/// it leaves the repo.
fn join_rel(dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for p in dir.split('/').chain(rel.split('/')) {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            x => parts.push(x),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Include folders (Settings `shaderIncludeDirs`) as repo-relative paths: relative ones as given,
/// absolute ones when inside the repo (others are skipped: the index covers the repo only).
pub fn normalize_include_dirs(root: &Path, dirs: &[String]) -> Vec<String> {
    let slash = |s: &str| s.replace('\\', "/").trim_end_matches('/').to_string();
    let r = slash(&root.to_string_lossy());
    let mut out: Vec<String> = Vec::new();
    for d in dirs {
        let t = slash(d.trim());
        if t.is_empty() {
            continue;
        }
        let rel = if Path::new(&t).is_absolute() || t.contains(':') {
            if lower(&t) == lower(&r) {
                continue; // the repo root is always searched
            }
            match lower(&t).strip_prefix(&format!("{}/", lower(&r))) {
                Some(_) => t[r.len() + 1..].to_string(),
                None => {
                    log::warn!("source: include folder {t} is outside the source repository {r}; ignored");
                    continue;
                }
            }
        } else {
            t
        };
        if let Some(rel) = join_rel("", &rel) {
            if !out.contains(&rel) {
                out.push(rel);
            }
        }
    }
    out
}

/// `#include "x"` / `#include <x>` of `from` → repo-relative path: next to the including file, then in
/// each include folder, then at the repo root.
fn resolve_include(root: &Path, from: &str, inc: &str, include_dirs: &[String]) -> Option<String> {
    let inc = inc.replace('\\', "/");
    let dir = from.rsplit_once('/').map(|x| x.0).unwrap_or("");
    std::iter::once(dir)
        .chain(include_dirs.iter().map(String::as_str))
        .chain(std::iter::once(""))
        .filter_map(|base| join_rel(base, &inc))
        .find(|cand| root.join(cand).is_file())
}

/// The include target of an `#include` line.
fn include_target(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix('#')?.trim_start().strip_prefix("include")?.trim();
    if let Some(r) = rest.strip_prefix('"') {
        r.split('"').next()
    } else {
        rest.strip_prefix('<')?.split('>').next()
    }
}

fn read_shader(root: &Path, rel: &str, mt: Option<SystemTime>, include_dirs: &[String]) -> Option<ShaderFile> {
    let text = String::from_utf8_lossy(&std::fs::read(root.join(rel)).ok()?).into_owned();
    let includes = text.lines().filter_map(include_target).filter_map(|inc| resolve_include(root, rel, inc, include_dirs)).collect();
    Some(ShaderFile { mtime: mt, idents: identifiers(&text), lines: text.lines().map(str::to_string).collect(), includes })
}

/// Nsight / API / attribute stage names → one vocabulary ("compute", "vertex", "fragment", "ray_tracing", …).
fn norm_stage(s: &str) -> String {
    match lower(s.trim()).as_str() {
        "pixel" | "ps" | "fragment" | "frag" => "fragment".into(),
        "vertex" | "vs" | "vert" => "vertex".into(),
        "compute" | "cs" | "comp" | "kernel" => "compute".into(),
        "geometry" | "gs" | "geom" => "geometry".into(),
        "hull" | "hs" | "tesc" | "tessellation_control" => "hull".into(),
        "domain" | "ds" | "tese" | "tessellation_evaluation" => "domain".into(),
        "mesh" | "ms" => "mesh".into(),
        "amplification" | "task" | "as" => "task".into(),
        "raygeneration" | "closesthit" | "anyhit" | "miss" | "intersection" | "callable" | "rgen" | "rchit" | "rahit" | "rmiss"
        | "rint" | "rcall" => "ray_tracing".into(),
        x if x.contains("ray") => "ray_tracing".into(),
        x => x.to_string(),
    }
}

/// Stage of the entry point defined at `def` (1-based), with the evidence: the attributes just above
/// the definition and its signature (`[numthreads]`, `[shader("…")]`, `SV_Target`, …), else the file
/// extension (`.comp`, `.frag.glsl`, `.rgen`, …), else a GLSL `layout(local_size_x …)` in the file.
fn stage_hint(file: &str, lines: &[String], def: u32) -> Option<(String, String)> {
    let d = def as usize - 1;
    let above = lines[d.saturating_sub(4)..d].join("\n");
    let mut sig = String::new();
    for l in lines.iter().skip(d).take(6) {
        sig.push_str(l.split("//").next().unwrap_or(""));
        sig.push('\n');
        if l.contains('{') || l.trim_end().ends_with(';') {
            break;
        }
    }
    let attrs = format!("{above}\n{sig}");
    if let Some(i) = attrs.find("[shader(\"") {
        let s = attrs[i + 9..].split('"').next().unwrap_or("");
        return Some((norm_stage(s), format!("[shader(\"{s}\")]")));
    }
    if attrs.contains("[numthreads") {
        return Some(("compute".into(), "[numthreads]".into()));
    }
    if attrs.contains("[outputtopology") {
        return Some(("mesh".into(), "[outputtopology]".into()));
    }
    let tail = sig.rsplit_once(')').map(|x| x.1).unwrap_or("");
    if sig.contains("SV_Target") {
        return Some(("fragment".into(), "SV_Target output".into()));
    }
    if tail.contains("SV_Position") {
        return Some(("vertex".into(), "SV_Position return".into()));
    }
    let name = lower(base_name(file));
    for ext in name.split('.').skip(1) {
        let s = norm_stage(ext);
        if ["compute", "vertex", "fragment", "geometry", "hull", "domain", "mesh", "task", "ray_tracing"].contains(&s.as_str()) {
            return Some((s, format!(".{ext} file")));
        }
    }
    if lines.iter().any(|l| l.contains("local_size_x")) {
        return Some(("compute".into(), "layout(local_size_x …)".into()));
    }
    None
}

/// Bring the shader index of `root` up to date (list the repo's shader files, re-read the ones whose
/// mtime changed; every file when the include folders changed) and run `f` on it.
fn with_index<R>(root: &Path, include_dirs: &[String], f: impl FnOnce(&ShaderIndex) -> R) -> R {
    let t = Instant::now();
    let mut cache = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    let ix = cache.entry(root.to_path_buf()).or_default();
    if ix.include_dirs != include_dirs {
        ix.files.clear();
        ix.include_dirs = include_dirs.to_vec();
    }
    let names: Vec<String> = repo_files(root).iter().filter(|f| is_shader_file(f)).cloned().collect();
    let mut reread = 0;
    let keep: HashSet<&String> = names.iter().collect();
    ix.files.retain(|k, _| keep.contains(k));
    for rel in &names {
        let mt = mtime(&root.join(rel));
        if ix.files.get(rel).is_some_and(|f| f.mtime == mt && mt.is_some()) {
            continue;
        }
        if let Some(sf) = read_shader(root, rel, mt, include_dirs) {
            ix.files.insert(rel.clone(), sf);
            reread += 1;
        }
    }
    if reread > 0 {
        log::debug!("source: shader index of {} refreshed ({reread} of {} files read) in {:.1} ms", root.display(), names.len(), t.elapsed().as_secs_f64() * 1e3);
    }
    f(ix)
}

/// Line (1-based) where `kernel` is defined in `lines` (a function definition, not a call).
fn entry_line(lines: &[String], kernel: &str) -> Option<u32> {
    for (i, l) in lines.iter().enumerate() {
        let mut from = 0;
        while let Some(pos) = l[from..].find(kernel) {
            let at = from + pos;
            from = at + kernel.len();
            let before = &l[..at];
            let rest = l[at + kernel.len()..].trim_start();
            if !rest.starts_with('(') || before.chars().last().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            let pre = before.trim();
            // a return type (possibly templated / attributed) and nothing else before the name
            let looks_like_def = !pre.is_empty()
                && !pre.starts_with("//")
                && !pre.starts_with("return")
                && !pre.contains(['=', '(', '.', ',', ';', '?', '+', '-', '*', '/', '&', '|', '!'])
                && !rest.trim_end().ends_with(';');
            if looks_like_def {
                return Some(i as u32 + 1);
            }
        }
    }
    None
}

/// Last line (1-based) of the function starting at `start`: brace matching from its first `{`.
fn body_end(lines: &[String], start: u32) -> u32 {
    let mut depth = 0i32;
    let mut opened = false;
    for (i, l) in lines.iter().enumerate().skip(start as usize - 1).take(3000) {
        let code = l.split("//").next().unwrap_or("");
        for c in code.chars() {
            if c == '{' {
                depth += 1;
                opened = true;
            } else if c == '}' {
                depth -= 1;
                if opened && depth == 0 {
                    return i as u32 + 1;
                }
            }
        }
    }
    start
}

/// Lines (1-based) in `[a, b]` mentioning identifier `name`.
fn lines_with(lines: &[String], name: &str, a: u32, b: u32, max: usize) -> Vec<u32> {
    let mut out = Vec::new();
    for i in a.max(1)..=b.min(lines.len() as u32) {
        let l = &lines[i as usize - 1];
        if identifiers(l.split("//").next().unwrap_or("")).contains(name) {
            out.push(i);
            if out.len() >= max {
                break;
            }
        }
    }
    out
}

/// Identifiers of a file and everything it includes (transitively).
fn closure_idents<'a>(ix: &'a ShaderIndex, root_file: &str) -> Vec<&'a HashSet<String>> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut stack = vec![root_file];
    let mut out = Vec::new();
    while let Some(f) = stack.pop() {
        if !seen.insert(f) {
            continue;
        }
        if let Some(sf) = ix.files.get(f) {
            out.push(&sf.idents);
            for inc in &sf.includes {
                stack.push(inc.as_str());
            }
        }
        if seen.len() > 200 {
            break;
        }
    }
    out
}

/// A SPIR-V name worth matching against the source: resource / struct / variable names, not
/// numeric ids, scalar / vector / pointer type names, constants or builtins.
pub fn useful_spirv_name(n: &str) -> bool {
    if n.len() < 2 || n.as_bytes()[0].is_ascii_digit() {
        return false;
    }
    let l = lower(n);
    if l == "main" {
        return false;
    }
    for p in ["type_", "_ptr_", "gl_", "ptr_", "_arr_", "_runtimearr_", "spirv_"] {
        if l.starts_with(p) {
            return false;
        }
    }
    let core = l.trim_start_matches(|c: char| c == 'v' || c == 'm' || c.is_ascii_digit());
    for t in ["float", "uint", "int", "bool", "half", "double", "void", "ushort", "short", "ulong", "long"] {
        if l == t || core == t || core.starts_with(&format!("{t}_")) || l.starts_with(&format!("{t}_")) {
            return false;
        }
    }
    !(l.starts_with("arr") || l.starts_with("_struct") || l.starts_with("const"))
}

/// `in_var_POSITION_RWS` → `POSITION_RWS` (the HLSL semantic); other names unchanged.
fn source_name(n: &str) -> &str {
    n.strip_prefix("in_var_").or_else(|| n.strip_prefix("out_var_")).unwrap_or(n)
}

/// `%Name` tokens of SPIR-V lines.
pub fn spirv_names<'a>(texts: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in texts {
        let mut rest = t;
        while let Some(i) = rest.find('%') {
            rest = &rest[i + 1..];
            let name: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
            if useful_spirv_name(&name) && !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// The shader whose source is wanted.
#[derive(Debug, Clone, Default)]
pub struct ShaderQuery {
    pub entry_point: String,
    /// Stage name ("compute", "fragment", …), when known.
    pub stage: Option<String>,
    /// SPIR-V names seen in the shader's hot lines.
    pub names: Vec<String>,
    /// Include folders (Settings `shaderIncludeDirs`): repo-relative, or absolute inside the repo.
    pub include_dirs: Vec<String>,
}

/// Ranked candidate source locations for a shader, as JSON: every shader file of the repo that
/// defines the entry point, scored by stage agreement and the SPIR-V names found in it (or its includes).
pub fn rank_candidates(root: &Path, q: &ShaderQuery, limit: usize) -> Vec<Value> {
    let include_dirs = normalize_include_dirs(root, &q.include_dirs);
    with_index(root, &include_dirs, |ix| {
        let mut kernel = q.entry_point.trim().to_string();
        // Nsight de-duplicates names ("vert_2", "frag_1"): fall back to the base name when nothing has it
        let known = |k: &str| ix.files.values().any(|f| f.idents.contains(k));
        if !known(&kernel) {
            if let Some((base, n)) = kernel.rsplit_once('_') {
                if !base.is_empty() && n.chars().all(|c| c.is_ascii_digit()) && known(base) {
                    kernel = base.to_string();
                }
            }
        }
        let stage = q.stage.as_deref().map(norm_stage);
        // candidate files: the ones defining the entry point
        let mut files: Vec<(&String, &ShaderFile, u32)> =
            ix.files.iter().filter(|(_, f)| f.idents.contains(&kernel)).filter_map(|(k, f)| entry_line(&f.lines, &kernel).map(|d| (k, f, d))).collect();
        files.sort_by(|a, b| a.0.cmp(b.0));
        let names: Vec<&String> = q.names.iter().filter(|n| **n != kernel).collect();
        let mut out: Vec<(f64, Value)> = Vec::new();
        for (file, sf, def) in files {
            let hint = stage_hint(file, &sf.lines, def);
            let mut evidence: Vec<String> = vec![format!("entry point `{kernel}` defined at line {def}")];
            let mut score = match (&stage, &hint) {
                (Some(s), Some((h, why))) if s == h => {
                    evidence.push(format!("stage {h} ({why}) matches the trace"));
                    0.6
                }
                (Some(s), Some((h, why))) => {
                    evidence.push(format!("stage {h} ({why}) differs from the trace's {s}"));
                    0.3
                }
                (_, Some((h, why))) => {
                    evidence.push(format!("stage {h} ({why})"));
                    0.5
                }
                (_, None) => {
                    evidence.push("stage not evident from the file".into());
                    0.5
                }
            };
            let (a, b) = (def, body_end(&sf.lines, def));
            let closure = closure_idents(ix, file);
            let mut found = Vec::new();
            let mut missing = Vec::new();
            let mut weight = 0.0;
            let mut resource_lines = Vec::new();
            for n in &names {
                let sn = source_name(n);
                if sf.idents.contains(sn) {
                    weight += 1.0;
                    let ls = lines_with(&sf.lines, sn, a, b, 4);
                    let ls = if ls.is_empty() { lines_with(&sf.lines, sn, 1, sf.lines.len() as u32, 3) } else { ls };
                    found.push(format!("{n}{}", if ls.is_empty() { String::new() } else { format!(" (lines {})", ls.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")) }));
                    if !ls.is_empty() {
                        resource_lines.push(json!({"name": n, "source_name": sn, "lines": ls}));
                    }
                } else if closure.iter().any(|s| s.contains(sn)) {
                    weight += 0.7;
                    found.push(format!("{n} (via #include)"));
                } else {
                    missing.push(n.to_string());
                }
            }
            if !names.is_empty() {
                score += 0.4 * weight / names.len() as f64;
                if !found.is_empty() {
                    evidence.push(format!("SPIR-V names found in the source: {}", found.join(", ")));
                }
                if !missing.is_empty() {
                    evidence.push(format!("SPIR-V names not found: {}", missing.join(", ")));
                }
            }
            out.push((
                score,
                json!({"file": file, "line": def, "entry_point": kernel, "body_lines": [a, b], "stage": hint.map(|h| h.0),
                       "evidence": evidence, "resource_lines": resource_lines}),
            ));
        }
        out.sort_by(|x, y| y.0.total_cmp(&x.0));
        let best = out.first().map_or(0.0, |x| x.0);
        let second = out.get(1).map_or(0.0, |x| x.0);
        // candidates within this score of the best are indistinguishable by the evidence at hand
        const TIE: f64 = 0.05;
        let tied = out.iter().filter(|x| best - x.0 < TIE).count();
        out.into_iter()
            .take(limit)
            .enumerate()
            .map(|(i, (s, mut v))| {
                let conf = if i == 0 && s >= 0.8 && best - second >= 0.15 {
                    "high"
                } else if s >= 0.6 && (i == 0 || best - s < TIE) {
                    "medium"
                } else {
                    "low"
                };
                v["score"] = json!((s * 100.0).round() / 100.0);
                v["confidence"] = json!(conf);
                if tied > 1 && best - s < TIE {
                    v["ambiguous"] = json!(format!(
                        "{tied} candidates score within {TIE} of each other: the entry point and SPIR-V names do not separate them; name them all or say which is likely and why"
                    ));
                }
                v
            })
            .collect()
    })
}

/// A source path from the trace's debug info (absolute, as on the build machine) → the repo file it
/// names: the path itself when it is inside the repo, else the repo file with the same name and the
/// longest common path suffix.
pub fn map_debug_path(root: &Path, trace_file: &str) -> Option<String> {
    let t = trace_file.trim().replace('\\', "/");
    let r = root.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_string();
    if let Some(rel) = lower(&t).strip_prefix(&format!("{}/", lower(&r))).map(|_| &t[r.len() + 1..]) {
        if let Some(rel) = join_rel("", rel) {
            if root.join(&rel).is_file() {
                return Some(rel);
            }
        }
    }
    let t = join_rel("", t.split_once(':').map_or(t.as_str(), |x| x.1)).unwrap_or_default();
    similar_files(root, &t, 1).into_iter().find(|f| lower(base_name(f)) == lower(base_name(&t)))
}

/// SPIR-V names of a stored shader's hot lines (intermediate files only).
fn shader_spirv_names(conn: &Connection, trace: TraceId, shader: u32) -> ToolResult<(Vec<String>, bool, usize)> {
    if !has_table(conn, "shader_hotspots") {
        return Ok((Vec::new(), false, 0));
    }
    let lines = rows(conn, "SELECT file, line_text FROM shader_hotspots WHERE trace_id = ? AND shader_index = ? ORDER BY rank", params![trace, shader], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    let spirv = !lines.is_empty() && lines.iter().all(|l| is_intermediate_file(&l.0));
    let texts: Vec<&str> = lines.iter().filter_map(|l| l.1.as_deref()).collect();
    Ok((spirv_names(texts), spirv, lines.len()))
}

/// Source files (not intermediate SPIR-V / DXIL) of a stored shader's hot lines: debug-info paths.
fn shader_debug_files(conn: &Connection, trace: TraceId, shader: u32) -> ToolResult<Vec<String>> {
    if !has_table(conn, "shader_hotspots") {
        return Ok(Vec::new());
    }
    let files = rows(conn, "SELECT DISTINCT file FROM shader_hotspots WHERE trace_id = ? AND shader_index = ? AND file <> '' ORDER BY file", params![trace, shader], |r| {
        r.get::<_, String>(0)
    })?;
    Ok(files.into_iter().filter(|f| !is_intermediate_file(f)).collect())
}

/// Recommendation printed with every result: line-exact hotspots need shaders with debug info.
pub const DEBUG_INFO_NOTE: &str = "Line-exact hotspots need shaders built with debug info. Keep the optimisation level \
and add the compiler's debug flags, e.g. DXC -Zi -Qembed_debug (HLSL → SPIR-V or DXIL), glslang -g / glslc -g (GLSL), \
slangc -g (Slang): the instructions stay the same and the trace then carries the source with line markers pointing at \
the real files (hotspot files become source paths; include paths can mix \\ and /). Naming passes and shader modules \
with debug markers / object names helps too. Without debug info, hot lines are SPIR-V: map the shader by entry point \
with find_shader_source.";

/// `find_shader_source`: candidate source locations of a trace shader (by `shader_index`) or of an entry
/// point name, in the configured source repository.
#[allow(clippy::too_many_arguments)]
pub fn find_shader_source(
    conn: &Connection,
    trace: Option<TraceId>,
    root: Option<&Path>,
    include_dirs: &[String],
    shader_index: Option<u32>,
    entry_point: Option<&str>,
    stage: Option<&str>,
    limit: usize,
) -> ToolResult<Value> {
    let root = root.ok_or_else(|| {
        ToolError::new("source_repo_unavailable", "no source repository is configured")
            .hint("set the source repository in the app's settings (Claude panel → settings; stdio: --source-repo <path>), or answer from the trace alone")
    })?;
    if !root.is_dir() {
        return Err(ToolError::new("source_repo_unavailable", format!("source repository {} not found", root.display())));
    }
    let mut q = ShaderQuery { include_dirs: include_dirs.to_vec(), ..Default::default() };
    let mut shader_json = Value::Null;
    let mut spirv = false;
    let mut debug_files: Vec<String> = Vec::new();
    match (shader_index, entry_point) {
        (Some(si), _) => {
            let trace = trace.ok_or_else(|| ToolError::bad_args("shader_index needs a trace"))?;
            let cat = shader_catalog(conn, trace)?;
            let (name, st, file) = cat.get(&si).cloned().ok_or_else(|| {
                ToolError::new("not_found", format!("no shader {si} in trace {trace}")).hint("list them with shaders (pass_key optional)")
            })?;
            let (names, is_spirv, n) = shader_spirv_names(conn, trace, si)?;
            spirv = is_spirv;
            debug_files = shader_debug_files(conn, trace, si)?;
            // the display name is the entry point, except for generic ones shown as "main (<hash>)" or by their file
            let entry = if name == file.trim() || name.starts_with("main (") { "main".to_string() } else { name.clone() };
            q.entry_point = entry_point.map(str::to_string).unwrap_or(entry);
            q.stage = stage.map(str::to_string).or(Some(st.clone()));
            q.names = names;
            shader_json = json!({"shader_index": si, "name": name, "stage": st, "file": file, "hot_lines_stored": n,
                                 "source_kind": if is_spirv { "intermediate" } else if n > 0 { "source" } else { "unknown" }});
        }
        (None, Some(ep)) => {
            q.entry_point = ep.trim().to_string();
            q.stage = stage.map(str::to_string);
            // a trace shader with this entry point (unique) lends its SPIR-V names
            if let Some(trace) = trace {
                let cat = shader_catalog(conn, trace).unwrap_or_default();
                let hits: Vec<(&u32, &(String, String, String))> = cat.iter().filter(|(_, c)| c.0 == q.entry_point && q.stage.as_deref().is_none_or(|s| norm_stage(s) == norm_stage(&c.1))).collect();
                if hits.len() == 1 {
                    let (si, (name, st, file)) = hits[0];
                    let (names, is_spirv, n) = shader_spirv_names(conn, trace, *si)?;
                    spirv = is_spirv;
                    debug_files = shader_debug_files(conn, trace, *si)?;
                    q.names = names;
                    q.stage = q.stage.or(Some(st.clone()));
                    shader_json = json!({"shader_index": si, "name": name, "stage": st, "file": file, "hot_lines_stored": n});
                }
            }
        }
        (None, None) => return Err(ToolError::bad_args("give shader_index or entry_point")),
    }
    if q.entry_point.is_empty() {
        return Err(ToolError::bad_args("the shader has no entry point name to search for"));
    }
    let ep = q.entry_point.clone();
    q.names.retain(|n| *n != ep && ep.rsplit_once('_').is_none_or(|(b, _)| n != b));
    let cands = rank_candidates(root, &q, limit.clamp(1, 10));
    let mut out = json!({
        "trace": trace,
        "shader": shader_json,
        "entry_point": q.entry_point,
        "stage": q.stage,
        "spirv_names": q.names,
        "candidates": cands,
        "note": "Mapping by entry point, stage and the resource/type names in the SPIR-V hot lines: it finds the function, not the \
                 hot source line. Cite the candidate's file:line (entry point, or a resource_lines line) in sourceRefs; \
                 report_insight marks it origin \"repo\". Say in the finding that the mapping is by entry point, not line-exact.",
    });
    if !debug_files.is_empty() {
        // shaders built with debug info: their hot lines name real source files, line-exact
        out["debug_info_files"] = json!(debug_files
            .iter()
            .take(20)
            .map(|f| json!({"trace_file": f, "repo_file": map_debug_path(root, f)}))
            .collect::<Vec<_>>());
        out["note"] = json!(
            "The shader was built with debug info: its hot lines (shader_hotspots) name source files and lines directly. Cite \
             them via debug_info_files' repo_file (origin \"repo\") with the hot line numbers; the candidates below only \
             locate the entry point."
        );
    }
    if spirv || shader_json.is_null() {
        out["debug_info"] = json!(DEBUG_INFO_NOTE);
    }
    if out["candidates"].as_array().is_some_and(Vec::is_empty) {
        out["hint"] = json!(format!("no shader source defines `{}`; try Grep on the repo for the name, or a related resource name", q.entry_point));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spirv_names_keep_resources_only() {
        let n = spirv_names([
            "%613 = OpLoad %EnvMapData %612",
            "%x = OpLoad %type_2d_image %_ColorTexture",
            "%1 = OpLoad %v4float %in_var_POSITION_RWS",
            "%2 = OpFDiv %float %float_0_707106769 %uint_16 %gl_GlobalInvocationID %v2bool %_ptr_Function_uint",
        ]);
        assert_eq!(n, ["EnvMapData", "_ColorTexture", "in_var_POSITION_RWS"]);
        assert_eq!(source_name("in_var_POSITION_RWS"), "POSITION_RWS");
    }

    #[test]
    fn entry_definitions_not_calls() {
        let lines: Vec<String> = [
            "float3 x = frag(input);",
            "[numthreads(8, 8, 1)]",
            "void gather_far(in uint2 coord : SV_DispatchThreadID)",
            "{",
            "    if (a) { b(); }",
            "}",
            "float3 frag(in VaryingStruct input) : SV_Target",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(entry_line(&lines, "gather_far"), Some(3));
        assert_eq!(body_end(&lines, 3), 6);
        assert_eq!(entry_line(&lines, "frag"), Some(7));
        assert_eq!(line_count(b"a\nb\n"), 2);
        assert_eq!(line_count(b"a\nb"), 2);
        // stages from attributes and signatures
        assert_eq!(stage_hint("x.hlsl", &lines, 3).map(|h| h.0).as_deref(), Some("compute"));
        assert_eq!(stage_hint("x.hlsl", &lines, 7).map(|h| h.0).as_deref(), Some("fragment"));
    }

    #[test]
    fn stages_from_extensions_and_attributes() {
        let l = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(stage_hint("a/blur.comp", &l(&["void main()", "{", "}"]), 1).unwrap().0, "compute");
        assert_eq!(stage_hint("oit.frag.glsl", &l(&["void main()", "{", "}"]), 1).unwrap().0, "fragment");
        assert_eq!(stage_hint("x.glsl", &l(&["layout(local_size_x = 64) in;", "void main()", "{", "}"]), 2).unwrap().0, "compute");
        assert_eq!(stage_hint("rt.slang", &l(&["[shader(\"closesthit\")]", "void hit(inout Payload p)", "{", "}"]), 2).unwrap().0, "ray_tracing");
        assert_eq!(stage_hint("v.hlsl", &l(&["float4 vs(float3 p : POSITION) : SV_Position", "{", "}"]), 1).unwrap().0, "vertex");
        assert_eq!(stage_hint("u.hlsl", &l(&["float4 f(float3 p)", "{", "}"]), 1), None);
        assert!(is_shader_file("shaders/a.frag.glsl") && is_shader_file("B.HLSL") && !is_shader_file("readme.md") && !is_shader_file("x.cpp"));
    }

    #[test]
    fn include_paths() {
        assert_eq!(join_rel("shaders/post", "../common/math.hlsl").as_deref(), Some("shaders/common/math.hlsl"));
        assert_eq!(join_rel("", "../x.hlsl"), None);
        assert_eq!(include_target("#include \"a/b.hlsl\" // c"), Some("a/b.hlsl"));
        assert_eq!(include_target("  #  include <lib/c.glsl>"), Some("lib/c.glsl"));
        assert_eq!(include_target("#define X"), None);
        let root = Path::new("C:/src/engine");
        assert_eq!(
            normalize_include_dirs(root, &["shaders/include/".into(), "C:\\src\\engine\\third_party\\".into(), "D:/elsewhere".into(), "c:/src/engine".into(), " ".into()]),
            ["shaders/include", "third_party"]
        );
    }

    #[test]
    fn trace_file_names() {
        assert!(same_trace_file("shaders/oitSpinlock.frag.glsl", "oitSpinlock.frag.glsl"));
        assert!(same_trace_file("comp.10000.spv (faa5e3917b3fc3e4)", "comp.10000.spv (faa5e3917b3fc3e4)"));
        assert!(!same_trace_file("gather.compute", "oitSpinlock.frag.glsl"));
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// A small engine layout: two files define `gather_far` (one a compute kernel using the trace's
    /// resources), two `frag`s; one include resolves through an include folder.
    #[test]
    fn ranks_candidates_by_stage_and_spirv_names() {
        let root = std::env::temp_dir().join(format!("profile-mcp-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        write(&root, "shaders/include/camera_data.hlsl", "struct CameraData { float4x4 view; };\ncbuffer ViewConstants { CameraData _Camera; };\n");
        write(
            &root,
            "shaders/post/dof/gather.hlsl",
            "#include \"camera_data.hlsl\"\nTexture2D<float3> _ColorTexture;\nRWTexture2D<float3> _FarColorTextureRW;\n[numthreads(8, 8, 1)]\nvoid gather_far(in uint2 coord : SV_DispatchThreadID)\n{\n    CameraData camera = current_camera_data();\n    float3 c = _ColorTexture.Load(int3(coord, 0));\n    _FarColorTextureRW[coord] = c;\n}\n",
        );
        write(&root, "shaders/old/gather_copy.hlsl", "void gather_far(uint2 c : SV_DispatchThreadID)\n{\n}\n");
        write(&root, "shaders/forward/render.hlsl", "struct V { float3 positionRWS : POSITION_RWS; uint matID : MATID; };\nfloat3 frag(in V input) : SV_Target\n{\n    MaterialData m = _MaterialBuffer[input.matID];\n    EnvMapData e;\n    return 0;\n}\n");
        write(&root, "shaders/sky_box.hlsl", "float4 frag(float4 p : SV_Position) : SV_Target\n{\n    EnvMapData e;\n    return 0;\n}\n");
        write(&root, "src/notes.txt", "void gather_far(uint2 c)\n{\n}\n");

        let names = vec!["CameraData".to_string(), "_ColorTexture".into(), "_FarColorTextureRW".into(), "ViewConstants".into()];
        let q = ShaderQuery { entry_point: "gather_far".into(), stage: Some("compute".into()), names: names.clone(), include_dirs: vec!["shaders/include".into()] };
        let c = rank_candidates(&root, &q, 5);
        assert_eq!(c.len(), 2, "{c:?}");
        assert_eq!(c[0]["file"], "shaders/post/dof/gather.hlsl");
        assert_eq!(c[0]["line"], 5);
        assert_eq!(c[0]["stage"], "compute");
        assert_eq!(c[0]["confidence"], "high", "{}", c[0]);
        assert!(c[0]["evidence"].to_string().contains("ViewConstants (via #include)"), "{}", c[0]);
        assert!(c[0]["resource_lines"].as_array().unwrap().iter().any(|r| r["name"] == "_ColorTexture" && r["lines"][0] == 8), "{}", c[0]);
        assert_eq!(c[1]["file"], "shaders/old/gather_copy.hlsl");
        assert_eq!(c[1]["confidence"], "low");
        // without the include folder, ViewConstants is not reachable from the kernel's file
        let c = rank_candidates(&root, &ShaderQuery { include_dirs: vec![], ..q.clone() }, 5);
        assert!(c[0]["evidence"].to_string().contains("SPIR-V names not found: ViewConstants"), "{}", c[0]);
        // generic "frag": the SPIR-V names (incl. an input semantic) pick the forward shader; Nsight's "frag_1" suffix is dropped
        let q = ShaderQuery { entry_point: "frag_1".into(), stage: Some("pixel".into()), names: vec!["MaterialData".into(), "EnvMapData".into(), "in_var_POSITION_RWS".into()], include_dirs: vec![] };
        let c = rank_candidates(&root, &q, 5);
        assert_eq!(c[0]["file"], "shaders/forward/render.hlsl", "{c:?}");
        assert_eq!((c[0]["entry_point"].as_str(), c[0]["line"].as_u64()), (Some("frag"), Some(2)));
        assert_eq!(c[1]["file"], "shaders/sky_box.hlsl");
        // an edited file is re-read (mtime)
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&root, "shaders/post/dof/gather.hlsl", "\n[numthreads(8, 8, 1)]\nvoid gather_far(uint2 c : SV_DispatchThreadID)\n{\n}\n");
        let q = ShaderQuery { entry_point: "gather_far".into(), stage: Some("compute".into()), ..Default::default() };
        assert_eq!(rank_candidates(&root, &q, 5)[0]["line"], 3);
        // debug-info paths from another machine map by path suffix
        assert_eq!(map_debug_path(&root, "D:\\build\\engine\\shaders/post//dof\\gather.hlsl").as_deref(), Some("shaders/post/dof/gather.hlsl"));
        let abs = format!("{}/shaders/sky_box.hlsl", root.display());
        assert_eq!(map_debug_path(&root, &abs).as_deref(), Some("shaders/sky_box.hlsl"));
        assert_eq!(map_debug_path(&root, "D:/x/missing.hlsl"), None);
        // repo checks
        assert_eq!(check_repo_file(&root, "shaders/sky_box.hlsl", Some(5)), RepoCheck::Found);
        assert_eq!(check_repo_file(&root, "shaders/sky_box.hlsl", Some(6)), RepoCheck::LineOutOfRange { lines: 5 });
        assert_eq!(check_repo_file(&root, "sky_box.hlsl", None), RepoCheck::Missing);
        assert_eq!(similar_files(&root, "sky_box.hlsl", 3), ["shaders/sky_box.hlsl"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
