//! Tier 2 end-to-end: JavaScript mutates the DOM and the change flows into the
//! engine's incremental relayout.
//!
//! Loads a page, attaches the V8 engine to its tree + styler, runs a script, and
//! asserts the computed layout reflects the script's mutation — proving the
//! `document` / `element.style` / `classList` bindings drive real relayout.

use futures::stream;
use rewrite_core::{DomBroadcast, NodeId, Subscriber, Subpixel};
use rewrite_js::JsEngine;
use rewrite_page::Browser;
use rewrite_renderer::{ComputedBox, LayoutState};
use std::sync::{Arc, Mutex};

const VW: u32 = 800;
const VH: u32 = 600;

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
                self.layout.lock().expect("lock").on_node_created(node, parent);
            }
            DomBroadcast::RemoveNode { node, parent } => {
                self.layout.lock().expect("lock").on_node_removed(node, parent);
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

fn px(value: i32) -> Subpixel {
    Subpixel::from_px(value)
}

/// `element.style.height = '100px'` reflows a stacked sibling.
#[test]
fn js_style_mutation_reflows_sibling() {
    // #a starts at height 20 (inline); #b is a stacked block, so #b.y == #a.height.
    let html = "<html><head><style>html,body{margin:0;padding:0}</style></head><body>\
        <div id=\"a\" style=\"height:20px\"></div>\
        <div id=\"b\" style=\"height:20px\"></div>\
        </body></html>";

    let browser = Browser::default();
    let page = browser.new_page_headless();
    let collector = Arc::new(LayoutCollector {
        layout: Mutex::new(LayoutState::new(page.styler.clone(), page.db.clone(), VW, VH)),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));
    page.load_html(stream::iter(vec![html.to_owned()]));

    let a = find_by_id(&page.tree, "a");
    let b = find_by_id(&page.tree, "b");

    let b_before = collector.layout.lock().expect("lock").get_node(b);
    assert_eq!(b_before.y, Some(px(20)), "baseline: #b.y == #a height (20)");

    // Run JS that grows #a to 100px via the inline-style binding.
    let mut engine = JsEngine::new().expect("engine");
    engine
        .attach_dom(page.tree.clone(), page.styler.clone())
        .expect("attach_dom");
    engine
        .eval("document.getElementById('a').style.height = '100px';")
        .expect("eval");

    let a_after = collector.layout.lock().expect("lock").get_node(a);
    let b_after = collector.layout.lock().expect("lock").get_node(b);
    assert_eq!(a_after.height, Some(px(100)), "#a grew to 100 via JS");
    assert_eq!(
        b_after.y,
        Some(px(100)),
        "#b reflowed down to y=100 after JS mutation; got {b_after:?}"
    );
}

/// `classList.add(...)` applies a stylesheet rule and reflows.
#[test]
fn js_classlist_add_applies_rule() {
    let html = "<html><head><style>html,body{margin:0;padding:0}.tall{height:80px}</style></head><body>\
        <div id=\"a\"></div>\
        <div id=\"b\" style=\"height:10px\"></div>\
        </body></html>";

    let browser = Browser::default();
    let page = browser.new_page_headless();
    let collector = Arc::new(LayoutCollector {
        layout: Mutex::new(LayoutState::new(page.styler.clone(), page.db.clone(), VW, VH)),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));
    page.load_html(stream::iter(vec![html.to_owned()]));

    let b = find_by_id(&page.tree, "b");

    let mut engine = JsEngine::new().expect("engine");
    engine
        .attach_dom(page.tree.clone(), page.styler.clone())
        .expect("attach_dom");

    // querySelector + classList.add should pull in `.tall { height: 80px }`.
    let tag = engine
        .eval("var el = document.querySelector('#a'); el.classList.add('tall'); el.tagName")
        .expect("eval");
    assert_eq!(tag, "DIV", "querySelector returned the element wrapper");

    let b_after = collector.layout.lock().expect("lock").get_node(b);
    assert_eq!(
        b_after.y,
        Some(px(80)),
        "#b reflowed to y=80 after classList.add('tall'); got {b_after:?}"
    );
}
