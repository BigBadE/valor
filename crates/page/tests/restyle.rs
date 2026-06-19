//! Incremental *re-styling* correctness tests for class-attribute changes.
//!
//! These cover the framework "toggle a className" feature: mutating a node's
//! `class` attribute post-load and re-matching/re-cascading its subtree. The
//! APIs under test:
//!   * `DomTree::set_class(node, class_list)` — overrides the `class` attribute
//!     (full replacement; `""` clears it).
//!   * `Styler::restyle_subtree(node)` — re-matches + re-cascades the subtree,
//!     emitting `on_property` for values that moved and `on_property_removed`
//!     for properties no longer set by any matching rule.
//!
//! The notifications flow through `Subscriber::on_property` AND
//! `Subscriber::on_property_removed` into the `LayoutState`, which lazily
//! invalidates the affected formulas (the next read recomputes). Unlike the
//! eager-push tests, this uses the lazy invalidate path — no push tracking.
//!
//! Each assertion is anchored to a FRESH-LOAD BASELINE: a second page loaded
//! with the final classes baked into the HTML. The toggled page's full layout
//! must be byte-for-byte identical to the baked-in baseline. That equality is
//! the strongest correctness check (independent of the exact pixel numbers).

mod chromium_compare;

use chromium_compare::common;
use futures::stream;
use rewrite_core::{DomBroadcast, NodeId, Subscriber};
use rewrite_css::Styler;
use rewrite_page::{Browser, Page};
use rewrite_renderer::{ComputedBox, LayoutState};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Harness (mirrors crates/page/tests/incremental_push.rs)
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

