//! End-to-end tests for the JavaScript Web APIs implemented on top of the
//! page host: `getComputedStyle` *used* values, `history` + `location`,
//! `IntersectionObserver`, `ResizeObserver`, `XMLHttpRequest`, and the real
//! Canvas 2D context.
//!
//! These run through the full `Page::load_html` pipeline (the same one the
//! browser uses), which installs the live-layout rect + used-value queries and
//! runs the observer pump after layout settles. Because the JS engine is
//! dropped once the load returns, each script records its results back into the
//! DOM (an attribute on `#out`), which the test then reads from the tree.
//!
//! Requires the `js` feature (V8). Without it, `Page::load_html` does not run
//! scripts and every assertion here would read an empty attribute.
#![cfg(feature = "js")]

use futures::stream;
use rewrite_core::NodeId;
use rewrite_html::NodeData;
use rewrite_page::Browser;

/// Load `html` (running its inline scripts through the host) and return the
/// value of `#out`'s `data-result` attribute — the channel each script uses to
/// report a result back to the test after the engine is gone.
fn run_and_read(html: &str) -> String {
    let browser = Browser::default();
    let page = browser.new_page_headless();
    page.load_html(stream::iter(vec![html.to_owned()]));
    read_attr(&page.tree, "out", "data-result")
}

/// Read the `attr` attribute of the first element with the given `id`.
fn read_attr(tree: &rewrite_html::DomTree, id: &str, attr: &str) -> String {
    for (idx, node) in tree.nodes.iter() {
        if let NodeData::Element { attributes, .. } = node {
            let is_match = attributes.iter().any(|(k, v)| {
                tree.interner.resolve(k) == "id" && v.as_ref() == id
            });
            if is_match {
                return tree
                    .node_attribute(NodeId(idx as u32), attr)
                    .map(|value| value.into_string())
                    .unwrap_or_default();
            }
        }
    }
    String::new()
}

// ============================================================================
// getComputedStyle — resolved (used) values
// ============================================================================

/// A percentage width resolves to a used px value against the viewport (800px):
/// `50%` of the 800px body → `400px`, not the cascaded `50%`.
#[test]
fn computed_style_width_is_used_px() {
    let html = "<html><head><style>html,body{margin:0;padding:0}\
        #t{width:50%;height:100px}</style></head><body>\
        <div id=\"t\"></div><div id=\"out\"></div>\
        <script>\
          var el = document.getElementById('t');\
          document.getElementById('out').setAttribute('data-result', getComputedStyle(el).width);\
        </script></body></html>";
    assert_eq!(run_and_read(html), "400px");
}

/// `padding` percentages and fixed values resolve to used px through the layout
/// resolver (padding percentages are relative to the *width* of the containing
/// block per CSS, so `10%` of 800 → `80px`).
#[test]
fn computed_style_padding_is_used_px() {
    let html = "<html><head><style>html,body{margin:0;padding:0}\
        #t{width:100px;padding-left:10%;padding-top:20px}</style></head><body>\
        <div id=\"t\"></div><div id=\"out\"></div>\
        <script>\
          var cs = getComputedStyle(document.getElementById('t'));\
          document.getElementById('out').setAttribute('data-result',\
            cs.paddingLeft + '|' + cs.getPropertyValue('padding-top'));\
        </script></body></html>";
    assert_eq!(run_and_read(html), "80px|20px");
}

/// Non-layout properties keep their cascaded value (color is serialized, not a
/// px used value).
#[test]
fn computed_style_nonlayout_stays_cascaded() {
    let html = "<html><head><style>#t{color:red}</style></head><body>\
        <div id=\"t\"></div><div id=\"out\"></div>\
        <script>\
          var c = getComputedStyle(document.getElementById('t')).color;\
          document.getElementById('out').setAttribute('data-result', c);\
        </script></body></html>";
    let result = run_and_read(html);
    assert!(
        result.contains("255") || result.contains("red"),
        "color kept its cascaded value; got {result:?}"
    );
}

// ============================================================================
// history + location
// ============================================================================

/// `history.pushState` updates `location.pathname` + `history.state` +
/// `history.length` without a navigation, and `back()` fires `popstate` with
/// the prior state.
#[test]
fn history_pushstate_and_popstate() {
    let html = "<html><body><div id=\"out\"></div><script>\
        var log = [];\
        window.addEventListener('popstate', function (e) { log.push('pop:' + JSON.stringify(e.state)); });\
        history.pushState({ n: 1 }, '', '/one');\
        log.push('path:' + location.pathname);\
        log.push('state:' + JSON.stringify(history.state));\
        log.push('len:' + history.length);\
        history.pushState({ n: 2 }, '', '/two');\
        history.back();\
        log.push('after:' + location.pathname);\
        document.getElementById('out').setAttribute('data-result', log.join(','));\
      </script></body></html>";
    let result = run_and_read(html);
    assert!(result.contains("path:/one"), "pushState set pathname; got {result}");
    assert!(result.contains("state:{\"n\":1}"), "history.state updated; got {result}");
    assert!(result.contains("len:2"), "history.length grew; got {result}");
    assert!(result.contains("pop:{\"n\":1}"), "back() fired popstate with prior state; got {result}");
    assert!(result.contains("after:/one"), "back() restored the previous URL; got {result}");
}

