//! The screenshots Nsight stored in a trace (`gpu_trace.get_trace_info query=screenshots include_data=true`).
//!
//! Protocol (ngfx-mcp 2026.4.0, fixtures/mcp/oit_screenshots_small.jsonl.gz): the usual list envelope, `records:
//! [{screenshot_index, byte_count, payload: {encoding: "base64", byte_count, data}}]`, the PNG inline (not an MCP
//! resource); `range_selector` is rejected (`invalid_gpu_trace_arguments`). Nsight attaches no frame or time: the
//! image is trace-level (the frame the app presented at the end of the capture, its own UI included). Headless,
//! submit-triggered captures have `trace_info.screenshot_count` 0. One image per call (`limit` 1): a 1080p PNG is
//! ≈ 3 MB, and the reply line carries it twice.

use std::io::Cursor;
use std::sync::atomic::AtomicBool;

use base64::Engine as _;
use ngfx_client::McpCall;
use serde_json::{Value, json};
use store::ScreenshotRecord;

use crate::{Ctx, Error, Result, T_INFO, T_OPEN, s, u};

/// Target width of the stored thumbnail.
pub const THUMB_WIDTH: u32 = 320;
/// Screenshots read per trace at most (Nsight stores one per capture so far).
pub const MAX_SCREENSHOTS: u64 = 8;
const T_CLOSE: &str = "gpu_trace.close_trace";

/// Width and height from a PNG's IHDR chunk.
pub fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || &png[..8] != b"\x89PNG\r\n\x1a\n" || &png[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(png[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(png[20..24].try_into().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

/// A ≈ `target_w` px wide RGB copy of `png` (box filter), or `None` when it cannot be decoded or is already small.
pub fn thumbnail(png: &[u8], target_w: u32) -> Option<Vec<u8>> {
    let mut dec = png::Decoder::new(Cursor::new(png));
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width as usize, info.height as usize);
    if info.width <= target_w || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let ch = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Indexed => return None,
    };
    let tw = target_w as usize;
    let th = ((h * tw) as f64 / w as f64).round().max(1.0) as usize;
    let mut out = vec![0u8; tw * th * 3];
    for ty in 0..th {
        let (y0, y1) = (ty * h / th, ((ty + 1) * h / th).max(ty * h / th + 1).min(h));
        for tx in 0..tw {
            let (x0, x1) = (tx * w / tw, ((tx + 1) * w / tw).max(tx * w / tw + 1).min(w));
            let mut acc = [0u32; 3];
            for y in y0..y1 {
                let row = &buf[y * info.line_size..];
                for x in x0..x1 {
                    let p = &row[x * ch..x * ch + ch];
                    let rgb = if ch >= 3 { [p[0], p[1], p[2]] } else { [p[0], p[0], p[0]] };
                    for c in 0..3 {
                        acc[c] += u32::from(rgb[c]);
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            let o = (ty * tw + tx) * 3;
            for c in 0..3 {
                out[o + c] = ((acc[c] + n / 2) / n) as u8;
            }
        }
    }
    let mut png_out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_out, tw as u32, th as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().ok()?;
        wr.write_image_data(&out).ok()?;
    }
    Some(png_out)
}

/// The screenshot records of one `screenshots` page with data: decoded PNG, size from its IHDR, thumbnail. Records
/// without a decodable PNG are skipped (logged).
pub fn records_of(payload: &Value) -> Vec<ScreenshotRecord> {
    let mut out = Vec::new();
    for r in payload.get("records").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]) {
        let index = u(r, "screenshot_index").unwrap_or(out.len() as u64) as u32;
        let Some(p) = r.get("payload") else { continue };
        let enc = s(p, "encoding").unwrap_or("base64");
        if !enc.eq_ignore_ascii_case("base64") {
            log::warn!("ingest: screenshot {index}: unsupported encoding {enc}");
            continue;
        }
        let Some(data) = s(p, "data") else { continue };
        let png = match base64::engine::general_purpose::STANDARD.decode(data.trim()) {
            Ok(b) => b,
            Err(e) => {
                log::warn!("ingest: screenshot {index}: bad base64: {e}");
                continue;
            }
        };
        let Some((width, height)) = png_size(&png) else {
            log::warn!("ingest: screenshot {index}: not a PNG ({} bytes)", png.len());
            continue;
        };
        let thumb_png = thumbnail(&png, THUMB_WIDTH);
        out.push(ScreenshotRecord { index, width, height, png, thumb_png });
    }
    out
}

/// Read up to `count` screenshots of the open trace (one per call). Errors other than cancellation are logged and
/// end the read with what was read so far: a screenshot never fails an import.
pub(crate) fn fetch(ctx: &mut Ctx<'_>, count: u64) -> Result<Vec<ScreenshotRecord>> {
    let mut out = Vec::new();
    for i in 0..count.min(MAX_SCREENSHOTS) {
        ctx.check()?;
        ctx.report("open", 0, 1, "Reading the screenshot");
        match ctx.call(T_INFO, json!({ "query": "screenshots", "include_data": true, "offset": i, "limit": 1 })) {
            Ok(p) => out.extend(records_of(&p)),
            Err(e) => {
                log::warn!("ingest: screenshots: {e}");
                break;
            }
        }
    }
    Ok(out)
}

/// What [`read_trace_screenshots`] found (the caller stores it with `Store::set_trace_screenshots`).
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenshotRead {
    /// Nsight's `screenshot_count` (the number read when the trace does not report it).
    pub count: u32,
    pub shots: Vec<ScreenshotRecord>,
    pub collect_setting: Option<String>,
}

/// Read the screenshots of an already imported trace from its `.ngfx-gputrace` file (traces imported before schema
/// v13): open the file, read `screenshot_count`, the session settings ("Collect Screenshot") and the images, close
/// it. No store access, so the caller holds no store lock during the MCP calls.
pub fn read_trace_screenshots(mcp: &mut dyn McpCall, path: &str, cancel: &AtomicBool) -> Result<ScreenshotRead> {
    let mut progress = |_: &str, _: u64, _: u64, _: &str| {};
    let mut ctx = Ctx { mcp, progress: &mut progress, cancel, tid: String::new() };
    ctx.check()?;
    let opened = ctx.mcp.call(T_OPEN, json!({ "path": path }))?;
    ctx.tid = s(&opened, "trace_id").ok_or_else(|| Error::Data("open_trace without trace_id".into()))?.to_string();
    let r = (|| -> Result<ScreenshotRead> {
        let info = match opened.get("trace_info") {
            Some(i) if i.is_object() => i.clone(),
            _ => ctx.call(T_INFO, json!({ "query": "summary" }))?.get("trace_info").cloned().unwrap_or(Value::Null),
        };
        let collect_setting = crate::read_settings(&mut ctx).ok().and_then(|st| st.collect_screenshot);
        let count = u(&info, "screenshot_count");
        let shots = match count {
            Some(0) => Vec::new(),
            Some(n) => fetch(&mut ctx, n)?,
            None => fetch(&mut ctx, 1)?,
        };
        let count = count.map_or(shots.len() as u32, |n| n as u32);
        if count > 0 && shots.is_empty() {
            return Err(Error::Data(format!("the trace reports {count} screenshot(s) but none could be read")));
        }
        Ok(ScreenshotRead { count, shots, collect_setting })
    })();
    let _ = ctx.call(T_CLOSE, json!({}));
    r
}
