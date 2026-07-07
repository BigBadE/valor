//! JavaScript engine (V8) for the Valor browser engine.
//!
//! Tier 2 foundation: embed V8, run scripts, and (incrementally) expose DOM
//! bindings wired to the engine's mutation seam so script-driven DOM/style
//! changes flow into incremental restyle + relayout.

use anyhow::{Result, anyhow};
use rewrite_core::{NodeId, Subscriptions};
use rewrite_css::Styler;
use rewrite_html::DomTree;
use rewrite_net::fetch_str;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::runtime::Runtime;
use url::Url;
use v8::{Context, ContextScope, CreateParams, Global, Isolate, Local, OwnedIsolate, Script};

mod dom;

use dom::PendingScript;
pub use dom::{DomBindings, RectQuery, UsedValueQuery};

/// Render `text` as a double-quoted JavaScript string literal (escaping quotes,
/// backslashes, and newlines) for safe interpolation into evaluated source.
fn js_string_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(character),
        }
    }
    out.push('"');
    out
}

/// Initialize the V8 platform exactly once per process.
fn init_platform() {
    static START: Once = Once::new();
    START.call_once(|| {
        let platform = v8::new_default_platform(0, false).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
}

/// A V8-backed JavaScript engine bound to a single isolate + context.
pub struct JsEngine {
    /// Owned isolate, pinned so `Global<Context>`'s raw pointer stays valid.
    isolate: Pin<Box<OwnedIsolate>>,
    /// The persistent global context scripts run in.
    context: Global<Context>,
    /// DOM bindings backing store. Held so the raw pointer handed to V8's native
    /// callbacks stays valid for the engine's lifetime (the heap allocation does
    /// not move when the `Box` is stored here).
    bindings: Option<Box<DomBindings>>,
    /// Runtime used to drive `fetch()` requests synchronously inside the event
    /// loop (the engine presents a blocking API to its single-threaded caller).
    runtime: Runtime,
    /// Cooperative interrupt flag. A watchdog sets it to stop the event loop
    /// promptly once a JS time budget is exceeded — `terminate_execution` only
    /// aborts a *single* JS slice, but a runaway scheduler runs many slices, so
    /// the loop must also bail on this flag rather than keep dispatching work.
    interrupt: Arc<AtomicBool>,
}

impl JsEngine {
    /// Create a new engine: V8 platform + isolate + a fresh global context.
    ///
    /// # Errors
    /// Returns an error if context creation fails.
    pub fn new() -> Result<Self> {
        init_platform();

        let mut isolate = Box::pin(Isolate::new(CreateParams::default()));
        let context = {
            // SAFETY: the isolate is pinned in a Box and never moved; taking a
            // mutable reference through the pin is sound for scope creation.
            let isolate_mut = unsafe { isolate.as_mut().get_unchecked_mut() };
            // Drain microtasks (promise reactions) only on an explicit checkpoint,
            // so the event loop controls async ordering deterministically.
            isolate_mut.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
            v8::scope!(let scope, isolate_mut);
            let ctx: Local<Context> = Context::new(scope, Default::default());
            Global::new(scope, ctx)
        };

        let runtime = Runtime::new().map_err(|err| anyhow!("failed to create runtime: {err}"))?;

        Ok(Self {
            isolate,
            context,
            bindings: None,
            runtime,
            interrupt: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Attach a page's DOM to this engine: install the native `__valor_*`
    /// functions and the `document`/`Element` JS prelude. After this, scripts can
    /// query and mutate the DOM, and mutations flow into incremental relayout.
    ///
    /// # Errors
    /// Returns an error if the DOM prelude fails to execute.
    pub fn attach_dom(
        &mut self,
        tree: Arc<DomTree>,
        styler: Arc<Styler>,
        subscriptions: Arc<Subscriptions>,
    ) -> Result<()> {
        let bindings = Box::new(DomBindings::new(tree, styler, subscriptions));
        let bindings_ptr: *const DomBindings = &*bindings;
        // Keep the box alive for the engine's lifetime before exposing its
        // pointer to V8 callbacks.
        self.bindings = Some(bindings);

        // SAFETY: the isolate is pinned and re-entered only for the install.
        let isolate_mut = unsafe { self.isolate.as_mut().get_unchecked_mut() };
        unsafe { isolate_mut.enter() };
        dom::install(isolate_mut, &self.context, bindings_ptr);
        // SAFETY: balances the matching `enter` above.
        unsafe { isolate_mut.exit() };

        self.eval(dom::DOM_PRELUDE).map(drop)
    }

    /// Set the page base URL used to resolve relative `<script src>` and
    /// `fetch()` targets. Requires [`Self::attach_dom`] first (no-op otherwise).
    pub fn set_base_url(&mut self, base: Option<Url>) {
        if let Some(bindings) = self.bindings.as_deref() {
            bindings.set_base(base);
        }
    }

    /// Install the live-layout geometry source backing `getBoundingClientRect`.
    /// Requires [`Self::attach_dom`] first (no-op otherwise).
    pub fn set_rect_query(&mut self, query: RectQuery) {
        if let Some(bindings) = self.bindings.as_deref() {
            bindings.set_rect_query(query);
        }
    }

    /// Install the used-value source backing `getComputedStyle` for box-model
    /// layout properties (margin/padding/border-width). Requires
    /// [`Self::attach_dom`] first (no-op otherwise).
    pub fn set_used_value_query(&mut self, query: UsedValueQuery) {
        if let Some(bindings) = self.bindings.as_deref() {
            bindings.set_used_value_query(query);
        }
    }

    /// A thread-safe handle to this engine's isolate. Its
    /// [`v8::IsolateHandle::terminate_execution`] can be called from a watchdog
    /// thread to abort a runaway script (a real-site bundle can spin forever),
    /// bounding total JS time so the engine degrades to "render what completed"
    /// instead of hanging. Pair with [`Self::cancel_terminate`] afterward.
    pub fn isolate_handle(&self) -> v8::IsolateHandle {
        self.isolate.thread_safe_handle()
    }

    /// A shared interrupt flag for this engine's event loop. A watchdog sets it
    /// (alongside [`v8::IsolateHandle::terminate_execution`]) to stop the loop
    /// dispatching further timers / microtasks / injected scripts once a time
    /// budget is exceeded — necessary because termination only aborts one slice.
    pub fn interrupt_flag(&self) -> Arc<AtomicBool> {
        self.interrupt.clone()
    }

    /// A shared handle to the DOM content-mutation counter, for a quiescence
    /// watchdog: when this stops advancing the page has stopped building, so a
    /// still-running script is spinning and can be cut early. `None` until
    /// [`Self::attach_dom`] has run. See [`DomBindings`].
    pub fn dom_activity(&self) -> Option<Arc<std::sync::atomic::AtomicU64>> {
        self.bindings.as_deref().map(DomBindings::activity_counter)
    }

    /// Clear a pending termination requested via [`Self::isolate_handle`], so the
    /// isolate can run JS again. No-op if execution was not terminated.
    pub fn cancel_terminate(&mut self) {
        // SAFETY: the isolate is pinned and only re-entered for this call.
        let isolate_mut = unsafe { self.isolate.as_mut().get_unchecked_mut() };
        isolate_mut.cancel_terminate_execution();
    }

    /// Dispatch a DOM event of `event_type` to `node`, running registered
    /// listeners through the capture → target → bubble phases. Returns `false`
    /// if a listener called `preventDefault()` (i.e. the default action should be
    /// cancelled), `true` otherwise. Requires [`Self::attach_dom`] first.
    ///
    /// # Errors
    /// Returns an error if event dispatch raises an uncaught exception.
    pub fn dispatch_event(&mut self, node: NodeId, event_type: &str) -> Result<bool> {
        let script = format!(
            "__valor_dispatch({}, {})",
            node.0,
            js_string_literal(event_type)
        );
        Ok(self.eval(&script)? == "true")
    }

    /// Run the event loop to completion: repeatedly drain the microtask queue
    /// (promise reactions, `queueMicrotask`) and then fire the next-due
    /// `setTimeout` callback, until both are empty. This is how async work
    /// scheduled by scripts actually executes.
    ///
    /// Timers fire in logical order (earliest delay first, then insertion order)
    /// rather than against a wall clock — suitable for headless/deterministic
    /// runs. A fired callback may schedule more work; a fixed budget bounds
    /// runaway `setTimeout(f, 0)` chains.
    ///
    /// # Errors
    /// Currently infallible, but returns `Result` for forward compatibility.
    pub fn run_event_loop(&mut self) -> Result<()> {
        // SAFETY: the isolate is pinned and re-entered for the loop, then exited.
        let isolate_mut = unsafe { self.isolate.as_mut().get_unchecked_mut() };
        unsafe { isolate_mut.enter() };
        Self::run_loop_impl(
            isolate_mut,
            &self.context,
            self.bindings.as_deref(),
            &self.runtime,
            &self.interrupt,
        );
        // SAFETY: balances the matching `enter` above.
        unsafe { isolate_mut.exit() };
        // Task boundary: flush restyles queued by timer/microtask callbacks.
        if let Some(bindings) = self.bindings.as_deref() {
            bindings.flush_styles();
        }
        Ok(())
    }

    fn run_loop_impl(
        isolate_mut: &mut Isolate,
        context: &Global<Context>,
        bindings: Option<&DomBindings>,
        runtime: &Runtime,
        interrupt: &AtomicBool,
    ) {
        // Bounds pathological self-rescheduling timer/fetch chains.
        let mut budget = 100_000u32;
        loop {
            // 0. Bail immediately if the watchdog tripped the time budget — a
            // runaway scheduler reschedules endlessly, so terminating one slice
            // is not enough; the loop itself must stop dispatching.
            if interrupt.load(Ordering::Relaxed) {
                break;
            }
            // 1. Drain microtasks (promise reactions) before the next macrotask.
            {
                v8::scope!(let scope, isolate_mut);
                let local_context: Local<Context> = Local::new(scope, context);
                let scope = &mut ContextScope::new(scope, local_context);
                scope.perform_microtask_checkpoint();
            }

            let Some(bindings) = bindings else {
                break;
            };
            if budget == 0 {
                break;
            }

            // 2. Run any newly-connected `<script>` (dynamic injection — the SPA
            // main-bundle mechanism). Drained before timers so an injected
            // bundle boots before the callbacks it schedules run.
            if let Some(script) = bindings.take_script() {
                budget -= 1;
                // An external injected `<script>` fires `load` (or `error`) after
                // it runs; an inline one fires nothing (matches the browser).
                let (source, notify) = match script {
                    PendingScript::Inline(text) => (Some(text), None),
                    PendingScript::External { url, node } => {
                        (runtime.block_on(fetch_str(&url)).ok(), Some(node))
                    }
                };
                match &source {
                    Some(source) => Self::run_source(isolate_mut, context, source),
                    None => {}
                }
                if let Some(node) = notify {
                    let ok = source.is_some();
                    let fire = format!(
                        "globalThis.__valor_fire_script_event && __valor_fire_script_event({}, {})",
                        node.0, ok
                    );
                    Self::run_source(isolate_mut, context, &fire);
                }
                continue;
            }

            // 3. Fire the next-due timer, if any.
            if let Some(due) = bindings.take_next_timer() {
                budget -= 1;
                v8::scope!(let scope, isolate_mut);
                let local_context: Local<Context> = Local::new(scope, context);
                let scope = &mut ContextScope::new(scope, local_context);
                let function = Local::new(scope, &due.callback);
                let recv = v8::undefined(scope);
                let _called = function.call(scope, recv.into(), &[]);
                // Re-arm a repeating (setInterval) timer under its stable id.
                if let Some((id, interval)) = due.repeat {
                    bindings.rearm_timer(id, interval, Global::new(scope, function));
                }
                continue;
            }

            // 4. Otherwise settle a pending fetch (performed synchronously here).
            if let Some(fetch) = bindings.take_fetch() {
                budget -= 1;
                let result = runtime.block_on(fetch_str(&fetch.url));
                Self::settle_fetch(isolate_mut, context, &fetch.resolver, result);
                continue;
            }

            break;
        }
    }

    /// Resolve (with the body string) or reject (with an Error) a `fetch`'s
    /// promise. The follow-on `.then` reactions run on the next loop iteration's
    /// microtask checkpoint.
    fn settle_fetch(
        isolate_mut: &mut Isolate,
        context: &Global<Context>,
        resolver: &Global<v8::PromiseResolver>,
        result: Result<String>,
    ) {
        v8::scope!(let scope, isolate_mut);
        let local_context: Local<Context> = Local::new(scope, context);
        let scope = &mut ContextScope::new(scope, local_context);
        let resolver = Local::new(scope, resolver);
        match result {
            Ok(body) => {
                if let Some(value) = v8::String::new(scope, &body) {
                    let _settled = resolver.resolve(scope, value.into());
                }
            }
            Err(err) => {
                if let Some(message) = v8::String::new(scope, &err.to_string()) {
                    let exception = v8::Exception::error(scope, message);
                    let _settled = resolver.reject(scope, exception);
                }
            }
        }
    }

    /// Compile and run `source` inside the event loop (a dynamically-injected
    /// `<script>`), discarding the result. A throw is contained — it must not
    /// abort the loop, just as a real browser isolates a failing script — and is
    /// surfaced only when `VALOR_JS_DEBUG` is set.
    fn run_source(isolate_mut: &mut Isolate, context: &Global<Context>, source: &str) {
        v8::scope!(let scope, isolate_mut);
        let local_context: Local<Context> = Local::new(scope, context);
        let scope = &mut ContextScope::new(scope, local_context);
        let mut try_catch_storage = v8::TryCatch::new(scope);
        let mut try_catch = {
            let pinned = unsafe { Pin::new_unchecked(&mut try_catch_storage) };
            pinned.init()
        };
        let try_catch = &mut try_catch;
        if let Some(code) = v8::String::new(try_catch, source)
            && let Some(script) = Script::compile(try_catch, code, None)
        {
            let _ran = script.run(try_catch);
        }
        if std::env::var_os("VALOR_JS_DEBUG").is_some()
            && let Some(exception) = try_catch.exception()
        {
            eprintln!(
                "[js] injected script error: {}",
                exception.to_rust_string_lossy(try_catch)
            );
        }
    }

    /// Compile and run `source`, returning the result coerced to a string.
    ///
    /// # Errors
    /// Returns an error if compilation or execution fails.
    pub fn eval(&mut self, source: &str) -> Result<String> {
        // SAFETY: the isolate is pinned and re-entered for the duration of the
        // scopes below, then exited before returning.
        let isolate_mut = unsafe { self.isolate.as_mut().get_unchecked_mut() };
        unsafe { isolate_mut.enter() };
        let result = Self::eval_impl(isolate_mut, &self.context, source);
        // SAFETY: balances the matching `enter` above.
        unsafe { isolate_mut.exit() };
        // Task boundary: apply any restyles the script queued, so a layout read
        // right after `eval` sees current style. Coalescing held within the task.
        if let Some(bindings) = self.bindings.as_deref() {
            bindings.flush_styles();
        }
        result
    }

    fn eval_impl(
        isolate_mut: &mut Isolate,
        context: &Global<Context>,
        source: &str,
    ) -> Result<String> {
        v8::scope!(let scope, isolate_mut);
        let local_context: Local<Context> = Local::new(scope, context);
        let scope = &mut ContextScope::new(scope, local_context);
        // A `TryCatch` so a thrown exception surfaces its real message (and line)
        // instead of an opaque "execution failed" — essential for diagnosing
        // which Web API a real-site script is missing. `TryCatch::new` returns a
        // `ScopeStorage` that must be pinned + `init()`-ed like the `scope!`
        // macro does for `HandleScope` (the macro is hardcoded to `HandleScope`).
        let mut try_catch_storage = v8::TryCatch::new(scope);
        let mut try_catch = {
            let pinned = unsafe { std::pin::Pin::new_unchecked(&mut try_catch_storage) };
            pinned.init()
        };
        let try_catch = &mut try_catch;

        let code = v8::String::new(try_catch, source).ok_or_else(|| anyhow!("alloc v8 string"))?;
        let Some(script) = Script::compile(try_catch, code, None) else {
            let exc = try_catch.exception();
            let msg = exc.map_or_else(
                || "compile failed".to_owned(),
                |value| value.to_rust_string_lossy(try_catch),
            );
            return Err(anyhow!("compile: {msg}"));
        };
        match script.run(try_catch) {
            Some(value) => Ok(value.to_rust_string_lossy(try_catch)),
            None => {
                let line = try_catch
                    .message()
                    .and_then(|detail| detail.get_line_number(try_catch))
                    .unwrap_or(0);
                let exc = try_catch.exception();
                let msg = exc.map_or_else(
                    || "execution failed".to_owned(),
                    |value| value.to_rust_string_lossy(try_catch),
                );
                Err(anyhow!("{msg} (line {line})"))
            }
        }
    }
}
