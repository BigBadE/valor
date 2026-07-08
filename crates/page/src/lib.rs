//! Page handler that coordinates HTML parsing and DOM tree management.

use futures::Stream;
use futures::StreamExt;
use futures::stream;
use rewrite_core::{Database, DomBroadcast, NodeId, Parser, Subscriptions};
use rewrite_css::{
    CssParser, FontFaceRule, FontFaceSource, ParsedRule, ParsedSheet, Styler,
    parse_stylesheet_collect,
};
use rewrite_html::{DomTree, DomUpdate, HtmlParser, NodeData};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;
use tokio::runtime::Runtime;
use tokio::task::LocalSet;
use url::Url;

mod browser;
#[cfg(feature = "js")]
mod js_host;
mod ua_stylesheet;

use rewrite_net as net;

pub use browser::Browser;
pub use rewrite_net::{fetch_text, parse_base_url, resolve};

/// An author CSS source encountered during HTML parsing, in document order.
enum CssSource {
    /// Inline CSS text from a `<style>` element. A single `<style>` may deliver
    /// its content as several text-node chunks; consecutive chunks from the same
    /// element (`style_node`) are merged into one source so a rule split across
    /// chunks parses correctly (and so `@import` stays first in its own sheet).
    Inline { style_node: NodeId, text: String },
    /// An external stylesheet referenced by `<link rel="stylesheet">`.
    External(Url),
}

/// A `<script>` source encountered during HTML parsing, in document order.
/// Collected during parse regardless of the `js` feature (cheap); only executed
/// when the feature is enabled (see `run_scripts_if_enabled`).
#[cfg_attr(not(feature = "js"), allow(dead_code))]
enum ScriptSource {
    /// Inline JavaScript text from a `<script>` element without `src`. Like
    /// `<style>`, a single element may deliver its text in several chunks;
    /// consecutive chunks from the same element are merged.
    Inline { script_node: NodeId, text: String },
    /// An external script referenced by `<script src="...">`.
    External(Url),
}

/// Per-navigation page state.
pub struct Page<'br> {
    pub db: Arc<Database>,
    pub tree: Arc<DomTree>,
    pub styler: Arc<Styler>,
    pub subscriptions: Arc<Subscriptions>,
    /// Viewport size (CSS px) used to evaluate `@media` queries during the
    /// cascade. Should match the layout viewport for consistent results.
    viewport: (u32, u32),
    runtime: &'br Runtime,
}

impl<'br> Page<'br> {
    pub fn new(
        runtime: &'br Runtime,
        tree: Arc<DomTree>,
        db: Arc<Database>,
        styler: Arc<Styler>,
        subscriptions: Arc<Subscriptions>,
        viewport: (u32, u32),
    ) -> Self {
        // The Styler writes resolved properties directly into the database
        // (and only broadcasts to layout subscribers when a value actually
        // changes), so the database no longer needs to be a subscriber.
        Self {
            db,
            tree,
            styler,
            subscriptions,
            viewport,
            runtime,
        }
    }

    /// Load HTML from a stream (no base URL: external resources are skipped).
    pub fn load_html(&self, html_stream: impl Stream<Item = String> + Send + 'static) {
        let scripts = self.run_load(html_stream, None);
        self.run_scripts_if_enabled(scripts, None);
    }

    /// Execute collected `<script>` sources via the JS engine, then re-finalize
    /// layout so JS-created DOM is laid out. No-op unless the `js` feature is on.
    #[cfg(not(feature = "js"))]
    #[allow(clippy::unused_self)]
    fn run_scripts_if_enabled(&self, _scripts: Vec<ScriptSource>, _base: Option<&Url>) {}

    /// Execute collected `<script>` sources via the JS engine, then re-finalize
    /// layout so JS-created DOM is laid out.
    #[cfg(feature = "js")]
    fn run_scripts_if_enabled(&self, scripts: Vec<ScriptSource>, base: Option<&Url>) {
        js_host::execute_scripts(self, scripts, base);
    }

