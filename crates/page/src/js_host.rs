//! JavaScript host integration (feature `js`).
//!
//! Runs a page's collected `<script>` sources through the V8-backed
//! [`rewrite_js::JsEngine`], wired to the same `DomTree`/`Styler`/`Subscriptions`
//! the rest of the page uses, then re-finalizes layout so JS-created DOM is laid
//! out. A `window`/`document` bootstrap supplies the common browser globals
//! (location, navigator, console, storage, rAF, lifecycle events) that real-site
//! scripts reference, so a framework can initialize without throwing on the
//! first missing global.

use lightningcss::properties::{Property, PropertyId};
use rewrite_core::{Database, DomBroadcast, NodeId, Subscriber, Subscriptions};
use rewrite_css::Styler;
use rewrite_js::JsEngine;
use rewrite_renderer::LayoutState;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use url::Url;

use super::{Page, ScriptSource};

/// A live layout view used to answer `getBoundingClientRect()` during JS.
///
/// Created lazily on the first geometry query (so a page that never measures
/// pays nothing): it lays out the current DOM once, then subscribes so later
/// mutations invalidate it incrementally and subsequent reads re-resolve only
/// what moved. Separate from whatever layout subscriber the embedder attaches
/// for painting — the JS host can't assume one exists during load.
struct LiveLayout {
    styler: Arc<Styler>,
    db: Arc<Database>,
    subscriptions: Arc<Subscriptions>,
    viewport: (u32, u32),
    state: RefCell<Option<Arc<Mutex<LayoutState>>>>,
}

impl LiveLayout {
    fn ensure(&self) -> Arc<Mutex<LayoutState>> {
        if let Some(state) = self.state.borrow().as_ref() {
            return state.clone();
        }
        let state = Arc::new(Mutex::new(LayoutState::new(
            self.styler.clone(),
            self.db.clone(),
            self.viewport.0,
            self.viewport.1,
        )));
        // Lay out the DOM as it stands now, then start tracking mutations so
        // future reads stay correct without a full re-layout each call.
        if let Ok(mut layout) = state.lock() {
            layout.finalize();
        }
        self.subscriptions
            .add_subscriber(Box::new(LiveSubscriber(state.clone())));
        *self.state.borrow_mut() = Some(state.clone());
        state
    }

    fn rect(&self, node: NodeId) -> Option<[f32; 4]> {
        let state = self.ensure();
        let layout = state.lock().ok()?;
        let computed = layout.get_node(node);
        let width = computed.width?; // no box → no rect (caller falls back to 0s)
        Some([
            computed.x.map_or(0.0, |v| v.to_f32()),
            computed.y.map_or(0.0, |v| v.to_f32()),
            width.to_f32(),
            computed.height.map_or(0.0, |v| v.to_f32()),
        ])
    }
}

/// Forwards subscription events into a [`LiveLayout`]'s `LayoutState` (locking
/// the shared state), mirroring how an embedder's layout subscriber is driven.
struct LiveSubscriber(Arc<Mutex<LayoutState>>);

impl Subscriber for LiveSubscriber {
    fn on_property(&self, node: NodeId, property: &Property<'static>) {
        if let Ok(mut layout) = self.0.lock() {
            layout.on_property_change(node, property);
        }
    }
    fn on_property_removed(&self, node: NodeId, prop_id: &PropertyId<'static>) {
        if let Ok(mut layout) = self.0.lock() {
            layout.on_property_removed(node, prop_id);
        }
    }
    fn on_dom(&self, update: DomBroadcast) {
        if let Ok(mut layout) = self.0.lock() {
            match update {
                DomBroadcast::CreateNode { node, parent } => layout.on_node_created(node, parent),
                DomBroadcast::RemoveNode { node, parent } => layout.on_node_removed(node, parent),
                DomBroadcast::MoveNode { node, old_parent, new_parent } => {
                    layout.on_node_moved(node, old_parent, new_parent);
                }
            }
        }
    }
    fn on_finalize(&self) {
        if let Ok(mut layout) = self.0.lock() {
            layout.finalize();
        }
    }
}

