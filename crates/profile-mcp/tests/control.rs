//! Capture and job tools (docs/AGENT.md "Capture and job tools") against a fake app, plus `trace_screenshot`.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{oit_store, server, temp_dir};
use model::{AnalysisEstimate, CollectPreset, CollectRequest, ImportOptions, MetricLoadStatus, TraceId};
use profile_mcp::{AppControl, JobInfo, ProfileServer};
use serde_json::{Value, json};

#[derive(Default)]
struct FakeApp {
    collected: Mutex<Vec<CollectRequest>>,
    imported: Mutex<Vec<(String, ImportOptions)>>,
    analysed: Mutex<Vec<(TraceId, Option<u32>, Option<(f64, f64)>, Option<(u32, u32)>)>>,
    loads: Mutex<Vec<(TraceId, Vec<u32>)>>,
    cancelled: Mutex<Vec<u64>>,
    waits: Mutex<Vec<(u64, Duration)>>,
}

impl FakeApp {
    fn job(id: u64, state: &str) -> JobInfo {
        JobInfo { job_id: id, kind: "collect".into(), label: "app.exe".into(), state: state.into(), done: 1, total: 4, ..Default::default() }
    }
}

impl AppControl for FakeApp {
    fn collect(&self, req: CollectRequest, _: ImportOptions) -> Result<u64, String> {
        self.collected.lock().unwrap().push(req);
        Ok(11)
    }
    fn import(&self, path: String, o: ImportOptions) -> Result<u64, String> {
        self.imported.lock().unwrap().push((path, o));
        Ok(12)
    }
    fn analyze(&self, t: TraceId, f: Option<u32>, s: Option<(f64, f64)>, r: Option<(u32, u32)>) -> Result<u64, String> {
        self.analysed.lock().unwrap().push((t, f, s, r));
        Ok(13)
    }
    fn estimate_analysis(&self, _: TraceId, t0: f64, t1: f64, _: Option<f64>) -> Result<AnalysisEstimate, String> {
        Ok(AnalysisEstimate { t0_ns: t0, t1_ns: t1, requested_t1_ns: t1, frames: 2, estimated_ms: 12_340.0, requested_ms: 12_340.0, ..Default::default() })
    }
    fn load_metrics(&self, t: TraceId, m: Vec<u32>) -> Result<u64, String> {
        self.loads.lock().unwrap().push((t, m));
        Ok(14)
    }
    fn metric_load_status(&self, _: TraceId) -> Result<MetricLoadStatus, String> {
        Ok(MetricLoadStatus {
            state: "window".into(),
            series_total: 363,
            series_done: 0,
            samples_stored: 0,
            grid_samples: 0,
            job_id: Some(14),
            workers: 1,
            message: String::new(),
        })
    }
    fn job(&self, id: u64) -> Option<JobInfo> {
        (id != 99).then(|| Self::job(id, "running"))
    }
    fn jobs(&self) -> Vec<JobInfo> {
        vec![Self::job(11, "running"), Self::job(10, "done")]
    }
    fn wait_job(&self, id: u64, t: Duration) -> Option<JobInfo> {
        self.waits.lock().unwrap().push((id, t));
        (id != 99).then(|| {
            let mut j = Self::job(id, "done");
            j.kind = "import".into();
            j.trace_id = Some(4);
            j.follow_up_job = Some(id + 1);
            j
        })
    }
    fn cancel_job(&self, id: u64) -> bool {
        self.cancelled.lock().unwrap().push(id);
        id != 99
    }
    fn ensure_screenshots(&self, _: TraceId) -> Result<(), String> {
        Err("ngfx-mcp not found".into())
    }
}

fn with_app(s: ProfileServer) -> (ProfileServer, Arc<FakeApp>) {
    let app = Arc::new(FakeApp::default());
    (s.with_app_control(app.clone()), app)
}

fn ok(s: &ProfileServer, name: &str, args: Value) -> Value {
    s.call_blocking(name, args.clone()).unwrap_or_else(|e| panic!("{name}({args}): {e:?}"))
}

fn err(s: &ProfileServer, name: &str, args: Value) -> profile_mcp::ToolError {
    s.call_blocking(name, args).expect_err("expected an error")
}

