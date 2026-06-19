//! Tier 2 end-to-end: JavaScript mutates the DOM and the change flows into the
//! engine's incremental relayout.
//!
//! Loads a page, attaches the V8 engine to its tree + styler, runs a script, and
//! asserts the computed layout reflects the script's mutation — proving the
//! `document` / `element.style` / `classList` bindings (and events +
//! createElement/appendChild) drive real relayout.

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
        .attach_dom(page.tree.clone(), page.styler.clone(), page.subscriptions.clone())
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
        .attach_dom(page.tree.clone(), page.styler.clone(), page.subscriptions.clone())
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

/// Build a page + engine wired to a layout collector. Returns everything the
/// caller needs to drive JS and read layout.
fn setup(html: &str, browser: &Browser) -> (Arc<LayoutCollector>, JsEngine) {
    let page = browser.new_page_headless();
    let collector = Arc::new(LayoutCollector {
        layout: Mutex::new(LayoutState::new(page.styler.clone(), page.db.clone(), VW, VH)),
    });
    browser
        .subscriptions()
        .add_subscriber(Box::new(CollectorSubscriber(collector.clone())));
    page.load_html(stream::iter(vec![html.to_owned()]));

    let mut engine = JsEngine::new().expect("engine");
    engine
        .attach_dom(page.tree.clone(), page.styler.clone(), page.subscriptions.clone())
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
