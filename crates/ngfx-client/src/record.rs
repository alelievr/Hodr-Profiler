//! Session recording and replay.
//!
//! File format: JSON lines, optionally gzip-compressed (`.gz` suffix when writing; gzip magic when
//! reading). One line per call:
//! `{"tool": …, "args": …, "response": <payload>}` or
//! `{"tool": …, "args": …, "error": {"kind", "code", "message", "payload"}}`.
//! Lines without `"tool"` (e.g. `{"meta": …}` headers) are ignored by the replayer.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use serde_json::{Map, Value, json};

use crate::{Error, McpCall, Result};

/// Placeholder that replaces normalised argument values (see [`normalize_args`]).
pub const NORMALIZED: &str = "<normalized>";

/// Serialize an error for a recording: `{kind, code, message, payload}`.
pub fn error_to_json(e: &Error) -> Value {
    let (code, message, payload) = match e {
        Error::NotFound(m) | Error::Protocol(m) => (Value::Null, m.clone(), Value::Null),
        Error::Io(io) => (Value::Null, io.to_string(), Value::Null),
        Error::Rpc { code, message, data } => (json!(code), message.clone(), data.clone()),
        Error::Tool { code, message, payload } => (json!(code), message.clone(), payload.clone()),
        Error::Timeout(ms) => (json!(ms), e.to_string(), Value::Null),
        Error::Cancelled => (Value::Null, e.to_string(), Value::Null),
    };
    json!({"kind": e.kind(), "code": code, "message": message, "payload": payload})
}

/// Rebuild the error variant written by [`error_to_json`].
pub fn error_from_json(v: &Value) -> Error {
    let kind = v.get("kind").and_then(Value::as_str).unwrap_or("");
    let message = v.get("message").and_then(Value::as_str).unwrap_or("").to_string();
    let payload = v.get("payload").cloned().unwrap_or(Value::Null);
    let code = v.get("code").cloned().unwrap_or(Value::Null);
    match kind {
        "not_found" => Error::NotFound(message),
        "io" => Error::Io(std::io::Error::other(message)),
        "rpc" => Error::Rpc { code: code.as_i64().unwrap_or(0), message, data: payload },
        "tool" => Error::Tool {
            code: match code {
                Value::String(s) => s,
                Value::Null => String::new(),
                other => other.to_string(),
            },
            message,
            payload,
        },
        "timeout" => Error::Timeout(code.as_u64().unwrap_or(0)),
        "cancelled" => Error::Cancelled,
        _ => Error::Protocol(message),
    }
}

enum Sink {
    Plain(BufWriter<File>),
    Gz(GzEncoder<BufWriter<File>>),
}

impl Sink {
    fn write_line(&mut self, v: &Value) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(v).map_err(std::io::Error::other)?;
        line.push(b'\n');
        match self {
            // Plain files are flushed per line so a crash keeps everything recorded so far.
            Sink::Plain(w) => {
                w.write_all(&line)?;
                w.flush()
            }
            Sink::Gz(w) => w.write_all(&line),
        }
    }

    fn finish(self) -> std::io::Result<()> {
        match self {
            Sink::Plain(mut w) => w.flush(),
            Sink::Gz(w) => w.finish()?.flush(),
        }
    }
}

/// Wraps any [`McpCall`] and appends one JSON line per call (response or error) to a file.
/// Paths ending in `.gz` are gzip-compressed (finish with [`Recorder::finish`]; dropping also
/// finishes the stream but swallows errors).
pub struct Recorder<T: McpCall> {
    inner: T,
    sink: Option<Sink>,
    path: PathBuf,
    write_error: Option<std::io::Error>,
    calls: u64,
}

impl<T: McpCall> Recorder<T> {
    /// Create (truncate) `path` and record into it.
    pub fn create(inner: T, path: &Path) -> Result<Self> {
        Self::with_file(inner, path, File::create(path)?)
    }

    /// Append to `path` (a gzip file gets a new gzip member; the replayer reads multi-member files).
    pub fn append(inner: T, path: &Path) -> Result<Self> {
        let f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
        Self::with_file(inner, path, f)
    }

