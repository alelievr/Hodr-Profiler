//! Store access for the MCP tools: a source of DuckDB connections (the app's database, or the store
//! file opened read-only by the stdio binary), tool errors, and small SQL helpers.
//!
//! The tools only ever run their own `SELECT`s (there is no raw-SQL tool), so a connection borrowed
//! from the app's read-write database is safe to use.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use duckdb::{Connection, OptionalExt};
use serde_json::{Value, json};

/// Oldest store schema the tools understand (feature 2: queue ranges, API events, `complete`).
pub const MIN_SCHEMA_VERSION: i32 = 2;

/// A tool failure the caller (the model) should read: a stable code, a message and an optional hint
/// naming the tool or argument that fixes it.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
    pub hint: Option<String>,
    /// Structured detail for the caller (e.g. the rejected evidence of `report_insight`).
    pub details: Option<Value>,
}

impl ToolError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), hint: None, details: None }
    }

    pub fn details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn bad_args(message: impl Into<String>) -> Self {
        Self::new("invalid_arguments", message)
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({"error": self.code, "message": self.message});
        if let Some(h) = &self.hint {
            v["hint"] = json!(h);
        }
        if let Some(d) = &self.details {
            v["details"] = d.clone();
        }
        v
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl From<duckdb::Error> for ToolError {
    fn from(e: duckdb::Error) -> Self {
        ToolError::new("store_error", format!("store query failed: {e}"))
    }
}

pub type ToolResult<T> = Result<T, ToolError>;

type ConnectFn = dyn Fn() -> Result<Connection, String> + Send + Sync;

/// Where tool calls get their DuckDB connection. Each call gets a connection of its own (DuckDB
/// connections are `Send` but not `Sync`; clones of one database run concurrently).
#[derive(Clone)]
pub struct Source {
    connect: Arc<ConnectFn>,
    label: String,
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Source").field("label", &self.label).finish()
    }
}

impl Source {
    /// Connections from a callback. The app passes one that clones a connection of its current
    /// database, so a store switch in Settings is picked up on the next call.
    pub fn from_fn(label: impl Into<String>, f: impl Fn() -> Result<Connection, String> + Send + Sync + 'static) -> Self {
        Self { connect: Arc::new(f), label: label.into() }
    }

    /// Clones of an open connection (tests: a `store::Store::connection()`).
    pub fn from_connection(label: impl Into<String>, conn: Connection) -> Self {
        let base = Mutex::new(conn);
        Self::from_fn(label, move || {
            base.lock().unwrap_or_else(|e| e.into_inner()).try_clone().map_err(|e| format!("store connection: {e}"))
        })
    }

    /// Open a store file read-only (the stdio binary). Fails while another process (the app) holds
    /// the database: DuckDB allows one writer process and no readers next to it.
    pub fn open_read_only(path: &Path) -> Result<Self, String> {
        if !path.is_file() {
            return Err(format!("no profile store at {}", path.display()));
        }
        let cfg = store::duckdb_config()
            .map_err(|e| format!("duckdb config: {e}"))?
            .access_mode(duckdb::AccessMode::ReadOnly)
            .map_err(|e| format!("duckdb config: {e}"))?;
        let conn = Connection::open_with_flags(path, cfg).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("lock") || msg.contains("used by another process") {
                format!(
                    "the profile store {} is held by another process (the Hodr Profiler app?). While the app runs, \
                     connect to its HTTP endpoint instead (`hodr-profiler-mcp --print-config` prints it). DuckDB: {msg}",
                    path.display()
                )
            } else {
                format!("cannot open {} read-only: {msg}", path.display())
            }
        })?;
        check_schema(&conn).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self::from_connection(path.display().to_string(), conn))
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn connect(&self) -> ToolResult<Connection> {
        (self.connect)().map_err(|e| ToolError::new("store_unavailable", e))
    }
}

/// The store must have the feature-2 schema or newer (newer versions only add tables/columns).
pub fn check_schema(conn: &Connection) -> Result<i32, String> {
    let v: Option<i32> = conn
        .query_row("SELECT max(version) FROM schema_version", [], |r| r.get(0))
        .optional()
        .map_err(|e| format!("not a Hodr Profiler store: {e}"))?
        .flatten();
    match v {
        Some(v) if v >= MIN_SCHEMA_VERSION => Ok(v),
        Some(v) => Err(format!("store schema v{v} is too old (need v{MIN_SCHEMA_VERSION}+); open it once in the app to migrate")),
        None => Err("store has no schema version".into()),
    }
}