/// A desktop-Chrome `User-Agent`, matching the one the network layer sends.
const USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

/// Wall-clock ceiling for a page's whole JavaScript phase. Real-site bundles can
/// busy-loop or spin in their own scheduler against APIs we only approximate; a
/// watchdog terminates V8 past this so one page can never hang the engine. Set
/// well above an honest app's boot (sub-second for most) to avoid false cutoffs.
const JS_DEADLINE: Duration = Duration::from_secs(10);

/// Execute `scripts` in document order, then re-finalize layout.
///
/// Best-effort: a failing engine, fetch, or individual script never aborts the
/// load — the page just renders whatever the successful scripts produced (or the
/// static HTML if none did).
pub(super) fn execute_scripts(page: &Page<'_>, scripts: Vec<ScriptSource>, base: Option<&Url>) {
    if scripts.is_empty() {
        return;
    }

    // Resolve every source to text (external scripts fetched concurrently, order
    // preserved). Fetch on the page's runtime — `run_load`'s own `block_on` has
    // already returned, so this is sequential, not nested.
    let texts = page.runtime.block_on(resolve_scripts(scripts));
    debug_js(|| format!("{} script(s) to run", texts.len()));
    if texts.iter().all(|text| text.trim().is_empty()) {
        return;
    }

    let Ok(mut engine) = JsEngine::new() else {
        return;
    };
    if engine
        .attach_dom(
            page.tree.clone(),
            page.styler.clone(),
            page.subscriptions.clone(),
        )
        .is_err()
    {
        return;
    }
    // Resolve relative `<script src>` / `fetch()` targets against the document.
    engine.set_base_url(base.cloned());

    // Back `getBoundingClientRect()` / `offsetWidth` with a live layout view so
    // measurement-driven components (carousels, virtualized lists, popovers) see
    // real geometry instead of zeros. Lazily built on first use.
    let live = Rc::new(LiveLayout {
        styler: page.styler.clone(),
        db: page.db.clone(),
        subscriptions: page.subscriptions.clone(),
        viewport: page.viewport,
        state: RefCell::new(None),
    });
    engine.set_rect_query(Box::new(move |node| live.rect(node)));

    // Arm the runaway-script watchdog: a thread that, once the JS phase outlasts
    // `JS_DEADLINE`, sets the engine's interrupt flag (to stop the event loop
    // dispatching more work) AND keeps calling `terminate_execution` (to abort
    // whatever JS slice is in flight — termination is one-shot, so a runaway
    // scheduler that runs many slices needs both). Whatever DOM was built so far
    // still gets laid out below; the page just stops executing further JS.
    // `start` marks the JS-phase origin (after the network fetch above), so the
    // budget bounds execution, not download time.
    let start = Instant::now();
    let watchdog_handle = engine.isolate_handle();
    let interrupt = engine.interrupt_flag();
    let finished = Arc::new(AtomicBool::new(false));
    let watchdog = {
        let finished = finished.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + JS_DEADLINE;
            loop {
                if finished.load(Ordering::Relaxed) {
                    return;
                }
                if Instant::now() >= deadline {
                    interrupt.store(true, Ordering::Relaxed);
                    watchdog_handle.terminate_execution();
                    std::thread::sleep(Duration::from_millis(5));
                } else {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        })
    };
    let timed_out = || start.elapsed() >= JS_DEADLINE;

    // Browser-global bootstrap (window/location/navigator/console/…). Run after
    // attach_dom so it can extend the `document`/`Element` surface the engine's
    // own prelude installed.
    if let Err(err) = engine.eval(&bootstrap_js(base)) {
        debug_js(|| format!("bootstrap error: {err}"));
    }

    for (idx, text) in texts.iter().enumerate() {
        // Stop launching new scripts once the budget is blown — no point feeding
        // more source to an isolate the watchdog is busy terminating.
        if timed_out() {
            debug_js(|| format!("deadline before script[{idx}]; skipping rest"));
            break;
        }
        debug_js(|| format!("eval script[{idx}] ({} bytes)", text.len()));
        // A throw in one script must not stop the others (matches the browser).
        if let Err(err) = engine.eval(text) {
            debug_js(|| format!("script[{idx}] error: {err}"));
        }
    }

    // Fire DOMContentLoaded / load for handlers the scripts registered, then
    // drain timers / microtasks / settled fetches (and any injected scripts).
    let _ = engine.eval("globalThis.__valor_fire_lifecycle && __valor_fire_lifecycle();");
    let _ = engine.run_event_loop();

    // Disarm the watchdog and clear any pending termination.
    finished.store(true, Ordering::Relaxed);
    let _ = watchdog.join();
    engine.cancel_terminate();
    if Instant::now().saturating_duration_since(start) >= JS_DEADLINE {
        debug_js(|| "JS phase hit the deadline; terminated".to_owned());
    }

    // Resolve any low-confidence rules now matched on JS-created nodes, then lay
    // out everything JS created or changed: a fresh finalize over the (mutated)
    // tree. DOM/property broadcasts already updated subscribers incrementally;
    // the flush + finalize guarantee newly-attached subtrees get boxes.
    page.styler.flush();
    page.subscriptions.notify_finalize();
}

