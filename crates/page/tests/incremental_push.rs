//! Incremental *eager-push* correctness tests.
//!
//! These cover the new layout-engine APIs on [`rewrite_renderer::LayoutState`]:
//!   * `push_property_change` — applies a CSS property change, recomputes the
//!     reverse-dependency closure eagerly, and returns the NodeIds whose layout
//!     box actually moved (the "damage").
//!   * `resize` — change the viewport and invalidate viewport-dependent formulas.
//!
//! The guardrails here are:
//!   1. push correctness — an eager `push_property_change` leaves the cache in the
//!      same state a lazy `on_property_change` + full pull would (TEST 1).
//!   2. damage completeness/minimality — the returned damage set is a superset of
//!      the nodes that actually changed, and is targeted (not the whole tree) for
//!      a localized change (TEST 2).
//!   3. viewport resize — the root/body and a full-width child track a new
//!      viewport width (TEST 3).

mod chromium_compare;

use chromium_compare::common;
use futures::stream;
use lightningcss::properties::{Property, PropertyId};
use lightningcss::stylesheet::ParserOptions;
use lightningcss::traits::IntoOwned;
use rewrite_core::{DomBroadcast, NodeId, Subpixel, Subscriber};
use rewrite_css::Styler;
use rewrite_page::{Browser, Page};
use rewrite_renderer::{ComputedBox, LayoutState};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Harness (mirrors crates/page/tests/incremental.rs and bench_vs_chrome.rs)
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

/// Build a headless page on `browser`, wire up a `LayoutCollector`, and load
/// `html` (with the shared CSS reset prepended). `browser` is owned by the
/// caller because [`Page`] borrows it.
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
    // Eager-push tracking (reverse-dependency edges + damage set) is now OPT-IN
    // and OFF by default. Enable it BEFORE load_html so the resolver builds
    // reverse edges as entries are computed; otherwise push/damage is empty.
    collector
        .layout
        .lock()
        .expect("lock")
        .enable_push_tracking();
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

/// The first element node whose tag matches `tag` (e.g. "body").
fn find_by_tag(tree: &rewrite_html::DomTree, tag: &str) -> NodeId {
    for (idx, node) in tree.nodes.iter() {
        if let rewrite_html::NodeData::Element { tag: t, .. } = node {
            if tree.interner.resolve(t) == tag {
                return NodeId(idx as u32);
            }
        }
    }
    panic!("node with tag={tag} not found");
}

/// All node ids in the tree, in index order.
fn all_nodes(page: &Page) -> Vec<NodeId> {
    (0..page.tree.nodes.count() as u32).map(NodeId).collect()
}

/// Parse a single CSS declaration into an owned Property.
fn prop(name: &str, value: &str) -> Property<'static> {
    let id = PropertyId::from(name);
    Property::parse_string(id, value, ParserOptions::default())
        .expect("parse property")
        .into_owned()
}

/// Pull every node's box into a parallel vector indexed by tree position.
fn pull_all(collector: &LayoutCollector, nodes: &[NodeId]) -> Vec<ComputedBox> {
    let layout = collector.layout.lock().expect("lock");
    nodes.iter().map(|&n| layout.get_node(n)).collect()
}

// ===========================================================================
// TEST 1 — push_equals_pull
// ===========================================================================
//
// A width change on a parent ripples to a percentage-width child and to the Y
// offset of a following sibling (whose position depends on the prior sibling's
// height). We build two identical pages: page A drives the change through the
// LAZY path (`on_property_change` + pull), page B through the EAGER path
// (`push_property_change` + pull). Every node's ComputedBox must match.

#[test]
fn push_equals_pull() {
    let html = r#"<div id="root" style="width:400px">
        <div id="parent" style="width:300px">
            <div id="child50" style="width:50%; height:30px"></div>
            <div id="childAuto" style="height:20px"></div>
        </div>
        <div id="sibling" style="height:15px"></div>
        <div id="sibling2" style="width:25%; height:10px"></div>
    </div>"#;

    let browser_a = Browser::default();
    let browser_b = Browser::default();
    let (page_a, coll_a) = build_page(&browser_a, html);
    let (page_b, coll_b) = build_page(&browser_b, html);

    let nodes_a = all_nodes(&page_a);
    let nodes_b = all_nodes(&page_b);
    assert_eq!(
        nodes_a.len(),
        nodes_b.len(),
        "identical HTML should yield identical node counts"
    );

    // The mutation: shrink #parent from 300px to 180px. This moves #child50
    // (50% of parent) and re-flows everything that depends on parent geometry.
    let target_a = find_by_id(&page_a.tree, "parent");
    let target_b = find_by_id(&page_b.tree, "parent");
    let change = prop("width", "180px");

    // Page A: LAZY invalidate, then pull.
    {
        page_a
            .db
            .set_property(target_a, change.clone(), rewrite_core::Specificity::INLINE);
        coll_a
            .layout
            .lock()
            .expect("lock")
            .on_property_change(target_a, &change);
    }
    let boxes_a = pull_all(&coll_a, &nodes_a);

    // Page B: EAGER push, then pull.
    let damage = {
        page_b
            .db
            .set_property(target_b, change.clone(), rewrite_core::Specificity::INLINE);
        coll_b
            .layout
            .lock()
            .expect("lock")
            .push_property_change(target_b, &change)
    };
    let boxes_b = pull_all(&coll_b, &nodes_b);

    eprintln!(
        "push_equals_pull: {} nodes, eager push reported {} damaged nodes",
        nodes_a.len(),
        damage.len()
    );

    for (i, (a, b)) in boxes_a.iter().zip(boxes_b.iter()).enumerate() {
        assert_eq!(
            a, b,
            "node index {i}: lazy-pull box {a:?} != eager-push box {b:?}"
        );
    }

    // Sanity: the change actually did something (otherwise the equality is vacuous).
    let child_a = find_by_id(&page_a.tree, "child50");
    let after = coll_a.layout.lock().expect("lock").get_node(child_a);
    assert_eq!(
        after.width,
        Some(Subpixel::from_px(90)),
        "#child50 should be 50% of the new 180px parent = 90px"
    );
}

