//! The JavaScript prelude installed after the native `__valor_*` bindings.
//!
//! It builds the ergonomic, web-like API (`document`, `Element`, `element.style`,
//! events, timers) on top of the minimal native surface. Keeping this layer in JS
//! means the Rust side only deals in `NodeId` handles + strings; ergonomics
//! (Proxies, prototypes, event objects, microtask scheduling) live here.

/// Source of the prelude, evaluated once by `JsEngine::attach_dom`.
pub(crate) const DOM_PRELUDE: &str = r#"
(function () {
  function kebab(p) { return p.replace(/[A-Z]/g, function (m) { return '-' + m.toLowerCase(); }); }
  function classes(id) { return __valor_getClass(id).split(/\s+/).filter(Boolean); }

  function makeStyle(id) {
    var store = {};
    function flush() {
      var parts = [];
      for (var k in store) { if (store[k] !== '' && store[k] != null) parts.push(kebab(k) + ':' + store[k]); }
      __valor_setStyle(id, parts.join(';'));
    }
    return new Proxy(store, {
      get: function (t, p) { return p in t ? t[p] : ''; },
      set: function (t, p, v) { if (v === '' || v == null) { delete t[p]; } else { t[p] = String(v); } flush(); return true; }
    });
  }

  function Element(id) {
    this.__id = id;
    this.style = makeStyle(id);
  }
  Object.defineProperty(Element.prototype, 'className', {
    get: function () { return __valor_getClass(this.__id); },
    set: function (v) { __valor_setClass(this.__id, String(v)); }
  });
  Object.defineProperty(Element.prototype, 'tagName', {
    get: function () { return __valor_tagName(this.__id).toUpperCase(); }
  });
  Object.defineProperty(Element.prototype, 'textContent', {
    get: function () { return __valor_getText(this.__id); },
    set: function (v) { __valor_setText(this.__id, String(v)); }
  });
  // innerHTML: setter parses a fragment and replaces children. (Getter —
  // serialization — is not yet implemented.)
  Object.defineProperty(Element.prototype, 'innerHTML', {
    set: function (v) { __valor_setInnerHtml(this.__id, String(v)); }
  });
  Object.defineProperty(Element.prototype, 'classList', {
    get: function () {
      var id = this.__id;
      return {
        add: function (c) { var s = classes(id); if (s.indexOf(c) < 0) s.push(c); __valor_setClass(id, s.join(' ')); },
        remove: function (c) { __valor_setClass(id, classes(id).filter(function (x) { return x !== c; }).join(' ')); },
        toggle: function (c) { var s = classes(id); if (s.indexOf(c) < 0) { s.push(c); } else { s = s.filter(function (x) { return x !== c; }); } __valor_setClass(id, s.join(' ')); },
        contains: function (c) { return classes(id).indexOf(c) >= 0; }
      };
    }
  });
  Element.prototype.getAttribute = function (n) { var v = __valor_getAttr(this.__id, n); return v === '' ? null : v; };
  Element.prototype.setAttribute = function (n, v) { __valor_setAttr(this.__id, n, String(v)); };
  Element.prototype.appendChild = function (child) { __valor_appendChild(this.__id, child.__id); return child; };
  Element.prototype.focus = function () { __valor_focus(this.__id); };
  Element.prototype.blur = function () { __valor_blur(this.__id); };

  function wrap(id) { return id < 0 ? null : new Element(id); }

  // --- Events: listeners + capture/bubble dispatch, all in JS ---------------
  // id -> { type -> [ { fn, capture } ] }
  var listeners = Object.create(null);
  Element.prototype.addEventListener = function (type, fn, capture) {
    var id = this.__id;
    var byType = listeners[id] || (listeners[id] = Object.create(null));
    (byType[type] || (byType[type] = [])).push({ fn: fn, capture: !!capture });
  };
  Element.prototype.removeEventListener = function (type, fn, capture) {
    var byType = listeners[this.__id];
    if (!byType || !byType[type]) return;
    var want = !!capture;
    byType[type] = byType[type].filter(function (l) { return !(l.fn === fn && l.capture === want); });
  };
  Element.prototype.dispatchEvent = function (ev) { return dispatch(this.__id, ev.type); };

  function dispatch(targetId, type) {
    var ids = __valor_ancestors(targetId).split(/\s+/).filter(Boolean).map(function (x) { return parseInt(x, 10); });
    var stopped = false;
    var event = {
      type: type, target: wrap(targetId), currentTarget: null, defaultPrevented: false,
      preventDefault: function () { this.defaultPrevented = true; },
      stopPropagation: function () { stopped = true; }
    };
    function invoke(id, phase) {
      var byType = listeners[id];
      if (!byType || !byType[type]) return;
      var list = byType[type].slice();
      for (var i = 0; i < list.length && !stopped; i++) {
        var wantCapture = phase === 'capture';
        if (phase === 'target' || list[i].capture === wantCapture) {
          event.currentTarget = wrap(id);
          try { list[i].fn.call(event.currentTarget, event); } catch (e) {}
        }
      }
    }
    for (var i = 0; i < ids.length - 1 && !stopped; i++) invoke(ids[i], 'capture');
    if (!stopped) invoke(targetId, 'target');
    for (var j = ids.length - 2; j >= 0 && !stopped; j--) invoke(ids[j], 'bubble');
    return !event.defaultPrevented;
  }
  globalThis.__valor_dispatch = dispatch;

  // --- Timers + microtasks (driven by JsEngine::run_event_loop) --------------
  globalThis.setTimeout = function (fn, delay) { return __valor_setTimeout(fn, delay || 0); };
  globalThis.setInterval = function (fn, delay) { return __valor_setInterval(fn, delay || 0); };
  globalThis.clearTimeout = function (id) { __valor_clearTimeout(id | 0); };
  globalThis.clearInterval = function (id) { __valor_clearTimeout(id | 0); };
  globalThis.queueMicrotask = function (fn) { Promise.resolve().then(fn); };

  // fetch(url) → Promise<Response-like>. The native side resolves to the body
  // string; we wrap it in a minimal Response with text()/json(). (No request
  // options, headers, or streaming yet.)
  globalThis.fetch = function (url) {
    return __valor_fetch(String(url)).then(function (body) {
      return {
        ok: true,
        status: 200,
        text: function () { return Promise.resolve(body); },
        json: function () { return Promise.resolve(JSON.parse(body)); }
      };
    });
  };

  globalThis.document = {
    getElementById: function (id) { return wrap(__valor_getElementById(String(id))); },
    querySelector: function (s) { return wrap(__valor_querySelector(String(s))); },
    querySelectorAll: function (s) {
      return __valor_querySelectorAll(String(s)).split(/\s+/).filter(Boolean).map(function (x) { return wrap(parseInt(x, 10)); });
    },
    createElement: function (tag) { return wrap(__valor_createElement(String(tag))); },
    createTextNode: function (text) { return { __id: __valor_createTextNode(String(text)) }; }
  };
  Object.defineProperty(globalThis.document, 'body', {
    get: function () { return wrap(__valor_querySelector('body')); }
  });
  Object.defineProperty(globalThis.document, 'activeElement', {
    get: function () { return wrap(__valor_activeElement()); }
  });
  // Non-standard helper to advance keyboard focus (real Tab-key wiring belongs
  // to the input layer): returns the newly-focused element.
  globalThis.__valor_focusNextElement = function (forward) { return wrap(__valor_focusNext(forward !== false)); };
  globalThis.Element = Element;
})();
"#;