    /// Fetch an HTML document from a URL and load it, pulling in any external
    /// `<link rel="stylesheet">` resources (resolved against the document URL).
    ///
    /// # Errors
    /// Returns an error if the document URL is invalid or cannot be fetched.
    pub fn load_url(&self, url: &str) -> anyhow::Result<()> {
        let base = net::parse_base_url(url)?;
        let html = self.runtime.block_on(net::fetch_text(&base))?;
        self.load_document(html, base);
        Ok(())
    }

    /// Load an already-fetched HTML document, resolving external resources
    /// (`<link rel="stylesheet">`, `@import`) against `base`.
    ///
    /// This is the seam for callers that fetched the document themselves — e.g. a
    /// benchmark that wants to measure network time separately from parse + style
    /// + layout — while still getting full external-CSS resolution (which
    /// [`load_html`](Self::load_html) skips because it has no base URL).
    pub fn load_document(&self, html: String, base: Url) {
        let html_stream = stream::once(async move { html });
        let scripts = self.run_load(html_stream, Some(base.clone()));
        self.run_scripts_if_enabled(scripts, Some(&base));
    }

    /// Core load pipeline: parse HTML, gather author CSS (inline `<style>` and,
    /// when `base` is set, external `<link>` stylesheets) in document order,
    /// then cascade and flush.
    fn run_load(
        &self,
        html_stream: impl Stream<Item = String> + Send + 'static,
        base: Option<Url>,
    ) -> Vec<ScriptSource> {
        let tree = self.tree.clone();
        let interner = self.tree.interner.clone();
        let css_interner = self.tree.interner.clone();
        let styler = self.styler.clone();
        let subs = self.subscriptions.clone();
        let viewport = self.viewport;

        self.runtime.block_on(async move {
            let local = LocalSet::new();

            local
                .run_until(async move {
                    let t0 = Instant::now();

                    // Load UA stylesheet first so its rules have the lowest
                    // source-order priority in the cascade.
                    let ua_styler = self.styler.clone();
                    let ua_interner = css_interner.clone();
                    let mut ua_parser = CssParser::new(
                        move |rule: ParsedRule| ua_styler.add_rule(rule.with_ua_origin()),
                        ua_interner,
                        viewport,
                    );
                    ua_parser.push_chunk(ua_stylesheet::UA_CSS).await;
                    ua_parser.finish().await;

                    let t1 = Instant::now();

                    // Collect author CSS sources (inline + external) in the
                    // order they are encountered, preserving cascade order.
                    let css_sources: Arc<Mutex<Vec<CssSource>>> = Arc::new(Mutex::new(Vec::new()));
                    let script_sources: Arc<Mutex<Vec<ScriptSource>>> =
                        Arc::new(Mutex::new(Vec::new()));

                    let css_sources_cb = css_sources.clone();
                    let script_sources_cb = script_sources.clone();
                    let base_cb = base.clone();

                    let mut parser = HtmlParser::new(
                        move |update| {
                            match &update {
                                DomUpdate::CreateNode(_) => {
                                    let node_id = tree.apply_update(update);
                                    styler.style_node(node_id);
                                    node_id
                                }
                                DomUpdate::AppendChild { parent, child } => {
                                    let parent = *parent;
                                    let child = *child;
                                    let node_id = tree.apply_update(update);
                                    styler.restyle_node(child);

                                    // Buffer CSS text from <style> elements,
                                    // merging consecutive chunks of the same
                                    // <style> into one source.
                                    if is_style_element(&tree, parent) {
                                        if let Some(css_text) = tree.text_content(child) {
                                            let mut sources = css_sources_cb.lock().unwrap();
                                            match sources.last_mut() {
                                                Some(CssSource::Inline { style_node, text })
                                                    if *style_node == parent =>
                                                {
                                                    text.push_str(css_text);
                                                }
                                                _ => sources.push(CssSource::Inline {
                                                    style_node: parent,
                                                    text: css_text.to_owned(),
                                                }),
                                            }
                                        }
                                    }

                                    // Record external <link rel=stylesheet> URLs.
                                    if let Some(url) =
                                        stylesheet_link_url(&tree, child, base_cb.as_ref())
                                    {
                                        css_sources_cb
                                            .lock()
                                            .unwrap()
                                            .push(CssSource::External(url));
                                    }

                                    // Record external `<script src>` (when the
                                    // script element is attached) and inline
                                    // `<script>` text (when a text node is
                                    // attached to a script without `src`), in
                                    // document order, so they execute in order.
                                    if let Some(url) =
                                        external_script_url(&tree, child, base_cb.as_ref())
                                    {
                                        script_sources_cb
                                            .lock()
                                            .unwrap()
                                            .push(ScriptSource::External(url));
                                    } else if is_executable_inline_script(&tree, parent) {
                                        if let Some(text) = tree.text_content(child) {
                                            let mut sources = script_sources_cb.lock().unwrap();
                                            match sources.last_mut() {
                                                Some(ScriptSource::Inline {
                                                    script_node,
                                                    text: buf,
                                                }) if *script_node == parent => {
                                                    buf.push_str(text);
                                                }
                                                _ => sources.push(ScriptSource::Inline {
                                                    script_node: parent,
                                                    text: text.to_owned(),
                                                }),
                                            }
                                        }
                                    }

                                    subs.notify_dom(DomBroadcast::CreateNode {
                                        node: child,
                                        parent,
                                    });
                                    node_id
                                }
                            }
                        },
                        interner,
                    );

                    let mut stream = Box::pin(html_stream);
                    while let Some(chunk) = stream.next().await {
                        parser.process(&chunk);
                    }

                    parser.finish();

                    let t2 = Instant::now();

                    // Resolve every author CSS source to its text. External
                    // stylesheets are fetched concurrently; document order is
                    // preserved when feeding them into the cascade.
                    let sources = std::mem::take(&mut *css_sources.lock().unwrap());
                    let texts = resolve_css_sources(sources).await;

                    // `@font-face` rules collected across every author sheet
                    // (inline, external, and imported), in source order.
                    let font_faces: Arc<Mutex<Vec<FontFaceRule>>> =
                        Arc::new(Mutex::new(Vec::new()));

                    if !texts.is_empty() {
                        // Parse every author sheet concurrently on the rayon pool,
                        // then drain the results into the cascade in source order.
                        // Each sheet is parsed independently so that `@import` —
                        // which must precede style rules in its own sheet — is seen
                        // first, and so cross-sheet concatenation can't reorder
                        // rules. Feeding the buffered results back in source order
                        // keeps the cascade byte-for-byte identical to the old
                        // sequential path. @import urls are collected for a second
                        // fetch+cascade pass.
                        let parsed = parse_sheets_parallel(texts, viewport).await;
                        let mut import_urls: Vec<String> = Vec::new();
                        for sheet in parsed {
                            for rule in sheet.rules {
                                self.styler.add_rule(rule);
                            }
                            import_urls.extend(sheet.imports);
                            font_faces.lock().unwrap().extend(sheet.font_faces);
                        }

                        // Resolve @import urls against the document base, fetch
                        // them, and feed their rules. One level deep (imports
                        // within imported sheets are not followed); imported rules
                        // are appended after the importing sheet (a minor
                        // source-order simplification).
                        let import_urls = dedup(import_urls);
                        let resolved: Vec<CssSource> = import_urls
                            .iter()
                            .filter_map(|href| match &base {
                                Some(base_url) => net::resolve(base_url, href).ok(),
                                None => Url::parse(href).ok(),
                            })
                            .map(CssSource::External)
                            .collect();
                        let import_texts = resolve_css_sources(resolved).await;
                        let imported = parse_sheets_parallel(import_texts, viewport).await;
                        for sheet in imported {
                            for rule in sheet.rules {
                                self.styler.add_rule(rule);
                            }
                            // @import within an imported sheet is not followed.
                            font_faces.lock().unwrap().extend(sheet.font_faces);
                        }
                    }

                    // Fetch and register every `@font-face` font *before* the
                    // cascade is finalized below, so text measurement at
                    // finalize uses the web font's metrics. This whole load runs
                    // inside a single `block_on`, and layout is only materialized
                    // at `notify_finalize()` (triggered by `styler.flush()`), so
                    // registering here means the first (and only) layout pass
                    // already sees the correct fonts — no post-layout relayout
                    // needed for the initial navigation.
                    let faces = std::mem::take(&mut *font_faces.lock().unwrap());
                    register_font_faces(faces, base.as_ref()).await;

                    // Fetch each raster `<img>`'s header and inject its intrinsic
                    // dimensions (natural width + aspect ratio) as zero-specificity
                    // hints, so an attribute-less/CSS-less image gets a real box
                    // instead of collapsing to 0 (CSS Images §5.1). Runs before the
                    // flush so the first (only) layout pass already sees the sizes.
                    // Header-only decode — the full RGBA is decoded later at paint.
                    inject_image_intrinsics(&self.tree, &self.styler, base.as_ref()).await;

                    let t3 = Instant::now();

                    // Flush low-confidence rules now that all stylesheets are loaded.
                    self.styler.flush();

                    // Generate ::before/::after boxes now that the cascade is
                    // settled — synthetic children styled by the pseudo rules.
                    self.styler.inject_pseudo_elements();

                    let t4 = Instant::now();

                    // Timing output for debugging (slow loads, or always when
                    // VALOR_LOAD_PROFILE is set — to attribute per-phase cost).
                    let total = t4 - t0;
                    if total.as_secs() >= 1 || std::env::var_os("VALOR_LOAD_PROFILE").is_some() {
                        report_timing(t0, t1, t2, t3, t4);
                    }

                    std::mem::take(&mut *script_sources.lock().unwrap())
                })
                .await
        })
    }

