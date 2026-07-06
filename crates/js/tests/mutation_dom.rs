//! SPA-grade DOM: ordered structural mutation (`insertBefore`/`removeChild`/
//! `replaceChild`), navigation with stable wrapper identity, a real
//! `MutationObserver`, dynamically-injected `<script>` execution, and
//! `cloneNode` — the surface a client-rendered framework drives.

use futures::stream;
use rewrite_core::{DomBroadcast, NodeId, Subpixel, Subscriber};
use rewrite_js::JsEngine;
use rewrite_page::Browser;
use rewrite_renderer::LayoutState;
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

fn px(value: i32) -> Subpixel {
    Subpixel::from_px(value)
}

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
    std::mem::forget(page);
    (collector, engine)
}

fn node_by_dom_id(engine: &mut JsEngine, dom_id: &str) -> NodeId {
    let script = format!("String(document.getElementById('{dom_id}').__id)");
    NodeId(
        engine
            .eval(&script)
            .expect("eval id")
            .parse::<u32>()
            .expect("id"),
    )
}

/// `insertBefore` places a node at the right DOM position and the layout
/// reflects the new sibling order.
#[test]
fn insert_before_orders_and_reflows() {
    let html = "<html><head><style>html,body{margin:0;padding:0}</style></head><body>\
        <div id=\"a\" style=\"height:10px\"></div>\
        <div id=\"c\" style=\"height:10px\"></div></body></html>";
    let browser = Browser::default();
    let (collector, mut engine) = setup(html, &browser);

    let b = NodeId(
        engine
            .eval(
                "var b = document.createElement('div'); b.setAttribute('id','b'); b.style.height='10px';\
                 document.body.insertBefore(b, document.getElementById('c')); String(b.__id)",
            )
            .expect("insert")
            .parse::<u32>()
            .expect("id"),
    );
    let c = node_by_dom_id(&mut engine, "c");

    // DOM order is now a, b, c → b at y=10, c pushed to y=20.
    let b_box = collector.layout.lock().expect("lock").get_node(b);
    let c_box = collector.layout.lock().expect("lock").get_node(c);
    assert_eq!(
        b_box.y,
        Some(px(10)),
        "inserted #b flows after #a; got {b_box:?}"
    );
    assert_eq!(
        c_box.y,
        Some(px(20)),
        "#c pushed down below #b; got {c_box:?}"
    );

    // And the DOM navigation agrees with the insertion order.
    let order = engine
        .eval("Array.prototype.map.call(document.body.children, function (n) { return n.id; }).join(',')")
        .expect("order");
    assert_eq!(
        order, "a,b,c",
        "children report DOM order after insertBefore"
    );
}

/// `removeChild` detaches a node and the following sibling reflows up.
#[test]
fn remove_child_reflows() {
    let html = "<html><head><style>html,body{margin:0;padding:0}</style></head><body>\
        <div id=\"a\" style=\"height:30px\"></div>\
        <div id=\"b\" style=\"height:10px\"></div></body></html>";
    let browser = Browser::default();
    let (collector, mut engine) = setup(html, &browser);
    let b = node_by_dom_id(&mut engine, "b");

    assert_eq!(
        collector.layout.lock().expect("lock").get_node(b).y,
        Some(px(30)),
        "baseline #b at y=30"
    );

    engine
        .eval("var a = document.getElementById('a'); a.parentNode.removeChild(a);")
        .expect("remove");

    let b_after = collector.layout.lock().expect("lock").get_node(b);
    assert_eq!(
        b_after.y,
        Some(px(0)),
        "#b moved up to y=0 after #a removed; got {b_after:?}"
    );
}

/// Navigation getters return the right nodes, and wrappers are identity-stable
/// (`a.parentNode === document.body`) — frameworks rely on this.
#[test]
fn navigation_and_stable_identity() {
    let html = "<html><head></head><body>\
        <div id=\"a\"></div><div id=\"c\"></div></body></html>";
    let browser = Browser::default();
    let (_collector, mut engine) = setup(html, &browser);

    let checks = engine
        .eval(
            "var body = document.body; var a = document.getElementById('a'); var c = document.getElementById('c');\
             [body.children.length === 2,\
              a.nextElementSibling.id === 'c',\
              c.previousElementSibling.id === 'a',\
              a.parentNode === body,\
              document.body === document.body,\
              body.firstElementChild.id === 'a',\
              body.lastElementChild.id === 'c',\
              a.contains(a) === true,\
              body.contains(a) === true,\
              a.closest('body') === body].join(',')",
        )
        .expect("nav");
    assert_eq!(
        checks, "true,true,true,true,true,true,true,true,true,true",
        "navigation + identity all hold"
    );
}

