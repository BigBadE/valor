//! Real-site load benchmark + robustness driver.
//!
//! Points the engine at a list of live URLs (the "top N" use case) and, for
//! each one, measures load time and whether a non-trivial layout came out —
//! while isolating crashes and hangs so one bad site can't abort the run. This
//! is the coverage/timing harness for "can we load real pages, and how fast",
//! as opposed to `bench_vs_chrome` (synthetic pages, exact perf profiling) or
//! the fixture suite (zero-epsilon correctness).
//!
//! It is `#[ignore]`d (it does live network I/O). Run it explicitly:
//!
//! ```text
//! # built-in sample list:
//! cargo test -p rewrite_page --test bench_sites --release -- --ignored --nocapture
//!
//! # your own list (one URL per line, '#' comments allowed):
//! VALOR_SITES_FILE=top500.txt \
//!   cargo test -p rewrite_page --test bench_sites --release -- --ignored --nocapture
//!
//! # or inline, comma-separated:
//! VALOR_SITES="https://example.com,https://wikipedia.org" \
//!   cargo test -p rewrite_page --test bench_sites --release -- --ignored --nocapture
//! ```
//!
//! Environment knobs:
//!   * `VALOR_SITES_FILE`  path to a newline-delimited URL list.
//!   * `VALOR_SITES`       comma-separated URL list (overridden by the file).
//!   * `VALOR_SITE_TIMEOUT` per-site wall-clock budget in seconds (default 30).
//!   * `VALOR_SITES_CHROME=1` also load each URL in headless Chrome for a
//!     side-by-side `goto` time (slow; off by default).

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::expect_used,
    clippy::missing_panics_doc,
    reason = "standalone benchmark binary: prints a report and may panic on setup failure"
)]
#![allow(dead_code, reason = "shared test module partially used by this binary")]

mod chromium_compare;

