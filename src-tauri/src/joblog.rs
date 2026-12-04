//! What the MCP job tools report (docs/AGENT.md "Capture and job tools"): every background job's latest state, fed by
//! the same events the UI gets (`job-progress` / `job-done`) plus the queue itself, so a job started from the MCP, the
//! UI or the app (an import's follow-up analysis) can be listed, followed and awaited.

use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use model::TraceId;
use profile_mcp::JobInfo;

use crate::db::lock;
use crate::jobs::JobEvent;

/// Finished jobs kept (the oldest are forgotten first).
pub const KEEP_FINISHED: usize = 100;

#[derive(Default)]
pub struct JobLog {
    jobs: Mutex<BTreeMap<u64, JobInfo>>,
    cv: Condvar,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

impl JobLog {
    /// A job entered the queue.
    pub fn queued(&self, id: u64, kind: &str, label: &str, trace: Option<TraceId>, window: Option<(f64, f64)>) {
        let mut jobs = lock(&self.jobs);
        let j = jobs.entry(id).or_insert_with(|| JobInfo { job_id: id, state: "queued".into(), ..Default::default() });
        j.kind = kind.into();
        j.label = label.into();
        j.trace_id = j.trace_id.or(trace);
        j.window_start_ns = window.map(|w| w.0);
        j.window_end_ns = window.map(|w| w.1);
        j.queued_at_ms.get_or_insert_with(now_ms);
        drop(jobs);
        self.cv.notify_all();
    }

    /// Record an event (wrapped around the app's emitter).
    pub fn record(&self, ev: &JobEvent) {
        let mut jobs = lock(&self.jobs);
        match ev {
            JobEvent::Progress(p) => {
                let j = jobs.entry(p.job_id).or_insert_with(|| JobInfo { job_id: p.job_id, ..Default::default() });
                if j.finished() {
                    return;
                }
                j.kind.clone_from(&p.kind);
                j.label.clone_from(&p.label);
                if p.phase == "queued" {
                    j.state = "queued".into();
                    j.queued_at_ms.get_or_insert_with(now_ms);
                } else {
                    j.state = "running".into();
                    j.started_at_ms.get_or_insert_with(now_ms);
                }
                j.phase.clone_from(&p.phase);
                (j.done, j.total) = (p.done, p.total);
                j.message.clone_from(&p.message);
                if p.trace_id.is_some() {
                    j.trace_id = p.trace_id;
                }
                if p.window_start_ns.is_some() {
                    (j.window_start_ns, j.window_end_ns) = (p.window_start_ns, p.window_end_ns);
                }
                // an analysis of a trace a finished import / collect created: that job's follow-up
                if let (true, Some(t)) = (p.kind == "analyze", p.trace_id) {
                    let id = p.job_id;
                    if let Some(src) = jobs.values_mut().rev().find(|x| {
                        matches!(x.kind.as_str(), "import" | "collect") && x.trace_id == Some(t) && x.state == "done" && x.follow_up_job.is_none()
                    }) {
                        src.follow_up_job = Some(id);
                    }
                }
            }
            JobEvent::Done(d) => {
                let j = jobs.entry(d.job_id).or_insert_with(|| JobInfo { job_id: d.job_id, ..Default::default() });
                j.state = if d.cancelled {
                    "cancelled"
                } else if d.error.is_some() {
                    "error"
                } else {
                    "done"
                }
                .into();
                j.error.clone_from(&d.error);
                if d.trace_id.is_some() {
                    j.trace_id = d.trace_id;
                }
                j.ended_at_ms = Some(now_ms());
                Self::prune(&mut jobs);
            }
        }
        drop(jobs);
        self.cv.notify_all();
    }

    fn prune(jobs: &mut BTreeMap<u64, JobInfo>) {
        let finished: Vec<u64> = jobs.values().filter(|j| j.finished()).map(|j| j.job_id).collect();
        for id in finished.iter().take(finished.len().saturating_sub(KEEP_FINISHED)) {
            jobs.remove(id);
        }
    }

    pub fn get(&self, id: u64) -> Option<JobInfo> {
        lock(&self.jobs).get(&id).cloned()
    }