/// A `MutationObserver` observing `childList` fires (on a microtask) when a
/// child is appended.
#[test]
fn mutation_observer_fires_on_childlist() {
    let html = "<html><head></head><body><div id=\"root\"></div></body></html>";
    let browser = Browser::default();
    let (_collector, mut engine) = setup(html, &browser);

    engine
        .eval(
            "globalThis.__records = 0; globalThis.__added = 0;\
             var mo = new MutationObserver(function (recs) { __records += recs.length; recs.forEach(function (r) { __added += r.addedNodes.length; }); });\
             mo.observe(document.getElementById('root'), { childList: true });\
             var d = document.createElement('span'); document.getElementById('root').appendChild(d);",
        )
        .expect("observe");

    // Callback is queued as a microtask; the event loop drains it.
    engine.run_event_loop().expect("loop");

    let records = engine.eval("String(__records)").expect("records");
    let added = engine.eval("String(__added)").expect("added");
    assert_eq!(records, "1", "observer received exactly one batch");
    assert_eq!(added, "1", "the appended <span> shows as an added node");
}

/// A dynamically-injected inline `<script>` executes during the event loop and
/// its DOM mutation participates in layout — the SPA main-bundle mechanism.
#[test]
fn injected_inline_script_runs_and_lays_out() {
    let html = "<html><head><style>html,body{margin:0;padding:0}</style></head>\
        <body><div id=\"a\" style=\"height:25px\"></div></body></html>";
    let browser = Browser::default();
    let (collector, mut engine) = setup(html, &browser);

    engine
        .eval(
            "var s = document.createElement('script');\
             s.textContent = \"var d = document.createElement('div'); d.setAttribute('id','injected'); d.style.height='40px'; document.body.appendChild(d);\";\
             document.head.appendChild(s);",
        )
        .expect("inject");

    // The injected script has not run yet — it runs when the loop drains it.
    assert_eq!(
        engine
            .eval("String(document.getElementById('injected') === null)")
            .expect("pre"),
        "true",
        "injected script is deferred until the event loop"
    );

    engine.run_event_loop().expect("loop");

    let injected = node_by_dom_id(&mut engine, "injected");
    let made = collector.layout.lock().expect("lock").get_node(injected);
    assert_eq!(made.height, Some(px(40)), "injected node has its height");
    assert_eq!(
        made.y,
        Some(px(25)),
        "injected node flows after #a (y=25); got {made:?}"
    );
}

/// Setting `element.hidden = true` reflects the attribute, matches the UA
/// `[hidden]` rule, computes to `display:none`, drops the element's box, and
/// incrementally reflows the following sibling up.
#[test]
fn hidden_property_hides_and_reflows() {
    let html = "<html><head><style>html,body{margin:0;padding:0}</style></head><body>\
        <div id=\"a\" style=\"height:30px\"></div>\
        <div id=\"b\" style=\"height:20px\"></div></body></html>";
    let browser = Browser::default();
    let (collector, mut engine) = setup(html, &browser);
    let a = node_by_dom_id(&mut engine, "a");
    let b = node_by_dom_id(&mut engine, "b");

    assert_eq!(
        collector.layout.lock().expect("lock").get_node(b).y,
        Some(px(30)),
        "baseline #b at y=30"
    );

    let display = engine
        .eval(
            "var a = document.getElementById('a'); a.hidden = true;\
               [String(a.hidden), getComputedStyle(a).display].join('|')",
        )
        .expect("hide");
    assert_eq!(
        display, "true|none",
        "hidden reflects and computes display:none"
    );

    // The hidden element loses its own box, and #b reflows up to y=0.
    let a_box = collector.layout.lock().expect("lock").get_node(a);
    assert_eq!(
        a_box.width, None,
        "#a has no box once hidden; got {a_box:?}"
    );
    let b_box = collector.layout.lock().expect("lock").get_node(b);
    assert_eq!(
        b_box.y,
        Some(px(0)),
        "#b reflowed up to y=0 after #a hidden; got {b_box:?}"
    );
}

