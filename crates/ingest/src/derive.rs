//! Pure derivations on the raw timeline: base names, period frames, marker trees, pass keys.
//! No MCP or store access here, so everything is unit-testable.

use std::collections::HashMap;

/// Strip a trailing `\s*\(\d+(-\d+)?\)` ("vkCmdDrawIndexed (2-11)" → "vkCmdDrawIndexed").
pub fn base_name(name: &str) -> &str {
    let Some(body) = name.strip_suffix(')') else { return name };
    let Some(open) = body.rfind('(') else { return name };
    let inner = &body[open + 1..];
    let mut parts = inner.splitn(2, '-');
    let digits = |s: Option<&str>| s.is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    let first = parts.next();
    let second = parts.next();
    if !digits(first) || (second.is_some() && !digits(second)) {
        return name;
    }
    body[..open].trim_end()
}

/// Smallest period `p` (with at least two full cycles) at which `seq` repeats with at most
/// `max_mismatch` (fraction) of the `n - p` comparisons differing.
pub fn detect_period(seq: &[u32], max_mismatch: f64) -> Option<usize> {
    let n = seq.len();
    if n < 4 {
        return None;
    }
    for p in 1..=n / 2 {
        let cmp = n - p;
        let budget = (cmp as f64 * max_mismatch).floor() as usize;
        let mut mismatches = 0usize;
        let mut ok = true;
        for i in 0..cmp {
            if seq[i] != seq[i + p] {
                mismatches += 1;
                if mismatches > budget {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            return Some(p);
        }
    }
    None
}

/// Index of the frame containing time `t`: frames sorted by start; `t` in `[start, end)`, or equal to
/// the end of the last frame.
pub fn frame_of(frames: &[(f64, f64)], t: f64) -> Option<u32> {
    let i = frames.partition_point(|f| f.0 <= t);
    if i == 0 {
        return None;
    }
    let (s, e) = frames[i - 1];
    let last = i == frames.len();
    if t < e || (last && t <= e) || s == e && t == s {
        Some((i - 1) as u32)
    } else {
        None
    }
}

/// Parent and depth for markers given as a flat list where `children[i]` lists the local indices of
/// marker `i`'s children. Out-of-range or cyclic links are ignored.
pub fn marker_tree(children: &[Vec<usize>]) -> (Vec<Option<usize>>, Vec<u32>) {
    let n = children.len();
    let mut parent: Vec<Option<usize>> = vec![None; n];
    for (i, ch) in children.iter().enumerate() {
        for &c in ch {
            if c < n && c != i && parent[c].is_none() {
                parent[c] = Some(i);
            }
        }
    }
    let mut depth = vec![0u32; n];
    for i in 0..n {
        let mut d = 0u32;
        let mut cur = parent[i];
        while let Some(p) = cur {
            d += 1;
            if d as usize > n {
                // cycle: break the link
                d = 0;
                break;
            }
            cur = parent[p];
        }
        depth[i] = d;
    }
    // a cycle leaves members with depth 0 but a parent; detach them so the tree stays a forest
    for i in 0..n {
        if depth[i] == 0 {
            parent[i] = None;
        }
    }
    (parent, depth)
}

/// A marker interval for the innermost-marker sweep.
#[derive(Debug, Clone)]
pub struct Span {
    pub start: f64,
    pub end: f64,
    pub parent: Option<usize>,
}

/// For each action start (any order), the index of the innermost marker containing it
/// (`start <= t < end`, or `t == start`). Markers must form a forest via `parent`.
pub fn innermost_markers(markers: &[Span], action_starts: &[f64]) -> Vec<Option<usize>> {
    let mut morder: Vec<usize> = (0..markers.len()).collect();
    // pre-order by start: parents (same start) come before children because depth is smaller
    let depth = |mut i: usize| {
        let mut d = 0usize;
        while let Some(p) = markers[i].parent {
            d += 1;
            if d > markers.len() {
                break;
            }
            i = p;
        }
        d
    };
    let depths: Vec<usize> = (0..markers.len()).map(depth).collect();
    morder.sort_by(|&a, &b| markers[a].start.total_cmp(&markers[b].start).then(depths[a].cmp(&depths[b])).then(a.cmp(&b)));
    let mut aorder: Vec<usize> = (0..action_starts.len()).collect();
    aorder.sort_by(|&a, &b| action_starts[a].total_cmp(&action_starts[b]).then(a.cmp(&b)));

    let mut out = vec![None; action_starts.len()];
    let mut stack: Vec<usize> = Vec::new();
    let mut next = 0usize;
    for ai in aorder {
        let t = action_starts[ai];
        while next < morder.len() && markers[morder[next]].start <= t {
            let m = morder[next];
            next += 1;
            // keep only m's ancestors on the stack
            while let Some(&top) = stack.last() {
                if Some(top) == markers[m].parent || is_ancestor(markers, top, m) {
                    break;
                }
                stack.pop();
            }
            stack.push(m);
        }
        while let Some(&top) = stack.last() {
            let s = &markers[top];
            if s.end <= t && s.start < t {
                stack.pop();
            } else {
                break;
            }
        }
        // the stack top may still not contain t when a sibling chain was malformed; walk down
        out[ai] = stack.iter().rev().copied().find(|&m| {
            let s = &markers[m];
            (s.start <= t && t < s.end) || s.start == t
        });
    }
    out
}

fn is_ancestor(markers: &[Span], a: usize, mut m: usize) -> bool {
    let mut steps = 0;
    while let Some(p) = markers[m].parent {
        if p == a {
            return true;
        }
        m = p;
        steps += 1;
        if steps > markers.len() {
            return false;
        }
    }
    false
}

/// Join a root-to-leaf name path with "/", collapsing consecutive repeats ("A/A/B" → "A/B";
/// Nsight nests same-named markers with identical ranges).
pub fn join_path<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    let mut prev: Option<&str> = None;
    for n in names {
        if prev == Some(n) {
            continue;
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(n);
        prev = Some(n);
    }
    out
}

/// Input to pass-key assignment, one per action in action-id order.
pub struct PassInput<'a> {
    pub queue_row: u32,
    pub frame: Option<u32>,
    pub base_name: &'a str,
    /// Innermost marker (global id) and its collapsed path, when the queue has markers.
    pub marker: Option<(u32, &'a str)>,
    /// Whether the action's queue has markers at all.
    pub queue_has_markers: bool,
    /// Start offset inside its frame (or absolute start without a frame).
    pub offset_ns: f64,
    /// Debug name of the pipeline the action ran under, if it has one. Only used in labels of queues
    /// without markers ("#14 vkCmdDispatch · InterlockColor").
    pub pipeline: Option<&'a str>,
}

/// Assign pass keys. Returns `(key per action, passes as (label, queue_row, order_ns))`, keys dense in
/// first-appearance order.
pub fn assign_passes(inputs: &[PassInput<'_>]) -> (Vec<u32>, Vec<(String, u32, f64)>) {
    let mut keys = Vec::with_capacity(inputs.len());
    let mut ids: HashMap<(u32, String), u32> = HashMap::new();
    let mut passes: Vec<(String, u32)> = Vec::new();
    let mut offsets: Vec<Vec<f64>> = Vec::new();
    let mut position: HashMap<(u32, Option<u32>), u32> = HashMap::new();
    let mut ordinal: HashMap<(u32, Option<u32>, Option<u32>, &str), u32> = HashMap::new();
    for a in inputs {
        let pos = position.entry((a.queue_row, a.frame)).or_insert(0);
        let my_pos = *pos;
        *pos += 1;
        let label = if a.queue_has_markers {
            let mid = a.marker.map(|m| m.0);
            let o = ordinal.entry((a.queue_row, a.frame, mid, a.base_name)).or_insert(0);
            let my = *o;
            *o += 1;
            match a.marker {
                Some((_, path)) => format!("{path}/{} #{my}", a.base_name),
                None => format!("{} #{my}", a.base_name),
            }
        } else {
            match a.pipeline {
                Some(p) => format!("#{my_pos} {} · {p}", a.base_name),
                None => format!("#{my_pos} {}", a.base_name),
            }
        };
        let next_id = passes.len() as u32;
        let id = *ids.entry((a.queue_row, label.clone())).or_insert_with(|| {
            passes.push((label, a.queue_row));
            offsets.push(Vec::new());
            next_id
        });
        offsets[id as usize].push(a.offset_ns);
        keys.push(id);
    }
    let out = passes
        .into_iter()
        .zip(offsets)
        .map(|((label, row), mut o)| {
            o.sort_by(f64::total_cmp);
            let med = if o.is_empty() {
                0.0
            } else if o.len() % 2 == 1 {
                o[o.len() / 2]
            } else {
                (o[o.len() / 2 - 1] + o[o.len() / 2]) / 2.0
            };
            (label, row, med)
        })
        .collect();
    (keys, out)
}

/// Object debug name from a Nsight object range name "<name> | <Type>": the text before " | ", unless it
/// is a raw handle ("0x000001ad80729cd0 | VkPipeline") or empty. Names without " | " are taken whole.
pub fn object_debug_name(name: &str) -> Option<String> {
    let n = name.split_once(" | ").map_or(name, |(before, _)| before).trim();
    if n.is_empty() || n.starts_with("0x") || n.starts_with("0X") { None } else { Some(shorten_path_name(n)) }
}

/// An engine names its pipelines after an absolute shader path ("C:/…/shaders/forward/render.graphics::frag",
/// e.g. `file::kernel`): keep the file name ("render.graphics::frag"), so labels stay readable and carry no "/" (a
/// pass label's marker path is "/"-separated; the markers give the context). Other names are kept whole.
pub fn shorten_path_name(name: &str) -> String {
    let (path, kernel) = match name.rfind("::") {
        Some(i) => (&name[..i], &name[i..]),
        None => (name, ""),
    };
    let p = path.replace('\\', "/");
    let b = p.as_bytes();
    let absolute = p.starts_with('/') || (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/');
    if !absolute {
        return name.to_string();
    }
    let file = p.rsplit('/').find(|s| !s.is_empty()).unwrap_or(path);
    format!("{file}{kernel}")
}

/// Command buffer debug name: none for Nsight's default "VkCommandBuffer (n)" (or another API's object
/// type, "ID3D12CommandList (0)"), else as [`object_debug_name`].
pub fn command_buffer_debug_name(name: &str) -> Option<String> {
    if !name.contains(" | ") {
        let base = base_name(name);
        let api_type = !base.contains(' ') && ["Vk", "ID3D", "CU"].iter().any(|p| base.starts_with(p));
        if base != name && api_type {
            return None;
        }
    }
    object_debug_name(name)
}

/// Display label of an action: "<pipeline debug name> · <base name>", or the base name.
pub fn action_label(base_name: &str, pipeline_debug_name: Option<&str>) -> String {
    match pipeline_debug_name {
        Some(p) => format!("{p} · {base_name}"),
        None => base_name.to_string(),
    }
}

/// Spans `(start, end, id)` sorted by start; the latest-starting one containing `t` (`start <= t < end`,
/// or `t == start`). Bindings on a queue do not overlap, so only a few predecessors are checked.
pub fn containing_span(spans: &[(f64, f64, u32)], t: f64) -> Option<u32> {
    let i = spans.partition_point(|s| s.0 <= t);
    spans[..i]
        .iter()
        .rev()
        .take(16)
        .find(|s| t < s.1 || t == s.0)
        .map(|s| s.2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_names() {
        assert_eq!(base_name("vkCmdDrawIndexed (2-11)"), "vkCmdDrawIndexed");
        assert_eq!(base_name("vkCmdDispatch (15)"), "vkCmdDispatch");
        assert_eq!(base_name("CopyResource(0)"), "CopyResource");
        assert_eq!(base_name("Foo (bar)"), "Foo (bar)");
        assert_eq!(base_name("Foo (1-)"), "Foo (1-)");
        assert_eq!(base_name("Foo"), "Foo");
        assert_eq!(base_name("(3)"), "");
    }

    #[test]
    fn period() {
        let mut s: Vec<u32> = (0..50).flat_map(|_| [1, 2, 3, 2, 4]).collect();
        assert_eq!(detect_period(&s, 0.02), Some(5));
        s[17] = 9; // 2 mismatches out of 245
        assert_eq!(detect_period(&s, 0.02), Some(5));
        assert_eq!(detect_period(&[1, 2, 3, 4, 5, 6], 0.02), None);
        assert_eq!(detect_period(&[1, 1, 1, 1], 0.02), Some(1));
    }

    #[test]
    fn frames_lookup() {
        let f = [(0.0, 10.0), (10.0, 20.0), (25.0, 30.0)];
        assert_eq!(frame_of(&f, 0.0), Some(0));
        assert_eq!(frame_of(&f, 10.0), Some(1));
        assert_eq!(frame_of(&f, 22.0), None);
        assert_eq!(frame_of(&f, 30.0), Some(2));
        assert_eq!(frame_of(&f, 31.0), None);
        assert_eq!(frame_of(&f, -1.0), None);
    }

    #[test]
    fn tree_and_innermost() {
        // 0 { 1 { 2, 3 } }, 4
        let ch = vec![vec![1], vec![2, 3], vec![], vec![], vec![]];
        let (parent, depth) = marker_tree(&ch);
        assert_eq!(parent, vec![None, Some(0), Some(1), Some(1), None]);
        assert_eq!(depth, vec![0, 1, 2, 2, 0]);
        let spans: Vec<Span> = [(0.0, 10.0), (0.0, 10.0), (0.0, 4.0), (5.0, 9.0), (20.0, 30.0)]
            .iter()
            .zip(&parent)
            .map(|(&(s, e), &p)| Span { start: s, end: e, parent: p })
            .collect();
        let got = innermost_markers(&spans, &[0.0, 4.5, 6.0, 9.5, 15.0, 25.0, 3.0]);
        assert_eq!(got, vec![Some(2), Some(1), Some(3), Some(1), None, Some(4), Some(2)]);
        // cycle is broken
        let (p, _) = marker_tree(&[vec![1], vec![0]]);
        assert_eq!(p, vec![None, None]);
    }

    #[test]
    fn paths_and_passes() {
        assert_eq!(join_path(["A", "A", "B", "B", "A"]), "A/B/A");
        let mk = |frame, base, offset| PassInput {
            queue_row: 0,
            frame: Some(frame),
            base_name: base,
            marker: None,
            queue_has_markers: false,
            offset_ns: offset,
            pipeline: None,
        };
        let inputs = vec![mk(0, "a", 0.0), mk(0, "b", 5.0), mk(1, "a", 1.0), mk(1, "b", 7.0), mk(2, "a", 2.0)];
        let (keys, passes) = assign_passes(&inputs);
        assert_eq!(keys, vec![0, 1, 0, 1, 0]);
        assert_eq!(passes[0], ("#0 a".to_string(), 0, 1.0));
        assert_eq!(passes[1], ("#1 b".to_string(), 0, 6.0));
        let m = |frame, mid, base| PassInput {
            queue_row: 1,
            frame: Some(frame),
            base_name: base,
            marker: Some((mid, "R/X")),
            queue_has_markers: true,
            offset_ns: 0.0,
            pipeline: Some("ignored with markers"),
        };
        let (keys, passes) = assign_passes(&[m(0, 0, "d"), m(0, 0, "d"), m(1, 5, "d"), m(1, 5, "d")]);
        assert_eq!(keys, vec![0, 1, 0, 1]);
        assert_eq!(passes[1].0, "R/X/d #1");
        let p = |pipeline| PassInput {
            queue_row: 0,
            frame: Some(0),
            base_name: "vkCmdDispatch",
            marker: None,
            queue_has_markers: false,
            offset_ns: 0.0,
            pipeline,
        };
        let (_, passes) = assign_passes(&[p(None), p(Some("InterlockColor"))]);
        assert_eq!(passes[0].0, "#0 vkCmdDispatch");
        assert_eq!(passes[1].0, "#1 vkCmdDispatch · InterlockColor");
    }

    #[test]
    fn debug_names() {
        assert_eq!(object_debug_name("InterlockColor | VkPipeline").as_deref(), Some("InterlockColor"));
        assert_eq!(object_debug_name("0x000001ad80729cd0 | VkPipeline"), None);
        assert_eq!(object_debug_name(" | VkPipeline"), None);
        assert_eq!(object_debug_name("Plain"), Some("Plain".into()));
        assert_eq!(
            object_debug_name("C:/src/engine/shaders/forward/render.graphics::frag | VkPipeline").as_deref(),
            Some("render.graphics::frag")
        );
        assert_eq!(shorten_path_name("C:\\src\\engine\\shaders/rt//indirect.compute::integrate"), "indirect.compute::integrate");
        assert_eq!(shorten_path_name("/home/me/x.compute::main"), "x.compute::main");
        assert_eq!(shorten_path_name("InterlockColor"), "InterlockColor");
        assert_eq!(shorten_path_name("post::tonemap"), "post::tonemap");
        assert_eq!(command_buffer_debug_name("VkCommandBuffer (0)"), None);
        assert_eq!(command_buffer_debug_name("ID3D12CommandList (12)"), None);
        assert_eq!(command_buffer_debug_name("Main pass | VkCommandBuffer").as_deref(), Some("Main pass"));
        assert_eq!(command_buffer_debug_name("0x00ab | VkCommandBuffer"), None);
        assert_eq!(command_buffer_debug_name("Shadow CB").as_deref(), Some("Shadow CB"));
        assert_eq!(action_label("vkCmdDraw", Some("P")), "P · vkCmdDraw");
        assert_eq!(action_label("vkCmdDraw", None), "vkCmdDraw");
    }

    #[test]
    fn span_containment() {
        let s = [(10.0, 20.0, 0), (20.0, 30.0, 1), (35.0, 35.0, 2)];
        assert_eq!(containing_span(&s, 5.0), None);
        assert_eq!(containing_span(&s, 10.0), Some(0));
        assert_eq!(containing_span(&s, 20.0), Some(1));
        assert_eq!(containing_span(&s, 30.0), None);
        assert_eq!(containing_span(&s, 35.0), Some(2));
        assert_eq!(containing_span(&[], 1.0), None);
    }
}