use chromium_compare::common;
use rewrite_core::{DomBroadcast, NodeId, Subscriber};
use rewrite_css::Property;
use rewrite_page::Browser;
use rewrite_renderer::LayoutState;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Layout subscriber (minimal: finalize the deferred layout pass on the load's
// final broadcast, then we pull boxes to judge whether layout produced output).
// ---------------------------------------------------------------------------

struct LayoutCollector {
    // Bare `LayoutState` (no mutex): all methods are `&self` + lock-free
    // invalidation, so a parallel restyle's notifies don't serialize here.
    layout: LayoutState,
}

impl Subscriber for LayoutCollector {
    fn on_property(&self, node: NodeId, property: &Property<'static>) {
        self.layout.on_property_change(node, property);
    }
    fn on_dom(&self, update: DomBroadcast) {
        match update {
            DomBroadcast::CreateNode { node, parent } => self.layout.on_node_created(node, parent),
            DomBroadcast::RemoveNode { node, parent } => self.layout.on_node_removed(node, parent),
            DomBroadcast::MoveNode {
                node,
                old_parent,
                new_parent,
            } => self.layout.on_node_moved(node, old_parent, new_parent),
        }
    }
    fn on_finalize(&self) {
        self.layout.finalize();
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

// ---------------------------------------------------------------------------
// Per-site outcome
// ---------------------------------------------------------------------------

/// What happened when we loaded one site.
enum Outcome {
    /// Loaded and laid out. Carries the timing + size metrics.
    Ok(Metrics),
    /// The document fetch itself failed (DNS, TLS, non-2xx, unsupported scheme).
    FetchError(String),
    /// The load thread exceeded the per-site time budget (abandoned).
    Timeout,
    /// The load thread panicked (an engine bug surfaced by real-world input).
    Panic,
}

/// Timing + structural metrics for a successfully loaded site.
struct Metrics {
    /// Document fetch wall time (network only).
    fetch: Duration,
    /// Parse + style + layout wall time, plus any subresource (CSS) fetches.
    process: Duration,
    /// Total DOM nodes built.
    nodes: usize,
    /// Connected, *renderable* element nodes — excludes non-rendered scaffolding
    /// (`<head>`/`<script>`/`<style>`/`<meta>`/`<link>`/…) and SVG-internal
    /// elements (`<path>`/`<stop>`/gradients), none of which produce a CSS box in
    /// any browser. This is the honest denominator for "did the page render".
    renderable: usize,
    /// Renderable element nodes that came out with a resolved box (laid out).
    laid_out: usize,
    /// Total visible text length (chars) across connected text nodes — a content
    /// proxy comparable to Chrome's `document.body.innerText.length`.
    text_len: usize,
    /// Debug-only (`VALOR_SITE_DEBUG`): laid-out element counts keyed by
    /// `tag[.firstClass]`, for a per-category diff against Chrome's same key.
    laid_keys: std::collections::BTreeMap<String, usize>,
    /// Debug-only: no-box renderable element counts, same keying. Lets the diff
    /// distinguish "Valor never built this" from "Valor built it but gave no box".
    nobox_keys: std::collections::BTreeMap<String, usize>,
    /// Debug-only: no-box elements whose nearest renderable *ancestor* DID lay
    /// out — i.e. the box generation broke HERE, not upstream. These are the
    /// actionable root causes; a no-box element whose parent is also no-box is
    /// just a downstream symptom. Separating them points at the real bug site on
    /// any page (a general diagnostic, not a per-site one).
    root_nobox_keys: std::collections::BTreeMap<String, usize>,
}

/// Whether `node`'s nearest renderable element ancestor laid out to a real box.
/// Used to tell a root no-box (parent has a box, this child doesn't) from a
/// downstream one (an ancestor already collapsed).
fn parent_is_laid(
    tree: &rewrite_html::DomTree,
    layout: &rewrite_renderer::LayoutState,
    node: NodeId,
) -> bool {
    let mut cursor = tree.parent(node);
    let mut guard = tree.nodes.count() + 1;
    while let Some(current) = cursor {
        if guard == 0 {
            break;
        }
        guard -= 1;
        if let Some(rewrite_html::NodeData::Element { tag, .. }) = tree.get_node(current) {
            let t = tree.interner.resolve(tag);
            if t == "body" {
                return true;
            }
            if is_renderable_tag(t) && !t.starts_with("::") {
                let b = layout.get_node(current);
                return b.width.is_some_and(|w| w > rewrite_core::Subpixel::ZERO)
                    && b.height.is_some_and(|h| h > rewrite_core::Subpixel::ZERO);
            }
        }
        cursor = tree.parent(current);
    }
    false
}

/// Category key for the per-element Valor↔Chrome diff: tag name plus its first
/// class token (the same string is computed in Chrome's DOM, see
/// `CHROME_HISTOGRAM_JS`). Coarse enough to group, specific enough to localize
/// which kind of element a deficit lives in.
fn element_key(tag: &str, class: Option<&str>) -> String {
    match class.and_then(|c| c.split_whitespace().next()) {
        Some(first) if !first.is_empty() => format!("{tag}.{first}"),
        _ => tag.to_owned(),
    }
}

impl Metrics {
    fn total(&self) -> Duration {
        self.fetch + self.process
    }
    /// A page "loaded" if it laid out a meaningful fraction of its *renderable*
    /// elements. Ratio-based so a genuinely small page still counts; a near-empty
    /// bot wall / undecoded bytes (few renderable elements, almost none laid out)
    /// reads as blank.
    fn is_success(&self) -> bool {
        self.laid_out >= 1 && self.laid_out as f64 >= self.renderable as f64 * MIN_LAID_OUT_RATIO
    }
}

/// Fraction of renderable element nodes that must lay out for a "loaded" verdict.
const MIN_LAID_OUT_RATIO: f64 = 0.3;

/// Whether `tag` is a renderable element type (i.e. one that can produce a box).
/// Excludes metadata/scripting elements the UA stylesheet sets to `display:none`.
fn is_renderable_tag(tag: &str) -> bool {
    !matches!(
        tag,
        "head"
            | "meta"
            | "title"
            | "link"
            | "style"
            | "script"
            | "base"
            | "template"
            | "noscript"
            | "param"
            | "source"
            | "track"
            | "col"
            | "colgroup"
    )
}

/// Whether `node` is SVG content (has an `<svg>` ancestor). The `<svg>` root
/// itself is a replaced element with a box, but its descendants (`<path>`,
/// `<stop>`, gradients, …) are painted by SVG, not CSS-laid-out — so they must
/// not count against the render ratio.
fn inside_svg(tree: &rewrite_html::DomTree, node: NodeId) -> bool {
    let mut cursor = tree.parent(node);
    let mut guard = tree.nodes.count() + 1;
    while let Some(current) = cursor {
        if matches!(
            tree.get_node(current),
            Some(rewrite_html::NodeData::Element { tag, .. }) if tree.interner.resolve(tag) == "svg"
        ) {
            return true;
        }
        if guard == 0 {
            break;
        }
        guard -= 1;
        cursor = tree.parent(current);
    }
    false
}

/// Whether `node` is inside a `<template>` element's content. HTML template
/// content lives in an inert document fragment (HTML §4.12.3): it is parsed but
/// NOT rendered, so Chrome's `body *` + `getBoundingClientRect` gives every such
/// element no box. Counting template descendants as "renderable" therefore
/// inflated the deficit with elements Chrome never lays out either — the bulk of
/// GitHub's `svg.octicon` no-box (34 of 52 were octicons in `<template>` search
/// suggestions / flash / dialog templates). Excludes them so the metric compares
/// like with like.
fn inside_template(tree: &rewrite_html::DomTree, node: NodeId) -> bool {
    let mut cursor = tree.parent(node);
    let mut guard = tree.nodes.count() + 1;
    while let Some(current) = cursor {
        if matches!(
            tree.get_node(current),
            Some(rewrite_html::NodeData::Element { tag, .. })
                if tree.interner.resolve(tag) == "template"
        ) {
            return true;
        }
        if guard == 0 {
            break;
        }
        guard -= 1;
        cursor = tree.parent(current);
    }
    false
}

struct SiteResult {
    url: String,
    outcome: Outcome,
}

// ---------------------------------------------------------------------------
// Loading one site (runs on a worker thread for crash + hang isolation)
// ---------------------------------------------------------------------------

/// Whether `node` has a parent-chain path to the document root (so it actually
/// participates in the rendered document, vs a detached/orphan JS-built node).
fn is_connected(tree: &rewrite_html::DomTree, node: NodeId) -> bool {
    let mut cursor = Some(node);
    let mut guard = tree.nodes.count() + 1;
    while let Some(current) = cursor {
        if current == NodeId::ROOT {
            return true;
        }
        if guard == 0 {
            break;
        }
        guard -= 1;
        cursor = tree.parent(current);
    }
    false
}

/// Load a single site end to end and return its metrics. Runs on its own thread
/// (see [`run_site_isolated`]); a panic here unwinds that thread only.
fn load_site(url: &str) -> Outcome {
    // Resolve the URL up front so a bad input is a clean FetchError, not a panic.
    let base = match rewrite_page::parse_base_url(url) {
        Ok(b) => b,
        Err(e) => return Outcome::FetchError(format!("bad url: {e}")),
    };

    // Each site gets a fresh browser (and therefore a fresh tokio runtime,
    // interner, and dependency graph) so memory is released between sites.
    let browser = Browser::default();
    let page = browser.new_page_headless();
    let collector = Arc::new(LayoutCollector {
        layout: LayoutState::new(
            page.styler.clone(),
            page.db.clone(),
            common::VIEWPORT_WIDTH,
            common::VIEWPORT_HEIGHT,
        ),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));

    // 1. Fetch the document (network), timed on its own. Use the browser's own
    //    runtime — the same one `load_document` uses for subresource fetches — so
    //    the pooled connection to this host stays on a live reactor (fetching on a
    //    separate short-lived runtime strands it and hangs the next request).
    let t_fetch = Instant::now();
    let html = match browser.runtime().block_on(rewrite_page::fetch_text(&base)) {
        Ok(h) => h,
        Err(e) => return Outcome::FetchError(short_err(&e.to_string())),
    };
    let fetch = t_fetch.elapsed();

    // 2. Parse + style + layout (subresource CSS fetches fold into this).
    let t_proc = Instant::now();
    page.load_document(html, base);
    let process = t_proc.elapsed();

    // 3. Judge the result: count *renderable* (connected, box-producing) elements
    //    and how many laid out to a real box.
    let node_count = page.tree.nodes.count() as u32;
    let mut renderable = 0usize;
    let mut laid_out = 0usize;
    let mut text_len = 0usize;
    let debug = std::env::var_os("VALOR_SITE_DEBUG").is_some();
    let mut laid_keys: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    let mut nobox_keys: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    let mut root_nobox_keys: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    {
        let layout = &collector.layout;
        for n in 0..node_count {
            let id = NodeId(n);
            match page.tree.get_node(id) {
                // Text counts as visible content only when its parent is a
                // renderable element that actually laid out — excludes text in
                // <script>/<style>/<head> and in display:none subtrees, so it is
                // comparable to Chrome's `innerText.length` (not raw node text).
                Some(rewrite_html::NodeData::Text(text)) => {
                    if let Some(parent) = page.tree.parent(id)
                        && let Some(rewrite_html::NodeData::Element { tag, .. }) =
                            page.tree.get_node(parent)
                        && is_renderable_tag(page.tree.interner.resolve(tag))
                        // Generated content (::before/::after text) is not in
                        // Chrome's innerText; don't let it inflate text parity.
                        && !page.tree.interner.resolve(tag).starts_with("::")
                        && !inside_template(&page.tree, parent)
                        && layout.get_node(parent).width.is_some()
                    {
                        text_len += text.split_whitespace().map(|w| w.len() + 1).sum::<usize>();
                    }
                    continue;
                }
                Some(rewrite_html::NodeData::Element { tag, .. }) => {
                    let tag = page.tree.interner.resolve(tag);
                    // Synthetic ::before/::after boxes have no counterpart in
                    // Chrome's `body *` query — exclude so they don't inflate
                    // Valor's laid/renderable counts above Chrome.
                    if !is_renderable_tag(tag)
                        || tag.starts_with("::")
                        || !is_connected(&page.tree, id)
                        || inside_svg(&page.tree, id)
                        || inside_template(&page.tree, id)
                    {
                        continue;
                    }
                    renderable += 1;
                    // "Laid out" = a non-empty box, matching Chrome's metric
                    // (`getBoundingClientRect().width > 0 && height > 0`). Using
                    // only `width.is_some()` over-counted full-width 0-height
                    // wrappers Chrome excludes, and hid real height bugs (an
                    // element Valor sizes to 0 height where Chrome gives it
                    // height now shows up honestly as a deficit).
                    let b = layout.get_node(id);
                    let laid = b.width.is_some_and(|w| w > rewrite_core::Subpixel::ZERO)
                        && b.height.is_some_and(|h| h > rewrite_core::Subpixel::ZERO);
                    if laid {
                        laid_out += 1;
                    }
                    // Deep layout-state trace: for the first no-box element whose
                    // class contains `VALOR_NOBOX_TRACE`, walk up the ancestor
                    // chain and dump each node's resolved CSS + box + containing
                    // block. Locates exactly where a subtree loses its box.
                    if let Some(want) = std::env::var_os("VALOR_NOBOX_TRACE")
                        && !laid
                    {
                        let want = want.to_string_lossy().into_owned();
                        let cls = page
                            .tree
                            .with_node_attribute(id, "class", |s| s.to_owned())
                            .unwrap_or_default();
                        if !want.is_empty() && cls.contains(&want) {
                            eprintln!("[nobox-trace] chain for no-box .{want} #{}:", id.0);
                            eprintln!(
                                "[nobox-trace] display-rules: {}",
                                page.styler.debug_prop_rules(id, "display")
                            );
                            let mut cur = Some(id);
                            let mut depth = 0;
                            while let Some(c) = cur {
                                let tag = match page.tree.get_node(c) {
                                    Some(rewrite_html::NodeData::Element { tag, .. }) => {
                                        page.tree.interner.resolve(tag).to_owned()
                                    }
                                    _ => "?".to_owned(),
                                };
                                let fc = page
                                    .tree
                                    .with_node_attribute(c, "class", |s| {
                                        s.split_whitespace().next().unwrap_or("").to_owned()
                                    })
                                    .unwrap_or_default();
                                eprintln!(
                                    "[nobox-trace] {:>2} {}.{} :: {}",
                                    depth,
                                    tag,
                                    fc,
                                    layout.debug_node(c)
                                );
                                cur = page.tree.parent(c);
                                depth += 1;
                                if depth > 25 {
                                    break;
                                }
                            }
                        }
                    }
                    if debug {
                        let class = page
                            .tree
                            .with_node_attribute(id, "class", |s| {
                                s.split_whitespace().next().map(str::to_owned)
                            })
                            .flatten();
                        let key = element_key(tag, class.as_deref());
                        if laid {
                            *laid_keys.entry(key).or_default() += 1;
                        } else {
                            *nobox_keys.entry(key.clone()).or_default() += 1;
                            // Root cause = box generation broke here, not upstream.
                            if parent_is_laid(&page.tree, &layout, id) {
                                *root_nobox_keys.entry(key).or_default() += 1;
                            }
                        }
                    }
                }
                _ => continue,
            }
        }
    }
    if debug {
        let mut tags: Vec<_> = nobox_keys.iter().collect();
        tags.sort_by(|a, b| b.1.cmp(a.1));
        let top: Vec<String> = tags
            .iter()
            .take(12)
            .map(|(t, c)| format!("{t}:{c}"))
            .collect();
        eprintln!(
            "[site] {url}: renderable={renderable} laid_out={laid_out} \
             no-box=[{}]",
            top.join(" ")
        );
        let mut roots: Vec<_> = root_nobox_keys.iter().collect();
        roots.sort_by(|a, b| b.1.cmp(a.1));
        let rtop: Vec<String> = roots
            .iter()
            .take(12)
            .map(|(t, c)| format!("{t}:{c}"))
            .collect();
        eprintln!("        ROOT no-box (parent laid, box broke here)=[{}]", rtop.join(" "));
    }

    Outcome::Ok(Metrics {
        fetch,
        process,
        nodes: node_count as usize,
        renderable,
        laid_out,
        text_len,
        laid_keys,
        nobox_keys,
        root_nobox_keys,
    })
}

/// Load `url` on a dedicated thread, bounded by `timeout`. Distinguishes a hang
/// (timeout) from a crash (the thread's panic drops the channel sender, so the
/// receive sees a disconnect). A timed-out thread is abandoned, not joined — it
/// may keep running in the background, which is acceptable for a benchmark run.
fn run_site_isolated(url: &str, timeout: Duration) -> SiteResult {
    let (tx, rx) = mpsc::channel();
    let url_owned = url.to_owned();
    std::thread::Builder::new()
        .name(format!("load:{url}"))
        // V8 (with the `js` feature) needs a large native stack for deep JS call
        // chains; the 2 MB default overflows on real-site bundles. A real browser
        // runs JS on the main thread (8 MB+); match that generously here.
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            // If load_site panics, this send never happens and the sender drops,
            // which the receiver observes as a disconnect.
            let outcome = load_site(&url_owned);
            let _ = tx.send(outcome);
        })
        .expect("spawn load thread");

    let outcome = match rx.recv_timeout(timeout) {
        Ok(outcome) => outcome,
        Err(mpsc::RecvTimeoutError::Timeout) => Outcome::Timeout,
        Err(mpsc::RecvTimeoutError::Disconnected) => Outcome::Panic,
    };
    SiteResult {
        url: url.to_owned(),
        outcome,
    }
}

/// Collapse a multi-line / verbose error into a short single line for the table.
fn short_err(msg: &str) -> String {
    let first = msg.lines().next().unwrap_or(msg);
    let trimmed: String = first.chars().take(60).collect();
    trimmed
}

// ---------------------------------------------------------------------------
// URL list
// ---------------------------------------------------------------------------

/// A small built-in list so the benchmark runs with no configuration. Override
/// with `VALOR_SITES_FILE` (one URL per line) or `VALOR_SITES` for real runs.
const DEFAULT_SITES: &[&str] = &[
    "https://example.com",
    "https://www.wikipedia.org",
    "https://www.rust-lang.org",
    "https://news.ycombinator.com",
    "https://www.w3.org",
    "https://httpbin.org/html",
    "https://www.gnu.org",
    "https://danluu.com",
];

fn load_url_list() -> Vec<String> {
    if let Ok(path) = std::env::var("VALOR_SITES_FILE") {
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read VALOR_SITES_FILE {path}: {e}"));
        return parse_url_lines(&text);
    }
    if let Ok(inline) = std::env::var("VALOR_SITES") {
        return inline
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_url)
            .collect();
    }
    DEFAULT_SITES.iter().map(|s| normalize_url(s)).collect()
}