/// Setting `location.hash` fires `hashchange` and updates `location.hash`.
#[test]
fn location_hash_fires_hashchange() {
    let html = "<html><body><div id=\"out\"></div><script>\
        var fired = '';\
        window.addEventListener('hashchange', function () { fired = 'yes'; });\
        location.hash = 'section';\
        document.getElementById('out').setAttribute('data-result',\
          fired + '|' + location.hash);\
      </script></body></html>";
    assert_eq!(run_and_read(html), "yes|#section");
}

// ============================================================================
// IntersectionObserver
// ============================================================================

/// An element inside the 800x600 viewport reports as intersecting; the callback
/// fires with a full ratio.
#[test]
fn intersection_observer_reports_visible() {
    let html = "<html><head><style>html,body{margin:0;padding:0}\
        #t{width:100px;height:100px}</style></head><body>\
        <div id=\"t\"></div><div id=\"out\"></div>\
        <script>\
          var io = new IntersectionObserver(function (entries) {\
            var e = entries[0];\
            document.getElementById('out').setAttribute('data-result',\
              (e.isIntersecting ? 'in' : 'out') + '|' + Math.round(e.intersectionRatio));\
          });\
          io.observe(document.getElementById('t'));\
        </script></body></html>";
    assert_eq!(run_and_read(html), "in|1");
}

// ============================================================================
// ResizeObserver
// ============================================================================

/// A ResizeObserver fires with the observed element's content-box size.
#[test]
fn resize_observer_reports_content_rect() {
    let html = "<html><head><style>html,body{margin:0;padding:0}\
        #t{width:120px;height:40px}</style></head><body>\
        <div id=\"t\"></div><div id=\"out\"></div>\
        <script>\
          var ro = new ResizeObserver(function (entries) {\
            var r = entries[0].contentRect;\
            document.getElementById('out').setAttribute('data-result',\
              Math.round(r.width) + 'x' + Math.round(r.height));\
          });\
          ro.observe(document.getElementById('t'));\
        </script></body></html>";
    assert_eq!(run_and_read(html), "120x40");
}

// ============================================================================
// Canvas 2D
// ============================================================================

/// `fillRect` writes real pixels the offscreen buffer reads back via
/// `getImageData`, and `putImageData` round-trips.
#[test]
fn canvas_fillrect_and_getimagedata() {
    let html = "<html><body><canvas id=\"c\" width=\"20\" height=\"20\"></canvas>\
        <div id=\"out\"></div><script>\
          var ctx = document.getElementById('c').getContext('2d');\
          ctx.fillStyle = 'rgb(10, 200, 30)';\
          ctx.fillRect(2, 2, 5, 5);\
          var d = ctx.getImageData(3, 3, 1, 1).data;\
          var empty = ctx.getImageData(15, 15, 1, 1).data;\
          document.getElementById('out').setAttribute('data-result',\
            d[0] + ',' + d[1] + ',' + d[2] + ',' + d[3] + '|' + empty[3]);\
        </script></body></html>";
    assert_eq!(run_and_read(html), "10,200,30,255|0");
}

/// `measureText` returns a positive width proportional to the string length,
/// and `clearRect` erases previously-drawn pixels.
#[test]
fn canvas_measure_and_clear() {
    let html = "<html><body><canvas id=\"c\" width=\"30\" height=\"30\"></canvas>\
        <div id=\"out\"></div><script>\
          var ctx = document.getElementById('c').getContext('2d');\
          ctx.font = '20px sans-serif';\
          var w = ctx.measureText('hello').width;\
          ctx.fillStyle = '#ffffff';\
          ctx.fillRect(0, 0, 10, 10);\
          ctx.clearRect(0, 0, 10, 10);\
          var a = ctx.getImageData(5, 5, 1, 1).data[3];\
          document.getElementById('out').setAttribute('data-result',\
            (w > 0 ? 'pos' : 'zero') + '|' + a);\
        </script></body></html>";
    assert_eq!(run_and_read(html), "pos|0");
}

// ============================================================================
// XMLHttpRequest
// ============================================================================

/// An XHR against an unreachable URL still progresses through the readyState
/// machine to DONE and fires `error` (no network in the test harness). This
/// exercises open/send/readyState/onerror without depending on a live server.
#[test]
fn xhr_error_reaches_done() {
    let html = "<html><body><div id=\"out\"></div><script>\
        var xhr = new XMLHttpRequest();\
        var states = [];\
        xhr.onreadystatechange = function () { states.push(xhr.readyState); };\
        xhr.onerror = function () { states.push('err'); };\
        xhr.onloadend = function () {\
          document.getElementById('out').setAttribute('data-result', states.join(','));\
        };\
        xhr.open('GET', 'http://127.0.0.1:0/nope');\
        xhr.setRequestHeader('X-Test', '1');\
        xhr.send();\
      </script></body></html>";
    let result = run_and_read(html);
    // open() → readyState 1; the failed send drives it to 4, then error+loadend.
    assert!(result.starts_with('1'), "open() set readyState 1; got {result}");
    assert!(result.contains('4'), "reached DONE (4); got {result}");
    assert!(result.contains("err"), "onerror fired; got {result}");
}
