//! Tier 2 end-to-end: JavaScript mutates the DOM and the change flows into the
//! engine's incremental relayout.
//!
//! Loads a page, attaches the V8 engine to its tree + styler, runs a script, and
//! asserts the computed layout reflects the script's mutation — proving the
//! `document` / `element.style` / `classList` bindings (and events +
//! createElement/appendChild) drive real relayout.

use futures::stream;
use rewrite_core::{DomBroadcast, NodeId, Subpixel, Subscriber};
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
        layout: Mutex::new(LayoutState::new(
            page.styler.clone(),
            page.db.clone(),
            VW,
            VH,
        )),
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
        .attach_dom(
            page.tree.clone(),
            page.styler.clone(),
            page.subscriptions.clone(),
        )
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

/// Revealing a `display:none` *ancestor* via JS must lay out its whole subtree.
///
/// `display:none` prunes the entire subtree from the box tree (not just the
/// element carrying it), so a nested child starts with no box. When JS flips
/// the ancestor to `display:block`, the descendant must gain a box — i.e. the
/// subtree-pruning decision has to be invalidated and recomputed for every
/// descendant, not just the toggled element. This guards the ancestor-walk in
/// `size_query` against going stale on dynamic reveal (the common SPA pattern
/// of shipping content hidden and un-hiding it after hydration).
#[test]
fn js_unhide_ancestor_lays_out_subtree() {
    let html = "<html><head><style>html,body{margin:0;padding:0}\
        .box{width:100px;height:30px}</style></head><body>\
        <div id=\"p\" style=\"display:none\">\
        <div class=\"box\" id=\"child\"></div>\
        </div>\
        </body></html>";

    let browser = Browser::default();
    let page = browser.new_page_headless();
    let collector = Arc::new(LayoutCollector {
        layout: Mutex::new(LayoutState::new(
            page.styler.clone(),
            page.db.clone(),
            VW,
            VH,
        )),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));
    page.load_html(stream::iter(vec![html.to_owned()]));

    let child = find_by_id(&page.tree, "child");
    let before = collector.layout.lock().expect("lock").get_node(child);
    assert_eq!(
        before.width, None,
        "baseline: child of display:none ancestor has no box; got {before:?}"
    );

    // Reveal the ancestor.
    let mut engine = JsEngine::new().expect("engine");
    engine
        .attach_dom(
            page.tree.clone(),
            page.styler.clone(),
            page.subscriptions.clone(),
        )
        .expect("attach_dom");
    engine
        .eval("document.getElementById('p').style.display = 'block';")
        .expect("eval");

    let after = collector.layout.lock().expect("lock").get_node(child);
    assert_eq!(
        after.width,
        Some(px(100)),
        "child must lay out after ancestor revealed; got {after:?}"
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
        layout: Mutex::new(LayoutState::new(
            page.styler.clone(),
            page.db.clone(),
            VW,
            VH,
        )),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));
    page.load_html(stream::iter(vec![html.to_owned()]));

    let b = find_by_id(&page.tree, "b");

    let mut engine = JsEngine::new().expect("engine");
    engine
        .attach_dom(
            page.tree.clone(),
            page.styler.clone(),
            page.subscriptions.clone(),
        )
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

/// `setAttribute` of an attribute a selector references (`[data-tall]`) applies
/// the rule and reflows — the attribute-relevance restyle filter must treat it
/// as relevant (only attributes no selector mentions are skipped).
#[test]
fn js_setattribute_attr_selector_applies_rule() {
    let html = "<html><head><style>html,body{margin:0;padding:0}[data-tall]{height:80px}</style></head><body>\
        <div id=\"a\"></div>\
        <div id=\"b\" style=\"height:10px\"></div>\
        </body></html>";

    let browser = Browser::default();
    let page = browser.new_page_headless();
    let collector = Arc::new(LayoutCollector {
        layout: Mutex::new(LayoutState::new(
            page.styler.clone(),
            page.db.clone(),
            VW,
            VH,
        )),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));
    page.load_html(stream::iter(vec![html.to_owned()]));

    let b = find_by_id(&page.tree, "b");

    let mut engine = JsEngine::new().expect("engine");
    engine
        .attach_dom(
            page.tree.clone(),
            page.styler.clone(),
            page.subscriptions.clone(),
        )
        .expect("attach_dom");

    // setAttribute of a selector-referenced attribute must pull in the rule.
    engine
        .eval("document.querySelector('#a').setAttribute('data-tall', '1');")
        .expect("eval");

    let b_after = collector.layout.lock().expect("lock").get_node(b);
    assert_eq!(
        b_after.y,
        Some(px(80)),
        "#b reflowed to y=80 after setAttribute('data-tall'); got {b_after:?}"
    );
}