/// Build a headless page on `browser`, wire up a `LayoutCollector`, and load
/// `html` (with the shared CSS reset prepended). `browser` is owned by the
/// caller because [`Page`] borrows it. No push tracking — restyle uses the lazy
/// invalidate path.
fn build_page<'br>(browser: &'br Browser, html: &str) -> (Page<'br>, Arc<LayoutCollector>) {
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
    // Keep the styler alive for the lifetime of the test (mirrors existing tests).
    let _keep: &Styler = &page.styler;
    page.load_html(stream::iter(vec![common::prepend_css_reset(html)]));
    (page, collector)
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

/// All node ids in the tree, in index order.
fn all_nodes(page: &Page) -> Vec<NodeId> {
    (0..page.tree.nodes.count() as u32).map(NodeId).collect()
}

/// Pull every node's box into a parallel vector indexed by tree position.
fn pull_all(collector: &LayoutCollector, nodes: &[NodeId]) -> Vec<ComputedBox> {
    let layout = collector.layout.lock().expect("lock");
    nodes.iter().map(|&n| layout.get_node(n)).collect()
}

/// Pull a single node's box.
fn pull_one(collector: &LayoutCollector, node: NodeId) -> ComputedBox {
    collector.layout.lock().expect("lock").get_node(node)
}

/// Assert two full-page box vectors are identical, with a per-node diff on
/// failure.
fn assert_boxes_eq(label: &str, a: &[ComputedBox], b: &[ComputedBox]) {
    assert_eq!(
        a.len(),
        b.len(),
        "{label}: node counts differ ({} vs {})",
        a.len(),
        b.len()
    );
    for (i, (x, y)) in a.iter().zip(b.iter()).enumerate() {
        assert_eq!(x, y, "{label}: node index {i} differs: {x:?} != {y:?}");
    }
}

// ===========================================================================
// TEST 1 — class_toggle_reflows_sibling
// ===========================================================================
//
// `.tall { height: 100px }`. Two stacked block siblings #a/#b each with inline
// height:20px. In block flow #b.y == #a's height. Toggling `class="tall"` onto
// #a should raise its height to 100 and push #b down by 80. Toggling it back off
// reverts. Each state is checked against a fresh-load baseline with the class
// baked into the HTML.

#[test]
fn class_toggle_reflows_sibling() {
    // `.base` gives #a a 20px height; `.tall` (declared after, same class
    // specificity) overrides to 100px when present. Using class rules rather than
    // an inline `style="height"` is deliberate: an inline style has higher
    // specificity than any class rule, so it would always shadow `.tall` and the
    // toggle would be a no-op (the engine's correct cascade behavior). #b keeps
    // an inline height since nothing competes for it.
    let css = ".base { height: 20px } .tall { height: 100px }";
    let body = r#"<div id="a" class="base"></div><div id="b" style="height:20px"></div>"#;
    let html_plain = format!("<html><head><style>{css}</style></head><body>{body}</body></html>");
    // Baked-in baselines: #a with and without class="tall".
    let body_tall = r#"<div id="a" class="base tall"></div><div id="b" style="height:20px"></div>"#;
    let html_tall =
        format!("<html><head><style>{css}</style></head><body>{body_tall}</body></html>");

    let browser = Browser::default();
    let browser_base_off = Browser::default();
    let browser_base_on = Browser::default();
    let (page, coll) = build_page(&browser, &html_plain);
    let (page_off, coll_off) = build_page(&browser_base_off, &html_plain);
    let (page_on, coll_on) = build_page(&browser_base_on, &html_tall);

    let nodes = all_nodes(&page);
    let a = find_by_id(&page.tree, "a");
    let b = find_by_id(&page.tree, "b");

    // Baseline (no class): #b.y reflects #a.height == 20.
    let a0 = pull_one(&coll, a);
    let b0 = pull_one(&coll, b);
    eprintln!("TEST1 initial: a={a0:?} b={b0:?}");
    assert_eq!(a0.height, b0.y, "block flow: #b.y == #a.height (initial)");
    let baseline_off = pull_all(&coll_off, &all_nodes(&page_off));
    assert_boxes_eq(
        "TEST1 initial == baked-off",
        &pull_all(&coll, &nodes),
        &baseline_off,
    );

    // Toggle `tall` ON (keep `base`).
    page.tree.set_class(a, "base tall");
    page.styler.restyle_subtree(a);

    let a1 = pull_one(&coll, a);
    let b1 = pull_one(&coll, b);
    eprintln!("TEST1 after on: a={a1:?} b={b1:?}");
    assert_eq!(a1.height, b1.y, "block flow: #b.y == #a.height (class on)");
    // #a.height grew by 80 (20 -> 100); #b.y shifted down by the same 80.
    assert_eq!(
        a1.height.unwrap() - a0.height.unwrap(),
        b1.y.unwrap() - b0.y.unwrap(),
        "#a height delta should equal #b.y delta"
    );
    assert_eq!(
        a1.height.unwrap() - a0.height.unwrap(),
        rewrite_core::Subpixel::from_px(80),
        ".tall raises height from 20 to 100 (delta 80)"
    );
    let baseline_on = pull_all(&coll_on, &all_nodes(&page_on));
    assert_boxes_eq(
        "TEST1 toggled-on == baked-on",
        &pull_all(&coll, &nodes),
        &baseline_on,
    );

    // Toggle `tall` OFF again (keep `base`).
    page.tree.set_class(a, "base");
    page.styler.restyle_subtree(a);

    let a2 = pull_one(&coll, a);
    let b2 = pull_one(&coll, b);
    eprintln!("TEST1 after off: a={a2:?} b={b2:?}");
    assert_eq!(a2.height, a0.height, "#a height reverts to 20");
    assert_eq!(b2.y, b0.y, "#b.y reverts to original");
    assert_boxes_eq(
        "TEST1 toggled-off == baked-off",
        &pull_all(&coll, &nodes),
        &baseline_off,
    );
}

// ===========================================================================
// TEST 2 — class_removal_reverts_property
// ===========================================================================
//
// `.wide { width: 200px }`. #box has no inline width (auto -> fills parent).
// Toggling `class="wide"` sets width to 200; toggling it back must revert the
// width to the original auto value. This exercises the property-REMOVAL path:
// with no matching width rule, the property is removed from the DB and width
// recomputes to auto. Both states are checked against baked-in baselines.

#[test]
fn class_removal_reverts_property() {
    let css = ".wide { width: 200px }";
    let body = r#"<div id="box"></div>"#;
    let html_plain = format!("<html><head><style>{css}</style></head><body>{body}</body></html>");
    let body_wide = r#"<div id="box" class="wide"></div>"#;
    let html_wide =
        format!("<html><head><style>{css}</style></head><body>{body_wide}</body></html>");

    let browser = Browser::default();
    let browser_base_off = Browser::default();
    let browser_base_on = Browser::default();
    let (page, coll) = build_page(&browser, &html_plain);
    let (page_off, coll_off) = build_page(&browser_base_off, &html_plain);
    let (page_on, coll_on) = build_page(&browser_base_on, &html_wide);

    let nodes = all_nodes(&page);
    let boxid = find_by_id(&page.tree, "box");

    // Baseline auto width.
    let auto0 = pull_one(&coll, boxid);
    eprintln!("TEST2 initial (auto): box={auto0:?}");
    let baseline_off = pull_all(&coll_off, &all_nodes(&page_off));
    assert_boxes_eq(
        "TEST2 initial == baked-off",
        &pull_all(&coll, &nodes),
        &baseline_off,
    );

    // Toggle class="wide" ON -> width 200.
    page.tree.set_class(boxid, "wide");
    page.styler.restyle_subtree(boxid);

    let wide = pull_one(&coll, boxid);
    eprintln!("TEST2 after on (wide): box={wide:?}");
    assert_eq!(
        wide.width,
        Some(rewrite_core::Subpixel::from_px(200)),
        ".wide sets width to 200px"
    );
    let baseline_on = pull_all(&coll_on, &all_nodes(&page_on));
    assert_boxes_eq(
        "TEST2 toggled-on == baked-on",
        &pull_all(&coll, &nodes),
        &baseline_on,
    );

    // Toggle class OFF -> width reverts to original auto value (REMOVAL path).
    page.tree.set_class(boxid, "");
    page.styler.restyle_subtree(boxid);

    let reverted = pull_one(&coll, boxid);
    eprintln!("TEST2 after off (reverted): box={reverted:?}");
    assert_eq!(
        reverted.width, auto0.width,
        "width reverts to the original auto value after class removal"
    );
    assert_boxes_eq(
        "TEST2 toggled-off == baked-off",
        &pull_all(&coll, &nodes),
        &baseline_off,
    );
}

// ===========================================================================
// TEST 3 — descendant_combinator
// ===========================================================================
//
// `.on .child { height: 50px }`. #p > #c (inline height:10px). The descendant
// selector only matches once #p has class `on`. Restyling #p's subtree must
// re-match #c (descendant of the now-`on` ancestor) and raise its height to 50.
// Reverting drops the match and #c returns to 10. Baked-in baselines confirm.

#[test]
fn descendant_combinator() {
    // `.child` gives #c a 10px base height; `.on .child` (higher specificity:
    // two classes) overrides to 50px, but only matches once an ancestor has
    // class `on`. Base height comes from a class, not inline `style="height"`,
    // because an inline style outranks any selector and would shadow the
    // descendant rule (the engine's correct cascade).
    let css = ".child { height: 10px } .on .child { height: 50px }";
    let body = r#"<div id="p"><div id="c" class="child"></div></div>"#;
    let html_plain = format!("<html><head><style>{css}</style></head><body>{body}</body></html>");
    let body_on = r#"<div id="p" class="on"><div id="c" class="child"></div></div>"#;
    let html_on = format!("<html><head><style>{css}</style></head><body>{body_on}</body></html>");

    let browser = Browser::default();
    let browser_base_off = Browser::default();
    let browser_base_on = Browser::default();
    let (page, coll) = build_page(&browser, &html_plain);
    let (page_off, coll_off) = build_page(&browser_base_off, &html_plain);
    let (page_on, coll_on) = build_page(&browser_base_on, &html_on);

    let nodes = all_nodes(&page);
    let p = find_by_id(&page.tree, "p");
    let c = find_by_id(&page.tree, "c");

    // Baseline: descendant rule not matching, #c.height == 10.
    let c0 = pull_one(&coll, c);
    eprintln!("TEST3 initial: c={c0:?}");
    assert_eq!(
        c0.height,
        Some(rewrite_core::Subpixel::from_px(10)),
        "#c starts at inline height 10"
    );
    let baseline_off = pull_all(&coll_off, &all_nodes(&page_off));
    assert_boxes_eq(
        "TEST3 initial == baked-off",
        &pull_all(&coll, &nodes),
        &baseline_off,
    );

    // Add class `on` to #p -> descendant selector now matches #c.
    page.tree.set_class(p, "on");
    page.styler.restyle_subtree(p);

    let c1 = pull_one(&coll, c);
    eprintln!("TEST3 after on: c={c1:?}");
    assert_eq!(
        c1.height,
        Some(rewrite_core::Subpixel::from_px(50)),
        ".on .child raises #c height to 50"
    );
    let baseline_on = pull_all(&coll_on, &all_nodes(&page_on));
    assert_boxes_eq(
        "TEST3 toggled-on == baked-on",
        &pull_all(&coll, &nodes),
        &baseline_on,
    );

    // Remove class `on` -> descendant rule stops matching, #c reverts to 10.
    page.tree.set_class(p, "");
    page.styler.restyle_subtree(p);

    let c2 = pull_one(&coll, c);
    eprintln!("TEST3 after off: c={c2:?}");
    assert_eq!(c2.height, c0.height, "#c.height reverts to 10");
    assert_boxes_eq(
        "TEST3 toggled-off == baked-off",
        &pull_all(&coll, &nodes),
        &baseline_off,
    );
}
