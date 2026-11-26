//! `insights`: the findings already recorded for a trace (`report_insight`, table `insights`), so a new triage /
//! investigate run builds on (or contradicts) them instead of reporting them again. Read through the store's own
//! `Store::insights` (what the app's `list_insights` lists), newest first, without the app's source-ref re-check.

use std::collections::{HashMap, HashSet};

use model::Insight;
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::db::{ToolResult, has_table, int_list, rows};
use crate::fmt::ns;
use crate::tools::{Ctx, resolve_pass, resolve_trace};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InsightsArgs {
    /// Trace id (default: the trace selected in the app, else the latest import).
    #[serde(default)]
    pub trace: Option<i64>,
    /// Only insights about this pass (scope or evidence pass key, or an action of the pass).
    #[serde(default)]
    pub pass_key: Option<u32>,
    /// Alternative to pass_key: exact pass label, or a unique substring of one.
    #[serde(default)]
    pub pass_label: Option<String>,
    /// Only insights reported by this agent run.
    #[serde(default)]
    pub run_id: Option<String>,
    /// Skip this many insights (newest first).
    #[serde(default)]
    pub offset: Option<u32>,
    /// Default 20, max 50.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Does `ins` concern pass `key`? Its scope or an evidence names the pass, or an action of it.
fn about_pass(ins: &Insight, key: u32, pass_of: &HashMap<u32, u32>) -> bool {
    let by_action = |a: Option<u32>| a.and_then(|a| pass_of.get(&a)).is_some_and(|&p| p == key);
    ins.scope.pass_key == Some(key)
        || by_action(ins.scope.action_id)
        || ins.evidence.iter().any(|e| e.pass_key == Some(key) || by_action(e.action_id))
}

fn insight_json(ins: &Insight, modes: &HashMap<String, String>, labels: &HashMap<u32, String>) -> Value {
    let s = &ins.scope;
    let mut scope = json!({});
    if let Some(p) = s.pass_key {
        scope["pass_key"] = json!(p);
        if let Some(l) = labels.get(&p) {
            scope["pass_label"] = json!(l);
        }
    }
    if let Some(a) = s.action_id {
        scope["action_id"] = json!(a);
    }
    if let Some(f) = s.frame_range {
        scope["frames"] = json!([f.start, f.end]);
    }
    if let Some(t) = s.time_range {
        scope["t0_ns"] = ns(t.t0_ns);
        scope["t1_ns"] = ns(t.t1_ns);
    }
    let evidence: Vec<Value> = ins
        .evidence
        .iter()
        .map(|e| {
            let mut v = json!({"kind": e.kind, "value": e.value, "unit": e.unit});
            if let Some(m) = &e.metric {
                v["metric"] = json!(m);
            }
            if let Some(x) = e.actual {
                v["actual"] = json!(x);
            }
            if let Some(p) = e.pass_key {
                v["pass_key"] = json!(p);
            }
            if let Some(a) = e.action_id {
                v["action_id"] = json!(a);
            }
            if let Some(si) = e.shader_index {
                v["shader_index"] = json!(si);
            }
            if let Some(f) = e.frames {
                v["frames"] = json!([f.start, f.end]);
            }
            if let (Some(t0), Some(t1)) = (e.t0_ns, e.t1_ns) {
                v["t0_ns"] = ns(t0);
                v["t1_ns"] = ns(t1);
            }
            v
        })
        .collect();
    let refs: Vec<Value> = ins
        .source_refs
        .iter()
        .map(|r| {
            let mut v = json!({"file": r.file});
            if let Some(l) = r.line {
                v["line"] = json!(l);
            }
            if !r.note.is_empty() {
                v["note"] = json!(r.note);
            }
            if !r.origin.is_empty() {
                v["origin"] = json!(r.origin);
            }
            if let Some(sh) = &r.shader {
                v["shader"] = json!(sh);
            }
            v
        })
        .collect();
    let mut v = json!({
        "id": ins.id,
        "created_at_ms": ins.created_at_ms,
        "title": ins.title,
        "finding": ins.finding,
        "category": ins.category,
        "severity": ins.severity,
        "confidence": ins.confidence,
        "scope": scope,
        "evidence": evidence,
    });
    if let Some(r) = &ins.run_id {
        v["run_id"] = json!(r);
        if let Some(m) = modes.get(r) {
            v["mode"] = json!(m);
        }
    }
    if let Some(h) = &ins.headroom {
        let mut hv = json!({"conservative_pct": h.conservative_pct, "optimistic_pct": h.optimistic_pct, "rationale": h.rationale});
        if let Some(b) = h.bound_pct {
            hv["bound_pct"] = json!(b);
        }
        v["headroom"] = hv;
    }
    if !ins.fix_candidates.is_empty() {
        v["fix_candidates"] = json!(ins.fix_candidates);
    }
    if !refs.is_empty() {
        v["source_refs"] = json!(refs);
    }
    if let Some(d) = &ins.doc_citation {
        v["doc_citation"] = json!(d);
    }
    v
}

pub fn insights(ctx: &Ctx<'_>, a: InsightsArgs) -> ToolResult<Value> {
    let c = ctx.conn;
    let m = resolve_trace(ctx, a.trace)?;
    let id = m.id;
    let pass = match (a.pass_key, a.pass_label.as_deref()) {
        (None, None) => None,
        (k, l) => Some(resolve_pass(c, id, k, l)?),
    };
    let offset = a.offset.unwrap_or(0) as usize;
    let limit = a.limit.unwrap_or(20).clamp(1, 50) as usize;
    if !has_table(c, "insights") {
        return Ok(json!({"trace": id, "total": 0, "offset": offset, "insights": [],
                         "note": "this store predates insights (schema v5): nothing recorded"}));
    }
    let st = crate::allmetrics::store_of(ctx)?;
    let mut all = st.insights(id).map_err(crate::allmetrics::store_err)?;
    let stored_total = all.len();
    if let Some(r) = a.run_id.as_deref() {
        all.retain(|i| i.run_id.as_deref() == Some(r));
    }
    if let Some((key, _, _)) = &pass {
        // pass of every action the insights name
        let mut ids: HashSet<u32> = HashSet::new();
        for i in &all {
            ids.extend(i.scope.action_id);
            ids.extend(i.evidence.iter().filter_map(|e| e.action_id));
        }
        let pass_of: HashMap<u32, u32> = if ids.is_empty() {
            HashMap::new()
        } else {
            rows(
                c,
                &format!("SELECT id, pass_key FROM actions WHERE trace_id = ? AND id IN ({})", int_list(ids.iter())),
                duckdb::params![id],
                |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?)),
            )?
            .into_iter()
            .collect()
        };
        all.retain(|i| about_pass(i, *key, &pass_of));
    }
    let total = all.len();
    let modes: HashMap<String, String> = if has_table(c, "agent_runs") {
        st.agent_runs(id).unwrap_or_default().into_iter().map(|r| (r.run_id, r.mode)).collect()
    } else {
        HashMap::new()
    };
    let labels: HashMap<u32, String> =
        rows(c, "SELECT key, label FROM passes WHERE trace_id = ?", duckdb::params![id], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?)))?
            .into_iter()
            .collect();
    let page: Vec<Value> = all.iter().rev().skip(offset).take(limit).map(|i| insight_json(i, &modes, &labels)).collect();
    let mut out = json!({
        "trace": id,
        "total": total,
        "offset": offset,
        "insights": page,
    });
    if total != stored_total {
        out["recorded_for_trace"] = json!(stored_total);
    }
    if let Some((key, label, _)) = pass {
        out["pass"] = json!({"pass_key": key, "label": label});
    }
    if offset + limit < total {
        out["next_offset"] = json!(offset + limit);
    }
    out["notes"] = json!(if total == 0 {
        "no insights recorded for this scope yet"
    } else {
        "newest first. evidence value = what was claimed, actual = the store's value when the insight was checked. Build on these: do not report the same finding again; report a new insight only for something new or one that corrects an earlier one (say which id it supersedes in the finding)."
    });
    Ok(out)
}