/// Parse a URL list file: one entry per line, blank lines and `#` comments
/// ignored. A bare domain (`example.com`) is upgraded to `https://`.
fn parse_url_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        // Common top-list CSV shape: "1,example.com" — take the last field.
        .map(|line| line.rsplit(',').next().unwrap_or(line).trim())
        .map(normalize_url)
        .collect()
}

/// Ensure a scheme; bare hosts from top-site lists become `https://host`.
fn normalize_url(raw: &str) -> String {
    if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    }
}

// ---------------------------------------------------------------------------
// The benchmark
// ---------------------------------------------------------------------------

#[test]
#[ignore = "live-network benchmark; run with --ignored --nocapture --release"]
fn bench_sites() {
    let urls = load_url_list();
    let timeout = Duration::from_secs(
        std::env::var("VALOR_SITE_TIMEOUT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(30),
    );
    let want_chrome = std::env::var("VALOR_SITES_CHROME").is_ok_and(|v| v == "1");

    eprintln!(
        "Loading {} site(s), {}s timeout each{}.\n",
        urls.len(),
        timeout.as_secs(),
        if want_chrome { ", + Chrome goto" } else { "" }
    );

    // Optional Chrome side-channel (spun up once if requested + available).
    let chrome = want_chrome.then(setup_chrome).flatten();

    println!(
        "{:<40} {:>8} {:>9} {:>9} {:>9} {:>10} {}",
        "url", "fetch", "process", "total", "nodes", "laid/rend", "result"
    );
    println!("{}", "-".repeat(110));

    let mut ok = 0usize;
    let mut blank = 0usize;
    let mut fetch_err = 0usize;
    let mut timeouts = 0usize;
    let mut panics = 0usize;
    let mut totals_ms: Vec<f64> = Vec::new();

    for url in &urls {
        let result = run_site_isolated(url, timeout);
        let short = shorten(url, 40);
        match &result.outcome {
            Outcome::Ok(m) => {
                let verdict = if m.is_success() {
                    ok += 1;
                    totals_ms.push(m.total().as_secs_f64() * 1000.0);
                    "ok"
                } else {
                    blank += 1;
                    "BLANK (too few boxes)"
                };
                println!(
                    "{:<40} {:>7.1}ms {:>7.1}ms {:>7.1}ms {:>9} {:>10} {}",
                    short,
                    m.fetch.as_secs_f64() * 1000.0,
                    m.process.as_secs_f64() * 1000.0,
                    m.total().as_secs_f64() * 1000.0,
                    m.nodes,
                    format!("{}/{}", m.laid_out, m.renderable),
                    verdict,
                );
            }
            Outcome::FetchError(e) => {
                fetch_err += 1;
                println!(
                    "{short:<40} {:>8} {:>9} {:>9} {:>9} {:>10} FETCH-ERR: {e}",
                    "-", "-", "-", "-", "-"
                );
            }
            Outcome::Timeout => {
                timeouts += 1;
                println!(
                    "{short:<40} {:>8} {:>9} {:>9} {:>9} {:>10} TIMEOUT",
                    "-", "-", "-", "-", "-"
                );
            }
            Outcome::Panic => {
                panics += 1;
                println!(
                    "{short:<40} {:>8} {:>9} {:>9} {:>9} {:>10} PANIC",
                    "-", "-", "-", "-", "-"
                );
            }
        }

        if let (Some((rt, browser)), true) = (chrome.as_ref(), want_chrome) {
            let valor = if let Outcome::Ok(m) = &result.outcome {
                Some((
                    m.total().as_secs_f64() * 1000.0,
                    m.laid_out,
                    m.renderable,
                    m.text_len,
                ))
            } else {
                None
            };
            match measure_chrome(rt, browser, url, timeout) {
                Some(c) => {
                    if let Some((v_ms, v_laid, v_rend, v_text)) = valor {
                        // Apples-to-apples speed: BOTH measured to content-settled
                        // (page stopped changing). Ratio >1 ⇒ Chrome slower to the
                        // same milestone. DCL/load shown as reference brackets.
                        let ratio = c.settled_ms / v_ms.max(0.001);
                        let settled = if c.settle_timed_out {
                            format!("{:>7.0}ms*", c.settled_ms)
                        } else {
                            format!("{:>7.0}ms ", c.settled_ms)
                        };
                        println!(
                            "    └─ vs chrome   speed: valor {v_ms:>7.0}ms  chrome settled {settled} ({ratio:.2}x)  \
                             [chrome DCL {:>6.0}ms, load {:>6.0}ms]   \
                             content: laid {v_laid}/{} vs {}   text {v_text} vs {} ({:.0}%)",
                            c.dcl_ms,
                            c.load_ms,
                            v_rend,
                            c.laid,
                            c.text,
                            pct(v_text, c.text.max(1) as usize),
                        );
                    } else {
                        println!(
                            "    └─ chrome settled: {:>7.1}ms (valor did not load)",
                            c.settled_ms
                        );
                    }
                    if let Outcome::Ok(m) = &result.outcome
                        && !c.laid_keys.is_empty()
                    {
                        print_element_diff(&m.laid_keys, &m.nobox_keys, &c.laid_keys);
                    }
                }
                None => println!("    └─ chrome: (failed)"),
            }
        }
    }

    // Summary.
    let n = urls.len();
    println!("\n{}", "=".repeat(60));
    println!("Summary over {n} site(s):");
    println!("  loaded ok:   {ok:>4}  ({:.0}%)", pct(ok, n));
    println!(
        "  blank:       {blank:>4}  (fetched but <{:.0}% of elements laid out)",
        MIN_LAID_OUT_RATIO * 100.0
    );
    println!("  fetch error: {fetch_err:>4}");
    println!("  timeout:     {timeouts:>4}  (> {}s)", timeout.as_secs());
    println!("  panic:       {panics:>4}  (engine crash on real input)");
    if !totals_ms.is_empty() {
        totals_ms.sort_by(|a, b| a.partial_cmp(b).expect("no NaN in totals"));
        println!(
            "\n  load time (ok sites): median {:.0}ms  p90 {:.0}ms  max {:.0}ms",
            percentile(&totals_ms, 50.0),
            percentile(&totals_ms, 90.0),
            totals_ms.last().copied().unwrap_or(0.0),
        );
    }
    println!("{}", "=".repeat(60));
}

fn pct(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64 * 100.0
    }
}

