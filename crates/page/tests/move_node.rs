//! Incremental structural-mutation (node MOVE / reparent) correctness tests.
//!
//! The third structural-axis primitive after INSERT (`incremental.rs` create)
//! and REMOVE (`structural.rs`): load a page, *move* a DOM node from one parent
//! into another after layout is settled, and assert that BOTH parents reflow —
//! the old parent shrinks (lost a child) and the new parent grows (gained one),
//! and the moved node lays out inside its new containing block. This is the
//! guardrail for the reparent-overlay move path.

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

/// Moving `#x` out of `#p1` and into `#p2` reflows BOTH parents: `#p1` shrinks
/// (it no longer contains `#x`) and `#p2` grows (it now flows `#y` then `#x`).
/// `#x` lays out inside `#p2`'s flow (its Y sits below `#y`). The post-move
/// boxes must match a fresh load whose HTML has `#x` already inside `#p2`.
#[test]
fn move_node_reflows_both_parents() {
    // #p1 contains #x (height 30); #p2 contains #y (height 40). Body block flow
    // stacks #p1 then #p2. Initially #p1 is 30 tall, #p2 is 40 tall, and #p2.y
    // == #p1.height == 30.
    let html = r#"<div id="p1" style="width:200px">
        <div id="x" style="height:30px"></div>
    </div>
    <div id="p2" style="width:200px">
        <div id="y" style="height:40px"></div>
    </div>"#;

    let browser = Browser::default();
    let (page, collector) = build_page(&browser, html);

    let p1 = find_by_id(&page.tree, "p1");
    let p2 = find_by_id(&page.tree, "p2");
    let x = find_by_id(&page.tree, "x");
    let y = find_by_id(&page.tree, "y");
    let _keep: &Styler = &page.styler;

    // Baseline (pre-move): #x sits at the top of #p1 (y == 0); #y at top of #p2.
    let x_before = collector.layout.lock().expect("lock").get_node(x);
    let p1_before = collector.layout.lock().expect("lock").get_node(p1);
    let p2_before = collector.layout.lock().expect("lock").get_node(p2);
    assert_eq!(
        x_before.y,
        Some(Subpixel::from_px(0)),
        "x starts at the top of p1"
    );
    assert_eq!(
        p1_before.height,
        Some(Subpixel::from_px(30)),
        "p1 starts as tall as its single child x (30)"
    );
    assert_eq!(
        p2_before.height,
        Some(Subpixel::from_px(40)),
        "p2 starts as tall as its single child y (40)"
    );

    // #x is in p1's children, not p2's, before the move.
    assert!(
        page.tree.children(p1).any(|n| n == x),
        "x should be in p1's children before the move"
    );
    assert!(
        !page.tree.children(p2).any(|n| n == x),
        "x should NOT be in p2's children before the move"
    );

    // Move #x out of #p1 into #p2: reparent overlay in the DOM + notify layout.
    page.tree.move_node(x, p2);
    browser.subscriptions().notify_move_node(x, p1, p2);

    // Re-pull. #x now lives inside #p2 after #y: its Y reflects #p2's flow, so
    // it sits below #y (40) within #p2's content box.
    let x_after = collector.layout.lock().expect("lock").get_node(x);
    let p1_after = collector.layout.lock().expect("lock").get_node(p1);
    let p2_after = collector.layout.lock().expect("lock").get_node(p2);

    assert_eq!(
        x_after.y,
        Some(Subpixel::from_px(40)),
        "x.y should reflow to sit below y (40) inside p2"
    );
    assert_eq!(
        p1_after.height,
        Some(Subpixel::from_px(0)),
        "p1 shrinks to 0 once x leaves (no children)"
    );
    assert_eq!(
        p2_after.height,
        Some(Subpixel::from_px(70)),
        "p2 grows to y.height + x.height (40 + 30 = 70)"
    );

    // The child lists now reflect the move everywhere (layout + matching).
    assert!(
        !page.tree.children(p1).any(|n| n == x),
        "x must be filtered from p1's children after the move"
    );
    assert!(
        page.tree.children(p2).any(|n| n == x),
        "x must appear in p2's children after the move"
    );
    assert_eq!(
        page.tree.parent(x),
        Some(p2),
        "x's effective parent is now p2"
    );

    // ---- Compare against a fresh load with #x already inside #p2. ----
    let baseline_html = r#"<div id="p1" style="width:200px">
    </div>
    <div id="p2" style="width:200px">
        <div id="y" style="height:40px"></div>
        <div id="x" style="height:30px"></div>
    </div>"#;
    let browser2 = Browser::default();
    let (page2, collector2) = build_page(&browser2, baseline_html);
    let p1b = find_by_id(&page2.tree, "p1");
    let p2b = find_by_id(&page2.tree, "p2");
    let xb = find_by_id(&page2.tree, "x");
    let _keep2: &Styler = &page2.styler;

    let x_base = collector2.layout.lock().expect("lock").get_node(xb);
    let p1_base = collector2.layout.lock().expect("lock").get_node(p1b);
    let p2_base = collector2.layout.lock().expect("lock").get_node(p2b);

    let _ = y; // y's box is incidental to the assertions above.

    assert_eq!(
        x_after, x_base,
        "x's box after the move must match the fresh-load baseline"
    );
    assert_eq!(
        p1_after, p1_base,
        "p1's box after the move must match the fresh-load baseline"
    );
    assert_eq!(
        p2_after, p2_base,
        "p2's box after the move must match the fresh-load baseline"
    );
}