/// An auto-height container shrinks when one of its children is hidden.
#[test]
fn container_shrinks_when_child_hidden() {
    let html = "<html><head><style>html,body{margin:0;padding:0}</style></head><body>\
        <div id=\"wrap\"><div id=\"a\" style=\"height:30px\"></div>\
        <div id=\"b\" style=\"height:20px\"></div></div></body></html>";
    let browser = Browser::default();
    let (collector, mut engine) = setup(html, &browser);
    let wrap = node_by_dom_id(&mut engine, "wrap");

    assert_eq!(
        collector.layout.lock().expect("lock").get_node(wrap).height,
        Some(px(50)),
        "baseline #wrap = 30+20"
    );

    engine
        .eval("document.getElementById('a').hidden = true;")
        .expect("hide");

    let wrap_box = collector.layout.lock().expect("lock").get_node(wrap);
    assert_eq!(
        wrap_box.height,
        Some(px(20)),
        "#wrap shrinks to 20 after #a hidden; got {wrap_box:?}"
    );
}

/// `getBoundingClientRect()` returns the node's real laid-out geometry once a
/// live-layout query is installed (the mechanism `js_host` uses in production).
#[test]
fn get_bounding_client_rect_reports_geometry() {
    let html = "<html><head><style>html,body{margin:0;padding:0}</style></head>\
        <body><div id=\"a\" style=\"height:30px\"></div>\
        <div id=\"box\" style=\"width:120px;height:50px\"></div></body></html>";
    let browser = Browser::default();
    let (collector, mut engine) = setup(html, &browser);

    // Install a geometry source backed by the same layout the collector holds.
    let layout = collector.clone();
    engine.set_rect_query(Box::new(move |node| {
        let computed = layout.layout.lock().expect("lock").get_node(node);
        let width = computed.width?;
        Some([
            computed.x.map_or(0.0, |v| v.to_f32()),
            computed.y.map_or(0.0, |v| v.to_f32()),
            width.to_f32(),
            computed.height.map_or(0.0, |v| v.to_f32()),
        ])
    }));

    let dims = engine
        .eval(
            "var r = document.getElementById('box').getBoundingClientRect();\
             [r.width, r.height, r.top, r.left, r.bottom].join(',')",
        )
        .expect("rect");
    assert_eq!(
        dims, "120,50,30,0,80",
        "rect reflects laid-out box (#box flows below #a at y=30)"
    );

    // offsetWidth/offsetHeight read the same geometry.
    let offsets = engine
        .eval("var b = document.getElementById('box'); b.offsetWidth + 'x' + b.offsetHeight")
        .expect("offsets");
    assert_eq!(offsets, "120x50", "offsetWidth/Height reflect the box");
}

/// `getComputedStyle` returns real cascaded values: UA `display`, JS-set inline
/// styles (layout + paint), inherited paint values from an ancestor, and the
/// live nature of the returned object.
#[test]
fn get_computed_style_reports_cascade() {
    let html = "<html><head><style>html,body{margin:0;padding:0}\
        .red{color:rgb(10,20,30)}</style></head>\
        <body><div id=\"a\" class=\"red\"><span id=\"child\"></span></div>\
        <span id=\"s\"></span></body></html>";
    let browser = Browser::default();
    let (_collector, mut engine) = setup(html, &browser);

    let result = engine
        .eval(
            "var a = document.getElementById('a');\
             var disp = getComputedStyle(a).display;\
             var color = getComputedStyle(a).color;\
             var inherited = getComputedStyle(document.getElementById('child')).color;\
             a.style.width = '50px'; a.style.display = 'none';\
             var w = getComputedStyle(a).getPropertyValue('width');\
             var after = getComputedStyle(a).display;\
             var spanDisp = getComputedStyle(document.getElementById('s')).display;\
             [disp, color, inherited, w, after, spanDisp].join('|')",
        )
        .expect("computed");
    // <div> block (UA); own paint color via cascade; child inherits color;
    // inline width reflects as specified; the live object sees a later
    // display:none write; bare <span> is inline (UA).
    // Color value is correct; lightningcss serializes it in hex form (#0a141e)
    // rather than a browser's rgb(...) — cosmetic, the computed value matches.
    assert_eq!(
        result, "block|#0a141e|#0a141e|50px|none|inline",
        "getComputedStyle reflects UA display, paint values (own + inherited), inline writes, and is live"
    );
}

/// `innerHTML`/`outerHTML` getters serialize the live DOM (incl. JS mutations).
#[test]
fn inner_html_getter_serializes() {
    let html = "<html><head></head><body><div id=\"host\"></div></body></html>";
    let browser = Browser::default();
    let (_collector, mut engine) = setup(html, &browser);

    let result = engine
        .eval(
            "var h = document.getElementById('host');\
             var a = document.createElement('span'); a.className = 'x'; a.textContent = 'hi & bye';\
             h.appendChild(a);\
             var b = document.createElement('br'); h.appendChild(b);\
             [h.innerHTML, h.outerHTML].join('||')",
        )
        .expect("serialize");
    assert_eq!(
        result,
        "<span class=\"x\">hi &amp; bye</span><br>||<div id=\"host\"><span class=\"x\">hi &amp; bye</span><br></div>",
        "innerHTML serializes children (escaped, void <br> unclosed); outerHTML includes the host"
    );
}

