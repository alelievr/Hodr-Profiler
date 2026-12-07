//! Client for Nsight Graphics' `ngfx-mcp.exe` Native profile (stdio, MCP protocol 2026-07-28).
//! See docs/CONTRACT.md §ngfx-client for the quirks this must handle.
//!
//! - [`StdioClient`]: the live client (spawns `ngfx-mcp.exe`).
//! - [`call_paged`]: offset/limit paging over list queries.
//! - [`Recorder`] / [`Replayer`]: record a session to `.jsonl[.gz]` and replay it in tests.

use serde_json::Value;

mod record;
mod stdio;

pub use record::{Recorder, Replayer, error_from_json, error_to_json, normalize_args};
pub use stdio::{StdioClient, DEFAULT_TIMEOUT_MS, MIN_VERSION};

/// Errors from the MCP layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("ngfx-mcp.exe not found: {0}")]
    NotFound(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol: {0}")]
    Protocol(String),
    /// JSON-RPC error (e.g. -32602 "Invalid tool arguments").
    #[error("rpc error {code}: {message}")]
    Rpc { code: i64, message: String, data: Value },
    /// Tool-level error: `isError` result or a payload carrying `error_code`
    /// (e.g. `gpu_trace_gtapi_failed` with `gt_result` 4 for a queue without markers).
    #[error("tool error {code}: {message}")]
    Tool { code: String, message: String, payload: Value },
    #[error("timed out after {0} ms")]
    Timeout(u64),
    #[error("cancelled")]
    Cancelled,
}