/// Linear-interpolated percentile of a pre-sorted slice.
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (p / 100.0) * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let frac = rank - lo as f64;
        sorted[lo] * (1.0 - frac) + sorted[hi] * frac
    }
}

/// Truncate a URL for the table column, appending `…` when cut.
fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let kept: String = s.chars().take(max - 1).collect();
        format!("{kept}…")
    }
}

// ---------------------------------------------------------------------------
// Optional Chrome side-channel
// ---------------------------------------------------------------------------

use chromium_compare::chrome;

/// Start headless Chrome once. Returns a runtime + browser handle, or `None` if
/// Chrome is unavailable (the benchmark then reports Valor only).
fn setup_chrome() -> Option<(tokio::runtime::Runtime, chrome::BrowserWithHandler)> {
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    match rt.block_on(chrome::start_and_connect()) {
        Ok(h) => {
            eprintln!("Chrome connected.\n");
            Some((rt, h))
        }
        Err(e) => {
            eprintln!("Chrome requested but unavailable ({e}); reporting Valor only.\n");
            None
        }
    }
}

/// Print a per-category element diff (Chrome vs Valor), `VALOR_SITE_DEBUG` only.
///
/// For each `tag[.firstClass]` key, compares how many elements laid out in
/// Chrome vs Valor. The two lists localize the remaining content gaps:
///   * **DEFICIT** (Chrome > Valor): Valor renders fewer — the `nobox=N` annotation
///     says how many Valor built-but-gave-no-box (a layout/sizing bug) vs simply
///     never built (a JS/DOM gap, when `nobox` is 0 and Valor's count is short).
///   * **EXCESS** (Valor > Chrome): Valor renders more (e.g. content Chrome hides
///     by a mechanism Valor doesn't honor).
fn print_element_diff(
    valor_laid: &std::collections::BTreeMap<String, usize>,
    valor_nobox: &std::collections::BTreeMap<String, usize>,
    chrome_laid: &std::collections::BTreeMap<String, usize>,
) {
    let mut keys: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    keys.extend(valor_laid.keys().map(String::as_str));
    keys.extend(chrome_laid.keys().map(String::as_str));

    let mut deficits: Vec<(String, i64, usize, usize, usize)> = Vec::new();
    let mut excesses: Vec<(String, i64, usize, usize)> = Vec::new();
    for k in keys {
        let v = valor_laid.get(k).copied().unwrap_or(0);
        let nb = valor_nobox.get(k).copied().unwrap_or(0);
        let c = chrome_laid.get(k).copied().unwrap_or(0);
        let delta = c as i64 - v as i64;
        if delta > 0 {
            deficits.push((k.to_owned(), delta, c, v, nb));
        } else if delta < 0 {
            excesses.push((k.to_owned(), -delta, c, v));
        }
    }
    deficits.sort_by(|a, b| b.1.cmp(&a.1));
    excesses.sort_by(|a, b| b.1.cmp(&a.1));

    let fmt_def: Vec<String> = deficits
        .iter()
        .take(12)
        .map(|(k, d, c, v, nb)| format!("{k} −{d} (chr {c}/val {v}, nobox {nb})"))
        .collect();
    let fmt_exc: Vec<String> = excesses
        .iter()
        .take(8)
        .map(|(k, d, c, v)| format!("{k} +{d} (chr {c}/val {v})"))
        .collect();
    if !fmt_def.is_empty() {
        println!("       DEFICIT (chrome>valor): {}", fmt_def.join("  "));
    }
    if !fmt_exc.is_empty() {
        println!("       EXCESS  (valor>chrome): {}", fmt_exc.join("  "));
    }
}