    fn with_file(inner: T, path: &Path, f: File) -> Result<Self> {
        let w = BufWriter::new(f);
        let gz = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gz"));
        let sink = if gz { Sink::Gz(GzEncoder::new(w, Compression::best())) } else { Sink::Plain(w) };
        Ok(Self { inner, sink: Some(sink), path: path.to_path_buf(), write_error: None, calls: 0 })
    }

    /// Write a non-call line `{"meta": meta}` (ignored by the replayer).
    pub fn write_meta(&mut self, meta: Value) -> Result<()> {
        self.write(&json!({ "meta": meta }));
        self.check()
    }

    pub fn inner(&self) -> &T {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Number of calls recorded so far.
    pub fn calls(&self) -> u64 {
        self.calls
    }

    /// Flush/finish the file and return the wrapped client. Reports the first write error, if any.
    pub fn finish(mut self) -> Result<T> {
        if let Some(sink) = self.sink.take() {
            if let Err(e) = sink.finish() {
                self.write_error.get_or_insert(e);
            }
        }
        match self.write_error.take() {
            Some(e) => Err(Error::Io(e)),
            None => Ok(self.inner),
        }
    }

    fn write(&mut self, v: &Value) {
        if let Some(sink) = self.sink.as_mut() {
            if let Err(e) = sink.write_line(v) {
                log::error!("recorder: writing {}: {e}", self.path.display());
                self.write_error.get_or_insert(e);
            }
        }
    }

    fn check(&mut self) -> Result<()> {
        match &self.write_error {
            Some(e) => Err(Error::Io(std::io::Error::new(e.kind(), e.to_string()))),
            None => Ok(()),
        }
    }
}

impl<T: McpCall> McpCall for Recorder<T> {
    fn call(&mut self, tool: &str, args: Value) -> Result<Value> {
        let r = self.inner.call(tool, args.clone());
        let line = match &r {
            Ok(v) => json!({"tool": tool, "args": args, "response": v}),
            Err(e) => json!({"tool": tool, "args": args, "error": error_to_json(e)}),
        };
        self.write(&line);
        self.calls += 1;
        r
    }

    fn restart(&mut self) -> Result<()> {
        self.inner.restart()
    }
}

/// Normalise call arguments for matching: every string value (at any depth) of a key in
/// `normalize_keys` becomes [`NORMALIZED`]; with `ignore_paging`, top-level `limit` is dropped and
/// `offset: 0` is dropped (so page size does not matter, only the page start does).
pub fn normalize_args(args: &Value, normalize_keys: &[String], ignore_paging: bool) -> Value {
    fn walk(v: &Value, keys: &[String]) -> Value {
        match v {
            Value::Object(m) => {
                let mut out = Map::new();
                for (k, x) in m {
                    let nx = if x.is_string() && keys.iter().any(|n| n == k) { Value::String(NORMALIZED.into()) } else { walk(x, keys) };
                    out.insert(k.clone(), nx);
                }
                Value::Object(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(|x| walk(x, keys)).collect()),
            other => other.clone(),
        }
    }
    let mut v = walk(args, normalize_keys);
    if ignore_paging {
        if let Value::Object(m) = &mut v {
            m.remove("limit");
            if m.get("offset").and_then(Value::as_u64) == Some(0) {
                m.remove("offset");
            }
        }
    }
    v
}

/// Canonical JSON text: object keys sorted at every depth, no whitespace.
fn canonical(v: &Value) -> String {
    fn go(v: &Value, out: &mut String) {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String(k.clone()).to_string());
                    out.push(':');
                    if let Some(x) = m.get(k) {
                        go(x, out);
                    }
                }
                out.push('}');
            }
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    go(x, out);
                }
                out.push(']');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut s = String::new();
    go(v, &mut s);
    s
}

#[derive(Clone)]
struct Entry {
    tool: String,
    args: Value,
    outcome: std::result::Result<Value, Value>,
}

