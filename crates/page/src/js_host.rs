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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
    state: RefCell<Option<Arc<LayoutState>>>,
}

impl LiveLayout {
    fn ensure(&self) -> Arc<LayoutState> {
        if let Some(state) = self.state.borrow().as_ref() {
            return state.clone();
        }
        // `LayoutState` is fully `&self` (lock-free invalidation — see Phase 1),
        // so the live view is shared as a bare `Arc` with no mutex: parallel
        // restyle can invalidate it concurrently with zero contention.
        let state = Arc::new(LayoutState::new(
            self.styler.clone(),
            self.db.clone(),
            self.viewport.0,
            self.viewport.1,
        ));
        // Lay out the DOM as it stands now, then start tracking mutations so
        // future reads stay correct without a full re-layout each call.
        state.finalize();
        self.subscriptions
            .add_subscriber(Box::new(LiveSubscriber(state.clone())));
        *self.state.borrow_mut() = Some(state.clone());
        state
    }

    fn rect(&self, node: NodeId) -> Option<[f32; 4]> {
        let state = self.ensure();
        let computed = state.get_node(node);
        let width = computed.width?; // no box → no rect (caller falls back to 0s)
        Some([
            computed.x.map_or(0.0, |v| v.to_f32()),
            computed.y.map_or(0.0, |v| v.to_f32()),
            width.to_f32(),
            computed.height.map_or(0.0, |v| v.to_f32()),
        ])
    }

    /// Resolve a box-model property (kebab-case `name`, e.g. `margin-top`) to
    /// its used px value via the layout resolver, for `getComputedStyle`.
    fn used_value(&self, node: NodeId, name: &str) -> Option<f32> {
        let prop_id = box_model_property_id(name)?;
        let state = self.ensure();
        state.used_property(node, &prop_id).map(|value| value.to_f32())
    }
}

/// Map a kebab-case box-model property name to its `PropertyId`. Only the
/// per-side margin/padding/border-width properties that
/// [`LayoutState::used_property`] can resolve are recognized.
fn box_model_property_id(name: &str) -> Option<PropertyId<'static>> {
    Some(match name {
        "margin-top" => PropertyId::MarginTop,
        "margin-right" => PropertyId::MarginRight,
        "margin-bottom" => PropertyId::MarginBottom,
        "margin-left" => PropertyId::MarginLeft,
        "padding-top" => PropertyId::PaddingTop,
        "padding-right" => PropertyId::PaddingRight,
        "padding-bottom" => PropertyId::PaddingBottom,
        "padding-left" => PropertyId::PaddingLeft,
        "border-top-width" => PropertyId::BorderTopWidth,
        "border-right-width" => PropertyId::BorderRightWidth,
        "border-bottom-width" => PropertyId::BorderBottomWidth,
        "border-left-width" => PropertyId::BorderLeftWidth,
        _ => return None,
    })
}

/// Forwards subscription events into a [`LiveLayout`]'s `LayoutState`. Holds a
/// bare `Arc` (no mutex): every `LayoutState` method is `&self` and invalidation
/// is lock-free, so concurrent notifies from a parallel restyle don't contend.
struct LiveSubscriber(Arc<LayoutState>);

impl Subscriber for LiveSubscriber {
    fn on_property(&self, node: NodeId, property: &Property<'static>) {
        self.0.on_property_change(node, property);
    }
    fn on_property_removed(&self, node: NodeId, prop_id: &PropertyId<'static>) {
        self.0.on_property_removed(node, prop_id);
    }
    fn on_dom(&self, update: DomBroadcast) {
        match update {
            DomBroadcast::CreateNode { node, parent } => self.0.on_node_created(node, parent),
            DomBroadcast::RemoveNode { node, parent } => self.0.on_node_removed(node, parent),
            DomBroadcast::MoveNode {
                node,
                old_parent,
                new_parent,
            } => {
                self.0.on_node_moved(node, old_parent, new_parent);
            }
        }
    }
    fn on_finalize(&self) {
        self.0.finalize();
    }
}

/// A desktop-Chrome `User-Agent`, matching the one the network layer sends.
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