/// `setAttribute('disabled')` applies a `:disabled` rule — the relevance filter
/// must treat the `disabled` attribute as relevant because `:disabled` reads it
/// directly (not via an `[attr]` selector).
#[test]
fn js_setattribute_disabled_pseudo_applies_rule() {
    let html = "<html><head><style>html,body{margin:0;padding:0}input{display:block;height:10px}\
        input:disabled{height:80px}</style></head><body>\
        <input id=\"a\">\
        <div id=\"b\" style=\"height:10px\"></div>\
        </body></html>";

    let browser = Browser::default();
    let page = browser.new_page_headless();
    let collector = Arc::new(LayoutCollector {
        layout: Mutex::new(LayoutState::new(
            page.styler.clone(),
            page.db.clone(),
            VW,
            VH,
        )),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));
    page.load_html(stream::iter(vec![html.to_owned()]));

    let b = find_by_id(&page.tree, "b");

    let mut engine = JsEngine::new().expect("engine");
    engine
        .attach_dom(
            page.tree.clone(),
            page.styler.clone(),
            page.subscriptions.clone(),
        )
        .expect("attach_dom");

    engine
        .eval("document.querySelector('#a').setAttribute('disabled', '');")
        .expect("eval");

    let b_after = collector.layout.lock().expect("lock").get_node(b);
    assert_eq!(
        b_after.y,
        Some(px(80)),
        "#b reflowed to y=80 after setAttribute('disabled') (:disabled rule); got {b_after:?}"
    );
}

/// Build a page + engine wired to a layout collector. Returns everything the
/// caller needs to drive JS and read layout.
fn setup(html: &str, browser: &Browser) -> (Arc<LayoutCollector>, JsEngine) {
    let page = browser.new_page_headless();
    let collector = Arc::new(LayoutCollector {
        layout: Mutex::new(LayoutState::new(
            page.styler.clone(),
            page.db.clone(),
            VW,
            VH,
        )),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));
    page.load_html(stream::iter(vec![html.to_owned()]));

    let mut engine = JsEngine::new().expect("engine");
    engine
        .attach_dom(
            page.tree.clone(),
            page.styler.clone(),
            page.subscriptions.clone(),
        )
        .expect("attach_dom");
    // Leak the page so its tree/styler outlive this helper (the engine holds
    // clones; the collector reads the same shared state).
    std::mem::forget(page);
    (collector, engine)
}

/// A click listener fires on dispatch and its DOM mutation reflows the page.
#[test]
fn js_click_listener_reflows() {
    let html = "<html><head><style>html,body{margin:0;padding:0}</style></head><body>\
        <div id=\"wrap\"><div id=\"btn\"></div></div>\
        <div id=\"b\" style=\"height:10px\"></div></body></html>";
    let browser = Browser::default();
    let (collector, mut engine) = setup(html, &browser);

    let b = {
        // Find #b before forgetting the page tree — re-resolve via a fresh query.
        let id = engine
            .eval("var bb = document.getElementById('b'); String(bb.__id)")
            .expect("eval");
        NodeId(id.parse::<u32>().expect("id"))
    };

    engine
        .eval(
            "var b = document.getElementById('b');\
             document.getElementById('btn').addEventListener('click', function () { b.style.height = '100px'; });",
        )
        .expect("register");

    let btn = NodeId(
        engine
            .eval("String(document.getElementById('btn').__id)")
            .expect("eval")
            .parse::<u32>()
            .expect("id"),
    );

    let not_prevented = engine.dispatch_event(btn, "click").expect("dispatch");
    assert!(not_prevented, "no preventDefault → returns true");

    let b_after = collector.layout.lock().expect("lock").get_node(b);
    assert_eq!(b_after.height, Some(px(100)), "#b grew via click listener");
}

/// Capture, target, and bubble listeners fire in the correct order, and
/// preventDefault is observed by the dispatcher.
#[test]
fn js_event_capture_bubble_and_prevent_default() {
    let html = "<html><head></head><body>\
        <div id=\"wrap\"><div id=\"btn\"></div></div></body></html>";
    let browser = Browser::default();
    let (_collector, mut engine) = setup(html, &browser);

    engine
        .eval(
            "globalThis.__order = [];\
             var wrap = document.getElementById('wrap');\
             var btn = document.getElementById('btn');\
             wrap.addEventListener('click', function () { __order.push('wrap-cap'); }, true);\
             wrap.addEventListener('click', function () { __order.push('wrap-bub'); }, false);\
             btn.addEventListener('click', function (e) { __order.push('btn'); e.preventDefault(); });",
        )
        .expect("register");

    let btn = NodeId(
        engine
            .eval("String(document.getElementById('btn').__id)")
            .expect("eval")
            .parse::<u32>()
            .expect("id"),
    );

    let not_prevented = engine.dispatch_event(btn, "click").expect("dispatch");
    assert!(!not_prevented, "preventDefault → dispatch returns false");

    let order = engine.eval("__order.join(',')").expect("read order");
    assert_eq!(
        order, "wrap-cap,btn,wrap-bub",
        "capture (ancestor) → target → bubble (ancestor)"
    );
}