/// [`McpCall`] served from a recording. A call matches a recorded line with the same tool and the same
/// canonical (key-sorted) arguments after [`normalize_args`]: by default `trace_id` and `path` string
/// values are normalised (trace ids die with the server; fixture paths are machine-specific) and paging
/// `limit` is ignored. Identical calls recorded several times are served in order, the last one
/// repeating. A recorded error comes back as the same [`Error`] variant. An unmatched call gives
/// [`Error::Protocol`] naming the call.
pub struct Replayer {
    entries: Vec<Entry>,
    index: HashMap<String, Vec<usize>>,
    cursors: HashMap<String, usize>,
    normalize_keys: Vec<String>,
    ignore_paging: bool,
    source: String,
    served: u64,
}

impl Replayer {
    /// Load a `.jsonl` or gzip-compressed `.jsonl.gz` recording.
    pub fn open(path: &Path) -> Result<Self> {
        let mut f = File::open(path)
            .map_err(|e| Error::Io(std::io::Error::new(e.kind(), format!("opening {}: {e}", path.display()))))?;
        let mut magic = [0u8; 2];
        let n = f.read(&mut magic)?;
        drop(f);
        let f = File::open(path)?;
        let reader: Box<dyn BufRead> =
            if n == 2 && magic == [0x1f, 0x8b] { Box::new(BufReader::new(MultiGzDecoder::new(f))) } else { Box::new(BufReader::new(f)) };
        Self::from_reader(reader, &path.display().to_string())
    }

    /// Load several recordings as one (e.g. an import session plus its analysis session). Identical calls
    /// are served in file order.
    pub fn open_all(paths: &[&Path]) -> Result<Self> {
        let mut entries = Vec::new();
        let mut sources = Vec::new();
        for p in paths {
            let r = Self::open(p)?;
            entries.extend(r.entries);
            sources.push(r.source);
        }
        let mut r = Self {
            entries,
            index: HashMap::new(),
            cursors: HashMap::new(),
            normalize_keys: vec!["trace_id".into(), "path".into()],
            ignore_paging: true,
            source: sources.join(" + "),
            served: 0,
        };
        r.reindex();
        Ok(r)
    }

    /// Load from JSON-lines text.
    pub fn from_jsonl(text: &str) -> Result<Self> {
        Self::from_reader(text.as_bytes(), "<memory>")
    }

    fn from_reader(reader: impl BufRead, source: &str) -> Result<Self> {
        let mut entries = Vec::new();
        for (i, line) in reader.lines().enumerate() {
            let line = line?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let v: Value = serde_json::from_str(line)
                .map_err(|e| Error::Protocol(format!("{source}:{}: invalid JSON line: {e}", i + 1)))?;
            let Some(tool) = v.get("tool").and_then(Value::as_str) else { continue };
            let args = v.get("args").cloned().unwrap_or(Value::Null);
            let outcome = match (v.get("response"), v.get("error")) {
                (_, Some(err)) => Err(err.clone()),
                (Some(resp), None) => Ok(resp.clone()),
                (None, None) => return Err(Error::Protocol(format!("{source}:{}: line has neither response nor error", i + 1))),
            };
            entries.push(Entry { tool: tool.to_string(), args, outcome });
        }
        let mut r = Self {
            entries,
            index: HashMap::new(),
            cursors: HashMap::new(),
            normalize_keys: vec!["trace_id".into(), "path".into()],
            ignore_paging: true,
            source: source.to_string(),
            served: 0,
        };
        r.reindex();
        Ok(r)
    }

    /// Keys whose string values are normalised before matching (default `["trace_id", "path"]`).
    pub fn set_normalize_keys(&mut self, keys: &[&str]) {
        self.normalize_keys = keys.iter().map(|k| k.to_string()).collect();
        self.reindex();
    }

    /// Whether `limit` (and `offset: 0`) are ignored when matching (default true).
    pub fn set_ignore_paging(&mut self, ignore: bool) {
        self.ignore_paging = ignore;
        self.reindex();
    }

    /// Number of recorded calls.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of calls served so far.
    pub fn served(&self) -> u64 {
        self.served
    }

    fn key(&self, tool: &str, args: &Value) -> String {
        format!("{tool} {}", canonical(&normalize_args(args, &self.normalize_keys, self.ignore_paging)))
    }