    /// Unfinished jobs (oldest first), then finished ones (newest first).
    pub fn all(&self) -> Vec<JobInfo> {
        let jobs = lock(&self.jobs);
        let mut out: Vec<JobInfo> = jobs.values().filter(|j| !j.finished()).cloned().collect();
        out.extend(jobs.values().rev().filter(|j| j.finished()).cloned());
        out
    }

    pub fn set_follow_up(&self, id: u64, follow_up: u64) {
        if let Some(j) = lock(&self.jobs).get_mut(&id) {
            j.follow_up_job.get_or_insert(follow_up);
        }
    }

    /// Wait until `done(log)` holds or `timeout` passes (woken by every recorded event, checked at least every 250 ms).
    pub fn wait_until(&self, timeout: Duration, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        loop {
            if done() {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let g = lock(&self.jobs);
            let step = (deadline - now).min(Duration::from_millis(250));
            drop(self.cv.wait_timeout(g, step).unwrap_or_else(|e| e.into_inner()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::{JobDone, JobProgress};

    fn progress(id: u64, kind: &str, phase: &str, trace: Option<TraceId>) -> JobEvent {
        JobEvent::Progress(JobProgress {
            job_id: id,
            kind: kind.into(),
            label: "x".into(),
            phase: phase.into(),
            done: 1,
            total: 4,
            message: String::new(),
            trace_id: trace,
            window_start_ns: None,
            window_end_ns: None,
        })
    }

    #[test]
    fn states_follow_events_and_link_the_follow_up_analysis() {
        let log = JobLog::default();
        log.queued(1, "import", "a.ngfx-gputrace", None, None);
        assert_eq!(log.get(1).unwrap().state, "queued");
        log.record(&progress(1, "import", "open", None));
        assert_eq!((log.get(1).unwrap().state.as_str(), log.get(1).unwrap().phase.as_str()), ("running", "open"));
        log.record(&JobEvent::Done(JobDone { job_id: 1, trace_id: Some(7), error: None, cancelled: false }));
        let j = log.get(1).unwrap();
        assert_eq!((j.state.as_str(), j.trace_id), ("done", Some(7)));
        // a late progress event does not reopen a finished job
        log.record(&progress(1, "import", "stats", None));
        assert_eq!(log.get(1).unwrap().state, "done");
        log.record(&progress(2, "analyze", "start", Some(7)));
        assert_eq!(log.get(1).unwrap().follow_up_job, Some(2));
        log.record(&JobEvent::Done(JobDone { job_id: 2, trace_id: None, error: Some("boom".into()), cancelled: false }));
        log.record(&JobEvent::Done(JobDone { job_id: 3, trace_id: None, error: None, cancelled: true }));
        let all = log.all();
        assert_eq!(all.iter().map(|j| (j.job_id, j.state.as_str())).collect::<Vec<_>>(), [(3, "cancelled"), (2, "error"), (1, "done")]);
        assert_eq!(log.get(2).unwrap().trace_id, Some(7), "Done without a trace keeps the analysed trace");
    }

    #[test]
    fn keeps_unfinished_jobs_and_the_newest_finished() {
        let log = JobLog::default();
        log.queued(1, "analyze", "t", Some(1), None);
        for id in 2..(KEEP_FINISHED as u64 + 12) {
            log.record(&JobEvent::Done(JobDone { job_id: id, trace_id: None, error: None, cancelled: false }));
        }
        let all = log.all();
        assert_eq!(all[0].job_id, 1);
        assert_eq!(all.len(), KEEP_FINISHED + 1);
        assert!(log.get(2).is_none());
    }

    #[test]
    fn wait_until_wakes_on_events() {
        let log = std::sync::Arc::new(JobLog::default());
        let l = std::sync::Arc::clone(&log);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            l.record(&JobEvent::Done(JobDone { job_id: 5, trace_id: None, error: None, cancelled: false }));
        });
        let start = Instant::now();
        log.wait_until(Duration::from_secs(5), || log.get(5).is_some_and(|j| j.finished()));
        assert!(start.elapsed() < Duration::from_secs(2));
        t.join().unwrap();
    }
}
