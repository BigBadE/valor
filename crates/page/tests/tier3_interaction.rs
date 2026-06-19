//! Tier 3 (events + interaction) tests — the JS-independent slice.
//!
//! Covers the two foundations: dynamic pseudo-class state (`:hover`) driving an
//! incremental re-cascade + reflow via `Styler::set_hover`, and geometric
//! hit-testing via `LayoutState::hit_test`. Together these are the input layer's
//! primitives: point → node, and state-change → restyle.

mod chromium_compare;

use chromium_compare::common;
use futures::stream;
use rewrite_core::{DomBroadcast, NodeId, Subpixel, Subscriber};
use rewrite_renderer::{ComputedBox, LayoutState};
use std::sync::{Arc, Mutex};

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

fn pull(collector: &LayoutCollector, node: NodeId) -> ComputedBox {
    collector.layout.lock().expect("lock").get_node(node)
}

fn px(value: i32) -> Subpixel {
    Subpixel::from_px(value)
}

/// `:hover` toggling re-cascades and reflows; un-hover reverts.
#[test]
fn hover_state_reflows() {
    // #a is 20px tall normally, 100px while hovered (id+pseudo beats plain id).
    let css = "html,body{margin:0;padding:0} #a{height:20px} #a:hover{height:100px}";
    let html = format!(
        "<html><head><style>{css}</style></head><body>\
         <div id=\"a\"></div><div id=\"b\" style=\"height:20px\"></div></body></html>"
    );

    let browser = rewrite_page::Browser::default();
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
    page.load_html(stream::iter(vec![html]));

    let a = find_by_id(&page.tree, "a");
    let b = find_by_id(&page.tree, "b");

    // Baseline: not hovered.
    assert_eq!(
        pull(&collector, a).height,
        Some(px(20)),
        "baseline #a height"
    );
    assert_eq!(pull(&collector, b).y, Some(px(20)), "baseline #b.y");

    // Hover #a → :hover rule wins, #a grows to 100, #b pushed to y=100.
    page.styler.set_hover(a, true);
    assert_eq!(
        pull(&collector, a).height,
        Some(px(100)),
        "hovered #a height"
    );
    assert_eq!(pull(&collector, b).y, Some(px(100)), "hovered #b.y");

    // Un-hover → revert to baseline.
    page.styler.set_hover(a, false);
    assert_eq!(
        pull(&collector, a).height,
        Some(px(20)),
        "unhovered #a height"
    );
    assert_eq!(pull(&collector, b).y, Some(px(20)), "unhovered #b.y");
}

/// `hit_test` maps viewport points to the containing node.
#[test]
fn hit_test_points() {
    let css = "html,body{margin:0;padding:0} #a{height:30px} #b{height:30px}";
    let html = format!(
        "<html><head><style>{css}</style></head><body>\
         <div id=\"a\"></div><div id=\"b\"></div></body></html>"
    );

    let browser = rewrite_page::Browser::default();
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
    page.load_html(stream::iter(vec![html]));

    let a = find_by_id(&page.tree, "a");
    let b = find_by_id(&page.tree, "b");

    let layout = collector.layout.lock().expect("lock");
    // #a spans y 0..30, #b spans y 30..60 (both full width).
    assert_eq!(layout.hit_test(10.0, 10.0), Some(a), "point in #a");
    assert_eq!(layout.hit_test(10.0, 45.0), Some(b), "point in #b");
}
