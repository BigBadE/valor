//! Tier 2 (cont.): the async event loop, full-selector queries, and text nodes.
//!
//! These exercise the JS-facing API that doesn't need layout assertions: timer +
//! promise ordering through `run_event_loop`, `querySelector` with real selector
//! syntax (descendant/compound), and `textContent`.

use futures::stream;
use rewrite_js::JsEngine;
use rewrite_page::Browser;

/// Load `html` into a headless page and return an engine attached to it. The
/// browser is returned too so the caller keeps it (and the runtime) alive.
fn engine_for(html: &str) -> (Browser, JsEngine) {
    let browser = Browser::default();
    let page = browser.new_page_headless();
    page.load_html(stream::iter(vec![html.to_owned()]));
    let mut engine = JsEngine::new().expect("engine");
    engine
        .attach_dom(
            page.tree.clone(),
            page.styler.clone(),
            page.subscriptions.clone(),
        )
        .expect("attach_dom");
    // Keep tree/styler alive via the engine's Arc clones; drop the Page wrapper.
    std::mem::forget(page);
    (browser, engine)
}

/// Microtasks (promise reactions) run before macrotasks (setTimeout), and the
/// loop drives both to completion.
#[test]
fn event_loop_orders_microtasks_before_timers() {
    let (_browser, mut engine) = engine_for("<html><body></body></html>");

    engine
        .eval(
            "globalThis.log = [];\
             setTimeout(function () { log.push('timeout'); }, 0);\
             Promise.resolve().then(function () { log.push('microtask'); });\
             log.push('sync');",
        )
        .expect("schedule");

    // Explicit microtask policy: only synchronous code has run so far.
    assert_eq!(engine.eval("log.join(',')").expect("read"), "sync");

    engine.run_event_loop().expect("loop");
    assert_eq!(
        engine.eval("log.join(',')").expect("read"),
        "sync,microtask,timeout",
        "microtask drains before the timer fires"
    );
}

/// A timer callback that schedules another timer is drained by the same loop.
#[test]
fn event_loop_drains_chained_timers() {
    let (_browser, mut engine) = engine_for("<html><body></body></html>");

    engine
        .eval(
            "globalThis.seq = [];\
             setTimeout(function () { seq.push(1); setTimeout(function () { seq.push(2); }, 0); }, 0);",
        )
        .expect("schedule");
    engine.run_event_loop().expect("loop");

    assert_eq!(engine.eval("seq.join(',')").expect("read"), "1,2");
}

/// clearTimeout cancels a pending timer before the loop runs.
#[test]
fn clear_timeout_cancels() {
    let (_browser, mut engine) = engine_for("<html><body></body></html>");
    engine
        .eval(
            "globalThis.fired = false;\
             var id = setTimeout(function () { fired = true; }, 0);\
             clearTimeout(id);",
        )
        .expect("schedule");
    engine.run_event_loop().expect("loop");
    assert_eq!(engine.eval("String(fired)").expect("read"), "false");
}

/// querySelector supports real selector syntax (descendant + compound), which
/// the previous `#id`/`.class`/`tag`-only matcher could not.
#[test]
fn query_selector_full_syntax() {
    let html = "<html><body>\
        <div class=\"outer\"><span class=\"leaf\" id=\"target\">x</span></div>\
        <span class=\"leaf\">y</span>\
        </body></html>";
    let (_browser, mut engine) = engine_for(html);

    // Descendant selector: only the span inside .outer.
    let tag = engine
        .eval(
            "var el = document.querySelector('.outer .leaf'); el ? el.getAttribute('id') : 'null'",
        )
        .expect("eval");
    assert_eq!(
        tag, "target",
        "descendant selector matched the nested .leaf"
    );

    // Compound selector span.leaf matches both; querySelectorAll returns 2.
    let count = engine
        .eval("String(document.querySelectorAll('span.leaf').length)")
        .expect("eval");
    assert_eq!(count, "2", "compound selector matched both spans");
}

/// textContent setter replaces children; getter concatenates descendant text.
#[test]
fn text_content_get_set() {
    let html = "<html><body><div id=\"a\"><span>one</span><span>two</span></div>\
        <div id=\"b\"></div></body></html>";
    let (_browser, mut engine) = engine_for(html);

    // Getter concatenates nested text in document order.
    assert_eq!(
        engine
            .eval("document.getElementById('a').textContent")
            .expect("eval"),
        "onetwo"
    );

    // Setter replaces children with a single text node.
    let result = engine
        .eval(
            "var b = document.getElementById('b');\
             b.textContent = 'hello world';\
             b.textContent",
        )
        .expect("eval");
    assert_eq!(result, "hello world");
}

