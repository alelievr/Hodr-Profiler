//! Transport round trips: the stdio binary through an rmcp client (initialize → tools/list → tools/call),
//! and the HTTP server's bearer check and initialize.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use common::{oit_store, oit_store_file, server, temp_dir};
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::TokioChildProcess;
use serde_json::{Value, json};

fn text_json(r: &rmcp::model::CallToolResult) -> Value {
    let t = r.content.first().and_then(|c| c.as_text()).map(|t| t.text.clone()).expect("text content");
    serde_json::from_str(&t).expect("tool output is JSON")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_round_trip() {
    let dir = temp_dir("stdio");
    let (path, id) = oit_store_file(&dir);

    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_hodr-profiler-mcp"));
    cmd.arg("--store").arg(&path).env("HODR_PROFILER_MCP_LOG", "warn");
    let transport = TokioChildProcess::new(cmd).expect("spawn hodr-profiler-mcp");
    let client = ().serve(transport).await.expect("initialize");

    let info = client.peer_info().expect("server info");
    assert_eq!(info.server_info.as_ref().map(|s| s.name.as_str()), Some("hodr-profiler"));
    assert!(info.instructions.as_deref().is_some_and(|i| i.contains("triage_guide")));

    let tools = client.list_all_tools().await.expect("tools/list");
    let names: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
    for n in ["trace_overview", "frame_summary", "pass_stats", "query_range", "get_selection", "triage_guide"] {
        assert!(names.iter().any(|x| x == n), "{n} missing from {names:?}");
    }

    let args = |v: Value| v.as_object().cloned().unwrap_or_default();
    let o = client
        .call_tool(CallToolRequestParams::new("trace_overview").with_arguments(args(json!({"trace": id}))))
        .await
        .expect("trace_overview");
    assert_ne!(o.is_error, Some(true));
    let o = text_json(&o);
    assert_eq!(o["trace"], id);
    assert_eq!(o["frames"]["count"], 3);

    let f = client
        .call_tool(CallToolRequestParams::new("frame_summary").with_arguments(args(json!({"trace": id, "limit": 5}))))
        .await
        .expect("frame_summary");
    let f = text_json(&f);
    assert!(!f["passes"].as_array().unwrap().is_empty());

    // tool errors come back as isError results with a JSON body, not protocol errors
    let e = client
        .call_tool(CallToolRequestParams::new("trace_overview").with_arguments(args(json!({"trace": 12345}))))
        .await
        .expect("call");
    assert_eq!(e.is_error, Some(true));
    assert_eq!(text_json(&e)["error"], "unknown_trace");

    client.cancel().await.expect("close");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Minimal HTTP/1.1 POST; returns (status, headers, body read until a JSON-RPC response arrives).
fn post(url_port: u16, token: Option<&str>, session: Option<&str>, body: &str) -> (u16, String, String) {
    post_with(url_port, token, session, &[], body)
}

fn post_with(url_port: u16, token: Option<&str>, session: Option<&str>, extra: &[(&str, &str)], body: &str) -> (u16, String, String) {
    let mut s = TcpStream::connect(("127.0.0.1", url_port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut req = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{url_port}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if let Some(sid) = session {
        req.push_str(&format!("Mcp-Session-Id: {sid}\r\nMCP-Protocol-Version: 2025-06-18\r\n"));
    }
    for (k, v) in extra {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                let t = String::from_utf8_lossy(&buf);
                if t.contains("\r\n\r\n") && (t.starts_with("HTTP/1.1 4") || t.contains("\"result\"") || t.contains("\"error\"")) {
                    // wait for the line to complete
                    if t.trim_end().ends_with('}') || t.starts_with("HTTP/1.1 4") {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    let t = String::from_utf8_lossy(&buf).to_string();
    let (head, body) = t.split_once("\r\n\r\n").unwrap_or((&t, ""));
    let status = head.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
    (status, head.to_string(), body.to_string())
}

fn first_json(body: &str) -> Value {
    for line in body.lines() {
        let l = line.trim();
        let l = l.strip_prefix("data:").map(str::trim).unwrap_or(l);
        if l.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(l) {
                return v;
            }
        }
    }
    panic!("no JSON in body: {body}");
}

#[test]
fn http_bearer_and_tools() {
    let (st, ids) = oit_store(1);
    let dir = temp_dir("http");
    let file = profile_mcp::endpoint_file_in(&dir);
    let srv = profile_mcp::HttpServer::start(
        server(&st),
        profile_mcp::HttpOptions { endpoint_file: Some(file.clone()), ..Default::default() },
    )
    .expect("start");
    let ep = profile_mcp::read_endpoint(&file).expect("endpoint file");
    assert_eq!(ep.url, srv.url());
    assert_eq!(ep.mcp_config["mcpServers"]["hodr-profiler"]["type"], "http");
    let port: u16 = srv.url().trim_start_matches("http://127.0.0.1:").trim_end_matches("/mcp").parse().unwrap();

    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
    assert_eq!(post(port, None, None, init).0, 401);
    assert_eq!(post(port, Some("wrong"), None, init).0, 401);
    let (status, head, body) = post(port, Some(srv.token()), None, init);
    assert_eq!(status, 200, "{head}\n{body}");
    let v = first_json(&body);
    assert_eq!(v["result"]["serverInfo"]["name"], "hodr-profiler");
    let sid = head
        .lines()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("mcp-session-id")).map(|(_, v)| v.trim().to_string()))
        .expect("session id");
    let (st2, _, _) = post(port, Some(srv.token()), Some(&sid), r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    assert!(st2 == 202 || st2 == 200, "{st2}");
    let call = format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"trace_overview","arguments":{{"trace":{}}}}}}}"#,
        ids[0]
    );
    let (status, _, body) = post(port, Some(srv.token()), Some(&sid), &call);
    assert_eq!(status, 200);
    let v = first_json(&body);
    let text = v["result"]["content"][0]["text"].as_str().expect("text");
    assert_eq!(serde_json::from_str::<Value>(text).unwrap()["trace"], ids[0]);

    srv.stop();
    assert!(!file.exists(), "endpoint file removed on stop");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The agent runner tags its calls with `X-Agent-Run`; insights stored through the sink carry that id.
#[test]
fn http_run_header_reaches_the_insight_sink() {
    use std::sync::{Arc, Mutex};
    let (st, ids) = oit_store(1);
    let id = ids[0];
    let s = server(&st);
    let ps = common::call(&s, "frame_summary", json!({"trace": id}));
    let pk = ps["passes"][0]["pass_key"].as_u64().unwrap();
    let ps = common::call(&s, "pass_stats", json!({"trace": id, "pass_key": pk, "metrics": []}));
    let t_us = ps["gpu_time"]["median_us"].as_f64().unwrap();
    let seen: Arc<Mutex<Vec<(Option<String>, i64)>>> = Arc::default();
    let seen2 = Arc::clone(&seen);
    let sink: profile_mcp::InsightSink = Arc::new(move |i| {
        seen2.lock().unwrap().push((i.run_id.clone(), i.scope.trace_id));
        Ok(7)
    });
    let conn = st.connection().try_clone().unwrap();
    let ps = profile_mcp::ProfileServer::with_insight_sink(profile_mcp::Source::from_connection("t", conn), Default::default(), sink);
    let srv = profile_mcp::HttpServer::start(ps, Default::default()).expect("start");
    let port: u16 = srv.url().trim_start_matches("http://127.0.0.1:").trim_end_matches("/mcp").parse().unwrap();
    let tok = srv.token().to_string();
    let run = [("X-Agent-Run", "run-42")];
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
    let (status, head, _) = post_with(port, Some(&tok), None, &run, init);
    assert_eq!(status, 200);
    let sid = head
        .lines()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("mcp-session-id")).map(|(_, v)| v.trim().to_string()))
        .expect("session id");
    post_with(port, Some(&tok), Some(&sid), &run, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    let args = json!({"title": "t", "finding": "f", "category": "frame", "severity": "low", "confidence": "low",
                      "scope": {"traceId": id, "passKey": pk},
                      "evidence": [{"kind": "pass_time", "value": t_us, "unit": "us"}]});
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "report_insight", "arguments": args}});
    let (status, _, body) = post_with(port, Some(&tok), Some(&sid), &run, &call.to_string());
    assert_eq!(status, 200);
    let v = first_json(&body);
    let text = v["result"]["content"][0]["text"].as_str().expect("text");
    let r: Value = serde_json::from_str(text).unwrap();
    assert_eq!((r["stored"].as_bool(), r["id"].as_i64()), (Some(true), Some(7)), "{r}");
    assert_eq!(seen.lock().unwrap().as_slice(), &[(Some("run-42".to_string()), id)]);
    srv.stop();
}
