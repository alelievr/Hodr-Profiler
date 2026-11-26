//! Trace screenshots (`get_trace_info query=screenshots include_data=true`) against the recorded session
//! fixtures/mcp/oit_screenshots_small.jsonl.gz (the OIT trace's 1600×1024 screenshot, downscaled to 200×128).

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use ingest::model::ImportOptions;
use ingest::screenshots::{png_size, read_trace_screenshots, thumbnail};
use ngfx_client::Replayer;
use store::Store;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp").join(name)
}

const OIT_PATH: &str = "C:/traces/vk_order_independent_transparency.ngfx-gputrace";

#[test]
fn reads_the_screenshot_of_an_open_trace() {
    let mut rp = Replayer::open(&fixture("oit_screenshots_small.jsonl.gz")).unwrap();
    let cancel = AtomicBool::new(false);
    let r = read_trace_screenshots(&mut rp, OIT_PATH, &cancel).expect("read");
    assert_eq!(r.count, 1);
    assert_eq!(r.shots.len(), 1);
    let s = &r.shots[0];
    assert_eq!((s.index, s.width, s.height), (0, 200, 128));
    assert_eq!(s.png.len(), 38_480, "byte_count of the record");
    assert_eq!(png_size(&s.png), Some((200, 128)));
    // already under the thumbnail width: no second copy
    assert!(s.thumb_png.is_none());
}

#[test]
fn import_stores_the_screenshot_and_reports_the_count() {
    let mut rp = Replayer::open_all(&[&fixture("oit.jsonl.gz"), &fixture("oit_screenshots_small.jsonl.gz")]).unwrap();
    let mut st = Store::open_in_memory().unwrap();
    let cancel = AtomicBool::new(false);
    let id = ingest::import_trace(&mut rp, &mut st, OIT_PATH, &ImportOptions::default(), &mut |_, _, _, _| {}, &cancel).expect("import");
    let m = st.trace_meta(id).unwrap();
    assert_eq!(m.screenshot_count, Some(1));
    let shots = st.trace_screenshots(id).unwrap();
    assert_eq!(shots.len(), 1);
    assert_eq!((shots[0].width, shots[0].height, shots[0].byte_count, shots[0].has_thumb), (200, 128, 38_480, false));
    let png = st.trace_screenshot_png(id, 0, true).unwrap().expect("png (full image without a thumbnail)");
    assert_eq!(png_size(&png), Some((200, 128)));
    assert!(st.trace_screenshot_png(id, 1, false).unwrap().is_none());
    st.delete_trace(id).unwrap();
    assert_eq!(st.connection().query_row("SELECT count(*) FROM trace_screenshots", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    assert_eq!(st.connection().query_row("SELECT count(*) FROM trace_screenshot_state", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
}

#[test]
fn import_without_the_recorded_screenshot_call_leaves_it_unread() {
    // oit.jsonl.gz reports screenshot_count 1 but has no screenshots call: the import goes on, nothing is recorded
    // (opening the trace reads it from the file later)
    let mut rp = Replayer::open(&fixture("oit.jsonl.gz")).unwrap();
    let mut st = Store::open_in_memory().unwrap();
    let cancel = AtomicBool::new(false);
    let id = ingest::import_trace(&mut rp, &mut st, OIT_PATH, &ImportOptions::default(), &mut |_, _, _, _| {}, &cancel).expect("import");
    assert_eq!(st.trace_meta(id).unwrap().screenshot_count, None);
    assert_eq!(st.trace_screenshot_count(id).unwrap(), None);
    // a trace with 0 screenshots is recorded as read
    st.set_trace_screenshots(id, 0, Some("No"), &[]).unwrap();
    let m = st.trace_meta(id).unwrap();
    assert_eq!((m.screenshot_count, m.collect_screenshot.as_deref()), (Some(0), Some("No")));
}

#[test]
fn thumbnail_is_320_wide_rgb() {
    let (w, h) = (1600u32, 1000u32);
    let mut px = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            px.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 128]);
        }
    }
    let mut png_bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_bytes, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(&px).unwrap();
    }
    let t = thumbnail(&png_bytes, 320).expect("thumbnail");
    assert_eq!(png_size(&t), Some((320, 200)));
    let mut dec = png::Decoder::new(Cursor::new(&t));
    dec.set_transformations(png::Transformations::IDENTITY);
    let r = dec.read_info().unwrap();
    assert_eq!(r.info().color_type, png::ColorType::Rgb);
    assert!(thumbnail(&png_bytes[..20], 320).is_none());
}