/// createElement + appendChild adds a node that participates in layout.
#[test]
fn js_create_and_append_grows_layout() {
    let html = "<html><head><style>html,body{margin:0;padding:0}</style></head>\
        <body><div id=\"a\" style=\"height:30px\"></div></body></html>";
    let browser = Browser::default();
    let (collector, mut engine) = setup(html, &browser);

    let new_id = NodeId(
        engine
            .eval(
                "var el = document.createElement('div');\
                 el.setAttribute('id', 'made');\
                 el.style.height = '40px';\
                 document.body.appendChild(el);\
                 String(el.__id)",
            )
            .expect("create")
            .parse::<u32>()
            .expect("id"),
    );

    let made = collector.layout.lock().expect("lock").get_node(new_id);
    assert_eq!(made.height, Some(px(40)), "created node has its set height");
    assert_eq!(
        made.y,
        Some(px(30)),
        "created node flows after #a (y=30); got {made:?}"
    );
}

/// Read an element's node handle by id via the engine.
fn node_id(engine: &mut JsEngine, dom_id: &str) -> NodeId {
    let script = format!("String(document.getElementById('{dom_id}').__id)");
    NodeId(
        engine
            .eval(&script)
            .expect("eval id")
            .parse::<u32>()
            .expect("id"),
    )
}

/// Full input loop: hit-test a point → dispatch the click to that node → the
/// JS listener mutates the DOM → layout reflows. (Tier 3 ↔ Tier 2 join.)
#[test]
fn click_at_point_dispatches_and_reflows() {
    let html = "<html><head><style>html,body{margin:0;padding:0} #btn{height:50px}</style></head>\
        <body><div id=\"btn\"></div><div id=\"b\" style=\"height:10px\"></div></body></html>";
    let browser = Browser::default();
    let (collector, mut engine) = setup(html, &browser);

    engine
        .eval(
            "var b = document.getElementById('b');\
             document.getElementById('btn').addEventListener('click', function () { b.style.height = '90px'; });",
        )
        .expect("register");
    let b = node_id(&mut engine, "b");
    let btn = node_id(&mut engine, "btn");

    // Hit-test a point inside #btn (which spans y 0..50, full width).
    let target = collector.layout.lock().expect("lock").hit_test(10.0, 25.0);
    assert_eq!(target, Some(btn), "hit-test resolves the button");

    // Dispatch the synthesized click to the hit node; its listener grows #b.
    engine
        .dispatch_event(target.expect("target"), "click")
        .expect("dispatch");

    let b_after = collector.layout.lock().expect("lock").get_node(b);
    assert_eq!(b_after.height, Some(px(90)), "#b grew via click at point");
}

/// z-index is scoped to its stacking context: a deep, high-z-index node does
/// NOT escape its branch to beat a sibling branch with a higher-z-index root.
#[test]
fn hit_test_nested_z_index_is_scoped() {
    // #p1(z=1) > #c1(z=100); #p2(z=2) > #c2(z=1). All overlap at (50,50).
    // Topmost should be #c2 (its branch root #p2 has z=2 > #p1's z=1), even
    // though #c1 has a much larger own z-index.
    let html = "<html><head><style>html,body{margin:0;padding:0}\
        #p1,#p2,#c1,#c2{position:absolute;top:0;left:0;width:100px;height:100px}\
        #p1{z-index:1} #p2{z-index:2} #c1{z-index:100} #c2{z-index:1}</style></head>\
        <body><div id=\"p1\"><div id=\"c1\"></div></div>\
        <div id=\"p2\"><div id=\"c2\"></div></div></body></html>";
    let browser = Browser::default();
    let page = browser.new_page_headless();
    let collector = Arc::new(LayoutCollector {
        layout: Mutex::new(LayoutState::new(
            page.styler.clone(),
            page.db.clone(),
            VW,
            VH,
        )),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));
    page.load_html(stream::iter(vec![html.to_owned()]));

    let c2 = find_by_id(&page.tree, "c2");
    let hit = collector.layout.lock().expect("lock").hit_test(50.0, 50.0);
    assert_eq!(
        hit,
        Some(c2),
        "deep z-index stays scoped to its branch; got {hit:?}"
    );
}

/// z-index orders overlapping hit-test candidates above document order: #high
/// comes first in the document but has the larger z-index, so it wins the point.
#[test]
fn hit_test_respects_z_index() {
    let html = "<html><head><style>html,body{margin:0;padding:0}\
        #high,#low{position:absolute;top:0;left:0;width:100px;height:100px}\
        #high{z-index:2} #low{z-index:1}</style></head>\
        <body><div id=\"high\"></div><div id=\"low\"></div></body></html>";
    let browser = Browser::default();
    let (collector, mut engine) = setup(html, &browser);

    let high = node_id(&mut engine, "high");

    // Both boxes cover (50,50); document order alone would pick #low (later),
    // but #high has the higher z-index.
    let target = collector.layout.lock().expect("lock").hit_test(50.0, 50.0);
    assert_eq!(
        target,
        Some(high),
        "higher z-index wins over document order"
    );
}
