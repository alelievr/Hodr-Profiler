//! Trace screenshots (schema v13): the PNGs Nsight stored in the trace (`get_trace_info query=screenshots`), with a
//! downscaled copy for thumbnails, and whether a trace's screenshots were read at all (`trace_screenshot_state`).

use duckdb::{OptionalExt, params};
use model::{TraceId, TraceScreenshot};

use crate::{Result, Store};

/// One screenshot to store.
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenshotRecord {
    pub index: u32,
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
    pub thumb_png: Option<Vec<u8>>,
}

impl Store {
    /// Record the screenshots read from trace `id` (`count` = Nsight's `screenshot_count`, the records may be fewer
    /// when one failed to decode) and its "Collect Screenshot" setting. Replaces an earlier record.
    pub fn set_trace_screenshots(&mut self, id: TraceId, count: u32, collect_setting: Option<&str>, shots: &[ScreenshotRecord]) -> Result<()> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM trace_screenshots WHERE trace_id = ?", params![id])?;
        tx.execute("DELETE FROM trace_screenshot_state WHERE trace_id = ?", params![id])?;
        for s in shots {
            tx.execute(
                "INSERT INTO trace_screenshots VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![id, s.index, s.width, s.height, s.png.len() as u64, s.png, s.thumb_png],
            )?;
        }
        tx.execute("INSERT INTO trace_screenshot_state VALUES (?, ?, ?, ?)", params![id, count, collect_setting, now])?;
        tx.commit()?;
        Ok(())
    }

    /// Whether trace `id`'s screenshots were read (`None`: not yet; else Nsight's screenshot count).
    pub fn trace_screenshot_count(&self, id: TraceId) -> Result<Option<u32>> {
        Ok(self
            .conn
            .prepare_cached("SELECT max(screenshot_count) FROM trace_screenshot_state WHERE trace_id = ?")?
            .query_row(params![id], |r| r.get::<_, Option<u32>>(0))
            .optional()?
            .flatten())
    }

    /// The stored screenshots of trace `id`, in index order (no image bytes).
    pub fn trace_screenshots(&self, id: TraceId) -> Result<Vec<TraceScreenshot>> {
        let mut st = self.conn.prepare_cached(
            "SELECT idx, width, height, byte_count, thumb_png IS NOT NULL FROM trace_screenshots WHERE trace_id = ? ORDER BY idx",
        )?;
        let rows = st
            .query_map(params![id], |r| {
                Ok(TraceScreenshot { index: r.get(0)?, width: r.get(1)?, height: r.get(2)?, byte_count: r.get(3)?, has_thumb: r.get(4)? })
            })?
            .collect::<duckdb::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// PNG bytes of screenshot `index` of trace `id`: the thumbnail when `thumb` (the full image when it has none).
    pub fn trace_screenshot_png(&self, id: TraceId, index: u32, thumb: bool) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .prepare_cached("SELECT CASE WHEN ?3 THEN coalesce(thumb_png, png) ELSE png END FROM trace_screenshots WHERE trace_id = ?1 AND idx = ?2 LIMIT 1")?
            .query_row(params![id, index, thumb], |r| r.get::<_, Vec<u8>>(0))
            .optional()?)
    }
}