/// Emit a JS-host diagnostic line when `VALOR_JS_DEBUG` is set in the
/// environment. The closure builds the message lazily so it costs nothing when
/// debugging is off.
fn debug_js(message: impl FnOnce() -> String) {
    if std::env::var_os("VALOR_JS_DEBUG").is_some() {
        eprintln!("[js] {}", message());
    }
}

/// Resolve script sources to their text, fetching external scripts concurrently
/// while preserving document order. Failed fetches are dropped.
async fn resolve_scripts(scripts: Vec<ScriptSource>) -> Vec<String> {
    let futures = scripts.into_iter().map(|source| async move {
        match source {
            ScriptSource::Inline { text, .. } => Some(text),
            ScriptSource::External(url) => rewrite_net::fetch_text(&url).await.ok(),
        }
    });
    futures::future::join_all(futures)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// Build the bootstrap script: a `__valor_url` descriptor derived from `base`
/// followed by the static global-surface definitions.
fn bootstrap_js(base: Option<&Url>) -> String {
    let (href, origin, protocol, host, hostname, port, pathname, search, hash) = match base {
        Some(url) => {
            let hostname = url.host_str().unwrap_or("").to_owned();
            let port = url.port().map(|p| p.to_string()).unwrap_or_default();
            let host = if port.is_empty() {
                hostname.clone()
            } else {
                format!("{hostname}:{port}")
            };
            (
                url.as_str().to_owned(),
                url.origin().ascii_serialization(),
                format!("{}:", url.scheme()),
                host,
                hostname,
                port,
                url.path().to_owned(),
                url.query().map(|q| format!("?{q}")).unwrap_or_default(),
                url.fragment().map(|f| format!("#{f}")).unwrap_or_default(),
            )
        }
        None => (
            "about:blank".to_owned(),
            "null".to_owned(),
            "about:".to_owned(),
            String::new(),
            String::new(),
            String::new(),
            "/".to_owned(),
            String::new(),
            String::new(),
        ),
    };

    // `{:?}` on `&str` yields a valid JS string literal here: URL components are
    // ASCII (percent-encoded), so no `\u{..}` escapes (which JS would reject).
    let header = format!(
        "globalThis.__valor_url={{href:{href:?},origin:{origin:?},protocol:{protocol:?},\
         host:{host:?},hostname:{hostname:?},port:{port:?},pathname:{pathname:?},\
         search:{search:?},hash:{hash:?},ua:{USER_AGENT:?}}};\n"
    );
    format!("{header}{BOOTSTRAP_JS}")
}

/// The static portion of the bootstrap: defines `window`, `location`,
/// `navigator`, `console`, storage, animation frames, `matchMedia`,
/// `getComputedStyle`, a window/document event registry, and `document`
/// conveniences. Reads `globalThis.__valor_url` for page-specific values.
const BOOTSTRAP_JS: &str = r#"
(function () {
  var W = globalThis;
  W.window = W; W.self = W; W.top = W; W.parent = W; W.frames = W;
  var u = W.__valor_url || {};
  W.location = {
    href: u.href || 'about:blank', protocol: u.protocol || 'https:',
    host: u.host || '', hostname: u.hostname || '', port: u.port || '',
    pathname: u.pathname || '/', search: u.search || '', hash: u.hash || '',
    origin: u.origin || 'null',
    assign: function () {}, replace: function () {}, reload: function () {},
    toString: function () { return this.href; }
  };
  W.navigator = {
    userAgent: u.ua || 'Mozilla/5.0', appName: 'Netscape', appVersion: '5.0',
    appCodeName: 'Mozilla', platform: 'MacIntel', vendor: 'Google Inc.',
    product: 'Gecko', productSub: '20030107', language: 'en-US',
    languages: ['en-US', 'en'], onLine: true, cookieEnabled: true,
    doNotTrack: null, hardwareConcurrency: 8, deviceMemory: 8, maxTouchPoints: 0,
    webdriver: false, javaEnabled: function () { return false; },
    sendBeacon: function () { return true; }
  };
  W.screen = {
    width: 1280, height: 800, availWidth: 1280, availHeight: 800,
    colorDepth: 24, pixelDepth: 24,
    orientation: { type: 'landscape-primary', angle: 0,
                   addEventListener: function () {}, removeEventListener: function () {} }
  };
  W.history = {
    length: 1, scrollRestoration: 'auto', state: null,
    pushState: function () {}, replaceState: function () {},
    back: function () {}, forward: function () {}, go: function () {}
  };
  W.devicePixelRatio = 1;
  W.innerWidth = 1280; W.innerHeight = 800; W.outerWidth = 1280; W.outerHeight = 800;
  W.pageXOffset = 0; W.pageYOffset = 0; W.scrollX = 0; W.scrollY = 0;
  W.screenX = 0; W.screenY = 0; W.screenLeft = 0; W.screenTop = 0;
  function storage() {
    var m = {};
    return {
      getItem: function (k) { k = String(k); return Object.prototype.hasOwnProperty.call(m, k) ? m[k] : null; },
      setItem: function (k, v) { m[String(k)] = String(v); },
      removeItem: function (k) { delete m[String(k)]; },
      clear: function () { m = {}; },
      key: function (i) { return Object.keys(m)[i] || null; },
      get length() { return Object.keys(m).length; }
    };
  }
  W.localStorage = storage(); W.sessionStorage = storage();
  if (!W.console) W.console = {};
  ['log','warn','error','info','debug','trace','dir','dirxml','group','groupCollapsed',
   'groupEnd','table','assert','count','countReset','time','timeEnd','timeLog','clear'
  ].forEach(function (m) { if (!W.console[m]) W.console[m] = function () {}; });
  W.requestAnimationFrame = function (cb) { return setTimeout(function () { try { cb(Date.now()); } catch (e) {} }, 16); };
  W.cancelAnimationFrame = function (id) { clearTimeout(id); };
  W.requestIdleCallback = function (cb) {
    return setTimeout(function () { try { cb({ didTimeout: false, timeRemaining: function () { return 50; } }); } catch (e) {} }, 1);
  };
  W.cancelIdleCallback = function (id) { clearTimeout(id); };
  W.matchMedia = function (q) {
    return { matches: false, media: String(q), onchange: null,
             addListener: function () {}, removeListener: function () {},
             addEventListener: function () {}, removeEventListener: function () {},
             dispatchEvent: function () { return false; } };
  };
  W.getComputedStyle = function () {
    return new Proxy({}, { get: function (t, p) {
      if (p === 'getPropertyValue') return function () { return ''; };
      return '';
    } });
  };
  W.scrollTo = function () {}; W.scroll = function () {}; W.scrollBy = function () {};
  W.alert = function () {}; W.confirm = function () { return false; }; W.prompt = function () { return null; };
  W.open = function () { return null; }; W.close = function () {}; W.print = function () {};
  W.focus = function () {}; W.blur = function () {}; W.stop = function () {};
  W.btoa = function (s) { return s; }; W.atob = function (s) { return s; };
  W.structuredClone = function (o) { try { return JSON.parse(JSON.stringify(o)); } catch (e) { return o; } };

  W.Event = function (type, opts) {
    opts = opts || {};
    this.type = String(type); this.bubbles = !!opts.bubbles; this.cancelable = !!opts.cancelable;
    this.composed = !!opts.composed; this.defaultPrevented = false;
    this.target = null; this.currentTarget = null; this.timeStamp = 0;
    this.eventPhase = 0; this.isTrusted = false;
    this.preventDefault = function () { this.defaultPrevented = true; };
    this.stopPropagation = function () {}; this.stopImmediatePropagation = function () {};
  };
  W.CustomEvent = function (type, opts) { W.Event.call(this, type, opts); this.detail = (opts && opts.detail) || null; };

  var winL = {}, docL = {};
  function on(map) { return function (t, f) { if (!f) return; t = String(t); (map[t] = map[t] || []).push(f); }; }
  function off(map) { return function (t, f) { t = String(t); if (map[t]) map[t] = map[t].filter(function (g) { return g !== f; }); }; }
  function fire(map, type, ev) { (map[type] || []).slice().forEach(function (f) { try { f.call(ev.currentTarget, ev); } catch (e) {} }); }
  W.addEventListener = on(winL); W.removeEventListener = off(winL);
  W.dispatchEvent = function (ev) { ev.currentTarget = W; fire(winL, ev.type, ev); return !ev.defaultPrevented; };

  var D = W.document;
  D.addEventListener = on(docL); D.removeEventListener = off(docL);
  D.dispatchEvent = function (ev) { ev.currentTarget = D; fire(docL, ev.type, ev); return !ev.defaultPrevented; };
  D.readyState = 'interactive';
  D.cookie = ''; if (!('title' in D)) D.title = '';
  D.referrer = ''; D.URL = W.location.href; D.documentURI = W.location.href;
  D.domain = W.location.hostname; D.characterSet = 'UTF-8'; D.charset = 'UTF-8'; D.compatMode = 'CSS1Compat';
  D.hidden = false; D.visibilityState = 'visible';
  // documentElement/head/createComment/createElementNS/createDocumentFragment/
  // getElementsBy* are real, defined by the DOM prelude — don't override them.
  D.write = function () {}; D.writeln = function () {}; D.open = function () {}; D.close = function () {};
  D.execCommand = function () { return false; };
  D.hasFocus = function () { return true; };

  // --- URL / URLSearchParams (real enough for routing logic) ---
  W.URLSearchParams = function (init) {
    var p = [];
    if (typeof init === 'string') {
      init.replace(/^\?/, '').split('&').forEach(function (kv) {
        if (!kv) return; var i = kv.indexOf('=');
        var k = i < 0 ? kv : kv.slice(0, i); var v = i < 0 ? '' : kv.slice(i + 1);
        try { p.push([decodeURIComponent(k), decodeURIComponent(v.replace(/\+/g, ' '))]); } catch (e) { p.push([k, v]); }
      });
    }
    this._p = p;
    this.get = function (k) { for (var i = 0; i < this._p.length; i++) if (this._p[i][0] === k) return this._p[i][1]; return null; };
    this.getAll = function (k) { return this._p.filter(function (e) { return e[0] === k; }).map(function (e) { return e[1]; }); };
    this.has = function (k) { return this.get(k) !== null; };
    this.set = function (k, v) { this.delete(k); this._p.push([String(k), String(v)]); };
    this.append = function (k, v) { this._p.push([String(k), String(v)]); };
    this.delete = function (k) { this._p = this._p.filter(function (e) { return e[0] !== k; }); };
    this.forEach = function (cb) { this._p.forEach(function (e) { cb(e[1], e[0]); }); };
    this.keys = function () { return this._p.map(function (e) { return e[0]; }); };
    this.values = function () { return this._p.map(function (e) { return e[1]; }); };
    this.toString = function () { return this._p.map(function (e) { return encodeURIComponent(e[0]) + '=' + encodeURIComponent(e[1]); }).join('&'); };
  };
  W.URL = function (url, base) {
    url = String(url);
    if (base && url.indexOf('://') < 0) {
      var b = String(base); var bi = b.indexOf('://');
      if (url.charAt(0) === '/') { var s = b.indexOf('/', bi < 0 ? 0 : bi + 3); url = (s < 0 ? b : b.slice(0, s)) + url; }
      else { url = b.replace(/[^/]*$/, '') + url; }
    }
    var m = /^([a-zA-Z][a-zA-Z0-9+.-]*:)?(?:\/\/([^/?#]*))?([^?#]*)(\?[^#]*)?(#.*)?$/.exec(url) || [];
    this.href = url; this.protocol = m[1] || 'https:';
    var host = m[2] || ''; this.host = host;
    var hp = host.split(':'); this.hostname = hp[0] || ''; this.port = hp[1] || '';
    this.pathname = m[3] || '/'; this.search = m[4] || ''; this.hash = m[5] || '';
    this.origin = this.protocol + '//' + host; this.username = ''; this.password = '';
    this.searchParams = new W.URLSearchParams(this.search);
    this.toString = function () { return this.href; };
  };
  W.URL.createObjectURL = function () { return 'blob:null/0'; };
  W.URL.revokeObjectURL = function () {};

  // --- Blob / File / FormData / Headers ---
  W.Blob = function (parts, opts) {
    this.size = 0; this.type = (opts && opts.type) || '';
    this.slice = function () { return new W.Blob([], opts); };
    this.text = function () { return Promise.resolve(''); };
    this.arrayBuffer = function () { return Promise.resolve(new ArrayBuffer(0)); };
  };
  W.File = function (parts, name, opts) { W.Blob.call(this, parts, opts); this.name = String(name); this.lastModified = 0; };
  W.FormData = function () {
    var d = [];
    this.append = function (k, v) { d.push([String(k), v]); };
    this.get = function (k) { for (var i = 0; i < d.length; i++) if (d[i][0] === k) return d[i][1]; return null; };
    this.getAll = function (k) { return d.filter(function (e) { return e[0] === k; }).map(function (e) { return e[1]; }); };
    this.has = function (k) { return this.get(k) !== null; };
    this.set = function (k, v) { this.delete(k); d.push([String(k), v]); };
    this.delete = function (k) { d = d.filter(function (e) { return e[0] !== k; }); };
    this.forEach = function (cb) { d.forEach(function (e) { cb(e[1], e[0]); }); };
  };
  W.Headers = function (init) {
    var m = {}; if (init) { for (var k in init) m[String(k).toLowerCase()] = init[k]; }
    this.get = function (k) { return m[String(k).toLowerCase()] || null; };
    this.set = function (k, v) { m[String(k).toLowerCase()] = v; };
    this.has = function (k) { return String(k).toLowerCase() in m; };
    this.append = function (k, v) { m[String(k).toLowerCase()] = v; };
    this.delete = function (k) { delete m[String(k).toLowerCase()]; };
    this.forEach = function (cb) { for (var k in m) cb(m[k], k); };
  };

  // --- PerformanceObserver only (Mutation/Resize/Intersection are real, and
  //     defined by the DOM prelude — do NOT redefine them here or the stub
  //     would clobber the working implementation). ---
  W.PerformanceObserver = function () {
    this.observe = function () {}; this.disconnect = function () {}; this.takeRecords = function () { return []; };
  };

  // --- Encoding ---
  W.TextEncoder = function () {
    this.encoding = 'utf-8';
    this.encode = function (s) { s = String(s); var a = new Uint8Array(s.length); for (var i = 0; i < s.length; i++) a[i] = s.charCodeAt(i) & 255; return a; };
  };
  W.TextDecoder = function () {
    this.decode = function (a) { if (!a) return ''; var u = a.buffer ? new Uint8Array(a.buffer) : new Uint8Array(a); var s = ''; for (var i = 0; i < u.length; i++) s += String.fromCharCode(u[i]); return s; };
  };

  // --- performance / crypto ---
  // `now()` MUST advance monotonically: real-world code busy-waits / time-slices
  // on it (e.g. `while (performance.now() < deadline)`, React's scheduler), and a
  // constant value makes those loops spin forever. Back it with the real clock.
  var perfOrigin = Date.now();
  W.performance = {
    now: function () { return Date.now() - perfOrigin; }, timeOrigin: perfOrigin,
    mark: function () {}, measure: function () {},
    clearMarks: function () {}, clearMeasures: function () {}, getEntriesByType: function () { return []; },
    getEntriesByName: function () { return []; }, getEntries: function () { return []; }, timing: {}, navigation: { type: 0 }
  };
  W.crypto = W.crypto || {
    getRandomValues: function (a) { for (var i = 0; i < a.length; i++) a[i] = (i * 2654435761) >>> 24; return a; },
    randomUUID: function () { return '00000000-0000-4000-8000-000000000000'; }, subtle: {}
  };

  // --- network / worker stubs (XMLHttpRequest is real, from the DOM prelude) ---
  W.WebSocket = function () { this.send = function () {}; this.close = function () {}; this.addEventListener = function () {}; this.removeEventListener = function () {}; this.readyState = 3; };
  W.Worker = function () { this.postMessage = function () {}; this.terminate = function () {}; this.addEventListener = function () {}; };
  W.AbortController = function () { this.signal = { aborted: false, addEventListener: function () {}, removeEventListener: function () {} }; this.abort = function () { this.signal.aborted = true; }; };
  W.AbortSignal = { timeout: function () { return { aborted: false, addEventListener: function () {}, removeEventListener: function () {} }; }, abort: function () { return { aborted: true }; } };

  // --- custom elements + DOM constructors (for instanceof / registration) ---
  W.customElements = { define: function () {}, get: function () {}, whenDefined: function () { return Promise.resolve(); }, upgrade: function () {} };
  // Node/Element/HTMLElement/Text/CharacterData are the real wrapper constructor
  // (set by the DOM prelude) so `instanceof` holds — don't overwrite them here.
  W.HTMLDivElement = W.HTMLElement; W.HTMLSpanElement = W.HTMLElement;
  W.HTMLDocument = function () {}; W.Document = function () {}; W.DocumentFragment = function () {};
  W.Comment = function () {}; W.Window = function () {}; W.EventTarget = function () {};
  W.DOMParser = function () { this.parseFromString = function () { return W.document; }; };
  W.XMLSerializer = function () { this.serializeToString = function () { return ''; }; };
  W.MessageChannel = function () { var port = { postMessage: function () {}, onmessage: null, addEventListener: function () {}, removeEventListener: function () {}, close: function () {}, start: function () {} }; this.port1 = port; this.port2 = port; };
  W.queueMicrotask = W.queueMicrotask || function (fn) { Promise.resolve().then(fn); };
  W.reportError = function () {};
  if (W.navigator) {
    W.navigator.serviceWorker = { register: function () { return Promise.reject(new Error('no sw')); }, addEventListener: function () {}, controller: null };
    W.navigator.clipboard = { writeText: function () { return Promise.resolve(); }, readText: function () { return Promise.resolve(''); } };
    W.navigator.geolocation = { getCurrentPosition: function () {}, watchPosition: function () {} };
    W.navigator.permissions = { query: function () { return Promise.resolve({ state: 'denied', addEventListener: function () {} }); } };
  }

  W.__valor_fire_lifecycle = function () {
    D.readyState = 'interactive';
    var e1 = new W.Event('DOMContentLoaded'); e1.target = D; e1.currentTarget = D; fire(docL, 'DOMContentLoaded', e1);
    D.readyState = 'complete';
    var e2 = new W.Event('readystatechange'); e2.target = D; e2.currentTarget = D; fire(docL, 'readystatechange', e2);
    var e3 = new W.Event('load'); e3.target = W; e3.currentTarget = W; fire(winL, 'load', e3);
    var e4 = new W.Event('load'); e4.target = D; e4.currentTarget = D; fire(docL, 'load', e4);
    var e5 = new W.Event('pageshow'); e5.target = W; e5.currentTarget = W; fire(winL, 'pageshow', e5);
  };
})();
"#;
