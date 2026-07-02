//! Screenshot-diff harness — measures Valor's *paint* fidelity against Chrome.
//!
//! The JSON layout harness (`chromium_tests.rs`) compares geometry at zero
//! epsilon. This one is the visual counterpart: it renders each fixture in both
//! Chrome (CDP `captureScreenshot`) and Valor (the `rewrite_paint` pass) at the
//! same 800×600 viewport, then diffs the two RGBA buffers pixel-by-pixel.
//!
//! Pixel-exact equality with Chrome is *not* achievable (font rasterizers,
//! gamma, sub-pixel AA all differ), so this is primarily a **reporting** tool:
//! it prints a per-fixture fidelity table and writes side-by-side + heatmap
//! artifacts to `target/test_cache/screenshot/`. It asserts only a generous
//! safety floor, to catch catastrophic regressions (blank canvas, total
//! mis-paint) without being brittle about AA noise.
//!
//! Fixtures live in `tests/paint_fixtures/` and are deliberately CSS-drawn
//! (solid fills, gradients, borders, radius, shadow, opacity, transforms) so
//! the diff isolates rendering — layout is already pixel-accurate, and Chrome
//! runs here with images disabled.
//!
//! Chrome screenshots are cached (`<hash>_chrome.png`) so re-runs without Chrome
//! still report against the last capture. Set `VALOR_SHOT_REFRESH=1` to force
//! re-capture.
#![allow(
    dead_code,
    reason = "reuses the chromium_compare module; only chrome + common are used here"
)]

mod chromium_compare;

use chromium_compare::{chrome, common};
use futures::stream;
use rewrite_core::{DomBroadcast, NodeId, Subscriber};
use rewrite_css::Property;
use rewrite_page::Browser;
use rewrite_renderer::LayoutState;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

// ---- Layout collector (mirrors chromium_tests.rs) -------------------------

struct LayoutCollector {
    layout: Mutex<LayoutState>,
}

impl Subscriber for LayoutCollector {
    fn on_property(&self, node: NodeId, property: &Property<'static>) {
        self.layout
            .lock()
            .expect("lock")
            .on_property_change(node, property);
    }
    fn on_dom(&self, update: DomBroadcast) {
        let layout = self.layout.lock().expect("lock");
        match update {
            DomBroadcast::CreateNode { node, parent } => layout.on_node_created(node, parent),
            DomBroadcast::RemoveNode { node, parent } => layout.on_node_removed(node, parent),
            DomBroadcast::MoveNode {
                node,
                old_parent,
                new_parent,
            } => layout.on_node_moved(node, old_parent, new_parent),
        }
    }
    fn on_finalize(&self) {
        self.layout.lock().expect("lock").finalize();
    }
}

struct CollectorSubscriber(Arc<LayoutCollector>);
impl Subscriber for CollectorSubscriber {
    fn on_property(&self, node: NodeId, property: &Property<'static>) {
        self.0.on_property(node, property);
    }
    fn on_dom(&self, update: DomBroadcast) {
        self.0.on_dom(update);
    }
    fn on_finalize(&self) {
        self.0.on_finalize();
    }
}

// ---- Valor render ---------------------------------------------------------

/// Render a fixture's HTML through the full Valor pipeline + paint pass into a
/// `width`×`height` straight-alpha-over-white RGBA buffer.
fn valor_render(html: &str, width: u32, height: u32) -> Vec<u8> {
    let html_with_reset = common::prepend_css_reset(html);

    let browser = Browser::default();
    let page = browser.new_page_headless();
    let collector = Arc::new(LayoutCollector {
        layout: Mutex::new(LayoutState::new(
            page.styler.clone(),
            page.db.clone(),
            width,
            height,
        )),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));

    page.load_html(stream::iter(vec![html_with_reset]));

    let layout = collector.layout.lock().expect("lock");
    // Inline `<svg>` elements paint through the image store (rasterized at
    // their laid-out box size), mirroring the valor binary's pipeline.
    let mut svg_srcs = rewrite_paint::svg::SvgSources::new();
    let mut images = rewrite_paint::svg::collect_inline_svgs(&page.tree, &page.db, &mut svg_srcs);
    rewrite_paint::svg::rasterize_svgs_at_box_size(&svg_srcs, &layout, &mut images);
    let bg_images = rewrite_paint::ImageStore::new();
    let canvas = rewrite_paint::paint_page(
        &page.tree,
        page.styler.clone(),
        page.db.clone(),
        &layout,
        &images,
        &bg_images,
        width,
        height,
    );
    canvas.data
}