impl Error {
    /// Short stable name of the variant, as written by the [`Recorder`].
    pub fn kind(&self) -> &'static str {
        match self {
            Error::NotFound(_) => "not_found",
            Error::Io(_) => "io",
            Error::Protocol(_) => "protocol",
            Error::Rpc { .. } => "rpc",
            Error::Tool { .. } => "tool",
            Error::Timeout(_) => "timeout",
            Error::Cancelled => "cancelled",
        }
    }

    /// The tool error code (`error_code`), when this is a tool error.
    pub fn tool_code(&self) -> Option<&str> {
        match self {
            Error::Tool { code, .. } => Some(code),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// The one seam between ingest and the MCP: a tool call returning the tool's structured payload.
/// Implemented by the live stdio client and by the fixture replayer used in tests.
pub trait McpCall {
    /// Call `tool` with `args`; returns `structuredContent` (or the JSON parsed from the text content).
    fn call(&mut self, tool: &str, args: Value) -> Result<Value>;

    /// Replace the server process with a fresh one: ngfx-mcp crashed on the `launch_session` after a failed one
    /// (measured 2026-12-06, Nsight 2026.4.1). Clients without a process do nothing.
    fn restart(&mut self) -> Result<()> {
        Ok(())
    }
}

impl<T: McpCall + ?Sized> McpCall for &mut T {
    fn call(&mut self, tool: &str, args: Value) -> Result<Value> {
        (**self).call(tool, args)
    }

    fn restart(&mut self) -> Result<()> {
        (**self).restart()
    }
}

impl<T: McpCall + ?Sized> McpCall for Box<T> {
    fn call(&mut self, tool: &str, args: Value) -> Result<Value> {
        (**self).call(tool, args)
    }

    fn restart(&mut self) -> Result<()> {
        (**self).restart()
    }
}

/// Turn a `tools/call` JSON-RPC `result` into the tool payload, or a tool error.
///
/// Payload = `structuredContent` when present and not null, else the concatenated `text` items of
/// `content` parsed as JSON (a non-JSON text is returned as a JSON string; no content gives `null`).
/// `isError: true`, or a payload object with `error_code`, gives [`Error::Tool`].
pub fn extract_payload(result: &Value) -> Result<Value> {
    let text = content_text(result);
    let payload = match result.get("structuredContent") {
        Some(v) if !v.is_null() => v.clone(),
        _ => match &text {
            Some(t) => serde_json::from_str::<Value>(t).unwrap_or_else(|_| Value::String(t.clone())),
            None => Value::Null,
        },
    };
    let is_error = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
    let error_code = payload.get("error_code").map(value_to_code);
    if is_error || error_code.is_some() {
        let code = error_code.unwrap_or_else(|| "tool_error".to_string());
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| payload.as_str().map(str::to_string))
            .or(text)
            .unwrap_or_default();
        return Err(Error::Tool { code, message, payload });
    }
    Ok(payload)
}

fn value_to_code(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn content_text(result: &Value) -> Option<String> {
    let items = result.get("content")?.as_array()?;
    let mut out = String::new();
    let mut any = false;
    for item in items {
        if let Some(t) = item.get("text").and_then(Value::as_str) {
            out.push_str(t);
            any = true;
        }
    }
    any.then_some(out)
}

/// Map a JSON-RPC `error` object to [`Error::Rpc`].
pub fn rpc_error(err: &Value) -> Error {
    Error::Rpc {
        code: err.get("code").and_then(Value::as_i64).unwrap_or(0),
        message: err.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
        data: err.get("data").cloned().unwrap_or(Value::Null),
    }
}

/// Call a list query page by page (`offset`/`limit`, `page` records per call, max 10000) until
/// `offset >= total`, and return all `records`. `args` must be a JSON object; its `offset`/`limit`
/// are overwritten. Stops early if a page comes back empty.
pub fn call_paged(mcp: &mut dyn McpCall, tool: &str, args: Value, page: u32) -> Result<Vec<Value>> {
    let Value::Object(base) = args else {
        return Err(Error::Protocol(format!("call_paged({tool}): args must be a JSON object")));
    };
    let page = page.clamp(1, 10_000);
    let mut out = Vec::new();
    let mut offset: u64 = 0;
    loop {
        let mut a = base.clone();
        a.insert("offset".into(), offset.into());
        a.insert("limit".into(), page.into());
        let payload = mcp.call(tool, Value::Object(a))?;
        let records = payload
            .get("records")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Protocol(format!("{tool}: paged payload without `records` array")))?;
        let n = records.len() as u64;
        out.extend(records.iter().cloned());
        offset += n;
        let total = payload.get("total").and_then(Value::as_u64);
        let more = match total {
            Some(t) => offset < t,
            // No total: keep going while pages come back full.
            None => n >= u64::from(page),
        };
        if !more || n == 0 {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn payload_prefers_structured_content() {
        let r = json!({"structuredContent": {"a": 1}, "content": [{"type": "text", "text": "{\"a\":2}"}]});
        assert_eq!(extract_payload(&r).unwrap(), json!({"a": 1}));
    }

    #[test]
    fn payload_from_text_content() {
        let r = json!({"content": [{"type": "text", "text": "{\"records\":"}, {"type": "text", "text": "[1,2]}"}]});
        assert_eq!(extract_payload(&r).unwrap(), json!({"records": [1, 2]}));
        let r = json!({"structuredContent": null, "content": [{"type": "text", "text": "hello"}]});
        assert_eq!(extract_payload(&r).unwrap(), json!("hello"));
        assert_eq!(extract_payload(&json!({"content": []})).unwrap(), Value::Null);
    }

    #[test]
    fn error_code_payload_is_tool_error() {
        let r = json!({"structuredContent": {"error_code": "gpu_trace_gtapi_failed", "message": "GTAPI failed", "gt_result": 4}});
        match extract_payload(&r) {
            Err(Error::Tool { code, message, payload }) => {
                assert_eq!(code, "gpu_trace_gtapi_failed");
                assert_eq!(message, "GTAPI failed");
                assert_eq!(payload["gt_result"], 4);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn is_error_with_text_is_tool_error() {
        let r = json!({"isError": true, "content": [{"type": "text", "text": "bad things"}]});
        match extract_payload(&r) {
            Err(Error::Tool { code, message, .. }) => {
                assert_eq!(code, "tool_error");
                assert_eq!(message, "bad things");
            }
            other => panic!("unexpected {other:?}"),
        }
        let r = json!({"isError": true, "content": [{"type": "text", "text": "{\"error_code\":\"x\",\"message\":\"m\"}"}]});
        assert_eq!(extract_payload(&r).unwrap_err().tool_code(), Some("x"));
    }

    #[test]
    fn rpc_error_mapping() {
        let e = rpc_error(&json!({"code": -32602, "message": "Value does not satisfy the schema combinator", "data": {"x": 1}}));
        match e {
            Error::Rpc { code, message, data } => {
                assert_eq!(code, -32602);
                assert!(message.contains("schema combinator"));
                assert_eq!(data, json!({"x": 1}));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// In-memory list server: `n` records, honours offset/limit, reports `total`.
    struct FakeList {
        n: u64,
        calls: Vec<Value>,
    }

    impl McpCall for FakeList {
        fn call(&mut self, _tool: &str, args: Value) -> Result<Value> {
            self.calls.push(args.clone());
            let off = args["offset"].as_u64().unwrap_or(0);
            let lim = args["limit"].as_u64().unwrap_or(500);
            let end = (off + lim).min(self.n);
            let records: Vec<Value> = (off..end).map(|i| json!({"i": i})).collect();
            Ok(json!({"total": self.n, "records": records, "records_truncated": end < self.n}))
        }
    }

    #[test]
    fn paging_collects_all_records() {
        let mut f = FakeList { n: 25, calls: vec![] };
        let recs = call_paged(&mut f, "t", json!({"trace_id": "x", "query": "q"}), 10).unwrap();
        assert_eq!(recs.len(), 25);
        assert_eq!(recs[24], json!({"i": 24}));
        let offsets: Vec<u64> = f.calls.iter().map(|c| c["offset"].as_u64().unwrap()).collect();
        assert_eq!(offsets, vec![0, 10, 20]);
        assert!(f.calls.iter().all(|c| c["limit"] == 10 && c["query"] == "q"));
    }

    #[test]
    fn paging_exact_multiple_and_empty() {
        let mut f = FakeList { n: 20, calls: vec![] };
        assert_eq!(call_paged(&mut f, "t", json!({}), 10).unwrap().len(), 20);
        assert_eq!(f.calls.len(), 2);
        let mut f = FakeList { n: 0, calls: vec![] };
        assert!(call_paged(&mut f, "t", json!({}), 10).unwrap().is_empty());
        assert_eq!(f.calls.len(), 1);
    }

    #[test]
    fn paging_rejects_non_object_and_missing_records() {
        let mut f = FakeList { n: 3, calls: vec![] };
        assert!(matches!(call_paged(&mut f, "t", json!([1]), 10), Err(Error::Protocol(_))));
        struct NoRecords;
        impl McpCall for NoRecords {
            fn call(&mut self, _: &str, _: Value) -> Result<Value> {
                Ok(json!({"total": 3}))
            }
        }
        assert!(matches!(call_paged(&mut NoRecords, "t", json!({}), 10), Err(Error::Protocol(_))));
    }

    #[test]
    fn paging_propagates_errors() {
        struct Fails;
        impl McpCall for Fails {
            fn call(&mut self, _: &str, _: Value) -> Result<Value> {
                Err(Error::Tool { code: "gpu_trace_gtapi_failed".into(), message: "m".into(), payload: json!({}) })
            }
        }
        let e = call_paged(&mut Fails, "t", json!({}), 10).unwrap_err();
        assert_eq!(e.tool_code(), Some("gpu_trace_gtapi_failed"));
    }
}
