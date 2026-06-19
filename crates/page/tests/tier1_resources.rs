//! Tier 1 (networking + resources) tests.
//!
//! Verifies that `Page::load_url` fetches the document and pulls in external
//! `<link rel="stylesheet">` resources, resolving relative hrefs against the
//! document URL and inserting their rules into the cascade in document order.
//!
//! The discriminating check: an external stylesheet sets `#a { height: 100px }`,
//! which pushes a stacked block sibling `#b` down to y=100. If the external
//! fetch silently failed, `#a` would keep its default height and `#b` would sit
//! at y=0 — so a byte-for-byte match against an inline-`<style>` baseline proves
//! the external resource was fetched, resolved, and cascaded correctly.

mod chromium_compare;

use chromium_compare::common;
use futures::stream;
use rewrite_core::{DomBroadcast, NodeId, Subscriber};
use rewrite_css::Styler;
use rewrite_page::{Browser, Page};
use rewrite_renderer::{ComputedBox, LayoutState};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Harness (mirrors crates/page/tests/restyle.rs)
// ---------------------------------------------------------------------------

struct LayoutCollector {
    layout: Mutex<LayoutState>,
}

impl Subscriber for LayoutCollector {
    fn on_property(&self, node: NodeId, property: &lightningcss::properties::Property<'static>) {
        self.layout
            .lock()
            .expect("lock")
            .on_property_change(node, property);
    }
    fn on_property_removed(
        &self,
        node: NodeId,
        prop_id: &lightningcss::properties::PropertyId<'static>,
    ) {
        self.layout
            .lock()
            .expect("lock")
            .on_property_removed(node, prop_id);
    }
    fn on_dom(&self, update: DomBroadcast) {
        match update {
            DomBroadcast::CreateNode { node, parent } => {
                self.layout
                    .lock()
                    .expect("lock")
                    .on_node_created(node, parent);
            }
            DomBroadcast::RemoveNode { node, parent } => {
                self.layout
                    .lock()
                    .expect("lock")
                    .on_node_removed(node, parent);
            }
            DomBroadcast::MoveNode {
                node,
                old_parent,
                new_parent,
            } => {
                self.layout
                    .lock()
                    .expect("lock")
                    .on_node_moved(node, old_parent, new_parent);
            }
        }
    }
    fn on_finalize(&self) {
        self.layout.lock().expect("lock").finalize();
    }
}

/// Build a headless page, wire a `LayoutCollector`, and return both. The caller
/// drives the load (external via `load_url`, inline via `load_html`).
fn build_page(browser: &Browser) -> (Page<'_>, Arc<LayoutCollector>) {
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
    (page, collector)
}

struct CollectorSubscriber(Arc<LayoutCollector>);
impl Subscriber for CollectorSubscriber {
    fn on_property(&self, node: NodeId, property: &lightningcss::properties::Property<'static>) {
        self.0.on_property(node, property);
    }
    fn on_property_removed(
        &self,
        node: NodeId,
        prop_id: &lightningcss::properties::PropertyId<'static>,
    ) {
        self.0.on_property_removed(node, prop_id);
    }
    fn on_dom(&self, update: DomBroadcast) {
        self.0.on_dom(update);
    }
    fn on_finalize(&self) {
        self.0.on_finalize();
    }
}

fn find_by_id(tree: &rewrite_html::DomTree, id: &str) -> NodeId {
    for (idx, node) in tree.nodes.iter() {
        if let rewrite_html::NodeData::Element { attributes, .. } = node {
            for (key, val) in attributes {
                if tree.interner.resolve(key) == "id" && val.as_ref() == id {
                    return NodeId(idx as u32);
                }
            }
        }
    }
    panic!("node with id={id} not found");
}

fn pull_one(collector: &LayoutCollector, node: NodeId) -> ComputedBox {
    collector.layout.lock().expect("lock").get_node(node)
}

// ===========================================================================
// TEST — external <link rel=stylesheet> matches an inline <style> baseline
// ===========================================================================