/// setInterval repeats until its callback calls clearInterval.
#[test]
fn set_interval_repeats_until_cleared() {
    let (_browser, mut engine) = engine_for("<html><body></body></html>");
    engine
        .eval(
            "globalThis.n = 0;\
             globalThis.id = setInterval(function () { n += 1; if (n >= 3) clearInterval(id); }, 10);",
        )
        .expect("schedule");
    engine.run_event_loop().expect("loop");
    assert_eq!(
        engine.eval("String(n)").expect("read"),
        "3",
        "fired 3x then stopped"
    );
}

/// fetch() resolves to a Response whose text() yields the body (data: URL, so
/// the test stays offline). Chained .then microtasks run within the loop.
#[test]
fn fetch_resolves_body() {
    let (_browser, mut engine) = engine_for("<html><body></body></html>");
    engine
        .eval(
            "globalThis.out = null;\
             fetch('data:text/plain,hello%20world')\
               .then(function (r) { return r.text(); })\
               .then(function (t) { out = t; });",
        )
        .expect("fetch");
    engine.run_event_loop().expect("loop");
    assert_eq!(engine.eval("String(out)").expect("read"), "hello world");
}

/// fetch() rejects on an unsupported scheme; .catch handles it.
#[test]
fn fetch_rejects_to_catch() {
    let (_browser, mut engine) = engine_for("<html><body></body></html>");
    engine
        .eval(
            "globalThis.out = 'pending';\
             fetch('bogus://nope').then(function () { out = 'resolved'; })\
               .catch(function () { out = 'rejected'; });",
        )
        .expect("fetch");
    engine.run_event_loop().expect("loop");
    assert_eq!(engine.eval("out").expect("read"), "rejected");
}

/// element.focus()/blur(), document.activeElement, and tab-order navigation.
#[test]
fn focus_and_tab_order() {
    // Focusable: button#a, input#b, a#d. Not focusable: div#c.
    let html = "<html><body>\
        <button id=\"a\"></button><input id=\"b\"><div id=\"c\"></div><a id=\"d\" href=\"#\"></a>\
        </body></html>";
    let (_browser, mut engine) = engine_for(html);

    assert_eq!(
        engine
            .eval("document.activeElement ? 'some' : 'null'")
            .expect("x"),
        "null",
        "nothing focused initially"
    );

    engine
        .eval("document.getElementById('b').focus();")
        .expect("focus");
    assert_eq!(
        engine
            .eval("document.activeElement.getAttribute('id')")
            .expect("x"),
        "b"
    );

    // Tab forward from #b skips the non-focusable div and lands on <a>#d.
    assert_eq!(
        engine
            .eval("__valor_focusNextElement(true).getAttribute('id')")
            .expect("tab"),
        "d"
    );
    // Tab forward again wraps to the first focusable (#a).
    assert_eq!(
        engine
            .eval("__valor_focusNextElement(true).getAttribute('id')")
            .expect("tab"),
        "a"
    );

    engine.eval("document.activeElement.blur();").expect("blur");
    assert_eq!(
        engine
            .eval("document.activeElement ? 'some' : 'null'")
            .expect("x"),
        "null",
        "blur clears focus"
    );
}

/// innerHTML parses a fragment, replaces children, and the new nodes are
/// queryable + connected (orphan parse artifacts are not matched).
#[test]
fn inner_html_replaces_children() {
    let html = "<html><body><div id=\"host\"><span>old</span></div></body></html>";
    let (_browser, mut engine) = engine_for(html);

    engine
        .eval(
            "document.getElementById('host').innerHTML = \
             '<p class=\"a\">x</p><p class=\"a\">y</p>';",
        )
        .expect("set innerHTML");

    // The two new <p> are matchable; the old <span> is gone.
    assert_eq!(
        engine
            .eval("String(document.querySelectorAll('p.a').length)")
            .expect("q"),
        "2",
        "both parsed <p> are present"
    );
    assert_eq!(
        engine
            .eval("String(document.querySelectorAll('span').length)")
            .expect("q"),
        "0",
        "old child removed"
    );
    // Concatenated text reflects the new children, in order.
    assert_eq!(
        engine
            .eval("document.getElementById('host').textContent")
            .expect("t"),
        "xy"
    );
    // Orphan <body>/<html> from fragment parsing must NOT be matched.
    assert_eq!(
        engine
            .eval("String(document.querySelectorAll('body').length)")
            .expect("q"),
        "1",
        "fragment parse leaves no extra connected <body>"
    );
}