// ---- Chrome screenshot capture + cache ------------------------------------

fn shot_cache_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test_cache/screenshot")
}

fn fixture_hash(path: &Path) -> u64 {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in canonical.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Decode a PNG byte buffer into RGBA8, returning `(width, height, rgba)`.
fn decode_png(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = (img.width(), img.height());
    Some((w, h, img.into_raw()))
}

/// Capture (or read from cache) Chrome's screenshot of `fixture`, returned as
/// `width`×`height` RGBA. Returns `None` if Chrome is unavailable and there is
/// no cache.
fn chrome_screenshot(
    page: Option<&chromiumoxide::page::Page>,
    fixture: &Path,
    rt: &tokio::runtime::Runtime,
    width: u32,
    height: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let cache_path = shot_cache_dir().join(format!("{}_chrome.png", fixture_hash(fixture)));
    let refresh = std::env::var("VALOR_SHOT_REFRESH").is_ok();

    if !refresh && let Ok(bytes) = fs::read(&cache_path) {
        return decode_png(&bytes);
    }

    let page = page?;
    let bytes = rt.block_on(capture(page, fixture, width, height)).ok()?;
    let _ = fs::create_dir_all(shot_cache_dir());
    let _ = fs::write(&cache_path, &bytes);
    decode_png(&bytes)
}

async fn capture(
    page: &chromiumoxide::page::Page,
    fixture: &Path,
    width: u32,
    height: u32,
) -> anyhow::Result<Vec<u8>> {
    use chromiumoxide::cdp::browser_protocol::emulation::SetDeviceMetricsOverrideParams;
    use chromiumoxide::cdp::browser_protocol::page::{CaptureScreenshotFormat, Viewport};
    use chromiumoxide::page::ScreenshotParams;

    let url = common::to_file_url(fixture).map_err(|e| anyhow::anyhow!("{e}"))?;
    page.goto(&url).await?;
    page.evaluate(common::css_reset_injection_script()).await?;

    let metrics = SetDeviceMetricsOverrideParams::builder()
        .width(i64::from(width))
        .height(i64::from(height))
        .device_scale_factor(1.0)
        .mobile(false)
        .build()
        .map_err(|e| anyhow::anyhow!("metrics: {e}"))?;
    page.execute(metrics).await?;

    let clip = Viewport::builder()
        .x(0.0)
        .y(0.0)
        .width(f64::from(width))
        .height(f64::from(height))
        .scale(1.0)
        .build()
        .map_err(|e| anyhow::anyhow!("viewport: {e}"))?;

    let params = ScreenshotParams::builder()
        .format(CaptureScreenshotFormat::Png)
        .clip(clip)
        .from_surface(true)
        .capture_beyond_viewport(false)
        .build();

    Ok(page.screenshot(params).await?)
}

// ---- Pixel diff -----------------------------------------------------------

/// Per-channel tolerance below which a pixel counts as a visual match. Absorbs
/// anti-aliasing / gamma noise without hiding real mis-paints.
const TOL: u8 = 24;

struct DiffStats {
    /// Fraction of pixels whose max RGB channel delta ≤ `TOL` (0..1).
    within_tol: f64,
    /// Mean absolute error across all RGB channels (0..255).
    mae: f64,
    /// Heatmap: per-pixel RGBA, brightness ∝ delta.
    heatmap: Vec<u8>,
}

fn diff(a: &[u8], b: &[u8], width: u32, height: u32) -> DiffStats {
    let px = (width * height) as usize;
    let mut matched = 0u64;
    let mut sum_abs = 0u64;
    let mut heatmap = vec![0u8; px * 4];
    for i in 0..px {
        let o = i * 4;
        let dr = (a[o] as i32 - b[o] as i32).unsigned_abs();
        let dg = (a[o + 1] as i32 - b[o + 1] as i32).unsigned_abs();
        let db = (a[o + 2] as i32 - b[o + 2] as i32).unsigned_abs();
        sum_abs += u64::from(dr + dg + db);
        let maxd = dr.max(dg).max(db);
        if maxd <= u32::from(TOL) {
            matched += 1;
        }
        // Heatmap: amplified delta as red-on-black; matched pixels stay dark.
        let v = (maxd * 3).min(255) as u8;
        heatmap[o] = v;
        heatmap[o + 1] = (maxd.min(255) / 2) as u8;
        heatmap[o + 2] = 0;
        heatmap[o + 3] = 255;
    }
    DiffStats {
        within_tol: matched as f64 / px as f64,
        mae: sum_abs as f64 / (px * 3) as f64,
        heatmap,
    }
}

fn write_rgba_png(path: &Path, rgba: &[u8], width: u32, height: u32) {
    if let Some(img) = image::RgbaImage::from_raw(width, height, rgba.to_vec()) {
        let _ = img.save(path);
    }
}

// ---- Test driver ----------------------------------------------------------

fn collect_fixtures() -> Vec<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/paint_fixtures");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "html"))
        .collect();
    files.sort();
    files
}