#[test]
fn without_the_app_the_job_tools_say_so() {
    let (st, _) = oit_store(1);
    let s = server(&st);
    let exe = std::env::current_exe().unwrap().display().to_string();
    for (name, args) in [
        ("collect_trace", json!({"executable": exe})),
        ("import_trace", json!({"path": "C:/x.ngfx-gputrace"})),
        ("analyze_trace", json!({})),
        ("estimate_analysis", json!({})),
        ("load_metrics", json!({})),
        ("job_status", json!({})),
        ("cancel_job", json!({"job_id": 1})),
    ] {
        let e = err(&s, name, args);
        assert_eq!(e.code, "app_not_running", "{name}");
        assert!(e.hint.as_deref().unwrap_or("").contains("--print-config"), "{name}");
    }
}

#[test]
fn collect_validates_and_applies_the_dialog_defaults() {
    let (st, _) = oit_store(1);
    let (s, app) = with_app(server(&st));
    assert_eq!(err(&s, "collect_trace", json!({"executable": "app.exe"})).code, "invalid_arguments");
    assert_eq!(err(&s, "collect_trace", json!({"executable": "C:/definitely/not/here.exe"})).code, "not_found");
    let exe = std::env::current_exe().unwrap().display().to_string();
    assert_eq!(err(&s, "collect_trace", json!({"executable": exe, "limit_frames": 2, "limit_submits": 2})).code, "invalid_arguments");
    assert_eq!(err(&s, "collect_trace", json!({"executable": exe, "preset": "turbo"})).code, "invalid_arguments");

    let v = ok(&s, "collect_trace", json!({"executable": exe}));
    assert_eq!(v["job"]["job_id"], 11);
    assert_eq!(v["job"]["state"], "running");
    assert_eq!(v["job"]["progress_pct"], 25.0);
    assert_eq!(v["request"]["preset"], "metrics");
    {
        let c = app.collected.lock().unwrap();
        let r = &c[0];
        assert_eq!((r.trigger_type.as_str(), r.trigger_value, r.limit_frames, r.limit_submits), ("frame", 100, Some(3), None));
        assert_eq!(r.preset, CollectPreset::Metrics);
    }
    // headless app: submits, shader profiling, waited for
    let v = ok(&s, "collect_trace", json!({"executable": exe, "arguments": ["--bench"], "trigger": "submit", "trigger_value": 10,
                                            "preset": "shader_profiling", "wait_s": 900}));
    let c = app.collected.lock().unwrap();
    let r = &c[1];
    assert_eq!((r.trigger_type.as_str(), r.limit_frames, r.limit_submits), ("submit", None, Some(1)));
    assert_eq!((r.preset, r.arguments.clone()), (CollectPreset::ShaderProfiling, vec!["--bench".to_string()]));
    assert_eq!(app.waits.lock().unwrap()[0], (11, Duration::from_secs(profile_mcp::MAX_WAIT_S as u64)), "wait capped");
    assert_eq!(v["job"]["follow_up_job"], 12);
    assert!(v["job"]["next"].as_str().unwrap().contains("job 12"), "{v}");
}

