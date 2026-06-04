//! Performance benchmark: Valor parse+style+layout vs real Chromium.
//!
//! This is NOT a correctness test — it does no layout comparison and is
//! excluded from the normal suite via `#[ignore]`. Run it explicitly:
//!
//! ```text
//! cargo test -p rewrite_page --test bench_vs_chrome --release -- --ignored --nocapture
//! ```
//!
//! It generates synthetic pages of increasing size (the long_test stylesheet
//! scaled up to thousands of elements), then reports:
//!   * Valor `load_html` wall time (parse + style + parallel layout finalize)
//!   * Chrome `goto` + forced-layout wall time (gross, includes navigation)
//!   * Chrome forced-reflow median (a style invalidation + full relayout) — the
//!     closest "pure style+layout" number Chrome will give us.
//!
//! Caveats are printed with the results; treat the gross numbers as ballpark.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::expect_used,
    clippy::missing_panics_doc,
    reason = "standalone benchmark binary: prints a report and may panic on setup failure"
)]
// The shared `chromium_compare` module is built for the full comparison suite;
// this benchmark binary uses only part of it (chrome + common helpers).
#![allow(dead_code, reason = "shared test module partially used by this binary")]

mod chromium_compare;

use chromium_compare::{chrome, common};
use futures::stream;
use rewrite_core::{DomBroadcast, NodeId, Subscriber};
use rewrite_css::{Property, Styler};
use rewrite_page::Browser;
use rewrite_renderer::LayoutState;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Layout subscriber: drives incremental property/DOM updates and finalizes
/// the deferred layout pass on `on_finalize` (mirrors the real renderer wiring).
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
        match update {
            DomBroadcast::CreateNode { node, parent } => {
                self.layout
                    .lock()
                    .expect("lock")
                    .on_node_created(node, parent);
            }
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

/// The long_test stylesheet, verbatim — a realistic mix of class rules,
/// universal/box-sizing, flex containers, and color utilities.
const STYLESHEET: &str = r#"
    * { box-sizing: border-box; }
    body { margin: 0; padding: 10px; }
    .container { display: flex; flex-wrap: wrap; gap: 5px; margin-bottom: 10px; }
    .grid { display: flex; flex-direction: column; }
    .row { display: flex; }
    .cell { width: 20px; height: 20px; border: 1px solid #333; }
    .card { width: 100px; padding: 10px; margin: 5px; border: 1px solid #ccc; }
    .nested { padding: 5px; margin: 2px; border: 1px solid #999; }
    .deep { padding: 2px; margin: 1px; background: #f0f0f0; }
    .red { background: #e74c3c; }
    .blue { background: #3498db; }
    .green { background: #2ecc71; }
    .yellow { background: #f1c40f; }
    .purple { background: #9b59b6; }
    .orange { background: #e67e22; }
    .teal { background: #1abc9c; }
    .pink { background: #fd79a8; }
    .flex-col { display: flex; flex-direction: column; }
    .flex-row { display: flex; flex-direction: row; }
"#;

const COLORS: [&str; 8] = [
    "red", "blue", "green", "yellow", "purple", "orange", "teal", "pink",
];

/// Generate a page with a `rows`×`cols` cell grid plus `cards` nested cards.
/// Approximate node count: rows*cols + cards*4 + a handful.
fn generate_html(rows: usize, cols: usize, cards: usize) -> (String, usize) {
    let mut s = String::with_capacity(rows * cols * 64 + cards * 200 + 4096);
    s.push_str("<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>");
    s.push_str(STYLESHEET);
    s.push_str("</style></head><body>");

    let mut nodes = 0usize;

    // Grid of colored cells.
    s.push_str("<div class=\"grid\">");
    nodes += 1;
    let mut k = 0usize;
    for _ in 0..rows {
        s.push_str("<div class=\"row\">");
        nodes += 1;
        for _ in 0..cols {
            let color = COLORS[k % COLORS.len()];
            s.push_str("<div class=\"cell ");
            s.push_str(color);
            s.push_str("\"></div>");
            nodes += 1;
            k += 1;
        }
        s.push_str("</div>");
    }
    s.push_str("</div>");

    // Deeply nested flex cards.
    s.push_str("<div class=\"container\">");
    nodes += 1;
    for i in 0..cards {
        let color = COLORS[i % COLORS.len()];
        s.push_str("<div class=\"card ");
        s.push_str(color);
        s.push_str("\"><div class=\"nested\"><div class=\"deep\">Card</div><div class=\"deep\">Content</div></div><div class=\"nested\"><div class=\"deep\">More</div></div></div>");
        nodes += 4; // card + nested + 2 deep (approx; 3 deep + 2 nested actually)
    }
    s.push_str("</div></body></html>");

    (s, nodes)
}

/// Result of one Valor measurement.
struct ValorTiming {
    load: std::time::Duration,
    /// Per-iteration relayout: toggle `<body>` width, then re-pull every node's
    /// box (what the renderer does to rebuild the display list). Comparable to
    /// Chrome's forced reflow. `None` if `<body>` wasn't found.
    reflow: Option<std::time::Duration>,
    entries: usize,
}

/// Build an explicit `width: <px>px` property.
fn width_prop(px: i32) -> lightningcss::properties::Property<'static> {
    use lightningcss::stylesheet::ParserOptions;
    use lightningcss::traits::IntoOwned;
    lightningcss::properties::Property::parse_string(
        lightningcss::properties::PropertyId::from("width"),
        &format!("{px}px"),
        ParserOptions::default(),
    )
    .expect("parse width")
    .into_owned()
}

fn time_valor(html: &str) -> ValorTiming {
    let html_with_reset = common::prepend_css_reset(html);
    let browser = Browser::default();
    let page = browser.new_page_headless();

    let collector = Arc::new(LayoutCollector {
        layout: Mutex::new(LayoutState::new(
            page.styler.clone(),
            page.db.clone(),
            common::VIEWPORT_WIDTH,
            common::VIEWPORT_HEIGHT,
        )),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));

    let _keep: &Styler = &page.styler;

    let t0 = Instant::now();
    page.load_html(stream::iter(vec![html_with_reset]));
    let load = t0.elapsed();
    let entries = collector.layout.lock().expect("lock").entry_count();

    // Relayout: find <body>, toggle its width, re-pull every node's box.
    let body = (0..page.tree.nodes.count() as u32).map(NodeId).find(|n| {
        matches!(page.tree.get_node(*n),
            Some(rewrite_html::NodeData::Element { tag, .. }) if page.tree.interner.resolve(tag) == "body")
    });
    let node_count = page.tree.nodes.count() as u32;
    let reflow = body.map(|body| {
        const ITERS: u32 = 10;
        let t = Instant::now();
        for i in 0..ITERS {
            let prop = width_prop(800 - (i % 2) as i32 * 20);
            page.db
                .set_property(body, prop.clone(), rewrite_core::Specificity::INLINE);
            {
                let mut layout = collector.layout.lock().expect("lock");
                layout.on_property_change(body, &prop);
                for n in 0..node_count {
                    let _ = layout.get_node(NodeId(n));
                }
            }
        }
        t.elapsed() / ITERS
    });

    ValorTiming {
        load,
        reflow,
        entries,
    }
}

/// Generate a "realistic" page: mostly bare `<div>`s (default box model — no
/// border/padding/margin) nested `depth` deep, `breadth` wide at each level,
/// with a little text. This is where the sparse-default fast path should shine,
/// unlike `generate_html` which decorates every node with borders/padding.
fn generate_realistic(depth: usize, breadth: usize) -> (String, usize) {
    fn rec(s: &mut String, depth: usize, breadth: usize, nodes: &mut usize) {
        if depth == 0 {
            // Bare, undecorated leaf (default box model, no text) so the entry
            // count isolates the box-model fast path rather than text measurement.
            s.push_str("<div></div>");
            *nodes += 1;
            return;
        }
        for _ in 0..breadth {
            s.push_str("<div>");
            *nodes += 1;
            rec(s, depth - 1, breadth, nodes);
            s.push_str("</div>");
        }
    }
    let mut s = String::with_capacity(1 << 20);
    s.push_str("<!DOCTYPE html><html><head></head><body>");
    let mut nodes = 1usize;
    rec(&mut s, depth, breadth, &mut nodes);
    s.push_str("</body></html>");
    (s, nodes)
}

/// In-page JS: force N full style-recalc + layout reflows (toggle the root
/// font-size, which inherits to every element, then force synchronous layout)
/// and return the *aggregate* per-reflow time in ms. Aggregate timing avoids
/// `performance.now()` precision clamping that made per-iteration timing read 0.
const CHROME_REFLOW_JS: &str = r#"(() => {
  const body = document.body;
  const flush = () => document.body.getBoundingClientRect().height;
  for (let i=0;i<5;i++){ body.style.width=(800-(i%2)*20)+'px'; flush(); }
  const N=100; let acc=0;
  const t0=performance.now();
  for (let i=0;i<N;i++){
    body.style.width=(800-(i%2)*20)+'px';
    acc+=flush();
  }
  const t1=performance.now();
  return JSON.stringify({per:(t1-t0)/N, total:t1-t0, n:N, acc:acc});
})()"#;

#[test]
#[ignore = "performance benchmark; run with --ignored --nocapture --release"]
fn bench_vs_chrome() {
    // (label, rows, cols, cards)
    //
    // Sizes are capped at ~10k nodes. Each layout builds a multi-hundred-MB
    // dependency graph; very large pages (25k+ nodes) run repeatedly alongside
    // a headless Chrome loading the same page can exhaust a memory-limited
    // WSL2 VM. Profiling scaling across S/M/L is enough to read the exponent.
    // To probe larger sizes, raise these *and* the VM's memory, or run one
    // size at a time. We run each size ONCE and return freed memory to the OS
    // between sizes (see `release_memory`) so RSS does not accumulate.
    let sizes: &[(&str, usize, usize, usize)] = &[
        ("S  (~0.5k)", 20, 20, 20),
        ("M  (~2.8k)", 50, 50, 80),
        ("L  (~10k)", 100, 100, 150),
    ];

    // Spin up Chrome once.
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    let chrome_handle = match rt.block_on(chrome::start_and_connect()) {
        Ok(h) => {
            eprintln!("Chrome connected.\n");
            Some(h)
        }
        Err(e) => {
            eprintln!("Chrome unavailable ({e}); reporting Valor only.\n");
            None
        }
    };

    println!(
        "{:<14} {:>7} | {:>10} {:>11} {:>9} | {:>10} {:>12}",
        "size", "nodes", "V load", "V relayout", "ent/node", "Chr goto", "Chr reflow"
    );
    println!("{}", "-".repeat(78));

    // (label, html, node count)
    let mut cases: Vec<(String, String, usize)> = Vec::new();
    for (label, rows, cols, cards) in sizes {
        let (html, nodes) = generate_html(*rows, *cols, *cards);
        cases.push(((*label).to_string(), html, nodes));
    }
    // Realistic (mostly-default) pages: 6^4 ≈ 1.5k, 6^5 ≈ 9k, 7^5 ≈ 19k nodes.
    for (label, depth, breadth) in [("R-S default", 4, 6), ("R-L default", 5, 6)] {
        let (html, nodes) = generate_realistic(depth, breadth);
        cases.push((label.to_string(), html, nodes));
    }

    for (label, html, nodes) in &cases {
        // One Valor run per size. Running each size once — rather than a
        // median-of-N — keeps peak memory to a single live dependency graph.
        let v = time_valor(html);

        // Chrome.
        let (goto_ms, reflow_ms) = if let Some(ref h) = chrome_handle {
            measure_chrome(&rt, &h.browser, html).unwrap_or((f64::NAN, f64::NAN))
        } else {
            (f64::NAN, f64::NAN)
        };

        let relayout_ms = v.reflow.map_or(f64::NAN, |d| d.as_secs_f64() * 1000.0);
        println!(
            "{:<14} {:>7} | {:>8.1}ms {:>9.2}ms {:>9.1} | {:>8.1}ms {:>10.2}ms",
            label,
            nodes,
            v.load.as_secs_f64() * 1000.0,
            relayout_ms,
            v.entries as f64 / *nodes as f64,
            goto_ms,
            reflow_ms,
        );

        // Return the dropped graph's memory to the OS before the next size, so
        // RSS reflects a single layout rather than the sum of all sizes.
        release_memory();
    }

    println!("\nNotes:");
    println!("  * V load     = Valor parse + style + layout (full, from scratch).");
    println!(
        "  * V relayout = toggle <body> width, then re-pull every node's box (per iteration)."
    );
    println!(
        "  * Chr goto   = navigation + parse + first layout (gross; includes process overhead)."
    );
    println!("  * Chr reflow = forced full style+layout recalc per iteration (aggregate-timed).");
    println!("  * relayout vs reflow is the apples-to-apples layout comparison (no parse).");
}

/// Ask the allocator to return free memory to the OS. Rust frees the dropped
/// dependency graph, but glibc retains the pages in per-thread arenas, so RSS
/// would otherwise grow with each size. `malloc_trim` releases them; on other
/// platforms this is a no-op.
fn release_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> core::ffi::c_int;
        }
        // SAFETY: malloc_trim is always safe to call; it only releases free pages.
        unsafe {
            malloc_trim(0);
        }
    }
}

fn measure_chrome(
    rt: &tokio::runtime::Runtime,
    browser: &chromiumoxide::Browser,
    html: &str,
) -> Option<(f64, f64)> {
    rt.block_on(async {
        // Write HTML to a temp file and navigate (file:// load, like the suite).
        let dir = std::env::temp_dir();
        let path = dir.join("valor_bench.html");
        std::fs::write(&path, html).ok()?;
        let url = common::to_file_url(&path).ok()?;

        let page = browser.new_page("about:blank").await.ok()?;
        page.evaluate(common::css_reset_injection_script())
            .await
            .ok()?;

        let t0 = Instant::now();
        page.goto(&url).await.ok()?;
        page.evaluate(common::css_reset_injection_script())
            .await
            .ok()?;
        // Force a layout flush to make goto+layout comparable to Valor.
        page.evaluate("void document.body.getBoundingClientRect();")
            .await
            .ok()?;
        let goto_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let reflow = page.evaluate(CHROME_REFLOW_JS).await.ok()?;
        let reflow_ms = reflow
            .value()
            .and_then(|v| v.as_str().map(str::to_owned))
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|j| j["per"].as_f64())
            .unwrap_or(f64::NAN);

        let _ = page.close().await;
        Some((goto_ms, reflow_ms))
    })
}

/// Per-`Formula`-variant cache-entry histogram for a decorated (flex-heavy) and
/// a realistic (block-heavy) page. Working-set profiling for fusion work.
#[test]
#[ignore]
fn entry_profile() {
    for (label, html, n) in [
        ("decorated L", generate_html(100, 100, 150).0, 10702usize),
        ("realistic R-L", generate_realistic(5, 6).0, 17107),
    ] {
        let html_with_reset = common::prepend_css_reset(&html);
        let browser = Browser::default();
        let page = browser.new_page_headless();
        let collector = Arc::new(LayoutCollector {
            layout: Mutex::new(LayoutState::new(
                page.styler.clone(),
                page.db.clone(),
                common::VIEWPORT_WIDTH,
                common::VIEWPORT_HEIGHT,
            )),
        });
        browser
            .subscriptions()
            .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));
        page.load_html(stream::iter(vec![html_with_reset]));
        let mut g = collector.layout.lock().expect("lock").entry_histogram();
        g.sort_by(|a, b| b.1.cmp(&a.1));
        let total: usize = g.iter().map(|(_, c)| *c).sum();
        eprintln!(
            "=== {label}: {n} nodes | {total} entries ({:.1}/node) ===",
            total as f64 / n as f64
        );
        for (lab, count) in &g {
            eprintln!(
                "    {lab:<20} {count:>9} ({:.2}/node)",
                *count as f64 / n as f64
            );
        }
    }
}