    /// Load and parse a CSS stylesheet from a stream.
    pub fn load_stylesheet(&self, css_stream: impl Stream<Item = String> + Send + 'static) {
        let interner = self.tree.interner.clone();
        let styler = self.styler.clone();
        let styler_flush = self.styler.clone();
        let viewport = self.viewport;

        // Tokio handles the async stream, rayon handles the parsing
        self.runtime.spawn(async move {
            let mut parser = CssParser::new(
                move |rule: ParsedRule| styler.add_rule(rule),
                interner,
                viewport,
            );

            let mut stream = Box::pin(css_stream);
            while let Some(chunk) = stream.next().await {
                parser.push_chunk(&chunk).await;
            }

            parser.finish().await;

            // Flush low-confidence rules now that parsing is complete
            styler_flush.flush();
        });
    }
}

/// Resolve a list of CSS sources to their text, fetching external stylesheets
/// concurrently while preserving document order. Sources that fail to fetch are
/// dropped (a missing stylesheet should not abort the page load).
async fn resolve_css_sources(sources: Vec<CssSource>) -> Vec<String> {
    let futures = sources.into_iter().map(|source| async move {
        match source {
            CssSource::Inline { text, .. } => Some(text),
            CssSource::External(url) => net::fetch_text(&url).await.ok(),
        }
    });
    futures::future::join_all(futures)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// Parse a batch of author stylesheets concurrently on the rayon pool,
/// preserving source order in the returned `Vec` (result `i` is `texts[i]`).
///
/// Each sheet is a self-contained parse (lightningcss + rule flattening) with no
/// cross-sheet dependency, so they parallelize cleanly across cores — replacing
/// the old loop that awaited one sheet's parse before starting the next.
///
/// Byte-identical duplicate sheets (real pages ship them — GitHub serves the
/// same 289 KB sheet three times) are parsed only once and cloned into their
/// other slots, since identical text always flattens to identical rules. Source
/// order is preserved: each slot receives the rules for the text at that
/// position.
async fn parse_sheets_parallel(texts: Vec<String>, viewport: (u32, u32)) -> Vec<ParsedSheet> {
    if texts.is_empty() {
        return Vec::new();
    }

    // Map each slot to the first slot carrying the same text; collect the set of
    // distinct texts to actually parse.
    let mut first_seen: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut rep_of: Vec<usize> = Vec::with_capacity(texts.len());
    let mut uniques: Vec<usize> = Vec::new();
    for (i, t) in texts.iter().enumerate() {
        match first_seen.get(t.as_str()) {
            Some(&rep) => rep_of.push(rep),
            None => {
                first_seen.insert(t.as_str(), i);
                rep_of.push(i);
                uniques.push(i);
            }
        }
    }

    // One rayon task per distinct sheet, all spawned before any is awaited, so
    // they run concurrently across the rayon pool.
    let tasks = uniques.into_iter().map(|i| {
        let text = texts[i].clone();
        async move {
            (
                i,
                rewrite_core::rayon_dispatch(move || parse_stylesheet_collect(&text, viewport))
                    .await,
            )
        }
    });
    let parsed: std::collections::HashMap<usize, ParsedSheet> =
        futures::future::join_all(tasks).await.into_iter().collect();

    // Reassemble in source order. A representative appears at its own slot and at
    // every duplicate slot, so its output is cloned into all of them (the common
    // no-duplicate case clones exactly once per sheet — unavoidable, since the
    // map owns them).
    let mut out = Vec::with_capacity(rep_of.len());
    for rep in rep_of {
        out.push(parsed[&rep].clone());
    }
    out
}

/// Fetch each `@font-face` font (first loadable `src` wins) and register it
/// with the text system under its CSS family name.
///
/// `src: url(...)` entries are resolved against `base` and fetched (skipping
/// formats we can't decode, e.g. svg/embedded-opentype); `src: local(...)`
/// entries are skipped here (matched by the system font database directly).
/// Fonts for all faces are fetched concurrently, then registered in source
/// order (a later face for the same family shadows an earlier one, per CSS).
/// Fetch every raster `<img>`'s bytes, decode only the header for its natural
/// pixel dimensions, and inject them as presentational hints (see
/// [`rewrite_css::Styler::apply_image_intrinsic`]). Images that carry a
/// `width`/`height` attribute are skipped (the styler's attribute path owns
/// those). Fetches run concurrently; a failed/unsupported image is silently
/// skipped so one bad URL never blocks the rest. No-op without a base URL
/// (relative `src`s can't resolve) — matching the external-CSS/font behavior.
async fn inject_image_intrinsics(tree: &DomTree, styler: &rewrite_css::Styler, base: Option<&Url>) {
    let Some(base) = base else { return };
    // Collect (node, resolved-url) for raster `<img>` with a src and no explicit
    // width/height attribute (the styler already sized those from the attrs).
    let mut targets: Vec<(NodeId, Url)> = Vec::new();
    for n in 0..tree.nodes.count() as u32 {
        let node = NodeId(n);
        let is_img = matches!(
            tree.get_node(node),
            Some(NodeData::Element { tag, .. }) if tree.interner.resolve(tag).eq_ignore_ascii_case("img")
        );
        if !is_img {
            continue;
        }
        // Both dimension attributes present → styler already sized it fully.
        // Only ONE (or none) still needs the decoded aspect ratio to derive the
        // other axis (the ubiquitous `height`-only responsive logo).
        if tree.node_attribute(node, "width").is_some()
            && tree.node_attribute(node, "height").is_some()
        {
            continue;
        }
        let Some(src) = tree.node_attribute(node, "src") else {
            continue;
        };
        if let Ok(url) = net::resolve(base, &src) {
            targets.push((node, url));
        }
    }
    if targets.is_empty() {
        return;
    }

    let fetches = targets.into_iter().map(|(node, url)| async move {
        let bytes = net::fetch_bytes(&url).await.ok()?;
        // Header-only for raster formats: `image` reads just enough to report
        // dimensions without decoding the full pixel buffer.
        if let Ok(reader) =
            image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format()
            && let Ok(dims) = reader.into_dimensions()
        {
            return Some((node, dims.0 as f32, dims.1 as f32));
        }
        // Not a raster `image` understands — try SVG: its intrinsic ratio comes
        // from `width`/`height` or the `viewBox`. (An `<img src=*.svg>` is a
        // replaced element; unlike inline `<svg>` it has no styler viewBox path.)
        let (w, h) = svg_intrinsic_size(&bytes)?;
        Some((node, w, h))
    });
    let results = futures::future::join_all(fetches).await;
    for (node, w, h) in results.into_iter().flatten() {
        // Pre-flush: no box is cached yet, so no notify needed — the first
        // layout pass reads the injected hints directly.
        styler.apply_image_intrinsic(node, w, h, false);
    }
}

/// Extract an `<svg>`'s intrinsic pixel size from its root element for use as an
/// aspect ratio: prefer explicit `width`/`height` (px), else the `viewBox`'s
/// `width height`. Returns `None` if neither yields a positive ratio. A tiny
/// hand parse over the leading bytes — enough for the `<img src=*.svg>` logo
/// case without pulling a full XML/SVG stack into the load path.
fn svg_intrinsic_size(bytes: &[u8]) -> Option<(f32, f32)> {
    let head = std::str::from_utf8(bytes.get(..bytes.len().min(4096))?).ok()?;
    // Locate the opening `<svg ...>` tag.
    let start = head.find("<svg")?;
    let tag = &head[start..head[start..].find('>').map(|i| start + i)?];

    // Read an attribute's raw value (`name="..."` or `name='...'`).
    let attr = |name: &str| -> Option<&str> {
        let key = format!("{name}=");
        let pos = tag.find(&key)? + key.len();
        let rest = tag.get(pos..)?;
        let quote = rest.chars().next()?;
        if quote != '"' && quote != '\'' {
            return None;
        }
        let body = &rest[1..];
        Some(&body[..body.find(quote)?])
    };
    // A px length: a bare number or one suffixed `px` (percentages/other units
    // don't give an intrinsic pixel size).
    let px = |v: &str| -> Option<f32> {
        let t = v.trim();
        let n = t.strip_suffix("px").unwrap_or(t);
        n.trim().parse::<f32>().ok().filter(|x| *x > 0.0)
    };

    if let (Some(w), Some(h)) = (attr("width").and_then(px), attr("height").and_then(px)) {
        return Some((w, h));
    }
    let vb = attr("viewBox")?;
    let nums: Vec<f32> = vb
        .split([' ', ','])
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f32>().ok())
        .collect();
    match nums.as_slice() {
        [_, _, w, h] if *w > 0.0 && *h > 0.0 => Some((*w, *h)),
        _ => None,
    }
}