/// Chrome's load result: the *content-settled* wall time (apples-to-apples with
/// Valor) plus rendered-content metrics, so the benchmark can compare both speed
/// and "how much came out" against Valor on the same milestone.
struct ChromeResult {
    /// Wall time (ms from navigation start) until Chrome's rendered content stops
    /// changing — the laid-out element count is stable across consecutive polls
    /// and the document is no longer parsing. This is the SAME observable Valor
    /// stops on (page quiesced) and Servo settle-polls, so it is the fair
    /// like-for-like comparison. Crucially it does NOT wait for the `load` event,
    /// which on ad-heavy sites (cnn) fires ~18s after the content is on screen.
    settled_ms: f64,
    /// True if content never stabilized within the budget (settled_ms is capped).
    settle_timed_out: bool,
    /// Elements in `<body>` with a non-zero box (laid out / visible).
    laid: u64,
    /// Visible text length (`document.body.innerText.length`).
    text: u64,
    /// Chrome's own `domContentLoadedEventEnd` (ms from nav start) — parse + sync
    /// JS, before async hydration. Reference point (earlier than settled).
    dcl_ms: f64,
    /// Chrome's own `loadEventEnd` (ms from nav start), or 0 if `load` had not
    /// fired by the time content settled. Reference point (later than settled).
    load_ms: f64,
    /// Debug-only (`VALOR_SITE_DEBUG`): laid-out element counts keyed by
    /// `tag[.firstClass]`, mirroring Valor's `laid_keys` for a per-category diff.
    laid_keys: std::collections::BTreeMap<String, usize>,
}

