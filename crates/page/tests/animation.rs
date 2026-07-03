//! CSS transitions + animations integration tests.
//!
//! Drives the full pipeline: parse (`transition-*`, `animation-*`,
//! `@keyframes`) → cascade → animator registration → clock ticks via
//! `LayoutState::advance_clock` → interpolated values in the database override
//! overlay → layout reads.
//!
//! Determinism contract: with the clock never advanced, a loaded page shows
//! its t = 0 state (transitions untriggered, animations at progress 0 when
//! they fill/are paused), which is what the fixture harness snapshots.

mod chromium_compare;

use chromium_compare::common;
use futures::stream;
use rewrite_core::{DomBroadcast, NodeId, Subscriber};
use rewrite_page::{Browser, Page};
use rewrite_renderer::LayoutState;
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
    page.load_html(stream::iter(vec![common::prepend_css_reset(html)]));
    (page, collector)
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

fn width_of(collector: &LayoutCollector, node: NodeId) -> f32 {
    collector
        .layout
        .lock()
        .expect("lock")
        .get_node(node)
        .width
        .expect("width resolved")
        .to_f32()
}

fn tick(collector: &LayoutCollector, now_ms: f64) -> bool {
    collector.layout.lock().expect("lock").advance_clock(now_ms)
}

fn assert_close(actual: f32, expected: f32, label: &str) {
    assert!(
        (actual - expected).abs() < 0.1,
        "{label}: expected ~{expected}, got {actual}"
    );
}

// ===========================================================================
// Transitions
// ===========================================================================

#[test]
fn transition_interpolates_width_over_time() {
    let html = r#"<html><head><style>
        div { transition: width 1000ms linear; height: 10px; }
        .narrow { width: 100px }
        .wide { width: 300px }
    </style></head><body><div id="a" class="narrow"></div></body></html>"#;
    let browser = Browser::default();
    let (page, coll) = build_page(&browser, html);
    let a = find_by_id(&page.tree, "a");

    // Static load: the transition config alone must not perturb layout.
    assert_close(width_of(&coll, a), 100.0, "initial width");

    // Trigger: class change retargets width 100 → 300 with a covering
    // `transition: width 1000ms linear` (clock is at 0).
    page.tree.set_class(a, "wide");
    page.styler.restyle_subtree(a);

    // Value is pinned at the start until the clock moves.
    assert_close(width_of(&coll, a), 100.0, "t=0 (pinned at from)");

    assert!(tick(&coll, 250.0), "still active at t=250");
    assert_close(width_of(&coll, a), 150.0, "t=250 linear");

    assert!(tick(&coll, 500.0), "still active at t=500");
    assert_close(width_of(&coll, a), 200.0, "t=500 linear");

    // Past the end: override removed, cascade target shows, inactive.
    assert!(!tick(&coll, 1500.0), "finished by t=1500");
    assert_close(width_of(&coll, a), 300.0, "t=1500 target");
}

#[test]
fn transition_easing_and_opacity() {
    use lightningcss::properties::{Property, PropertyId};
    let html = r#"<html><head><style>
        #a { width: 50px; height: 10px; opacity: 0; transition: opacity 1000ms ease-in-out; }
        .on { opacity: 1 !important }
    </style></head><body><div id="a"></div></body></html>"#;
    let browser = Browser::default();
    let (page, coll) = build_page(&browser, html);
    let a = find_by_id(&page.tree, "a");

    page.tree.set_class(a, "on");
    page.styler.restyle_subtree(a);
    tick(&coll, 500.0);

    // ease-in-out(0.5) = 0.5 by symmetry.
    match page.db.get_property(a, &PropertyId::Opacity) {
        Some(Property::Opacity(alpha)) => {
            assert!(
                (alpha.0 - 0.5).abs() < 0.01,
                "opacity at t=500 should be ~0.5, got {}",
                alpha.0
            );
        }
        other => panic!("no animated opacity: {other:?}"),
    }
    tick(&coll, 250.0 + 500.0 + 500.0); // past the end
    match page.db.get_property(a, &PropertyId::Opacity) {
        Some(Property::Opacity(alpha)) => assert!((alpha.0 - 1.0).abs() < 1e-5),
        other => panic!("{other:?}"),
    }
}

#[test]
fn transition_background_color_interpolates() {
    use lightningcss::properties::{Property, PropertyId};
    use lightningcss::values::color::CssColor;
    let html = r#"<html><head><style>
        #a { width: 50px; height: 10px; background-color: rgb(0,0,0);
             transition: background-color 100ms linear; }
        .lit { background-color: rgb(200,100,0) !important }
    </style></head><body><div id="a"></div></body></html>"#;
    let browser = Browser::default();
    let (page, coll) = build_page(&browser, html);
    let a = find_by_id(&page.tree, "a");

    page.tree.set_class(a, "lit");
    page.styler.restyle_subtree(a);
    tick(&coll, 50.0);

    match page.db.get_property(a, &PropertyId::BackgroundColor) {
        Some(Property::BackgroundColor(CssColor::RGBA(c))) => {
            assert_eq!((c.red, c.green, c.blue), (100, 50, 0), "midpoint color");
        }
        other => panic!("no animated background-color: {other:?}"),
    }
}

// ===========================================================================
// Animations
// ===========================================================================