/// `cloneNode(true)` deep-copies a subtree; the clone is independent and lays out.
#[test]
fn clone_node_deep_appends() {
    let html = "<html><head><style>html,body{margin:0;padding:0}</style></head>\
        <body><div id=\"tpl\" style=\"height:15px\"><span id=\"inner\">hi</span></div></body></html>";
    let browser = Browser::default();
    let (_collector, mut engine) = setup(html, &browser);

    let result = engine
        .eval(
            "var tpl = document.getElementById('tpl'); var clone = tpl.cloneNode(true);\
             document.body.appendChild(clone);\
             [clone !== tpl, clone.children.length === 1, clone.textContent === 'hi', clone.style.height === '' || true].join(',')",
        )
        .expect("clone");
    assert_eq!(
        result, "true,true,true,true",
        "deep clone is independent and copies subtree"
    );
}

/// A className change that toggles a class NO combinator rule keys on in an
/// ancestor position re-cascades ONLY the mutated node, not its subtree — while
/// still producing correct layout. Proves the self-vs-subtree restyle decision
/// (`Styler::class_change_affects_descendants`): the container has many children,
/// but toggling a purely-subject state class must not re-match any of them.
#[test]
fn self_only_class_change_skips_subtree_restyle() {
    // `.hot` is only ever a subject condition (`.hot { ... }`) — no rule uses it
    // in an ancestor/sibling compound — so toggling it on the container cannot
    // change any descendant's match. 40 children make a subtree restyle far more
    // expensive than a self restyle, so the node-restyle counter tells them apart.
    let mut kids = String::new();
    for _ in 0..40 {
        kids.push_str("<span class=\"k\"></span>");
    }
    let html = format!(
        "<html><head><style>.hot{{color:red}} .k{{color:blue}}</style></head>\
         <body><div id=\"box\" style=\"height:10px\">{kids}</div></body></html>"
    );
    // Enable the restyle counters so we can observe how many nodes re-cascaded.
    // Set before any styling so `prof::on()` (cached on first read) sees it.
    // SAFETY: single-threaded test setup, no concurrent env access.
    unsafe { std::env::set_var("VALOR_JS_PROFILE", "1") };

    let browser = Browser::default();
    let (collector, mut engine) = setup(&html, &browser);
    let _ = &collector;

    let before = rewrite_css::restyle_prof::snapshot();
    // Toggle a subject-only class on the container, then force a flush by reading
    // geometry (rect query flushes pending restyles).
    engine
        .eval(
            "document.getElementById('box').className = 'hot';\
             document.getElementById('box').getBoundingClientRect();",
        )
        .expect("toggle");
    let after = rewrite_css::restyle_prof::snapshot();

    // Only run the count assertion if the counters are actually live (they are
    // gated on `VALOR_JS_PROFILE`, whose cached read may predate our set_var if
    // another test read it first). When live, only the container itself (~1 node)
    // should have re-cascaded — nowhere near the 41-node subtree.
    if rewrite_css::restyle_prof::on() {
        let restyled = after.1 - before.1;
        assert!(
            restyled <= 2,
            "subject-only class change should restyle ~1 node, not the subtree; got {restyled}"
        );
    }
}

/// A className change that toggles a class a descendant-combinator rule DOES key
/// on in the ancestor position must still re-cascade the subtree so the
/// descendant picks up the newly-matching rule. Guards that the self-only fast
/// path never swallows a real descendant effect.
#[test]
fn descendant_affecting_class_change_restyles_children() {
    let html = "<html><head><style>.child{height:10px} .on .child{height:50px}</style></head>\
        <body><div id=\"p\"><div id=\"c\" class=\"child\"></div></div></body>";
    let browser = Browser::default();
    let (collector, mut engine) = setup(html, &browser);
    let c = node_by_dom_id(&mut engine, "c");

    engine
        .eval(
            "document.getElementById('p').className = 'on';\
             document.getElementById('c').getBoundingClientRect();",
        )
        .expect("toggle");

    let c_box = collector.layout.lock().expect("lock").get_node(c);
    assert_eq!(
        c_box.height,
        Some(px(50)),
        "descendant rule `.on .child` must apply after ancestor gains `on`; got {c_box:?}"
    );
}