/// JS run each settle poll: `[laidOutBodyElementCount, stillParsing]`. Cheap —
/// just the count and `readyState`, so polling adds minimal per-call overhead.
const CHROME_SETTLE_JS: &str = r#"
(() => {
  const els = document.querySelectorAll('body *');
  let laid = 0;
  for (const e of els) { const r = e.getBoundingClientRect(); if (r.width > 0 && r.height > 0) laid++; }
  return [laid, document.readyState === 'loading'];
})()
"#;

/// Debug histogram of laid-out body elements keyed by `tag[.firstClass]`,
/// applying the same renderability filters as Valor's metric loop (skip
/// metadata/scripting tags and SVG-internal elements) so the two key sets are
/// comparable. Returns `{ "tag.class": count, ... }`.
const CHROME_HISTOGRAM_JS: &str = r#"
(() => {
  const SKIP = new Set(["head","meta","title","link","style","script","base",
    "template","noscript","param","source","track","col","colgroup"]);
  const m = {};
  for (const e of document.querySelectorAll('body *')) {
    const tag = e.tagName.toLowerCase();
    // Skip SVG-internal nodes but keep the <svg> root (matches Valor's filter).
    if (SKIP.has(tag) || (tag !== 'svg' && e.closest('svg'))) continue;
    const r = e.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) continue;
    const k = tag + (e.classList.length ? '.' + e.classList[0] : '');
    m[k] = (m[k] || 0) + 1;
  }
  return m;
})()
"#;