#[test]
fn external_link_stylesheet_matches_inline() {
    // The reset is inlined in BOTH pages; only the test rule differs in delivery
    // (external file vs inline <style>), so any layout difference isolates the
    // external-resource path.
    let reset = common::CSS_RESET;
    let test_rule = "#a { height: 100px }";
    let body = r#"<div id="a"></div><div id="b" style="height:20px"></div>"#;

    // Unique temp dir for this test's resource files.
    let dir = std::env::temp_dir().join(format!("valor_tier1_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let css_path = dir.join("ext.css");
    let html_path = dir.join("page.html");
    std::fs::write(&css_path, test_rule).expect("write css");

    // External page: reset inline, test rule via a RELATIVE external link.
    let html_external = format!(
        "<html><head><style>{reset}</style>\
         <link rel=\"stylesheet\" href=\"ext.css\"></head><body>{body}</body></html>"
    );
    std::fs::write(&html_path, &html_external).expect("write html");

    // Baseline: reset + test rule both inline, same source order.
    let html_inline = format!(
        "<html><head><style>{reset}</style><style>{test_rule}</style></head>\
         <body>{body}</body></html>"
    );

    // Load the external page via load_url (fetches + resolves the link).
    let browser_ext = Browser::default();
    let (page_ext, coll_ext) = build_page(&browser_ext);
    let url = common::to_file_url(&html_path).expect("file url");
    page_ext.load_url(&url).expect("load_url");
    let ext_a = pull_one(&coll_ext, find_by_id(&page_ext.tree, "a"));
    let ext_b = pull_one(&coll_ext, find_by_id(&page_ext.tree, "b"));

    // Load the inline baseline via load_html.
    let browser_base = Browser::default();
    let (page_base, coll_base) = build_page(&browser_base);
    page_base.load_html(stream::iter(vec![html_inline]));
    let base_a = pull_one(&coll_base, find_by_id(&page_base.tree, "a"));
    let base_b = pull_one(&coll_base, find_by_id(&page_base.tree, "b"));

    drop(std::fs::remove_dir_all(&dir));

    // External-link cascade must produce the same boxes as the inline baseline.
    assert_eq!(ext_a, base_a, "#a: external {ext_a:?} != inline {base_a:?}");
    assert_eq!(ext_b, base_b, "#b: external {ext_b:?} != inline {base_b:?}");

    // Sanity: the external rule actually took effect (#a height 100 → #b at y=100),
    // so the match above isn't two identically-broken layouts.
    let hundred = rewrite_core::Subpixel::from_px(100);
    assert_eq!(
        ext_a.height,
        Some(hundred),
        "external #a height should be 100px; got {ext_a:?}"
    );
    assert_eq!(
        ext_b.y,
        Some(hundred),
        "external #b should be pushed to y=100; got {ext_b:?}"
    );
}

// ===========================================================================
// TEST — <img width/height> presentational hints size the box
// ===========================================================================

#[test]
fn img_dimension_attrs_size_box() {
    let reset = common::CSS_RESET;
    let body = r#"<img id="x" width="120" height="60">"#;
    let html = format!("<html><head><style>{reset}</style></head><body>{body}</body></html>");

    let browser = Browser::default();
    let (page, coll) = build_page(&browser);
    page.load_html(stream::iter(vec![html]));
    let img = pull_one(&coll, find_by_id(&page.tree, "x"));

    assert_eq!(
        img.width,
        Some(rewrite_core::Subpixel::from_px(120)),
        "img width from attribute; got {img:?}"
    );
    assert_eq!(
        img.height,
        Some(rewrite_core::Subpixel::from_px(60)),
        "img height from attribute; got {img:?}"
    );
}

// ===========================================================================
// TEST — @import pulls in a stylesheet's rules
// ===========================================================================

#[test]
fn at_import_pulls_rules() {
    let reset = common::CSS_RESET;
    let body = r#"<div id="a"></div><div id="b" style="height:20px"></div>"#;

    let dir = std::env::temp_dir().join(format!("valor_tier1_import_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let imported_path = dir.join("imported.css");
    let html_path = dir.join("page.html");
    std::fs::write(&imported_path, "#a { height: 70px }").expect("write imported css");

    // Reset in its own <style>; a second <style> whose first statement is the
    // relative @import (must precede other rules in its own sheet).
    let html = format!(
        "<html><head><style>{reset}</style>\
         <style>@import url(\"imported.css\");</style></head>\
         <body>{body}</body></html>"
    );
    std::fs::write(&html_path, &html).expect("write html");

    let browser = Browser::default();
    let (page, coll) = build_page(&browser);
    let url = common::to_file_url(&html_path).expect("file url");
    page.load_url(&url).expect("load_url");
    let a = pull_one(&coll, find_by_id(&page.tree, "a"));
    let b = pull_one(&coll, find_by_id(&page.tree, "b"));

    drop(std::fs::remove_dir_all(&dir));

    let seventy = rewrite_core::Subpixel::from_px(70);
    assert_eq!(a.height, Some(seventy), "@import rule set #a height to 70");
    assert_eq!(
        b.y,
        Some(seventy),
        "#b pushed to y=70 by imported #a height"
    );
}