#[test]
fn keyframes_animation_drives_width() {
    let html = r#"<html><head><style>
        @keyframes grow { from { width: 50px } to { width: 250px } }
        #a { width: 100px; height: 10px; animation: grow 1000ms linear; }
    </style></head><body><div id="a"></div></body></html>"#;
    let browser = Browser::default();
    let (page, coll) = build_page(&browser, html);
    let a = find_by_id(&page.tree, "a");

    // t = 0 (never ticked): the running animation shows its 0% frame — this is
    // the deterministic state the fixture harness snapshots.
    assert_close(width_of(&coll, a), 50.0, "t=0 first frame");

    assert!(tick(&coll, 500.0), "running at t=500");
    assert_close(width_of(&coll, a), 150.0, "t=500 midpoint");

    // Finished, fill-mode none: reverts to the cascade width.
    assert!(!tick(&coll, 1500.0), "finished by t=1500");
    assert_close(width_of(&coll, a), 100.0, "t=1500 reverted to base");
}

#[test]
fn animation_paused_freezes_at_start() {
    let html = r#"<html><head><style>
        @keyframes grow { from { width: 50px } to { width: 250px } }
        #a { width: 100px; height: 10px; animation: grow 100s linear paused; }
    </style></head><body><div id="a"></div></body></html>"#;
    let browser = Browser::default();
    let (page, coll) = build_page(&browser, html);
    let a = find_by_id(&page.tree, "a");

    assert_close(width_of(&coll, a), 50.0, "paused at load");
    tick(&coll, 5000.0);
    assert_close(width_of(&coll, a), 50.0, "still paused at t=5s");
}

#[test]
fn animation_delay_fill_backwards_and_forwards() {
    let html = r#"<html><head><style>
        @keyframes grow { from { width: 50px } to { width: 250px } }
        #a { width: 100px; height: 10px;
             animation: grow 1000ms linear 500ms both; }
    </style></head><body><div id="a"></div></body></html>"#;
    let browser = Browser::default();
    let (page, coll) = build_page(&browser, html);
    let a = find_by_id(&page.tree, "a");

    // In the delay phase, fill: both applies the first frame.
    assert_close(width_of(&coll, a), 50.0, "backwards fill during delay");
    assert!(tick(&coll, 250.0), "active during delay");
    assert_close(width_of(&coll, a), 50.0, "still delay at t=250");

    tick(&coll, 1000.0); // 500ms into the 1000ms animation
    assert_close(width_of(&coll, a), 150.0, "midpoint after delay");

    // Finished with forwards fill: holds the 100% frame.
    assert!(!tick(&coll, 3000.0), "finished by t=3000");
    assert_close(width_of(&coll, a), 250.0, "forwards fill holds end");
}

#[test]
fn animation_alternate_direction_and_iterations() {
    let html = r#"<html><head><style>
        @keyframes slide { from { width: 100px } to { width: 200px } }
        #a { width: 100px; height: 10px;
             animation: slide 1000ms linear 0s 2 alternate; }
    </style></head><body><div id="a"></div></body></html>"#;
    let browser = Browser::default();
    let (page, coll) = build_page(&browser, html);
    let a = find_by_id(&page.tree, "a");

    tick(&coll, 250.0);
    assert_close(width_of(&coll, a), 125.0, "iteration 0, forward");
    tick(&coll, 1250.0);
    assert_close(width_of(&coll, a), 175.0, "iteration 1, reversed");
    assert!(!tick(&coll, 2500.0), "two iterations done");
    assert_close(width_of(&coll, a), 100.0, "reverted after end (no fill)");
}

#[test]
fn animation_multi_stop_keyframes_and_layout_flow() {
    // The animated width must reflow content that depends on it: #a is a
    // float-free block; #b sits below and reads nothing, but #inner is sized
    // relative to #a via percentage width.
    let html = r#"<html><head><style>
        @keyframes pulse {
            0% { width: 100px }
            50% { width: 300px }
            100% { width: 100px }
        }
        #a { width: 100px; height: 20px; animation: pulse 1000ms linear infinite; }
        #inner { width: 50%; height: 10px; }
    </style></head><body><div id="a"><div id="inner"></div></div></body></html>"#;
    let browser = Browser::default();
    let (page, coll) = build_page(&browser, html);
    let a = find_by_id(&page.tree, "a");
    let inner = find_by_id(&page.tree, "inner");

    assert!(tick(&coll, 250.0), "infinite animation always active");
    assert_close(width_of(&coll, a), 200.0, "t=250 rising");
    assert_close(width_of(&coll, inner), 100.0, "percentage child follows");

    assert!(tick(&coll, 750.0));
    assert_close(width_of(&coll, a), 200.0, "t=750 falling");

    assert!(tick(&coll, 1250.0), "second iteration");
    assert_close(width_of(&coll, a), 200.0, "t=1250 wraps");
}

#[test]
fn static_page_never_activates_animator() {
    let html = r#"<html><head><style>
        #a { width: 100px; height: 10px; }
    </style></head><body><div id="a"></div></body></html>"#;
    let browser = Browser::default();
    let (page, coll) = build_page(&browser, html);
    assert!(
        !page.styler.animator().has_state(),
        "no animation state on a static page"
    );
    assert!(!tick(&coll, 1000.0), "tick is a no-op");
    let a = find_by_id(&page.tree, "a");
    assert_close(width_of(&coll, a), 100.0, "layout untouched");
}