/// Wall-clock ceiling for a page's whole JavaScript phase. Real-site bundles can
/// busy-loop or spin in their own scheduler against APIs we only approximate; a
/// watchdog terminates V8 past this so one page can never hang the engine. Set
/// well above an honest app's boot (sub-second for most) to avoid false cutoffs.
const JS_DEADLINE: Duration = Duration::from_secs(10);

/// How long the DOM may stay unchanged, *after the page has started building*,
/// before the quiescence watchdog cuts a still-running script. Generous enough
/// that a normal synchronous gap (a fetch round-trip, a chunk of compute between
/// renders) doesn't trip it, but far below [`JS_DEADLINE`] so a genuine spin is
/// reclaimed in ~1s instead of 10. Overridable via `VALOR_JS_IDLE_MS`.
static JS_IDLE: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
    let ms = std::env::var("VALOR_JS_IDLE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(700);
    Duration::from_millis(ms)
});

/// Execute `scripts` in document order, then re-finalize layout.
///
/// Best-effort: a failing engine, fetch, or individual script never aborts the
/// load — the page just renders whatever the successful scripts produced (or the
/// static HTML if none did).
pub(super) fn execute_scripts(page: &Page<'_>, scripts: Vec<ScriptSource>, base: Option<&Url>) {
    if scripts.is_empty() {
        return;
    }

    let prof = Profiler::start();

    // Resolve every source to text (external scripts fetched concurrently, order
    // preserved). Fetch on the page's runtime — `run_load`'s own `block_on` has
    // already returned, so this is sequential, not nested.
    let script_count = scripts.len();
    let texts = page.runtime.block_on(resolve_scripts(scripts));
    prof.mark("fetch_scripts");
    let total_bytes: usize = texts.iter().map(String::len).sum();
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
    prof.mark("engine_init");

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
    let live_used = live.clone();
    engine.set_rect_query(Box::new(move |node| live.rect(node)));
    // Back `getComputedStyle` layout properties with the same resolver, so
    // frameworks that read used values (e.g. width "200px", not "100%") work.
    engine.set_used_value_query(Box::new(move |node, name| live_used.used_value(node, name)));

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
    let interrupt_guard = engine.interrupt_flag();
    let activity = engine.dom_activity();
    let finished = Arc::new(AtomicBool::new(false));
    let watchdog = {
        let finished = finished.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + JS_DEADLINE;
            // Quiescence: once the page has started building (activity > 0) and
            // then the DOM stops changing for `JS_IDLE`, a still-running script
            // is spinning on its own bookkeeping (a scheduler/animation/retry
            // loop, or reconciliation that never commits) rather than producing
            // content — cut it now instead of waiting out the hard deadline. The
            // content built so far is already laid out below. Only arming after
            // the first mutation keeps us from cutting a slow boot mid-parse
            // (e.g. a large bundle that hasn't rendered its first node yet).
            let mut last_count = activity.as_ref().map_or(0, |a| a.load(Ordering::Relaxed));
            let mut last_change = Instant::now();
            let mut armed = last_count > 0;
            loop {
                if finished.load(Ordering::Relaxed) {
                    return;
                }
                let now = Instant::now();
                if let Some(activity) = activity.as_ref() {
                    let count = activity.load(Ordering::Relaxed);
                    if count != last_count {
                        last_count = count;
                        last_change = now;
                        armed = true;
                    }
                }
                let quiescent = armed && now.duration_since(last_change) >= *JS_IDLE;
                if now >= deadline || quiescent {
                    interrupt.store(true, Ordering::Relaxed);
                    watchdog_handle.terminate_execution();
                    std::thread::sleep(Duration::from_millis(5));
                } else {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        })
    };
    // Stop launching scripts once either the watchdog tripped (quiescence or
    // deadline, surfaced via the interrupt flag) or the hard ceiling is hit.
    let timed_out = || interrupt_guard.load(Ordering::Relaxed) || start.elapsed() >= JS_DEADLINE;

    // Browser-global bootstrap (window/location/navigator/console/…). Run after
    // attach_dom so it can extend the `document`/`Element` surface the engine's
    // own prelude installed.
    if let Err(err) = engine.eval(&bootstrap_js(base)) {
        debug_js(|| format!("bootstrap error: {err}"));
    }
    prof.mark("bootstrap");

    // Snapshot restyle counters so the delta across script execution + event
    // loop isolates *JS-induced* re-cascade from parse-time styling.
    let restyle_before = rewrite_css::restyle_prof::snapshot();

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
    prof.mark("eval_scripts");

    // Fire DOMContentLoaded / load for handlers the scripts registered, then
    // drain timers / microtasks / settled fetches (and any injected scripts).
    let _ = engine.eval("globalThis.__valor_fire_lifecycle && __valor_fire_lifecycle();");
    let _ = engine.run_event_loop();
    prof.mark("event_loop");
    let restyle_after = rewrite_css::restyle_prof::snapshot();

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
    // Apply any restyles still queued from the last mutations (coalesced — see
    // `Styler::flush_pending_restyles`), then resolve low-confidence rules and
    // lay everything out.
    page.styler.flush_pending_restyles();
    page.styler.flush();
    // JS-created replaced elements (`<img>`/`<svg>`) set their `width`/`height`/
    // `viewBox` attributes after the node was styled, so the parse-time
    // presentational-hint pass missed them (every React-rendered icon rendered
    // at width 0). Re-apply the hints over the settled tree, notifying layout,
    // before the finalize below lays them out.
    page.styler.apply_replaced_size_hints_all();
    page.subscriptions.notify_finalize();
    prof.mark("flush_finalize");

    // Layout has settled: run the observer pump so IntersectionObserver /
    // ResizeObserver callbacks fire against the final geometry, then drain the
    // microtasks/timers they schedule. Guarded by the same time budget so a
    // callback that re-observes in a loop can't spin past the deadline.
    if !timed_out() {
        let _ = engine.eval("globalThis.__valor_observers_pump && __valor_observers_pump();");
        let _ = engine.run_event_loop();
    }

    prof.report(script_count, total_bytes, restyle_before, restyle_after);
}