// ===========================================================================
// TEST 2 — damage_is_complete_and_minimal
// ===========================================================================
//
// Apply a localized change and confirm the eager push's returned damage set is:
//   * complete: every node that *actually* moved is in the damage set, and
//   * minimal:  the damage set is meaningfully smaller than the whole tree.
//
// The change is `#a`'s height. `#a` is the first of several stacked block
// siblings, so its height feeds the Y-offset of every *following* sibling and
// their descendants (a real reverse-dependency fan-out) — but it does NOT touch
// the nodes laid out before it (the head/reset/style subtree). That makes it a
// clean tracked-yet-bounded change: damage covers exactly the following-sibling
// cone, which is < the total node count.
//
// IMPORTANT FINDING (why not a leaf *width*): a definite or even percentage
// `width` on a leaf that nothing else reads is resolved inline as a leaf CSS
// read with NO cache entry (see the `CssValue`/`CssValueOrDefault` fast path in
// `LayoutState::resolve`). The read is anchored one-hop on whatever entry
// consumed it; if nothing consumes the leaf's width, there is no entry whose
// reverse edge the eager push can follow, so the leaf is absent from the pushed
// damage set even though a lazy re-pull (which re-selects every node's formulas)
// still updates its box. We therefore exercise a change that drives downstream
// *computed* formulas, where the reverse-edge graph is populated and the damage
// set is exact.

#[test]
fn damage_is_complete_and_minimal() {
    let html = r#"<div id="root" style="width:400px">
        <div id="a" style="height:30px"></div>
        <div id="b" style="height:30px"></div>
        <div id="container" style="height:60px">
            <div id="sib" style="width:40px; height:20px"></div>
            <div id="leaf" style="width:50px; height:20px"></div>
        </div>
    </div>"#;

    let browser = Browser::default();
    let (page, coll) = build_page(&browser, html);
    let nodes = all_nodes(&page);

    // Baseline: full pull of every box. The finalize pull plus this baseline
    // pull populate the resolver's damage set (every node's box is computed for
    // the first time this revision). Drain it so the damage returned by the push
    // below reflects ONLY the localized change, not the warm-up.
    let before = pull_all(&coll, &nodes);
    let _ = coll.layout.lock().expect("lock").drain_damage();

    // Localized change: #a height 30px -> 90px. Pushes through the following
    // siblings' Y offsets but not the nodes laid out before #a.
    let target = find_by_id(&page.tree, "a");
    let change = prop("height", "90px");
    let damage = {
        page.db
            .set_property(target, change.clone(), rewrite_core::Specificity::INLINE);
        coll.layout
            .lock()
            .expect("lock")
            .push_property_change(target, &change)
    };

    // Full pull again; compute the set of nodes that actually moved.
    let after = pull_all(&coll, &nodes);
    let actually_changed: Vec<NodeId> = nodes
        .iter()
        .zip(before.iter().zip(after.iter()))
        .filter_map(|(&n, (b, a))| (b != a).then_some(n))
        .collect();

    let damage_set: std::collections::HashSet<NodeId> = damage.iter().copied().collect();

    eprintln!(
        "damage_is_complete_and_minimal: {} total nodes | damage set size = {} | actually-changed = {}",
        nodes.len(),
        damage_set.len(),
        actually_changed.len()
    );
    eprintln!("  damage set:       {damage:?}");
    eprintln!("  actually changed: {actually_changed:?}");

    // Completeness: no node moved without being reported as damaged.
    for n in &actually_changed {
        assert!(
            damage_set.contains(n),
            "node {n:?} changed but was missing from the damage set {damage:?}"
        );
    }

    // The change must have actually moved #a (otherwise completeness is vacuous).
    assert!(
        actually_changed.contains(&target),
        "#a height change should have moved its own box"
    );

    // Minimality: a localized change should not touch the whole tree.
    assert!(
        damage_set.len() < nodes.len(),
        "localized change should damage fewer than all {} nodes (got {})",
        nodes.len(),
        damage_set.len()
    );
}

