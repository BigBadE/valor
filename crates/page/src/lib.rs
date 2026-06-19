//! Page handler that coordinates HTML parsing and DOM tree management.

use futures::Stream;
use futures::StreamExt;
use futures::stream;
use rewrite_core::{Database, DomBroadcast, NodeId, Parser, Subscriptions};
use rewrite_css::{CssParser, ParsedRule, Styler};
use rewrite_html::{DomTree, DomUpdate, HtmlParser, NodeData};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;
use tokio::runtime::Runtime;
use tokio::task::LocalSet;
use url::Url;

mod browser;
mod net;
mod ua_stylesheet;

pub use browser::Browser;
pub use net::{fetch_text, parse_base_url, resolve};

/// An author CSS source encountered during HTML parsing, in document order.
enum CssSource {
    /// Inline CSS text from a `<style>` element.
    Inline(String),
    /// An external stylesheet referenced by `<link rel="stylesheet">`.
    External(Url),
}

/// Per-navigation page state.
pub struct Page<'br> {
    pub db: Arc<Database>,
    pub tree: Arc<DomTree>,
    pub styler: Arc<Styler>,
    pub subscriptions: Arc<Subscriptions>,
    runtime: &'br Runtime,
}

impl<'br> Page<'br> {
    pub fn new(
        runtime: &'br Runtime,
        tree: Arc<DomTree>,
        db: Arc<Database>,
        styler: Arc<Styler>,
        subscriptions: Arc<Subscriptions>,
    ) -> Self {
        // The Styler writes resolved properties directly into the database
        // (and only broadcasts to layout subscribers when a value actually
        // changes), so the database no longer needs to be a subscriber.
        Self {
            db,
            tree,
            styler,
            subscriptions,
            runtime,
        }
    }

    /// Load HTML from a stream (no base URL: external resources are skipped).
    pub fn load_html(&self, html_stream: impl Stream<Item = String> + Send + 'static) {
        self.run_load(html_stream, None);
    }

    /// Fetch an HTML document from a URL and load it, pulling in any external
    /// `<link rel="stylesheet">` resources (resolved against the document URL).
    ///
    /// # Errors
    /// Returns an error if the document URL is invalid or cannot be fetched.
    pub fn load_url(&self, url: &str) -> anyhow::Result<()> {
        let base = net::parse_base_url(url)?;
        let html = self.runtime.block_on(net::fetch_text(&base))?;
        let html_stream = stream::once(async move { html });
        self.run_load(html_stream, Some(base));
        Ok(())
    }

    /// Core load pipeline: parse HTML, gather author CSS (inline `<style>` and,
    /// when `base` is set, external `<link>` stylesheets) in document order,
    /// then cascade and flush.
    fn run_load(
        &self,
        html_stream: impl Stream<Item = String> + Send + 'static,
        base: Option<Url>,
    ) {
        let tree = self.tree.clone();
        let interner = self.tree.interner.clone();
        let css_interner = self.tree.interner.clone();
        let styler = self.styler.clone();
        let subs = self.subscriptions.clone();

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
                        move |rule: ParsedRule| ua_styler.add_rule(rule),
                        ua_interner,
                    );
                    ua_parser.push_chunk(ua_stylesheet::UA_CSS).await;
                    ua_parser.finish().await;

                    let t1 = Instant::now();

                    // Collect author CSS sources (inline + external) in the
                    // order they are encountered, preserving cascade order.
                    let css_sources: Arc<Mutex<Vec<CssSource>>> =
                        Arc::new(Mutex::new(Vec::new()));

                    let css_sources_cb = css_sources.clone();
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

                                    // Buffer CSS text from <style> elements.
                                    if is_style_element(&tree, parent) {
                                        if let Some(css_text) = tree.text_content(child) {
                                            css_sources_cb
                                                .lock()
                                                .unwrap()
                                                .push(CssSource::Inline(css_text.to_owned()));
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

                    if !texts.is_empty() {
                        let styler_css = self.styler.clone();
                        let mut css_parser = CssParser::new(
                            move |rule: ParsedRule| styler_css.add_rule(rule),
                            css_interner,
                        );

                        for text in texts {
                            css_parser.push_chunk(&text).await;
                        }

                        css_parser.finish().await;
                    }

                    let t3 = Instant::now();

                    // Flush low-confidence rules now that all stylesheets are loaded.
                    self.styler.flush();

                    let t4 = Instant::now();

                    // Timing output for debugging (only if slow)
                    let total = t4 - t0;
                    if total.as_secs() >= 1 {
                        report_timing(t0, t1, t2, t3, t4);
                    }
                })
                .await;
        });
    }

    /// Load and parse a CSS stylesheet from a stream.
    pub fn load_stylesheet(&self, css_stream: impl Stream<Item = String> + Send + 'static) {
        let interner = self.tree.interner.clone();
        let styler = self.styler.clone();
        let styler_flush = self.styler.clone();

        // Tokio handles the async stream, rayon handles the parsing
        self.runtime.spawn(async move {
            let mut parser =
                CssParser::new(move |rule: ParsedRule| styler.add_rule(rule), interner);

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
            CssSource::Inline(text) => Some(text),
            CssSource::External(url) => net::fetch_text(&url).await.ok(),
        }
    });
    futures::future::join_all(futures)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// Print the internal load timing breakdown.
fn report_timing(t0: Instant, t1: Instant, t2: Instant, t3: Instant, t4: Instant) {
    eprintln!("      [load internal breakdown]");
    eprintln!("        UA stylesheet parse:  {:>8.2?}", t1 - t0);
    eprintln!("        HTML parse + styling: {:>8.2?}", t2 - t1);
    eprintln!("        author CSS parse:     {:>8.2?}", t3 - t2);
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