/// Phase-timer for the JS host, active only when `VALOR_JS_PROFILE` is set.
/// Records the wall time of each named phase relative to the previous mark, and
/// at the end prints a one-block breakdown including how much of the JS phase
/// was spent in synchronous per-mutation re-cascade (the restyle delta).
struct Profiler {
    on: bool,
    start: Instant,
    last: std::cell::Cell<Instant>,
    marks: std::cell::RefCell<Vec<(&'static str, Duration)>>,
}

impl Profiler {
    fn start() -> Self {
        let now = Instant::now();
        Self {
            on: std::env::var_os("VALOR_JS_PROFILE").is_some(),
            start: now,
            last: std::cell::Cell::new(now),
            marks: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn mark(&self, name: &'static str) {
        if !self.on {
            return;
        }
        let now = Instant::now();
        self.marks
            .borrow_mut()
            .push((name, now.duration_since(self.last.get())));
        self.last.set(now);
    }

    fn report(
        &self,
        scripts: usize,
        bytes: usize,
        before: (u64, u64, u64, u64),
        after: (u64, u64, u64, u64),
    ) {
        if !self.on {
            return;
        }
        let total = self.start.elapsed().as_secs_f64() * 1000.0;
        let (ns0, nodes0, calls0, m0) = before;
        let (ns1, nodes1, calls1, m1) = after;
        let restyle_ms = (ns1.saturating_sub(ns0)) as f64 / 1e6;
        let restyle_nodes = nodes1.saturating_sub(nodes0);
        let restyle_calls = calls1.saturating_sub(calls0);
        let match_attempts = m1.saturating_sub(m0);
        eprintln!(
            "[js-prof] {scripts} script(s), {} KiB total JS",
            bytes / 1024
        );
        for (name, dur) in self.marks.borrow().iter() {
            eprintln!(
                "[js-prof]   {name:<16} {:>9.1}ms",
                dur.as_secs_f64() * 1000.0
            );
        }
        eprintln!("[js-prof]   {:<16} {total:>9.1}ms", "TOTAL");
        eprintln!(
            "[js-prof]   restyle (within eval_scripts+event_loop): {restyle_ms:.1}ms \
             across {restyle_calls} call(s), {restyle_nodes} node-restyle(s), \
             {match_attempts} selector match-attempt(s)"
        );
    }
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
  // location + history are wired together so a same-document URL update
  // (pushState/replaceState, location.hash=, back/forward) keeps the two views
  // consistent and fires popstate/hashchange without a full navigation. A
  // cross-document navigation (assign/replace/reload to a different path) can't
  // actually load in this headless host, so it degrades to a same-document URL
  // rewrite (the SPA router that owns the page reacts to popstate either way).
  function parseHref(href) {
    var m = /^([a-zA-Z][a-zA-Z0-9+.-]*:)?(?:\/\/([^/?#]*))?([^?#]*)(\?[^#]*)?(#.*)?$/.exec(String(href)) || [];
    var host = m[2] || '';
    var hp = host.split(':');
    return {
      protocol: m[1] || 'https:', host: host, hostname: hp[0] || '', port: hp[1] || '',
      pathname: m[3] || '/', search: m[4] || '', hash: m[5] || ''
    };
  }
  function resolveHref(next) {
    next = String(next);
    if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(next) || next.indexOf('//') === 0) return next;
    var base = W.location.href;
    if (next.charAt(0) === '#') return base.replace(/#.*$/, '') + next;
    if (next.charAt(0) === '?') return base.replace(/[?#].*$/, '') + next;
    if (next.charAt(0) === '/') {
      var origin = base.match(/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\/[^/?#]*/);
      return (origin ? origin[0] : '') + next;
    }
    return base.replace(/[^/?#]*([?#].*)?$/, '') + next;
  }
  var locState = {
    href: u.href || 'about:blank', protocol: u.protocol || 'https:',
    host: u.host || '', hostname: u.hostname || '', port: u.port || '',
    pathname: u.pathname || '/', search: u.search || '', hash: u.hash || '',
    origin: u.origin || 'null'
  };
  // Apply a resolved absolute href to the location fields, firing hashchange
  // when only the fragment changed (never a cross-document load here).
  function applyLocation(href, fireHash) {
    var oldHref = locState.href;
    var parts = parseHref(href);
    locState.href = href; locState.protocol = parts.protocol; locState.host = parts.host;
    locState.hostname = parts.hostname; locState.port = parts.port;
    locState.pathname = parts.pathname; locState.search = parts.search; locState.hash = parts.hash;
    if (fireHash && oldHref.replace(/#.*$/, '') === href.replace(/#.*$/, '') && oldHref !== href) {
      var e = new W.Event('hashchange'); e.oldURL = oldHref; e.newURL = href;
      e.target = W; e.currentTarget = W; W.dispatchEvent(e);
    }
  }
  W.location = {
    get href() { return locState.href; },
    set href(v) { applyLocation(resolveHref(v), true); },
    get protocol() { return locState.protocol; }, set protocol(v) { locState.protocol = v; },
    get host() { return locState.host; }, get hostname() { return locState.hostname; },
    get port() { return locState.port; }, get origin() { return locState.origin; },
    get pathname() { return locState.pathname; },
    set pathname(v) { applyLocation(resolveHref(v), false); },
    get search() { return locState.search; },
    set search(v) { applyLocation(resolveHref(v.charAt(0) === '?' ? v : '?' + v), false); },
    get hash() { return locState.hash; },
    set hash(v) { applyLocation(resolveHref(v.charAt(0) === '#' ? v : '#' + v), true); },
    assign: function (url) { applyLocation(resolveHref(url), true); },
    replace: function (url) { applyLocation(resolveHref(url), true); },
    reload: function () {},
    toString: function () { return locState.href; }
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
  // A real session-history stack over the same-document location. pushState/
  // replaceState update the current URL + state; back/forward/go move the
  // cursor and fire popstate with the target entry's state (the SPA-router seam).
  var histStack = [{ state: null, url: locState.href }];
  var histIndex = 0;
  function firePopstate(state) {
    var e = new W.Event('popstate'); e.state = state; e.target = W; e.currentTarget = W;
    W.dispatchEvent(e);
  }
  W.history = {
    scrollRestoration: 'auto',
    get length() { return histStack.length; },
    get state() { return histStack[histIndex].state; },
    pushState: function (state, title, url) {
      var href = (url == null) ? locState.href : resolveHref(url);
      histStack.splice(histIndex + 1);
      histStack.push({ state: state == null ? null : state, url: href });
      histIndex = histStack.length - 1;
      applyLocation(href, false);
    },
    replaceState: function (state, title, url) {
      var href = (url == null) ? locState.href : resolveHref(url);
      histStack[histIndex] = { state: state == null ? null : state, url: href };
      applyLocation(href, false);
    },
    back: function () { this.go(-1); },
    forward: function () { this.go(1); },
    go: function (delta) {
      delta = delta | 0;
      if (delta === 0) { applyLocation(histStack[histIndex].url, false); return; }
      var target = histIndex + delta;
      if (target < 0 || target >= histStack.length) return;
      histIndex = target;
      var entry = histStack[histIndex];
      applyLocation(entry.url, true);
      firePopstate(entry.state);
    }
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
  // getComputedStyle is the real, styler-backed implementation from the DOM
  // prelude — do NOT define it here (this runs after and would clobber it).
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
    this.keys = function () { return this._p.map(function (e) { return e[0]; })[Symbol.iterator](); };
    this.values = function () { return this._p.map(function (e) { return e[1]; })[Symbol.iterator](); };
    this.entries = function () { return this._p.map(function (e) { return [e[0], e[1]]; })[Symbol.iterator](); };
    this[Symbol.iterator] = function () { return this.entries(); };
    this.sort = function () { this._p.sort(function (a, b) { return a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0; }); };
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
    this.keys = function () { return d.map(function (e) { return e[0]; })[Symbol.iterator](); };
    this.values = function () { return d.map(function (e) { return e[1]; })[Symbol.iterator](); };
    this.entries = function () { return d.map(function (e) { return [e[0], e[1]]; })[Symbol.iterator](); };
    this[Symbol.iterator] = function () { return this.entries(); };
  };
  W.Headers = function (init) {
    var m = {}; if (init) { for (var k in init) m[String(k).toLowerCase()] = init[k]; }
    this.get = function (k) { return m[String(k).toLowerCase()] || null; };
    this.set = function (k, v) { m[String(k).toLowerCase()] = v; };
    this.has = function (k) { return String(k).toLowerCase() in m; };
    this.append = function (k, v) { m[String(k).toLowerCase()] = v; };
    this.delete = function (k) { delete m[String(k).toLowerCase()]; };
    this.forEach = function (cb) { for (var k in m) cb(m[k], k); };
    this.keys = function () { return Object.keys(m)[Symbol.iterator](); };
    this.values = function () { return Object.keys(m).map(function (k) { return m[k]; })[Symbol.iterator](); };
    this.entries = function () { return Object.keys(m).map(function (k) { return [k, m[k]]; })[Symbol.iterator](); };
    this[Symbol.iterator] = function () { return this.entries(); };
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

  // --- custom elements registry (real, so SSR'd custom elements upgrade) ---
  // A no-op `define` was why framework-driven markup never came alive: elements
  // like GitHub's `<react-partial>` (and every Catalyst/Stimulus controller)
  // stayed inert SSR shells, so their JS-populated subtrees never rendered.
  // We register the definition, resolve `whenDefined`, and upgrade every already
  // -parsed matching element: reparent its prototype to the definition's, mark
  // it, and invoke `connectedCallback` (where hydration/wiring runs). The element
  // wrappers already chain to `HTMLElement.prototype`, and a definition class
  // `extends HTMLElement`, so DOM methods survive the prototype swap.
  W.customElements = (function () {
    var defs = {}, waiters = {};
    function upgradeOne(el, ctor) {
      if (!el || el.__ceUpgraded) return;
      el.__ceUpgraded = true;
      try { Object.setPrototypeOf(el, ctor.prototype); } catch (e) {}
      // Run observedAttributes callbacks for present attributes, then connect.
      try {
        var oa = ctor.observedAttributes;
        if (oa && typeof el.connectedCallback !== 'undefined' && el.getAttribute) {
          for (var k = 0; k < oa.length; k++) {
            var v = el.getAttribute(oa[k]);
            if (v !== null && typeof el.attributeChangedCallback === 'function') {
              try { el.attributeChangedCallback(oa[k], null, v); } catch (e) {}
            }
          }
        }
      } catch (e) {}
      try { if (typeof el.connectedCallback === 'function') el.connectedCallback(); } catch (e) {}
    }
    function upgradeAll(name, ctor) {
      try {
        var els = W.document.querySelectorAll(name);
        for (var i = 0; i < els.length; i++) upgradeOne(els[i], ctor);
      } catch (e) {}
    }
    return {
      define: function (name, ctor) {
        if (!name || !ctor || defs[name]) return;
        defs[name] = ctor;
        try { ctor.prototype.__ceName = name; } catch (e) {}
        upgradeAll(name, ctor);
        if (waiters[name]) { var ws = waiters[name]; delete waiters[name]; ws.forEach(function (r) { try { r(ctor); } catch (e) {} }); }
      },
      get: function (name) { return defs[name]; },
      getName: function (ctor) { for (var k in defs) if (defs[k] === ctor) return k; return null; },
      whenDefined: function (name) {
        if (defs[name]) return Promise.resolve(defs[name]);
        return new Promise(function (res) { (waiters[name] = waiters[name] || []).push(res); });
      },
      upgrade: function (root) {
        if (!root || !root.querySelectorAll) return;
        for (var name in defs) {
          try { var els = root.querySelectorAll(name); for (var i = 0; i < els.length; i++) upgradeOne(els[i], defs[name]); } catch (e) {}
        }
      }
    };
  })();
  // Node/Element/HTMLElement/Text/CharacterData are the real wrapper constructor
  // (set by the DOM prelude) so `instanceof` holds — don't overwrite them here.
  // Every concrete HTML*Element interface aliases the HTMLElement wrapper so that
  // `class Foo extends HTMLButtonElement {}` (Catalyst/Stimulus/web-component
  // controllers, ubiquitous on real sites) compiles instead of throwing
  // `HTMLButtonElement is not defined` and aborting the whole script module.
  [
    'HTMLAnchorElement','HTMLAreaElement','HTMLAudioElement','HTMLBaseElement',
    'HTMLQuoteElement','HTMLBodyElement','HTMLBRElement','HTMLButtonElement',
    'HTMLCanvasElement','HTMLTableCaptionElement','HTMLTableColElement',
    'HTMLDataElement','HTMLDataListElement','HTMLModElement','HTMLDetailsElement',
    'HTMLDialogElement','HTMLDivElement','HTMLDListElement','HTMLEmbedElement',
    'HTMLFieldSetElement','HTMLFormElement','HTMLHeadingElement','HTMLHeadElement',
    'HTMLHRElement','HTMLHtmlElement','HTMLIFrameElement','HTMLImageElement',
    'HTMLInputElement','HTMLLabelElement','HTMLLegendElement','HTMLLIElement',
    'HTMLLinkElement','HTMLMapElement','HTMLMenuElement','HTMLMetaElement',
    'HTMLMeterElement','HTMLObjectElement','HTMLOListElement','HTMLOptGroupElement',
    'HTMLOptionElement','HTMLOutputElement','HTMLParagraphElement','HTMLPictureElement',
    'HTMLPreElement','HTMLProgressElement','HTMLScriptElement','HTMLSelectElement',
    'HTMLSlotElement','HTMLSourceElement','HTMLSpanElement','HTMLStyleElement',
    'HTMLTableElement','HTMLTableSectionElement','HTMLTableCellElement',
    'HTMLTableRowElement','HTMLTemplateElement','HTMLTextAreaElement','HTMLTimeElement',
    'HTMLTitleElement','HTMLTrackElement','HTMLUListElement','HTMLVideoElement',
    'HTMLMediaElement','HTMLUnknownElement','SVGElement','SVGSVGElement'
  ].forEach(function (n) { if (!W[n]) W[n] = W.HTMLElement; });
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