/// Does `table` exist in the main schema? (Feature-3 analysis tables are optional.)
pub fn has_table(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT count(*) FROM information_schema.tables WHERE table_schema = 'main' AND table_name = ?",
        [table],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

/// The app's Tauri identifier: its data directory is `%APPDATA%\com.hodr.profiler` on Windows.
pub const APP_ID: &str = "com.hodr.profiler";
/// The identifier before the rename to Hodr Profiler: the app copies its store and settings from this
/// directory at first start (`src-tauri/src/migrate.rs`); never written.
pub const LEGACY_APP_ID: &str = "com.gpuprofiler.app";

/// Data directory of an app identifier, as Tauri's `app_data_dir` places it.
pub fn app_data_dir_for(id: &str) -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("APPDATA") {
        return Some(PathBuf::from(d).join(id));
    }
    let home = std::env::var_os("HOME")?;
    let home = PathBuf::from(home);
    if cfg!(target_os = "macos") {
        Some(home.join("Library/Application Support").join(id))
    } else {
        Some(std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share")).join(id))
    }
}

/// The app's data directory (`%APPDATA%\com.hodr.profiler` on Windows, Tauri's `app_data_dir`).
pub fn app_data_dir() -> Option<PathBuf> {
    app_data_dir_for(APP_ID)
}

/// Environment variable `name`, else its pre-rename name `legacy` (logged as deprecated). Empty values
/// count as unset.
pub fn env_var_compat(name: &str, legacy: &str) -> Option<std::ffi::OsString> {
    if let Some(v) = std::env::var_os(name).filter(|v| !v.is_empty()) {
        return Some(v);
    }
    let v = std::env::var_os(legacy).filter(|v| !v.is_empty())?;
    log::warn!("{legacy} is deprecated: set {name} instead");
    Some(v)
}

/// `storePath` of the `settings.json` in `dir`, else `dir/profiles.duckdb`.
fn store_path_in(dir: &std::path::Path) -> PathBuf {
    let from_settings = std::fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("storePath").and_then(Value::as_str).map(str::trim).map(str::to_string))
        .filter(|s| !s.is_empty());
    from_settings.map(PathBuf::from).unwrap_or_else(|| dir.join("profiles.duckdb"))
}

/// The store the app uses: `storePath` from its `settings.json`, else `profiles.duckdb` in its data dir.
/// Before the app has run once under its current identifier (nothing migrated yet), the store of the
/// legacy data directory.
pub fn default_store_path() -> Option<PathBuf> {
    let dir = app_data_dir()?;
    let p = store_path_in(&dir);
    if !p.is_file() && !dir.join("settings.json").is_file() {
        if let Some(old) = app_data_dir_for(LEGACY_APP_ID).map(|d| store_path_in(&d)).filter(|o| o.is_file()) {
            log::info!("store: none in {} yet (start the app once to migrate); using the legacy store {}", dir.display(), old.display());
            return Some(old);
        }
    }
    Some(p)
}

/// Run a query and map every row.
pub fn rows<T, P: duckdb::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    f: impl FnMut(&duckdb::Row<'_>) -> duckdb::Result<T>,
) -> ToolResult<Vec<T>> {
    let mut st = conn.prepare_cached(sql)?;
    let out = st.query_map(params, f)?.collect::<duckdb::Result<Vec<T>>>()?;
    Ok(out)
}

/// Run a query returning at most one row.
pub fn row<T, P: duckdb::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    f: impl FnOnce(&duckdb::Row<'_>) -> duckdb::Result<T>,
) -> ToolResult<Option<T>> {
    let mut st = conn.prepare_cached(sql)?;
    Ok(st.query_row(params, f).optional()?)
}

/// `1, 2, 3` for an inlined `IN (…)` list (integers only, so inlining is safe).
pub fn int_list<I: std::fmt::Display>(v: impl IntoIterator<Item = I>) -> String {
    v.into_iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", ")
}

/// Does `table` have `column`? (Stores opened read-only may predate a migration.)
pub fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    conn.query_row(
        "SELECT count(*) FROM information_schema.columns WHERE table_schema = 'main' AND table_name = ? AND column_name = ?",
        [table, column],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

/// SQL expression of a shader's display name in table alias `s` (`shaders.display_name`, v8), else its catalog name.
pub fn shader_name_sql(conn: &Connection, alias: &str) -> String {
    if has_column(conn, "shaders", "display_name") {
        format!("coalesce(nullif({alias}.display_name, ''), {alias}.name)")
    } else {
        format!("{alias}.name")
    }
}

/// Passes whose label names their shaders (v8): pass key → (API-call label, source text).
pub fn pass_label_notes(conn: &Connection, trace: model::TraceId) -> std::collections::HashMap<u32, (String, String)> {
    if !has_column(conn, "passes", "api_label") {
        return Default::default();
    }
    rows(
        conn,
        "SELECT key, api_label, coalesce(label_source, '') FROM passes WHERE trace_id = ? AND api_label IS NOT NULL",
        duckdb::params![trace],
        |r| Ok((r.get::<_, u32>(0)?, (r.get::<_, String>(1)?, r.get::<_, String>(2)?))),
    )
    .map(|v| v.into_iter().collect())
    .unwrap_or_default()
}