async fn register_font_faces(faces: Vec<FontFaceRule>, base: Option<&Url>) {
    if faces.is_empty() {
        return;
    }

    let fetches = faces.into_iter().map(|face| async move {
        let bytes = fetch_first_usable_source(&face.sources, base).await?;
        Some((face, bytes))
    });

    let results = futures::future::join_all(fetches).await;
    for loaded in results.into_iter().flatten() {
        let (face, bytes) = loaded;
        let style = match face.style {
            rewrite_css::FontFaceStyle::Normal => rewrite_text::WebFontStyle::Normal,
            rewrite_css::FontFaceStyle::Italic => rewrite_text::WebFontStyle::Italic,
            rewrite_css::FontFaceStyle::Oblique => rewrite_text::WebFontStyle::Oblique,
        };
        // Register under the low end of the declared weight range. cosmic-text
        // matches a requested weight to the nearest registered face; a single
        // face covering a range is the common case (variable-ish declarations),
        // and using the range floor keeps a plain `font-weight: 400` face at
        // 400. (Multi-face weight fan-out is a future refinement.)
        let weight = face.weight.0.round().clamp(1.0, 1000.0) as u16;
        rewrite_text::register_web_font(&face.family, weight, style, bytes);
    }
}

/// Fetch the first `src: url(...)` entry we can both resolve and decode,
/// trying entries in declared preference order. Returns the raw bytes.
async fn fetch_first_usable_source(
    sources: &[FontFaceSource],
    base: Option<&Url>,
) -> Option<Vec<u8>> {
    for source in sources {
        let FontFaceSource::Url { url, format } = source else {
            // local(...) is resolved by the system font DB, not fetched.
            continue;
        };
        // Skip formats we can't decode into sfnt.
        if matches!(
            format,
            Some(rewrite_css::FontFormatHint::Svg)
                | Some(rewrite_css::FontFormatHint::EmbeddedOpenType)
        ) {
            continue;
        }
        let resolved = match base {
            Some(base_url) => net::resolve(base_url, url).ok(),
            None => Url::parse(url).ok(),
        };
        let Some(resolved) = resolved else {
            continue;
        };
        if let Ok(bytes) = net::fetch_bytes(&resolved).await {
            return Some(bytes);
        }
    }
    None
}