#[test]
fn paint_fidelity() {
    let (w, h) = (common::VIEWPORT_WIDTH, common::VIEWPORT_HEIGHT);
    let fixtures = collect_fixtures();
    assert!(!fixtures.is_empty(), "no paint fixtures found");

    let out_dir = shot_cache_dir();
    let _ = fs::create_dir_all(&out_dir);

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let chrome_handle = match rt.block_on(chrome::start_and_connect()) {
        Ok(b) => {
            eprintln!("Chrome connected for screenshot comparison");
            Some(b)
        }
        Err(e) => {
            eprintln!("Warning: Chrome unavailable ({e}); using cached screenshots if present");
            None
        }
    };

    let mut rows: Vec<(String, f64, f64)> = Vec::new();
    let mut skipped = 0;

    for fixture in &fixtures {
        let name = fixture
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .to_string();

        let chrome_page = chrome_handle
            .as_ref()
            .and_then(|handle| rt.block_on(handle.browser.new_page("about:blank")).ok());

        let Some((cw, ch, chrome_rgba)) =
            chrome_screenshot(chrome_page.as_ref(), fixture, &rt, w, h)
        else {
            eprintln!("- {name}: skipped (no Chrome, no cache)");
            skipped += 1;
            continue;
        };
        if (cw, ch) != (w, h) {
            eprintln!("- {name}: skipped (Chrome shot {cw}×{ch} != {w}×{h})");
            skipped += 1;
            continue;
        }

        let html = fs::read_to_string(fixture).expect("read fixture");
        let valor_rgba = valor_render(&html, w, h);

        let stats = diff(&valor_rgba, &chrome_rgba, w, h);

        write_rgba_png(
            &out_dir.join(format!("{name}.chrome.png")),
            &chrome_rgba,
            w,
            h,
        );
        write_rgba_png(
            &out_dir.join(format!("{name}.valor.png")),
            &valor_rgba,
            w,
            h,
        );
        write_rgba_png(
            &out_dir.join(format!("{name}.diff.png")),
            &stats.heatmap,
            w,
            h,
        );

        rows.push((name, stats.within_tol * 100.0, stats.mae));
    }

    // Report
    eprintln!("\n  paint fidelity (vs Chrome, {w}×{h}, tol ±{TOL}/ch)");
    eprintln!("  {:<22} {:>10} {:>10}", "fixture", "match%", "MAE");
    eprintln!("  {:-<44}", "");
    let mut sum_match = 0.0;
    for (name, m, mae) in &rows {
        eprintln!("  {name:<22} {m:>9.2}% {mae:>10.2}");
        sum_match += m;
    }
    if !rows.is_empty() {
        let avg = sum_match / rows.len() as f64;
        eprintln!("  {:-<44}", "");
        eprintln!("  {:<22} {avg:>9.2}%", "AVERAGE");
        eprintln!("\n  artifacts: {}", out_dir.display());
        eprintln!("  ({skipped} skipped)");

        // Generous safety floor: catches blank/garbage renders, not AA noise.
        let worst = rows.iter().map(|r| r.1).fold(f64::INFINITY, f64::min);
        assert!(
            avg >= 75.0,
            "average paint fidelity {avg:.1}% below floor 75% — likely a paint regression"
        );
        assert!(
            worst >= 50.0,
            "a fixture scored {worst:.1}% (<50%) — likely a paint regression; see {}",
            out_dir.display()
        );
    } else {
        eprintln!("  (no comparisons ran — Chrome unavailable and no cache)");
    }
}