    fn reindex(&mut self) {
        let mut index: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, e) in self.entries.iter().enumerate() {
            index.entry(self.key(&e.tool, &e.args)).or_default().push(i);
        }
        self.index = index;
        self.cursors.clear();
    }
}

impl McpCall for Replayer {
    fn call(&mut self, tool: &str, args: Value) -> Result<Value> {
        let key = self.key(tool, &args);
        let Some(list) = self.index.get(&key) else {
            return Err(Error::Protocol(format!("replay ({}): no recorded call matches {key}", self.source)));
        };
        let cursor = self.cursors.entry(key).or_insert(0);
        let Some(&i) = list.get((*cursor).min(list.len().saturating_sub(1))) else {
            return Err(Error::Protocol(format!("replay ({}): empty match list", self.source)));
        };
        *cursor += 1;
        self.served += 1;
        match &self.entries[i].outcome {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(error_from_json(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ngfx-client-test-{}-{name}", std::process::id()))
    }

    /// Fake server: open_trace returns a fresh trace id; other calls echo; one tool errors.
    struct Fake {
        n: u32,
    }

    impl McpCall for Fake {
        fn call(&mut self, tool: &str, args: Value) -> Result<Value> {
            match tool {
                "gpu_trace.open_trace" => {
                    self.n += 1;
                    Ok(json!({"trace_id": format!("gpu-trace-{}", self.n), "opened": true}))
                }
                "markers" => Err(Error::Tool {
                    code: "gpu_trace_gtapi_failed".into(),
                    message: "GT_Queue_GetMarkerHierarchy failed with GTAPI result 4".into(),
                    payload: json!({"error_code": "gpu_trace_gtapi_failed", "gt_result": 4}),
                }),
                "bad" => Err(Error::Rpc { code: -32602, message: "Value does not satisfy the schema combinator".into(), data: json!(null) }),
                "slow" => Err(Error::Timeout(5)),
                _ => Ok(json!({"echo": args})),
            }
        }
    }

    fn record_session(path: &Path) {
        let mut rec = Recorder::create(Fake { n: 0 }, path).unwrap();
        rec.write_meta(json!({"note": "test"})).unwrap();
        let t = rec.call("gpu_trace.open_trace", json!({"path": "C:/a/b.ngfx-gputrace"})).unwrap();
        let id = t["trace_id"].as_str().unwrap().to_string();
        rec.call("info", json!({"query": "summary", "trace_id": id, "nested": {"trace_id": id, "x": [1, 2]}})).unwrap();
        rec.call("page", json!({"trace_id": id, "offset": 0, "limit": 10})).unwrap();
        rec.call("page", json!({"trace_id": id, "offset": 10, "limit": 10})).unwrap();
        assert!(rec.call("markers", json!({"trace_id": id, "queue_index": 0})).is_err());
        assert!(rec.call("bad", json!({})).is_err());
        assert!(rec.call("slow", json!({})).is_err());
        assert_eq!(rec.calls(), 7);
        rec.finish().unwrap();
    }

    fn check_replay(r: &mut Replayer) {
        assert_eq!(r.len(), 7);
        // Different trace id, different path, keys in another order: still matches.
        let t = r.call("gpu_trace.open_trace", json!({"path": "D:/elsewhere.ngfx-gputrace"})).unwrap();
        assert_eq!(t["trace_id"], "gpu-trace-1");
        let v = r.call("info", json!({"nested": {"x": [1, 2], "trace_id": "gpu-trace-99"}, "trace_id": "gpu-trace-99", "query": "summary"})).unwrap();
        assert_eq!(v["echo"]["query"], "summary");
        // Paging: limit ignored, offset 0 == absent.
        assert!(r.call("page", json!({"trace_id": "z", "limit": 500})).is_ok());
        assert!(r.call("page", json!({"trace_id": "z", "offset": 10, "limit": 10000})).is_ok());
        // Recorded errors come back as the same variant.
        match r.call("markers", json!({"trace_id": "q", "queue_index": 0})) {
            Err(Error::Tool { code, payload, .. }) => {
                assert_eq!(code, "gpu_trace_gtapi_failed");
                assert_eq!(payload["gt_result"], 4);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(r.call("bad", json!({})), Err(Error::Rpc { code: -32602, .. })));
        assert!(matches!(r.call("slow", json!({})), Err(Error::Timeout(5))));
        // Unmatched: different non-normalised argument.
        match r.call("info", json!({"query": "warnings", "trace_id": "x"})) {
            Err(Error::Protocol(m)) => assert!(m.contains("info") && m.contains("warnings"), "{m}"),
            other => panic!("unexpected {other:?}"),
        }
        match r.call("markers", json!({"trace_id": "q", "queue_index": 1})) {
            Err(Error::Protocol(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn record_and_replay_plain() {
        let p = tmp("plain.jsonl");
        record_session(&p);
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text.lines().count(), 8);
        let first_call: Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
        assert_eq!(first_call["tool"], "gpu_trace.open_trace");
        assert!(first_call["response"]["trace_id"].is_string());
        let err_line: Value = serde_json::from_str(text.lines().nth(5).unwrap()).unwrap();
        assert_eq!(err_line["error"]["kind"], "tool");
        assert_eq!(err_line["error"]["code"], "gpu_trace_gtapi_failed");
        let mut r = Replayer::open(&p).unwrap();
        check_replay(&mut r);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn record_and_replay_gzip() {
        let p = tmp("session.jsonl.gz");
        record_session(&p);
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(&bytes[..2], &[0x1f, 0x8b]);
        let mut r = Replayer::open(&p).unwrap();
        check_replay(&mut r);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn repeated_calls_served_in_order_then_last_repeats() {
        let text = [
            r#"{"tool":"t","args":{"a":1},"response":1}"#,
            r#"{"tool":"t","args":{"a":1},"response":2}"#,
            r#"{"meta":{"ignored":true}}"#,
        ]
        .join("\n");
        let mut r = Replayer::from_jsonl(&text).unwrap();
        assert_eq!(r.call("t", json!({"a": 1})).unwrap(), json!(1));
        assert_eq!(r.call("t", json!({"a": 1})).unwrap(), json!(2));
        assert_eq!(r.call("t", json!({"a": 1})).unwrap(), json!(2));
        assert_eq!(r.served(), 3);
    }

    #[test]
    fn strict_matching_options() {
        let text = r#"{"tool":"t","args":{"trace_id":"a","limit":10},"response":1}"#;
        let mut r = Replayer::from_jsonl(text).unwrap();
        assert!(r.call("t", json!({"trace_id": "b", "limit": 20})).is_ok());
        r.set_ignore_paging(false);
        assert!(r.call("t", json!({"trace_id": "b", "limit": 20})).is_err());
        assert!(r.call("t", json!({"trace_id": "b", "limit": 10})).is_ok());
        r.set_normalize_keys(&[]);
        assert!(r.call("t", json!({"trace_id": "b", "limit": 10})).is_err());
        assert!(r.call("t", json!({"trace_id": "a", "limit": 10})).is_ok());
    }

    #[test]
    fn error_json_roundtrip() {
        let errs = vec![
            Error::NotFound("x".into()),
            Error::Io(std::io::Error::other("disk")),
            Error::Protocol("p".into()),
            Error::Rpc { code: -32602, message: "m".into(), data: json!({"d": 1}) },
            Error::Tool { code: "c".into(), message: "m".into(), payload: json!({"error_code": "c"}) },
            Error::Timeout(42),
            Error::Cancelled,
        ];
        for e in errs {
            let back = error_from_json(&error_to_json(&e));
            assert_eq!(back.kind(), e.kind());
            assert_eq!(back.to_string(), e.to_string());
        }
    }

    #[test]
    fn canonical_sorts_keys() {
        assert_eq!(canonical(&json!({"b": 1, "a": {"d": [1, {"z": 0, "y": "s"}], "c": null}})), r#"{"a":{"c":null,"d":[1,{"y":"s","z":0}]},"b":1}"#);
    }
}