/// Deduplicate strings, preserving first-seen order. Import lists are tiny, so a
/// linear `contains` check is fine and avoids pulling in a hash set.
fn dedup(items: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// Print the internal load timing breakdown.
fn report_timing(t0: Instant, t1: Instant, t2: Instant, t3: Instant, t4: Instant) {
    eprintln!("      [load internal breakdown]");
    eprintln!("        UA stylesheet parse:  {:>8.2?}", t1 - t0);
    eprintln!("        HTML parse + styling: {:>8.2?}", t2 - t1);
    // t2..t3 spans external-sheet + @import fetches, the parallel parse, AND
    // web-font fetch/registration — network I/O dominates this window on
    // sheet-heavy pages, not the (rayon-parallel, ~tens-of-ms) parse itself.
    eprintln!("        author CSS fetch+parse: {:>6.2?}", t3 - t2);
    eprintln!("        styler.flush():       {:>8.2?}", t4 - t3);
}

/// Check if a node is a `<style>` element.
fn is_style_element(tree: &DomTree, node: NodeId) -> bool {
    match tree.get_node(node) {
        Some(NodeData::Element { tag, .. }) => tree.interner.resolve(tag) == "style",
        _ => false,
    }
}

/// If `node` is a `<link rel="stylesheet">` with an `href`, return the resolved
/// stylesheet URL. Relative hrefs are resolved against `base` when present;
/// without a base only absolute hrefs resolve.
fn stylesheet_link_url(tree: &DomTree, node: NodeId, base: Option<&Url>) -> Option<Url> {
    let NodeData::Element { tag, .. } = tree.get_node(node)? else {
        return None;
    };
    if tree.interner.resolve(tag) != "link" {
        return None;
    }
    let rel = tree.node_attribute(node, "rel")?;
    if !rel
        .split_ascii_whitespace()
        .any(|token| token.eq_ignore_ascii_case("stylesheet"))
    {
        return None;
    }
    let href = tree.node_attribute(node, "href")?;
    match base {
        Some(base_url) => net::resolve(base_url, &href).ok(),
        None => Url::parse(&href).ok(),
    }
}

/// Whether a `<script>`'s `type` attribute denotes executable JavaScript. Absent,
/// empty, or a classic/module JS MIME → yes; data/template types (e.g.
/// `application/json`, `application/ld+json`, `text/template`) → no.
fn is_executable_script_type(tree: &DomTree, node: NodeId) -> bool {
    match tree.node_attribute(node, "type") {
        None => true,
        Some(raw) => {
            let kind = raw.trim().to_ascii_lowercase();
            kind.is_empty()
                || kind == "module"
                || kind == "text/javascript"
                || kind == "application/javascript"
                || kind == "text/ecmascript"
                || kind == "application/ecmascript"
        }
    }
}

/// Whether `node` is an inline `<script>` (no `src`) whose text should execute.
fn is_executable_inline_script(tree: &DomTree, node: NodeId) -> bool {
    let Some(NodeData::Element { tag, .. }) = tree.get_node(node) else {
        return false;
    };
    tree.interner.resolve(tag) == "script"
        && tree.node_attribute(node, "src").is_none()
        && is_executable_script_type(tree, node)
}

/// If `node` is an external `<script src="...">` of an executable type, return
/// its resolved URL (relative to `base` when present).
fn external_script_url(tree: &DomTree, node: NodeId, base: Option<&Url>) -> Option<Url> {
    let NodeData::Element { tag, .. } = tree.get_node(node)? else {
        return None;
    };
    if tree.interner.resolve(tag) != "script" || !is_executable_script_type(tree, node) {
        return None;
    }
    let src = tree.node_attribute(node, "src")?;
    match base {
        Some(base_url) => net::resolve(base_url, &src).ok(),
        None => Url::parse(&src).ok(),
    }
}