#[test]
fn import_analyze_estimate_load() {
    let (st, ids) = oit_store(1);
    let id = ids[0];
    let (s, app) = with_app(server(&st));
    assert_eq!(err(&s, "import_trace", json!({"path": "C:/x.txt"})).code, "invalid_arguments");
    assert_eq!(err(&s, "import_trace", json!({"path": "relative.ngfx-gputrace"})).code, "invalid_arguments");
    assert_eq!(err(&s, "import_trace", json!({"path": "C:/missing/x.ngfx-gputrace"})).code, "not_found");
    let dir = temp_dir("import");
    let f = dir.join("capture.ngfx-gputrace");
    std::fs::write(&f, b"x").unwrap();
    let v = ok(&s, "import_trace", json!({"path": f.display().to_string(), "metrics": ["SM Throughput", " "]}));
    assert_eq!(v["job"]["job_id"], 12);
    assert!(v.get("already_imported_as").is_none());
    assert_eq!(app.imported.lock().unwrap()[0].1.metrics, vec!["SM Throughput".to_string()]);

    let v = ok(&s, "analyze_trace", json!({"trace": id, "t0_ns": 1000.0, "t1_ns": 5000.0, "frame_start": 1}));
    assert_eq!((v["job"]["job_id"].as_u64(), v["trace"].as_i64()), (Some(13), Some(id)));
    assert_eq!(v["estimate"]["estimated_s"], 12.3);
    assert_eq!(app.analysed.lock().unwrap()[0], (id, None, Some((1000.0, 5000.0)), Some((1, u32::MAX))));
    assert_eq!(err(&s, "analyze_trace", json!({"t0_ns": 5.0})).code, "invalid_arguments");

    let v = ok(&s, "estimate_analysis", json!({"trace": id}));
    assert_eq!(v["estimate"]["t0_ns"], 0);
    assert!(v["estimate"]["t1_ns"].as_f64().unwrap() > 0.0);

    let v = ok(&s, "load_metrics", json!({"trace": id, "metrics": [10, 11]}));
    assert_eq!((v["job"]["job_id"].as_u64(), v["load_status"]["series_total"].as_u64()), (Some(14), Some(363)));
    assert_eq!(app.loads.lock().unwrap()[0], (id, vec![10, 11]));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn job_status_and_cancel() {
    let (st, _) = oit_store(1);
    let (s, app) = with_app(server(&st));
    let v = ok(&s, "job_status", json!({}));
    assert_eq!((v["total"].as_u64(), v["active"].as_u64()), (Some(2), Some(1)));
    let v = ok(&s, "job_status", json!({"job_id": 11}));
    assert!(v["job"]["next"].as_str().unwrap().contains("cancel_job"));
    let v = ok(&s, "job_status", json!({"job_id": 11, "wait_s": 5}));
    assert_eq!(v["job"]["state"], "done");
    assert_eq!(err(&s, "job_status", json!({"job_id": 99})).code, "not_found");
    assert_eq!(ok(&s, "cancel_job", json!({"job_id": 11}))["cancel_requested"], true);
    assert_eq!(err(&s, "cancel_job", json!({"job_id": 99})).code, "not_found");
    assert_eq!(*app.cancelled.lock().unwrap(), [11, 99]);
}

#[test]
fn agent_runs_cannot_start_or_stop_work() {
    let (st, _) = oit_store(1);
    let (s, app) = with_app(server(&st));
    let exe = std::env::current_exe().unwrap().display().to_string();
    for (name, args) in [
        ("collect_trace", json!({"executable": exe})),
        ("analyze_trace", json!({})),
        ("load_metrics", json!({})),
        ("cancel_job", json!({"job_id": 11})),
    ] {
        assert_eq!(s.call_as(name, args, Some("run-1")).unwrap_err().code, "not_allowed", "{name}");
    }
    assert!(app.collected.lock().unwrap().is_empty() && app.cancelled.lock().unwrap().is_empty());
    // reading jobs is fine
    assert!(s.call_as("job_status", json!({}), Some("run-1")).is_ok());
}

#[test]
fn trace_screenshot_returns_the_stored_image() {
    let (mut st, ids) = oit_store(1);
    let id = ids[0];
    {
        let s = server(&st);
        let e = err(&s, "trace_screenshot", json!({"trace": id}));
        assert!(e.code == "not_found" && e.message.contains("open the trace once"), "{e:?}");
        let (s, _) = with_app(server(&st));
        let e = err(&s, "trace_screenshot", json!({"trace": id}));
        assert!(e.message.contains("ngfx-mcp not found"), "{e:?}");
    }
    let full = vec![0x89u8; 50_000];
    let thumb = vec![1u8, 2, 3];
    st.set_trace_screenshots(id, 1, Some("on"), &[store::ScreenshotRecord { index: 0, width: 1920, height: 1080, png: full.clone(), thumb_png: Some(thumb) }])
        .unwrap();
    let s = server(&st);
    let v = ok(&s, "trace_screenshot", json!({}));
    assert_eq!((v["width"].as_u64(), v["height"].as_u64(), v["size"].as_str()), (Some(1920), Some(1080), Some("thumbnail")));
    assert_eq!(v["_image"]["data"], "AQID");
    assert_eq!(v["_image"]["mime_type"], "image/png");
    // the full image is larger than the result cap: it travels outside it
    let v = ok(&s, "trace_screenshot", json!({"full": true}));
    assert_eq!(v["image_bytes"], 50_000);
    assert!(v["_image"]["data"].as_str().unwrap().len() > profile_mcp::MAX_RESULT_BYTES);
    assert!(v.get("truncated").is_none());
    assert_eq!(err(&s, "trace_screenshot", json!({"index": 3})).code, "invalid_arguments");
}