// ===========================================================================
// TEST 3 — viewport_resize_updates_root
// ===========================================================================
//
// A default block fills the viewport width; a width:100% child mirrors it.
// After `resize`, both must track the new viewport width.

#[test]
fn viewport_resize_updates_root() {
    let html = r#"<body><div id="filler"><div id="full" style="width:100%; height:10px"></div></div></body>"#;

    let browser = Browser::default();
    let (page, coll) = build_page(&browser, html);

    let body = find_by_tag(&page.tree, "body");
    let filler = find_by_id(&page.tree, "filler");
    let full = find_by_id(&page.tree, "full");

    let (body0, filler0, full0) = {
        let layout = coll.layout.lock().expect("lock");
        (
            layout.get_node(body),
            layout.get_node(filler),
            layout.get_node(full),
        )
    };
    eprintln!(
        "before resize ({}x{}): body.w={:?} filler.w={:?} full.w={:?}",
        common::VIEWPORT_WIDTH,
        common::VIEWPORT_HEIGHT,
        body0.width,
        filler0.width,
        full0.width
    );

    let initial = Subpixel::from_px(common::VIEWPORT_WIDTH as i32);
    assert_eq!(
        body0.width,
        Some(initial),
        "body (default block) should fill the initial viewport width"
    );
    assert_eq!(
        full0.width,
        Some(initial),
        "width:100% child should match the initial viewport width"
    );

    // Resize to a different width.
    let new_w: u32 = 500;
    let new_h: u32 = 700;
    coll.layout.lock().expect("lock").resize(new_w, new_h);

    let (body1, filler1, full1) = {
        let layout = coll.layout.lock().expect("lock");
        (
            layout.get_node(body),
            layout.get_node(filler),
            layout.get_node(full),
        )
    };
    eprintln!(
        "after resize ({new_w}x{new_h}): body.w={:?} filler.w={:?} full.w={:?}",
        body1.width, filler1.width, full1.width
    );

    let resized = Subpixel::from_px(new_w as i32);
    assert_eq!(
        body1.width,
        Some(resized),
        "body should track the new viewport width after resize"
    );
    assert_eq!(
        full1.width,
        Some(resized),
        "width:100% child should track the new viewport width after resize"
    );
}

// ===========================================================================
// TEST 4 — leaf_width_change_is_damaged
// ===========================================================================
//
// Soundness regression guard. Changing a leaf element's OWN explicit `width`
// when nothing else reads it used to return an EMPTY damage set: a leaf
// `CssValue` width resolves inline with no cache entry and no reverse edge for
// the eager push to follow (see the FINDING in TEST 2). The fix seeds the
// damage with the directly-changed node itself in `push_recompute`, so the
// damage list is now COMPLETE even for such inline-resolved leaf changes.
//
// This test builds a leaf #leaf whose explicit width nothing else depends on,
// warms the cache, drains the warm-up damage, then changes #leaf's width and
// asserts the returned damage set CONTAINS #leaf (the bug), and that a
// pull-after-push reflects the new width (correctness).

#[test]
fn leaf_width_change_is_damaged() {
    let html = r#"<body>
        <div id="leaf" style="width:50px;height:10px"></div>
        <div id="other" style="width:30px;height:10px"></div>
    </body>"#;

    let browser = Browser::default();
    let (page, coll) = build_page(&browser, html);
    let nodes = all_nodes(&page);

    let leaf = find_by_id(&page.tree, "leaf");

    // Warm the cache with a full pull, then drain the warm-up damage so the
    // push below reports ONLY the localized leaf change.
    let _ = pull_all(&coll, &nodes);
    let _ = coll.layout.lock().expect("lock").drain_damage();

    // Change #leaf's own explicit width 50px -> 120px. Nothing else reads it.
    let change = prop("width", "120px");
    let damage = {
        page.db
            .set_property(leaf, change.clone(), rewrite_core::Specificity::INLINE);
        coll.layout
            .lock()
            .expect("lock")
            .push_property_change(leaf, &change)
    };

    let damage_set: std::collections::HashSet<NodeId> = damage.iter().copied().collect();
    eprintln!(
        "leaf_width_change_is_damaged: damage set size = {} | damage = {damage:?} | #leaf = {leaf:?}",
        damage_set.len()
    );

    // The bug that was fixed: the directly-changed leaf must be in the damage
    // set even though its width resolves inline with no reverse edge.
    assert!(
        damage_set.contains(&leaf),
        "#leaf {leaf:?} (the directly-changed node) must be in the damage set {damage:?}; \
         an empty/missing leaf is the soundness bug that was fixed"
    );

    // Correctness: a pull after the push reflects the new 120px width.
    let after = coll.layout.lock().expect("lock").get_node(leaf);
    assert_eq!(
        after.width,
        Some(Subpixel::from_px(120)),
        "#leaf width should be the new 120px after the push"
    );
}
