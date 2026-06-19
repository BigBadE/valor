//! Affine-delta resize: exhaustive **self-validation** of the fast path.
//!
//! The layout resolver's `resize_delta` updates viewport-dependent values by an
//! affine nudge (`coefficient * Δviewport`) instead of recomputing them from
//! scratch, falling back to a full validate for any value it cannot PROVE is a
//! linear function of the viewport (see `ResolveContext::delta_coefficient`).
//!
//! This test is the correctness proof. For several block-heavy pages and a
//! sequence of viewport widths it asserts:
//!
//!   page A  : load once at W0, then `resize_delta` through W1, W2, W3, …,
//!             reading every node's box after each step (the FAST PATH)
//!   page B  : a FRESH page loaded directly at each Wk (the GROUND TRUTH)
//!
//!   ⇒  page A's boxes after the delta MUST EXACTLY equal page B's fresh-load
//!      boxes, for every node and every width.
//!
//! If they ever differ, `delta_coefficient` produced a wrong derivative (a sign
//! error in Sub/Div, a missed clamp, a CssValue unit it wrongly treated as
//! absolute, …). Passing across many widths and page shapes is the guarantee
//! that the affine arithmetic reproduces a from-scratch layout.

mod chromium_compare;

use chromium_compare::common;
use futures::stream;
use lightningcss::properties::{Property, PropertyId};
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

/// Build a headless page at viewport `(w, h)`, wire a `LayoutCollector`, enable
/// push tracking, and load `html` (with the shared CSS reset prepended).
fn build_page_at<'br>(
    browser: &'br Browser,
    html: &str,
    w: u32,
    h: u32,
) -> (Page<'br>, Arc<LayoutCollector>) {
    let page = browser.new_page_headless();
    let collector = Arc::new(LayoutCollector {
        layout: Mutex::new(LayoutState::new(page.styler.clone(), page.db.clone(), w, h)),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));
    collector
        .layout
        .lock()
        .expect("lock")
        .enable_push_tracking();
    let _keep: &Styler = &page.styler;
    page.load_html(stream::iter(vec![common::prepend_css_reset(html)]));
    (page, collector)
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

/// Pull every node's box AND its key box-model props, so the comparison covers
/// percentage paddings/margins (which `resolve_length` resolves against the
/// containing-block width and thus move with the viewport) in addition to the
/// size/offset box.
fn pull_full(collector: &LayoutCollector, nodes: &[NodeId]) -> Vec<NodeRow> {
    let layout = collector.layout.lock().expect("lock");
    nodes
        .iter()
        .map(|&n| NodeRow {
            boxv: layout.get_node(n),
            pad_l: layout.get_property(n, &PropertyId::PaddingLeft),
            pad_t: layout.get_property(n, &PropertyId::PaddingTop),
            mar_l: layout.get_property(n, &PropertyId::MarginLeft),
        })
        .collect()
}

#[derive(Debug, PartialEq)]
struct NodeRow {
    boxv: ComputedBox,
    pad_l: Option<rewrite_core::Subpixel>,
    pad_t: Option<rewrite_core::Subpixel>,
    mar_l: Option<rewrite_core::Subpixel>,
}

/// The block-heavy pages exercised. Each has a mix of px and percentage box
/// model on nested divs, `width:auto` (default block fill) and `width:100%`
/// children — every viewport-dependent shape the affine path must reproduce.
fn test_pages() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "auto-fill blocks",
            r#"<body>
                <div id="a"><div id="a1" style="height:20px"></div></div>
                <div id="b" style="height:40px"></div>
                <div id="c"><div id="c1" style="height:10px"></div><div id="c2" style="height:10px"></div></div>
            </body>"#,
        ),
        (
            "percent widths + px box",
            r#"<body>
                <div id="outer" style="padding:10px 20px; border-left:5px solid; border-right:3px solid">
                    <div id="half" style="width:50%; height:30px"></div>
                    <div id="full" style="width:100%; height:15px"></div>
                    <div id="fixed" style="width:120px; height:12px"></div>
                </div>
            </body>"#,
        ),
        (
            "nested percent + percent padding",
            r#"<body>
                <div id="g" style="padding:5%; height:80px">
                    <div id="g1" style="width:75%; height:25px; margin-left:10%">
                        <div id="g11" style="width:50%; height:8px"></div>
                    </div>
                    <div id="g2" style="height:18px"></div>
                </div>
            </body>"#,
        ),
        (
            "deep auto chain with px margins",
            r#"<body>
                <div id="d0" style="margin:8px">
                    <div id="d1" style="margin:6px">
                        <div id="d2" style="margin:4px">
                            <div id="d3" style="width:90%; height:14px"></div>
                        </div>
                    </div>
                </div>
            </body>"#,
        ),
    ]
}

// ===========================================================================
// THE proof: page-A delta == page-B fresh-load, across widths and pages.
// ===========================================================================

#[test]
fn affine_delta_matches_fresh_load() {
    // W0 is the initial load width; the rest are resize targets applied IN
    // SEQUENCE to page A. Shrink, grow, shrink — exercising both delta signs.
    let w0: u32 = 800;
    let targets: [u32; 4] = [600, 900, 500, 750];
    let vh = common::VIEWPORT_HEIGHT;

    let mut any_delta_fired = false;

    for (label, html) in test_pages() {
        // ---- page A: load once at W0, then resize_delta through the targets.
        let browser_a = Browser::default();
        let (page_a, coll_a) = build_page_at(&browser_a, html, w0, vh);
        let nodes_a = all_nodes(&page_a);
        // Warm + baseline pull at W0 so every entry is materialized before deltas.
        let _ = pull_full(&coll_a, &nodes_a);

        for &wk in &targets {
            // Apply the affine-delta resize, then full-pull page A.
            let damage = {
                coll_a.layout.lock().expect("lock").resize_delta(wk, vh)
            };
            if !damage.is_empty() {
                any_delta_fired = true;
            }
            let boxes_a = pull_full(&coll_a, &nodes_a);

            // ---- page B: a FRESH page loaded DIRECTLY at Wk.
            let browser_b = Browser::default();
            let (page_b, coll_b) = build_page_at(&browser_b, html, wk, vh);
            let nodes_b = all_nodes(&page_b);
            let boxes_b = pull_full(&coll_b, &nodes_b);

            assert_eq!(
                nodes_a.len(),
                nodes_b.len(),
                "[{label}] identical HTML must yield identical node counts"
            );

            for (i, (a, b)) in boxes_a.iter().zip(boxes_b.iter()).enumerate() {
                assert_eq!(
                    a, b,
                    "[{label}] width {wk}: node index {i}\n  delta(A)      = {a:?}\n  fresh-load(B) = {b:?}\n\
                     The affine fast path diverged from a from-scratch layout — \
                     delta_coefficient produced a wrong derivative for this node."
                );
            }

            eprintln!(
                "[{label}] width {w0}->...->{wk}: {} nodes match fresh load (damage={} nodes)",
                nodes_a.len(),
                damage.len()
            );
        }
    }

    // The equality is only meaningful if the delta path actually ran for at
    // least one page/width (otherwise everything could be falling back to a
    // full recompute and the test would prove nothing about the delta math).
    assert!(
        any_delta_fired,
        "expected the affine-delta path to fire (non-empty damage) for at least one resize"
    );
}
