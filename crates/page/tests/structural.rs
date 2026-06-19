//! Incremental structural-mutation (node removal) correctness tests.
//!
//! The structural-axis counterpart to `incremental.rs` (which mutates CSS
//! properties): load a page, *remove* a DOM node after layout is settled, and
//! assert that the surviving siblings reflow as if the node had never existed.
//! This is the guardrail for the tombstone-based removal path.

mod chromium_compare;

use chromium_compare::common;
use futures::stream;
use lightningcss::properties::Property;
use rewrite_core::{DomBroadcast, NodeId, Subpixel, Subscriber};
use rewrite_css::Styler;
use rewrite_page::Browser;
use rewrite_renderer::LayoutState;
use std::sync::{Arc, Mutex};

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

/// Find a node by its `id` attribute.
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

/// Build a page, register a fresh `LayoutCollector`, and load `html`.
/// Returns the page (kept alive for tree access) and the collector.
fn build_page<'b>(
    browser: &'b Browser,
    html: &str,
) -> (rewrite_page::Page<'b>, Arc<LayoutCollector>) {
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
    page.load_html(stream::iter(vec![common::prepend_css_reset(html)]));
    (page, collector)
}

/// Removing a middle block sibling reflows the following siblings up by exactly
/// the removed node's height, and the removed node vanishes from its parent's
/// child iteration. The result must match a fresh load whose HTML omits it.
#[test]
fn remove_node_reflows_siblings() {
    // Three stacked block siblings: #a (30) #b (40) #c (50). In block flow
    // #c.y == 30 + 40 == 70.
    let html = r#"<div id="root" style="width:200px">
        <div id="a" style="height:30px"></div>
        <div id="b" style="height:40px"></div>
        <div id="c" style="height:50px"></div>
    </div>"#;

    let browser = Browser::default();
    let (page, collector) = build_page(&browser, html);

    let root = find_by_id(&page.tree, "root");
    let a = find_by_id(&page.tree, "a");
    let b = find_by_id(&page.tree, "b");
    let c = find_by_id(&page.tree, "c");
    let _keep: &Styler = &page.styler;

    // Baseline (pre-removal): #a at 0, #b at 30, #c at 70.
    let a_before = collector.layout.lock().expect("lock").get_node(a);
    let c_before = collector.layout.lock().expect("lock").get_node(c);
    assert_eq!(
        a_before.y,
        Some(Subpixel::from_px(0)),
        "a starts at the top"
    );
    assert_eq!(
        c_before.y,
        Some(Subpixel::from_px(70)),
        "c.y starts at a.height + b.height (30 + 40 = 70)"
    );

    // #b is one of root's children before removal.
    assert!(
        page.tree.children(root).any(|n| n == b),
        "b should be in root's children before removal"
    );

    // Remove #b: tombstone in the DOM + notify the layout subscriber.
    page.tree.remove_node(b);
    browser.subscriptions().notify_remove_node(b, root);

    // Re-pull. With #b gone, #c sits directly below #a (only 30px above it).
    let a_after = collector.layout.lock().expect("lock").get_node(a);
    let c_after = collector.layout.lock().expect("lock").get_node(c);
    assert_eq!(
        a_after.y,
        Some(Subpixel::from_px(0)),
        "a is unaffected by the removal"
    );
    assert_eq!(
        c_after.y,
        Some(Subpixel::from_px(30)),
        "c.y should reflow up to a.height (30) once b is removed"
    );

    // #b no longer appears in root's child iteration anywhere (layout + match).
    assert!(
        !page.tree.children(root).any(|n| n == b),
        "b must be filtered from root's children after removal"
    );
    assert!(page.tree.is_removed(b), "b is tombstoned");

    // ---- Compare against a fresh load whose HTML simply omits #b. ----
    let baseline_html = r#"<div id="root" style="width:200px">
        <div id="a" style="height:30px"></div>
        <div id="c" style="height:50px"></div>
    </div>"#;
    let browser2 = Browser::default();
    let (page2, collector2) = build_page(&browser2, baseline_html);
    let a2 = find_by_id(&page2.tree, "a");
    let c2 = find_by_id(&page2.tree, "c");
    let _keep2: &Styler = &page2.styler;

    let a_base = collector2.layout.lock().expect("lock").get_node(a2);
    let c_base = collector2.layout.lock().expect("lock").get_node(c2);

    assert_eq!(
        a_after, a_base,
        "a's box after removal must match the fresh-load baseline"
    );
    assert_eq!(
        c_after, c_base,
        "c's box after removal must match the fresh-load baseline"
    );
}
