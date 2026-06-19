//! Incremental-update correctness tests.
//!
//! The fixture suite only exercises a single initial load. These tests cover
//! the *mutation* path: load a page, change a CSS property after layout is
//! settled, and assert that values depending on the change update. This is the
//! guardrail for the demand-driven (revision-validation) resolver.

mod chromium_compare;

use chromium_compare::common;
use futures::stream;
use lightningcss::properties::{Property, PropertyId};
use lightningcss::stylesheet::ParserOptions;
use lightningcss::traits::IntoOwned;
use rewrite_core::{Database, DomBroadcast, NodeId, Specificity, Subpixel, Subscriber};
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

/// Parse a single CSS declaration into an owned Property.
fn prop(name: &str, value: &str) -> Property<'static> {
    let id = PropertyId::from(name);
    Property::parse_string(id, value, ParserOptions::default())
        .expect("parse property")
        .into_owned()
}

/// Apply a property change to a node the way the styler would (DB write +
/// subscriber broadcast), then return a freshly-read box for `read`.
fn mutate(
    collector: &LayoutCollector,
    db: &Database,
    target: NodeId,
    property: &Property<'static>,
) {
    db.set_property(target, property.clone(), Specificity::INLINE);
    collector
        .layout
        .lock()
        .expect("lock")
        .on_property_change(target, property);
}

#[test]
fn block_sibling_offset_tracks_prev_height() {
    let html = r#"<div style="width:200px">
        <div id="a" style="height:40px"></div>
        <div id="b" style="height:10px"></div>
    </div>"#;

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
    page.load_html(stream::iter(vec![common::prepend_css_reset(html)]));

    let a = find_by_id(&page.tree, "a");
    let b = find_by_id(&page.tree, "b");
    let _keep: &Styler = &page.styler;

    let before = collector.layout.lock().expect("lock").get_node(b);
    assert_eq!(
        before.y,
        Some(Subpixel::from_px(40)),
        "b.y should start at a's height (40px)"
    );

    // Grow a 40 -> 100; b.y must follow.
    mutate(&collector, &page.db, a, &prop("height", "100px"));
    let after = collector.layout.lock().expect("lock").get_node(b);
    assert_eq!(
        after.y,
        Some(Subpixel::from_px(100)),
        "b.y should track a's new height (100px)"
    );

    // Shrink a 100 -> 25; b.y must follow back down.
    mutate(&collector, &page.db, a, &prop("height", "25px"));
    let after2 = collector.layout.lock().expect("lock").get_node(b);
    assert_eq!(
        after2.y,
        Some(Subpixel::from_px(25)),
        "b.y should track a's height shrinking to 25px"
    );
}