/// Navigate Chrome to `url` and measure wall-clock until its rendered content
/// settles — the milestone Valor's `total` also stops on. Navigation runs
/// concurrently with the settle poll (we never block on the `load` event), so
/// the ad/tracker tail can't inflate the timing.
fn measure_chrome(
    rt: &tokio::runtime::Runtime,
    handle: &chrome::BrowserWithHandler,
    url: &str,
    timeout: Duration,
) -> Option<ChromeResult> {
    rt.block_on(async {
        let fut = async {
            let page = handle.browser.new_page("about:blank").await.ok()?;
            let t0 = Instant::now();
            // Kick off navigation but DON'T await the load event — poll instead.
            let nav_page = page.clone();
            let nav_url = url.to_string();
            let nav = tokio::spawn(async move { nav_page.goto(nav_url).await.map(|_| ()).ok() });

            // Settle: poll the laid-out count until it repeats once while the
            // document is no longer parsing (mirrors the Servo driver + Valor
            // quiescence). Evaluations during the in-flight navigation may fail
            // (context torn down) — treat those as "keep polling".
            let deadline = t0 + timeout;
            let mut prev: i64 = -1;
            let mut settled_ms = timeout.as_secs_f64() * 1000.0;
            let mut settle_timed_out = true;
            loop {
                if Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
                let probe = page
                    .evaluate(CHROME_SETTLE_JS)
                    .await
                    .ok()
                    .and_then(|r| r.value().cloned())
                    .and_then(|v| {
                        let a = v.as_array()?;
                        Some((a.first()?.as_u64()? as i64, a.get(1)?.as_bool()?))
                    });
                let Some((laid, loading)) = probe else {
                    continue;
                };
                if !loading && laid > 0 && laid == prev {
                    settled_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    settle_timed_out = false;
                    break;
                }
                prev = laid;
            }

            // Final content + Navigation Timing snapshot (after settle).
            let c = page
                .evaluate(CHROME_CONTENT_JS)
                .await
                .ok()
                .and_then(|r| r.value().cloned())
                .and_then(|v| {
                    let a = v.as_array()?;
                    Some((
                        a.first()?.as_u64()?,
                        a.get(1)?.as_u64()?,
                        a.get(2)?.as_f64()?,
                        a.get(3)?.as_f64()?,
                    ))
                })
                .unwrap_or((0, 0, 0.0, 0.0));

            // Per-category histogram (debug only) for the element-level diff.
            let laid_keys = if std::env::var_os("VALOR_SITE_DEBUG").is_some() {
                page.evaluate(CHROME_HISTOGRAM_JS)
                    .await
                    .ok()
                    .and_then(|r| r.value().cloned())
                    .and_then(|v| v.as_object().cloned())
                    .map(|obj| {
                        obj.into_iter()
                            .filter_map(|(k, v)| Some((k, usize::try_from(v.as_u64()?).ok()?)))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                std::collections::BTreeMap::new()
            };

            nav.abort();
            let _ = page.close().await;
            Some(ChromeResult {
                settled_ms,
                settle_timed_out,
                laid: c.0,
                text: c.1,
                dcl_ms: c.2,
                load_ms: c.3,
                laid_keys,
            })
        };
        // Allow a little slack over the per-site budget for the final snapshot.
        tokio::time::timeout(timeout + Duration::from_secs(5), fut)
            .await
            .ok()
            .flatten()
    })
}

/// Returns `[laidOutBodyElements, visibleTextLength, domContentLoadedMs,
/// loadEventMs]`. The two timings come from the page's own Navigation Timing
/// (relative to navigation start), so they measure Chrome's parse→DCL and full
/// load *independent of* the chromiumoxide `goto` wall time — DCL is the fair
/// comparison to Valor's parse+style+layout+JS (Valor fetches no images/fonts/
/// ads, so it never reaches a real `load`).
const CHROME_CONTENT_JS: &str = r#"
(() => {
  const els = Array.from(document.querySelectorAll('body *'));
  let laid = 0;
  for (const e of els) { const r = e.getBoundingClientRect(); if (r.width > 0 && r.height > 0) laid++; }
  const text = (document.body && document.body.innerText ? document.body.innerText : '').replace(/\s+/g, ' ').trim().length;
  const nav = (performance.getEntriesByType('navigation') || [])[0] || {};
  const dcl = Math.round(nav.domContentLoadedEventEnd || 0);
  const load = Math.round(nav.loadEventEnd || 0);
  return [laid, text, dcl, load];
})()
"#;
