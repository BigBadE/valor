//! The JavaScript prelude installed after the native `__valor_*` bindings.
//!
//! It builds the ergonomic, web-like API (`document`, `Node`/`Element`,
//! `element.style`, events, timers, observers) on top of the minimal native
//! surface. Keeping this layer in JS means the Rust side only deals in `NodeId`
//! handles + strings; ergonomics (Proxies, prototypes, event objects, microtask
//! scheduling, the framework-facing DOM) live here.
//!
//! Two design choices matter for real frameworks:
//! - **Stable wrapper identity** — `wrap(id)` memoizes one `Element` per node, so
//!   `a === b` holds for the same node and frameworks can stash state on it
//!   (React's internal-instance pointer, event handles, etc.).
//! - **Mutation instrumentation** — every structural / attribute / character
//!   mutation routes through methods that record a `MutationRecord`, so a real
//!   `MutationObserver` can drive frameworks that observe the DOM.

/// Source of the prelude, evaluated once by `JsEngine::attach_dom`.
pub(crate) const DOM_PRELUDE: &str = r#"
(function () {
  var W = globalThis;
  function kebab(p) { return String(p).replace(/[A-Z]/g, function (m) { return '-' + m.toLowerCase(); }); }
  function camel(p) { return String(p).replace(/-([a-z])/g, function (_, c) { return c.toUpperCase(); }); }
  function classes(id) { return __valor_getClass(id).split(/\s+/).filter(Boolean); }
  function zeroRect() { return { x: 0, y: 0, top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0, toJSON: function () { return this; } }; }

  // queueMicrotask is needed by the observer scheduler below; define it first.
  W.queueMicrotask = W.queueMicrotask || function (fn) { Promise.resolve().then(fn); };

  // --- element.style ---------------------------------------------------------
  function makeStyle(id) {
    var store = {};
    function serialize(sep) { var parts = []; for (var k in store) { if (store[k] !== '' && store[k] != null) parts.push(kebab(k) + ':' + store[k]); } return parts.join(sep); }
    function flush() { __valor_setStyle(id, serialize(';')); }
    var api = {
      getPropertyValue: function (p) { var v = store[camel(p)]; return v == null ? '' : v; },
      setProperty: function (p, v) { if (v === '' || v == null) { delete store[camel(p)]; } else { store[camel(p)] = String(v); } flush(); },
      removeProperty: function (p) { var k = camel(p); var old = store[k] || ''; delete store[k]; flush(); return old; },
      item: function (i) { return Object.keys(store)[i] || ''; }
    };
    return new Proxy(store, {
      get: function (t, p) {
        if (p === 'cssText') return serialize('; ');
        if (p === 'length') return Object.keys(t).length;
        if (p in api) return api[p];
        if (typeof p !== 'string') return undefined;
        return p in t ? t[p] : '';
      },
      set: function (t, p, v) {
        if (p === 'cssText') {
          for (var k in t) delete t[k];
          String(v).split(';').forEach(function (decl) { var i = decl.indexOf(':'); if (i > 0) { t[camel(decl.slice(0, i).trim())] = decl.slice(i + 1).trim(); } });
          flush(); return true;
        }
        if (v === '' || v == null) { delete t[p]; } else { t[p] = String(v); }
        flush(); return true;
      },
      has: function (t, p) { return (p in api) || (p in t); }
    });
  }

  // --- Element wrapper + stable identity cache -------------------------------
  var wrapCache = Object.create(null);
  function Element(id) { this.__id = id; this.style = makeStyle(id); }
  function wrap(id) {
    if (id == null || id < 0) return null;
    var n = wrapCache[id];
    if (!n) { n = new Element(id); wrapCache[id] = n; }
    return n;
  }
  // Make an array behave like a live NodeList/HTMLCollection: real code calls
  // `.item(i)` / `.namedItem(name)` and iterates, and a plain Array lacks the
  // former two — their absence throws "x.item is not a function".
  function nodeList(arr) {
    if (!arr.item) arr.item = function (i) { return this[i] == null ? null : this[i]; };
    if (!arr.namedItem) arr.namedItem = function (n) {
      for (var i = 0; i < this.length; i++) { var e = this[i]; if (e && (e.id === n || (e.getAttribute && e.getAttribute('name') === n))) return e; }
      return null;
    };
    return arr;
  }
  function idList(s) { return nodeList(s.split(/\s+/).filter(Boolean).map(function (x) { return wrap(parseInt(x, 10)); })); }
  function toNode(x) { return (x && x.__id !== undefined) ? x : W.document.createTextNode(String(x)); }

  function def(name, getter, setter) { Object.defineProperty(Element.prototype, name, setter ? { get: getter, set: setter, configurable: true } : { get: getter, configurable: true }); }
  function reflect(prop, attr) {
    def(prop, function () { return __valor_getAttr(this.__id, attr); }, function (v) { __valor_setAttr(this.__id, attr, String(v)); });
  }

  // Identity / kind
  def('nodeType', function () { return __valor_nodeType(this.__id); });
  def('nodeName', function () { return __valor_nodeName(this.__id); });
  def('tagName', function () { return __valor_tagName(this.__id).toUpperCase(); });
  def('ownerDocument', function () { return W.document; });
  def('isConnected', function () { var p = this.__id; while (p > 0) { p = __valor_parentNode(p); } return p === 0; });

  // Attributes-as-properties (commonly reflected)
  reflect('id', 'id'); reflect('src', 'src'); reflect('href', 'href'); reflect('type', 'type');
  reflect('value', 'value'); reflect('name', 'name'); reflect('alt', 'alt'); reflect('title', 'title');
  reflect('rel', 'rel'); reflect('htmlFor', 'for'); reflect('placeholder', 'placeholder'); reflect('role', 'role');
  // Boolean attribute reflections: getter = presence, setter toggles. `hidden`
  // drives the UA `[hidden]{display:none}` rule so toggling it hides/shows.
  function reflectBool(prop, attr) {
    // Set the canonical non-empty value (e.g. hidden="hidden"): the override
    // layer treats "" as "removed", so an empty boolean attribute would read as
    // absent. Presence is what the `[attr]` selectors and hasAttribute see.
    def(prop,
      function () { return __valor_hasAttr(this.__id, attr); },
      function (v) { if (v) { __valor_setAttr(this.__id, attr, attr); } else { __valor_removeAttr(this.__id, attr); } });
  }
  reflectBool('hidden', 'hidden'); reflectBool('disabled', 'disabled'); reflectBool('checked', 'checked');
  reflectBool('selected', 'selected'); reflectBool('readOnly', 'readonly'); reflectBool('required', 'required');
  reflectBool('multiple', 'multiple'); reflectBool('autofocus', 'autofocus');
  def('className',
    function () { return __valor_getClass(this.__id); },
    function (v) { __valor_setClass(this.__id, String(v)); moRecord({ type: 'attributes', targetId: this.__id, attributeName: 'class' }); });

  // Text
  def('textContent', function () { return __valor_getText(this.__id); }, function (v) { __valor_setText(this.__id, String(v)); moRecord({ type: 'childList', targetId: this.__id }); });
  def('innerText', function () { return __valor_getText(this.__id); }, function (v) { __valor_setText(this.__id, String(v)); moRecord({ type: 'childList', targetId: this.__id }); });
  def('text', function () { return __valor_getText(this.__id); }, function (v) { __valor_setText(this.__id, String(v)); });
  def('nodeValue',
    function () { return __valor_nodeType(this.__id) === 1 ? null : __valor_nodeValue(this.__id); },
    function (v) { this.__setData(String(v)); });
  def('data', function () { return __valor_nodeValue(this.__id); }, function (v) { this.__setData(String(v)); });
  // Text-node data is immutable in the backing store; emulate a write by
  // replacing the node with a fresh text node under the same parent and
  // re-pointing this wrapper at it, so repeated writes keep working.
  Element.prototype.__setData = function (text) {
    if (__valor_nodeType(this.__id) === 1) return;
    var pid = __valor_parentNode(this.__id);
    if (pid < 0) return;
    var nn = __valor_createTextNode(text);
    __valor_replaceChild(pid, nn, this.__id);
    this.__id = nn; wrapCache[nn] = this;
    moRecord({ type: 'characterData', targetId: nn });
  };

  // innerHTML: setter parses a fragment and replaces children. (Getter —
  // serialization — is not implemented; returns "".)
  def('innerHTML',
    function () { return __valor_serialize(this.__id, false); },
    function (v) { __valor_setInnerHtml(this.__id, String(v)); moRecord({ type: 'childList', targetId: this.__id }); });
  def('outerHTML', function () { return __valor_serialize(this.__id, true); });

  // --- Attribute methods -----------------------------------------------------
  Element.prototype.getAttribute = function (n) { var v = __valor_getAttr(this.__id, String(n)); return (v === '' && !__valor_hasAttr(this.__id, String(n))) ? null : v; };
  Element.prototype.setAttribute = function (n, v) { __valor_setAttr(this.__id, String(n), String(v)); moRecord({ type: 'attributes', targetId: this.__id, attributeName: String(n) }); };
  Element.prototype.hasAttribute = function (n) { return __valor_hasAttr(this.__id, String(n)); };
  Element.prototype.removeAttribute = function (n) { __valor_removeAttr(this.__id, String(n)); moRecord({ type: 'attributes', targetId: this.__id, attributeName: String(n) }); };
  Element.prototype.toggleAttribute = function (n, force) { var has = this.hasAttribute(n); var on = (force === undefined) ? !has : !!force; if (on) this.setAttribute(n, ''); else this.removeAttribute(n); return on; };
  Element.prototype.getAttributeNS = function (ns, n) { return this.getAttribute(n); };
  Element.prototype.setAttributeNS = function (ns, n, v) { return this.setAttribute(n, v); };
  Element.prototype.hasAttributes = function () { return __valor_attrNames(this.__id).trim() !== ''; };
  Element.prototype.getAttributeNames = function () { return __valor_attrNames(this.__id).split(/\s+/).filter(Boolean); };
  def('attributes', function () {
    var id = this.__id;
    var names = __valor_attrNames(id).split(/\s+/).filter(Boolean);
    var arr = names.map(function (n) { return { name: n, localName: n, value: __valor_getAttr(id, n) }; });
    arr.getNamedItem = function (n) { var v = __valor_getAttr(id, n); return __valor_hasAttr(id, n) ? { name: n, value: v } : null; };
    arr.item = function (i) { return arr[i] || null; };
    return arr;
  });
  def('dataset', function () {
    var id = this.__id;
    return new Proxy({}, {
      get: function (t, p) { if (typeof p !== 'string') return undefined; var v = __valor_getAttr(id, 'data-' + kebab(p)); return __valor_hasAttr(id, 'data-' + kebab(p)) ? v : undefined; },
      set: function (t, p, v) { __valor_setAttr(id, 'data-' + kebab(p), String(v)); return true; },
      has: function (t, p) { return __valor_hasAttr(id, 'data-' + kebab(p)); },
      deleteProperty: function (t, p) { __valor_removeAttr(id, 'data-' + kebab(p)); return true; },
      ownKeys: function () { return __valor_attrNames(id).split(/\s+/).filter(function (n) { return n.indexOf('data-') === 0; }).map(function (n) { return camel(n.slice(5)); }); },
      getOwnPropertyDescriptor: function () { return { enumerable: true, configurable: true }; }
    });
  });
  def('classList', function () {
    var id = this.__id, self = this;
    function record() { moRecord({ type: 'attributes', targetId: id, attributeName: 'class' }); }
    return {
      add: function () { var s = classes(id); for (var i = 0; i < arguments.length; i++) if (s.indexOf(arguments[i]) < 0) s.push(arguments[i]); __valor_setClass(id, s.join(' ')); record(); },
      remove: function () { var rm = Array.prototype.slice.call(arguments); __valor_setClass(id, classes(id).filter(function (x) { return rm.indexOf(x) < 0; }).join(' ')); record(); },
      toggle: function (c, force) { var s = classes(id); var has = s.indexOf(c) >= 0; var on = (force === undefined) ? !has : !!force; if (on && !has) s.push(c); else if (!on && has) s = s.filter(function (x) { return x !== c; }); __valor_setClass(id, s.join(' ')); record(); return on; },
      contains: function (c) { return classes(id).indexOf(c) >= 0; },
      replace: function (a, b) { var s = classes(id); var i = s.indexOf(a); if (i < 0) return false; s[i] = b; __valor_setClass(id, s.join(' ')); record(); return true; },
      item: function (i) { return classes(id)[i] || null; },
      get length() { return classes(id).length; },
      get value() { return __valor_getClass(id); },
      set value(v) { __valor_setClass(id, String(v)); record(); },
      toString: function () { return __valor_getClass(id); },
      forEach: function (cb) { classes(id).forEach(cb); },
      keys: function () { return classes(id).keys(); },
      values: function () { return classes(id).values(); },
      entries: function () { return classes(id).entries(); }
    };
  });

  // --- Navigation ------------------------------------------------------------
  def('parentNode', function () { return wrap(__valor_parentNode(this.__id)); });
  def('parentElement', function () { var p = __valor_parentNode(this.__id); return (p >= 0 && __valor_nodeType(p) === 1) ? wrap(p) : null; });
  def('childNodes', function () { return idList(__valor_childNodes(this.__id)); });
  def('children', function () { return idList(__valor_children(this.__id)); });
  def('childElementCount', function () { return __valor_children(this.__id).split(/\s+/).filter(Boolean).length; });
  def('firstChild', function () { return wrap(__valor_firstChild(this.__id, false)); });
  def('lastChild', function () { return wrap(__valor_lastChild(this.__id, false)); });
  def('firstElementChild', function () { return wrap(__valor_firstChild(this.__id, true)); });
  def('lastElementChild', function () { return wrap(__valor_lastChild(this.__id, true)); });
  def('nextSibling', function () { return wrap(__valor_nextSibling(this.__id, false)); });
  def('previousSibling', function () { return wrap(__valor_prevSibling(this.__id, false)); });
  def('nextElementSibling', function () { return wrap(__valor_nextSibling(this.__id, true)); });
  def('previousElementSibling', function () { return wrap(__valor_prevSibling(this.__id, true)); });
  Element.prototype.hasChildNodes = function () { return __valor_firstChild(this.__id, false) >= 0; };
  Element.prototype.contains = function (other) { return other ? __valor_contains(this.__id, other.__id) : false; };
  Element.prototype.matches = function (s) { return __valor_matches(this.__id, String(s)); };
  Element.prototype.webkitMatchesSelector = Element.prototype.matches;
  Element.prototype.closest = function (s) { return wrap(__valor_closest(this.__id, String(s))); };

  // Scoped queries (filter the document-global match to this subtree).
  Element.prototype.querySelector = function (s) {
    var id = this.__id, all = __valor_querySelectorAll(String(s)).split(/\s+/).filter(Boolean);
    for (var i = 0; i < all.length; i++) { var c = parseInt(all[i], 10); if (c !== id && __valor_contains(id, c)) return wrap(c); }
    return null;
  };
  Element.prototype.querySelectorAll = function (s) {
    var id = this.__id;
    return nodeList(__valor_querySelectorAll(String(s)).split(/\s+/).filter(Boolean).map(function (x) { return parseInt(x, 10); }).filter(function (c) { return c !== id && __valor_contains(id, c); }).map(wrap));
  };
  Element.prototype.getElementsByTagName = function (t) { return this.querySelectorAll(String(t)); };
  Element.prototype.getElementsByClassName = function (c) { return this.querySelectorAll('.' + String(c).trim().split(/\s+/).join('.')); };

  // --- Structural mutation (each records a MutationRecord) --------------------
  Element.prototype.appendChild = function (child) {
    if (child && child.__fragment) { var ks = child.childNodes; for (var i = 0; i < ks.length; i++) this.appendChild(ks[i]); return child; }
    __valor_appendChild(this.__id, child.__id);
    moRecord({ type: 'childList', targetId: this.__id, addedNodes: [child] });
    return child;
  };
  Element.prototype.insertBefore = function (newNode, ref) {
    if (newNode && newNode.__fragment) { var ks = newNode.childNodes; for (var i = 0; i < ks.length; i++) this.insertBefore(ks[i], ref); return newNode; }
    __valor_insertBefore(this.__id, newNode.__id, ref ? ref.__id : -1);
    moRecord({ type: 'childList', targetId: this.__id, addedNodes: [newNode], nextSibling: ref || null });
    return newNode;
  };
  Element.prototype.removeChild = function (child) {
    __valor_removeChild(this.__id, child.__id);
    moRecord({ type: 'childList', targetId: this.__id, removedNodes: [child] });
    return child;
  };
  Element.prototype.replaceChild = function (newC, oldC) {
    __valor_replaceChild(this.__id, newC.__id, oldC.__id);
    moRecord({ type: 'childList', targetId: this.__id, addedNodes: [newC], removedNodes: [oldC] });
    return oldC;
  };
  Element.prototype.remove = function () { var p = __valor_parentNode(this.__id); __valor_remove(this.__id); if (p >= 0) moRecord({ type: 'childList', targetId: p, removedNodes: [this] }); };
  Element.prototype.append = function () { for (var i = 0; i < arguments.length; i++) this.appendChild(toNode(arguments[i])); };
  Element.prototype.prepend = function () { var first = this.firstChild; for (var i = 0; i < arguments.length; i++) this.insertBefore(toNode(arguments[i]), first); };
  Element.prototype.before = function () { var p = this.parentNode; if (!p) return; for (var i = 0; i < arguments.length; i++) p.insertBefore(toNode(arguments[i]), this); };
  Element.prototype.after = function () { var p = this.parentNode; if (!p) return; var next = this.nextSibling; for (var i = 0; i < arguments.length; i++) p.insertBefore(toNode(arguments[i]), next); };
  Element.prototype.replaceWith = function () { var p = this.parentNode; if (!p) return; var next = this.nextSibling; this.remove(); for (var i = 0; i < arguments.length; i++) p.insertBefore(toNode(arguments[i]), next); };
  Element.prototype.replaceChildren = function () { var ks = this.childNodes; for (var i = 0; i < ks.length; i++) this.removeChild(ks[i]); for (var j = 0; j < arguments.length; j++) this.appendChild(toNode(arguments[j])); };
  Element.prototype.cloneNode = function (deep) { return wrap(__valor_cloneNode(this.__id, !!deep)); };
  Element.prototype.insertAdjacentElement = function (pos, el) {
    pos = String(pos).toLowerCase();
    var p;
    if (pos === 'beforebegin') { p = this.parentNode; if (p) p.insertBefore(el, this); }
    else if (pos === 'afterbegin') { this.insertBefore(el, this.firstChild); }
    else if (pos === 'beforeend') { this.appendChild(el); }
    else if (pos === 'afterend') { p = this.parentNode; if (p) p.insertBefore(el, this.nextSibling); }
    return el;
  };
  Element.prototype.insertAdjacentText = function (pos, text) { return this.insertAdjacentElement(pos, W.document.createTextNode(String(text))); };
  Element.prototype.insertAdjacentHTML = function (pos, html) {
    var tmp = W.document.createElement('div'); tmp.innerHTML = String(html);
    var kids = tmp.childNodes; pos = String(pos).toLowerCase();
    var parent, ref;
    if (pos === 'beforebegin') { parent = this.parentNode; ref = this; }
    else if (pos === 'afterend') { parent = this.parentNode; ref = this.nextSibling; }
    else if (pos === 'afterbegin') { parent = this; ref = this.firstChild; }
    else { parent = this; ref = null; }
    if (!parent) return;
    for (var i = 0; i < kids.length; i++) parent.insertBefore(kids[i], ref);
  };

  // --- Geometry (backed by a live layout query when the host installs one;
  //     falls back to zeros so it never throws) --------------------------------
  function rectOf(id) {
    var s = __valor_rect(id);
    if (!s) return null;
    var p = s.split(' ');
    var x = parseFloat(p[0]) || 0, y = parseFloat(p[1]) || 0, w = parseFloat(p[2]) || 0, h = parseFloat(p[3]) || 0;
    return { x: x, y: y, left: x, top: y, right: x + w, bottom: y + h, width: w, height: h, toJSON: function () { return this; } };
  }
  Element.prototype.getBoundingClientRect = function () { return rectOf(this.__id) || zeroRect(); };
  Element.prototype.getClientRects = function () { var r = rectOf(this.__id); return r ? [r] : []; };
  Element.prototype.scrollIntoView = function () {};
  Element.prototype.scroll = function () {}; Element.prototype.scrollTo = function () {}; Element.prototype.scrollBy = function () {};
  function rectMetric(pick) { return function () { var r = rectOf(this.__id); return r ? pick(r) : 0; }; }
  def('offsetWidth', rectMetric(function (r) { return Math.round(r.width); }));
  def('offsetHeight', rectMetric(function (r) { return Math.round(r.height); }));
  def('offsetTop', rectMetric(function (r) { return Math.round(r.top); }));
  def('offsetLeft', rectMetric(function (r) { return Math.round(r.left); }));
  def('clientWidth', rectMetric(function (r) { return Math.round(r.width); }));
  def('clientHeight', rectMetric(function (r) { return Math.round(r.height); }));
  def('scrollWidth', rectMetric(function (r) { return Math.round(r.width); }));
  def('scrollHeight', rectMetric(function (r) { return Math.round(r.height); }));
  ['clientTop', 'clientLeft'].forEach(function (p) { def(p, function () { return 0; }); });
  // scrollTop/scrollLeft are read-write in the DOM: a getter-only def throws on
  // `el.scrollTop = 0` (common scroll-reset). Accept and discard the write.
  ['scrollTop', 'scrollLeft'].forEach(function (p) { def(p, function () { return 0; }, function () {}); });

  // HTMLCollection-valued properties frameworks probe by `.length`: absent, they
  // return `undefined` → "Cannot read properties of undefined (reading 'length')"
  // (the single most frequent real-site throw). Back them with a live NodeList.
  function childMatches(self, pred) { return nodeList(self.children.filter(pred)); }
  function tagPred(tag) { return function (e) { return e && e.tagName === tag; }; }
  def('options', function () { return childMatches(this, tagPred('OPTION')); });
  def('selectedOptions', function () { return childMatches(this, function (e) { return e && e.tagName === 'OPTION' && e.selected; }); });
  def('rows', function () { return nodeList(this.querySelectorAll('tr')); });
  def('cells', function () { return childMatches(this, function (e) { return e && (e.tagName === 'TD' || e.tagName === 'TH'); }); });
  def('tBodies', function () { return childMatches(this, tagPred('TBODY')); });
  def('elements', function () { return nodeList(this.querySelectorAll('input,select,textarea,button')); });
  def('labels', function () { return nodeList([]); });
  def('files', function () { return nodeList([]); });
  def('offsetParent', function () { return wrap(__valor_querySelector('body')); });
  Element.prototype.focus = function () { __valor_focus(this.__id); };
  Element.prototype.blur = function () { __valor_blur(this.__id); };
  Element.prototype.click = function () { try { dispatch(this.__id, 'click'); } catch (e) {} };
  Element.prototype.getAttributeNode = function () { return null; };

  // --- <canvas> 2D: a real CanvasRenderingContext2D backed by an offscreen
  //     RGBA (premultiplied-alpha-off, straight-alpha) pixel buffer. Drawing
  //     ops rasterize into the buffer, so getImageData/putImageData round-trip
  //     real pixels and pixel-reading libraries (hit-testing, image processing,
  //     fingerprinting probes) work. The buffer is exposed on the context as
  //     `__buf`/`__w`/`__h` for a future host-side compositing pass; painting
  //     the bitmap into the page paint is not yet wired (see task report). ------
  function parseColor(s) {
    s = String(s == null ? '#000' : s).trim();
    if (s === 'transparent') return [0, 0, 0, 0];
    var m;
    if (m = /^#([0-9a-fA-F]{3})$/.exec(s)) { return [parseInt(m[1][0] + m[1][0], 16), parseInt(m[1][1] + m[1][1], 16), parseInt(m[1][2] + m[1][2], 16), 255]; }
    if (m = /^#([0-9a-fA-F]{6})$/.exec(s)) { return [parseInt(m[1].slice(0, 2), 16), parseInt(m[1].slice(2, 4), 16), parseInt(m[1].slice(4, 6), 16), 255]; }
    if (m = /^#([0-9a-fA-F]{8})$/.exec(s)) { return [parseInt(m[1].slice(0, 2), 16), parseInt(m[1].slice(2, 4), 16), parseInt(m[1].slice(4, 6), 16), parseInt(m[1].slice(6, 8), 16)]; }
    if (m = /^rgba?\(([^)]+)\)$/.exec(s)) {
      var p = m[1].split(',').map(function (x) { return x.trim(); });
      return [parseInt(p[0], 10) || 0, parseInt(p[1], 10) || 0, parseInt(p[2], 10) || 0, p[3] == null ? 255 : Math.round((parseFloat(p[3]) || 0) * 255)];
    }
    var named = { black: [0, 0, 0, 255], white: [255, 255, 255, 255], red: [255, 0, 0, 255], green: [0, 128, 0, 255], blue: [0, 0, 255, 255], gray: [128, 128, 128, 255], grey: [128, 128, 128, 255], yellow: [255, 255, 0, 255], cyan: [0, 255, 255, 255], magenta: [255, 0, 255, 255], orange: [255, 165, 0, 255] };
    return named[s.toLowerCase()] || [0, 0, 0, 255];
  }
  function realCtx2d(canvas) {
    var W_ = Math.max(1, canvas.width | 0 || 300), H_ = Math.max(1, canvas.height | 0 || 150);
    var buf = new Uint8ClampedArray(W_ * H_ * 4); // all zero = transparent black
    var stack = [], path = [], curX = 0, curY = 0;
    // Affine transform [a,b,c,d,e,f]: x' = a*x + c*y + e ; y' = b*x + d*y + f
    var T = [1, 0, 0, 1, 0, 0];
    function applyT(x, y) { return [T[0] * x + T[2] * y + T[4], T[1] * x + T[3] * y + T[5]]; }
    function mul(m) {
      T = [T[0] * m[0] + T[2] * m[1], T[1] * m[0] + T[3] * m[1],
           T[0] * m[2] + T[2] * m[3], T[1] * m[2] + T[3] * m[3],
           T[0] * m[4] + T[2] * m[5] + T[4], T[1] * m[4] + T[3] * m[5] + T[5]];
    }
    function blend(x, y, rgba) {
      x = x | 0; y = y | 0; if (x < 0 || y < 0 || x >= W_ || y >= H_) return;
      var a = (rgba[3] / 255) * ctx.globalAlpha; if (a <= 0) return;
      var i = (y * W_ + x) * 4, ia = 1 - a;
      buf[i] = rgba[0] * a + buf[i] * ia; buf[i + 1] = rgba[1] * a + buf[i + 1] * ia;
      buf[i + 2] = rgba[2] * a + buf[i + 2] * ia;
      buf[i + 3] = Math.min(255, a * 255 + buf[i + 3] * ia);
    }
    function clearPx(x, y) { x = x | 0; y = y | 0; if (x < 0 || y < 0 || x >= W_ || y >= H_) return; var i = (y * W_ + x) * 4; buf[i] = buf[i + 1] = buf[i + 2] = buf[i + 3] = 0; }
    function fillDeviceRect(x0, y0, x1, y1, rgba) {
      var xa = Math.round(Math.min(x0, x1)), xb = Math.round(Math.max(x0, x1));
      var ya = Math.round(Math.min(y0, y1)), yb = Math.round(Math.max(y0, y1));
      for (var y = ya; y < yb; y++) for (var x = xa; x < xb; x++) blend(x, y, rgba);
    }
    function line(x0, y0, x1, y1, rgba, width) {
      width = Math.max(1, width | 0);
      var dx = Math.abs(x1 - x0), dy = Math.abs(y1 - y0), sx = x0 < x1 ? 1 : -1, sy = y0 < y1 ? 1 : -1, err = dx - dy;
      x0 = Math.round(x0); y0 = Math.round(y0); x1 = Math.round(x1); y1 = Math.round(y1);
      var half = (width - 1) >> 1;
      for (;;) {
        for (var oy = -half; oy <= half; oy++) for (var ox = -half; ox <= half; ox++) blend(x0 + ox, y0 + oy, rgba);
        if (x0 === x1 && y0 === y1) break;
        var e2 = 2 * err; if (e2 > -dy) { err -= dy; x0 += sx; } if (e2 < dx) { err += dx; y0 += sy; }
      }
    }
    // Scanline-fill the current path (as device-space polygon) with even-odd rule.
    function fillPath(rgba) {
      if (path.length < 2) return;
      var minY = Infinity, maxY = -Infinity;
      for (var i = 0; i < path.length; i++) { minY = Math.min(minY, path[i][1]); maxY = Math.max(maxY, path[i][1]); }
      minY = Math.max(0, Math.floor(minY)); maxY = Math.min(H_ - 1, Math.ceil(maxY));
      for (var y = minY; y <= maxY; y++) {
        var xs = [];
        for (var j = 0; j < path.length; j++) {
          var a = path[j], b = path[(j + 1) % path.length];
          var ay = a[1], by = b[1];
          if ((ay <= y && by > y) || (by <= y && ay > y)) { xs.push(a[0] + (y - ay) / (by - ay) * (b[0] - a[0])); }
        }
        xs.sort(function (p, q) { return p - q; });
        for (var k = 0; k + 1 < xs.length; k += 2) { for (var x = Math.round(xs[k]); x < Math.round(xs[k + 1]); x++) blend(x, y, rgba); }
      }
    }
    function strokePath(rgba) {
      for (var i = 0; i + 1 < path.length; i++) line(path[i][0], path[i][1], path[i + 1][0], path[i + 1][1], rgba, ctx.lineWidth);
    }
    var ctx = {
      canvas: canvas, fillStyle: '#000000', strokeStyle: '#000000', lineWidth: 1,
      font: '10px sans-serif', globalAlpha: 1, globalCompositeOperation: 'source-over',
      textAlign: 'start', textBaseline: 'alphabetic', lineCap: 'butt', lineJoin: 'miter',
      miterLimit: 10, shadowBlur: 0, shadowColor: 'rgba(0,0,0,0)', shadowOffsetX: 0, shadowOffsetY: 0,
      imageSmoothingEnabled: true, __buf: buf, __w: W_, __h: H_,
      save: function () { stack.push({ T: T.slice(), fillStyle: this.fillStyle, strokeStyle: this.strokeStyle, lineWidth: this.lineWidth, globalAlpha: this.globalAlpha, font: this.font }); },
      restore: function () { var s = stack.pop(); if (s) { T = s.T; this.fillStyle = s.fillStyle; this.strokeStyle = s.strokeStyle; this.lineWidth = s.lineWidth; this.globalAlpha = s.globalAlpha; this.font = s.font; } },
      scale: function (x, y) { mul([x, 0, 0, y, 0, 0]); },
      rotate: function (a) { var c = Math.cos(a), s = Math.sin(a); mul([c, s, -s, c, 0, 0]); },
      translate: function (x, y) { mul([1, 0, 0, 1, x, y]); },
      transform: function (a, b, c, d, e, f) { mul([a, b, c, d, e, f]); },
      setTransform: function (a, b, c, d, e, f) { T = (a && a.a !== undefined) ? [a.a, a.b, a.c, a.d, a.e, a.f] : [a, b, c, d, e, f]; },
      resetTransform: function () { T = [1, 0, 0, 1, 0, 0]; },
      getTransform: function () { return { a: T[0], b: T[1], c: T[2], d: T[3], e: T[4], f: T[5] }; },
      beginPath: function () { path = []; },
      closePath: function () { if (path.length) path.push(path[0].slice()); },
      moveTo: function (x, y) { var p = applyT(x, y); curX = x; curY = y; path.push(p); },
      lineTo: function (x, y) { var p = applyT(x, y); curX = x; curY = y; path.push(p); },
      bezierCurveTo: function (c1x, c1y, c2x, c2y, x, y) {
        var x0 = curX, y0 = curY;
        for (var t = 0; t <= 1.0001; t += 0.05) { var mt = 1 - t; var bx = mt * mt * mt * x0 + 3 * mt * mt * t * c1x + 3 * mt * t * t * c2x + t * t * t * x; var by = mt * mt * mt * y0 + 3 * mt * mt * t * c1y + 3 * mt * t * t * c2y + t * t * t * y; path.push(applyT(bx, by)); }
        curX = x; curY = y;
      },
      quadraticCurveTo: function (cx, cy, x, y) {
        var x0 = curX, y0 = curY;
        for (var t = 0; t <= 1.0001; t += 0.05) { var mt = 1 - t; var bx = mt * mt * x0 + 2 * mt * t * cx + t * t * x; var by = mt * mt * y0 + 2 * mt * t * cy + t * t * y; path.push(applyT(bx, by)); }
        curX = x; curY = y;
      },
      arc: function (cx, cy, r, sa, ea, ccw) {
        if (ccw) { var tmp = sa; sa = ea; ea = tmp; }
        if (ea < sa) ea += Math.PI * 2;
        for (var a = sa; a <= ea + 1e-6; a += 0.1) { path.push(applyT(cx + Math.cos(a) * r, cy + Math.sin(a) * r)); }
        curX = cx + Math.cos(ea) * r; curY = cy + Math.sin(ea) * r;
      },
      arcTo: function (x1, y1, x2, y2) { this.lineTo(x1, y1); this.lineTo(x2, y2); },
      ellipse: function (cx, cy, rx, ry, rot, sa, ea) { for (var a = sa; a <= ea + 1e-6; a += 0.1) { path.push(applyT(cx + Math.cos(a) * rx, cy + Math.sin(a) * ry)); } },
      rect: function (x, y, w, h) { path.push(applyT(x, y)); path.push(applyT(x + w, y)); path.push(applyT(x + w, y + h)); path.push(applyT(x, y + h)); path.push(applyT(x, y)); },
      fill: function () { fillPath(parseColor(this.fillStyle)); },
      stroke: function () { strokePath(parseColor(this.strokeStyle)); },
      clip: function () {}, isPointInPath: function () { return false; }, isPointInStroke: function () { return false; },
      fillRect: function (x, y, w, h) {
        var p0 = applyT(x, y), p1 = applyT(x + w, y + h);
        // Axis-aligned fast path when the transform has no rotation/skew.
        if (T[1] === 0 && T[2] === 0) fillDeviceRect(p0[0], p0[1], p1[0], p1[1], parseColor(this.fillStyle));
        else { var save = path; path = [applyT(x, y), applyT(x + w, y), applyT(x + w, y + h), applyT(x, y + h)]; fillPath(parseColor(this.fillStyle)); path = save; }
      },
      strokeRect: function (x, y, w, h) {
        var rgba = parseColor(this.strokeStyle), a = applyT(x, y), b = applyT(x + w, y), c = applyT(x + w, y + h), d = applyT(x, y + h);
        line(a[0], a[1], b[0], b[1], rgba, this.lineWidth); line(b[0], b[1], c[0], c[1], rgba, this.lineWidth);
        line(c[0], c[1], d[0], d[1], rgba, this.lineWidth); line(d[0], d[1], a[0], a[1], rgba, this.lineWidth);
      },
      clearRect: function (x, y, w, h) {
        var p0 = applyT(x, y), p1 = applyT(x + w, y + h);
        var xa = Math.round(Math.min(p0[0], p1[0])), xb = Math.round(Math.max(p0[0], p1[0]));
        var ya = Math.round(Math.min(p0[1], p1[1])), yb = Math.round(Math.max(p0[1], p1[1]));
        for (var yy = ya; yy < yb; yy++) for (var xx = xa; xx < xb; xx++) clearPx(xx, yy);
      },
      // Text: measure by an average glyph advance derived from the font-size in
      // `font`; render as a filled box of that metric so text visibly rasters.
      __fontPx: function () { var m = /(\d+(?:\.\d+)?)px/.exec(this.font); return m ? parseFloat(m[1]) : 10; },
      measureText: function (t) {
        var fs = this.__fontPx(); var w = String(t).length * fs * 0.55;
        return { width: w, actualBoundingBoxAscent: fs * 0.8, actualBoundingBoxDescent: fs * 0.2, actualBoundingBoxLeft: 0, actualBoundingBoxRight: w, fontBoundingBoxAscent: fs * 0.8, fontBoundingBoxDescent: fs * 0.2 };
      },
      fillText: function (t, x, y) {
        var fs = this.__fontPx(), w = this.measureText(t).width, rgba = parseColor(this.fillStyle);
        var ox = x; if (this.textAlign === 'center') ox -= w / 2; else if (this.textAlign === 'right' || this.textAlign === 'end') ox -= w;
        var oy = y - fs * 0.8;
        var a = applyT(ox, oy), b = applyT(ox + w, oy + fs);
        if (T[1] === 0 && T[2] === 0) fillDeviceRect(a[0], a[1], b[0], b[1], rgba);
      },
      strokeText: function (t, x, y) { this.fillText(t, x, y); },
      drawImage: function (img, dx, dy, dw, dh) {
        // Copy from another canvas's backing buffer (or an ImageData-like).
        var src = (img && img.getContext) ? img.getContext('2d') : img;
        var sbuf = src && (src.__buf || src.data), sw = src && (src.__w || src.width), sh = src && (src.__h || src.height);
        if (!sbuf) return;
        if (dw === undefined) { dw = sw; dh = sh; }
        for (var yy = 0; yy < dh; yy++) for (var xx = 0; xx < dw; xx++) {
          var srx = Math.floor(xx / dw * sw), sry = Math.floor(yy / dh * sh), si = (sry * sw + srx) * 4;
          var p = applyT(dx + xx, dy + yy); blend(p[0], p[1], [sbuf[si], sbuf[si + 1], sbuf[si + 2], sbuf[si + 3]]);
        }
      },
      createLinearGradient: function () { return { addColorStop: function () {} }; },
      createRadialGradient: function () { return { addColorStop: function () {} }; },
      createConicGradient: function () { return { addColorStop: function () {} }; },
      createPattern: function () { return null; },
      getImageData: function (x, y, w, h) {
        x = x | 0; y = y | 0; w = w | 0; h = h | 0;
        var out = new Uint8ClampedArray(Math.max(0, w * h * 4));
        for (var yy = 0; yy < h; yy++) for (var xx = 0; xx < w; xx++) {
          var sx = x + xx, sy = y + yy, di = (yy * w + xx) * 4;
          if (sx >= 0 && sy >= 0 && sx < W_ && sy < H_) { var si = (sy * W_ + sx) * 4; out[di] = buf[si]; out[di + 1] = buf[si + 1]; out[di + 2] = buf[si + 2]; out[di + 3] = buf[si + 3]; }
        }
        return { data: out, width: w, height: h, colorSpace: 'srgb' };
      },
      putImageData: function (imgData, dx, dy) {
        dx = dx | 0; dy = dy | 0; var d = imgData.data, iw = imgData.width, ih = imgData.height;
        for (var yy = 0; yy < ih; yy++) for (var xx = 0; xx < iw; xx++) {
          var tx = dx + xx, ty = dy + yy; if (tx < 0 || ty < 0 || tx >= W_ || ty >= H_) continue;
          var si = (yy * iw + xx) * 4, ti = (ty * W_ + tx) * 4;
          buf[ti] = d[si]; buf[ti + 1] = d[si + 1]; buf[ti + 2] = d[si + 2]; buf[ti + 3] = d[si + 3];
        }
      },
      createImageData: function (w, h) { if (w && w.width) { h = w.height; w = w.width; } return { data: new Uint8ClampedArray(Math.max(0, (w | 0) * (h | 0) * 4)), width: w | 0, height: h | 0, colorSpace: 'srgb' }; },
      setLineDash: function () {}, getLineDash: function () { return []; },
      setLineDashOffset: function () {}, getContextAttributes: function () { return { alpha: true }; },
      save2: function () {}
    };
    return ctx;
  }
  Element.prototype.getContext = function (kind) {
    if (String(kind).indexOf('2d') === 0) { if (!this.__ctx2d) this.__ctx2d = realCtx2d(this); return this.__ctx2d; }
    return null; // webgl/webgpu unsupported headless — null lets libs fall back
  };
  Element.prototype.toDataURL = function () { return 'data:,'; };
  Element.prototype.toBlob = function (cb) { if (typeof cb === 'function') setTimeout(function () { cb(new W.Blob([])); }, 0); };

  // <style>/<link>.sheet — a minimal CSSStyleSheet so `'insertRule' in sheet`
  // and `sheet.insertRule(...)` (CSS-in-JS libs) don't throw on `undefined`.
  def('sheet', function () {
    var tag = this.tagName;
    if (tag !== 'STYLE' && tag !== 'LINK') return null;
    if (!this.__sheet) {
      var rules = [];
      this.__sheet = {
        type: 'text/css', href: null, title: null, disabled: false, ownerNode: this,
        cssRules: rules, rules: rules, media: { mediaText: '', length: 0, item: function () { return null; } },
        insertRule: function (rule, index) { var i = (index == null) ? rules.length : index; rules.splice(i, 0, { cssText: String(rule), type: 1 }); return i; },
        deleteRule: function (index) { rules.splice(index, 1); },
        addRule: function (sel, decl) { rules.push({ cssText: sel + '{' + (decl || '') + '}', type: 1 }); return -1; },
        removeRule: function (index) { rules.splice(index || 0, 1); },
        replace: function () { return Promise.resolve(this); }, replaceSync: function () {}
      };
    }
    return this.__sheet;
  });

  // new Image()/Audio()/Option() — return real elements. Setting `.src` on an
  // <img> schedules a `load` event so lazy-loaders / preloaders proceed instead
  // of waiting forever on an onload that never fires (a common spin source).
  W.Image = function (w, h) { var el = document.createElement('img'); if (w != null) el.width = w; if (h != null) el.height = h; return el; };
  W.Audio = function (src) { var el = document.createElement('audio'); if (src != null) el.src = src; return el; };
  W.Option = function (text, value, defaultSelected, selected) {
    var el = document.createElement('option');
    if (text != null) el.textContent = String(text);
    if (value != null) el.setAttribute('value', String(value));
    if (selected) el.setAttribute('selected', 'selected');
    return el;
  };
  W.postMessage = function (data) {
    setTimeout(function () { try { W.dispatchEvent({ type: 'message', data: data, origin: '', source: W, ports: [] }); } catch (e) {} }, 0);
  };

  // Override `src` (was a plain attribute reflection) so setting an <img>'s src
  // schedules a `load` event — onload handlers and addEventListener('load') both
  // fire, so preloaders/lazy-loaders advance instead of awaiting a load forever.
  def('src',
    function () { return __valor_getAttr(this.__id, 'src'); },
    function (v) {
      __valor_setAttr(this.__id, 'src', String(v));
      if (this.tagName === 'IMG') {
        var self = this;
        setTimeout(function () {
          self.__complete = true;
          try { if (typeof self.onload === 'function') self.onload({ type: 'load', target: self }); } catch (e) {}
          try { dispatch(self.__id, 'load'); } catch (e) {}
        }, 0);
      }
    });
  def('complete', function () { return this.__complete !== false; }, function (v) { this.__complete = !!v; });
  def('currentSrc', function () { return __valor_getAttr(this.__id, 'src'); });
  def('naturalWidth', function () { return 0; }, function () {});
  def('naturalHeight', function () { return 0; }, function () {});

  // Fire a `load`/`error` event on a dynamically-injected `<script>` after the
  // engine has fetched+run it. This is the linchpin of webpack/rspack dynamic
  // chunk loading: `__webpack_require__.l` sets `script.onload` and resolves the
  // `__webpack_require__.e(chunkId)` promise from it, so code-split bundles
  // (React.lazy, route chunks, GitHub's react-partial hydration) only advance
  // once this fires. Called from the engine event loop via __valor_fire_script_event.
  W.__valor_fire_script_event = function (id, ok) {
    var el; try { el = wrap(id); } catch (e) { return; }
    if (!el) return;
    var type = ok ? 'load' : 'error';
    el.__complete = true;
    var ev = { type: type, target: el, currentTarget: el, bubbles: false };
    try { if (typeof el['on' + type] === 'function') el['on' + type](ev); } catch (e) {}
    try { dispatch(id, type, ev); } catch (e) {}
  };

  // --- Events: listeners + capture/bubble dispatch ---------------------------
  var listeners = Object.create(null); // id -> { type -> [ { fn, capture } ] }
  function normCapture(opts) { return (opts && typeof opts === 'object') ? !!opts.capture : !!opts; }
  Element.prototype.addEventListener = function (type, fn, opts) {
    if (!fn) return;
    var byType = listeners[this.__id] || (listeners[this.__id] = Object.create(null));
    (byType[type] || (byType[type] = [])).push({ fn: fn, capture: normCapture(opts) });
  };
  Element.prototype.removeEventListener = function (type, fn, opts) {
    var byType = listeners[this.__id]; if (!byType || !byType[type]) return;
    var want = normCapture(opts);
    byType[type] = byType[type].filter(function (l) { return !(l.fn === fn && l.capture === want); });
  };
  Element.prototype.dispatchEvent = function (ev) { return dispatch(this.__id, ev && ev.type, ev); };

  function dispatch(targetId, type, providedEvent) {
    var ids = __valor_ancestors(targetId).split(/\s+/).filter(Boolean).map(function (x) { return parseInt(x, 10); });
    var stopped = false, immediate = false;
    var event = providedEvent || {};
    event.type = type;
    event.target = wrap(targetId);
    event.currentTarget = null;
    if (event.defaultPrevented === undefined) event.defaultPrevented = false;
    event.preventDefault = function () { this.defaultPrevented = true; };
    event.stopPropagation = function () { stopped = true; };
    event.stopImmediatePropagation = function () { stopped = true; immediate = true; };
    function invoke(id, phase) {
      var byType = listeners[id]; if (!byType || !byType[type]) return;
      var list = byType[type].slice();
      for (var i = 0; i < list.length && !immediate; i++) {
        var wantCapture = phase === 'capture';
        if (phase === 'target' || list[i].capture === wantCapture) {
          event.currentTarget = wrap(id); event.eventPhase = (phase === 'capture') ? 1 : (phase === 'target' ? 2 : 3);
          try { list[i].fn.call(event.currentTarget, event); } catch (e) {}
        }
      }
    }
    for (var i = 0; i < ids.length - 1 && !stopped; i++) invoke(ids[i], 'capture');
    if (!stopped) { immediate = false; invoke(targetId, 'target'); }
    for (var j = ids.length - 2; j >= 0 && !stopped; j--) { immediate = false; invoke(ids[j], 'bubble'); }
    return !event.defaultPrevented;
  }
  W.__valor_dispatch = function (targetId, type) { return dispatch(targetId, type); };

  // --- MutationObserver (real; fed by the instrumented mutations above) ------
  var mObservers = [];
  var moFlushScheduled = false;
  function moSchedule() {
    if (moFlushScheduled) return; moFlushScheduled = true;
    W.queueMicrotask(function () {
      moFlushScheduled = false;
      var list = mObservers.slice();
      for (var i = 0; i < list.length; i++) {
        var ob = list[i];
        if (ob.__queue.length) { var records = ob.__queue; ob.__queue = []; try { ob.__cb(records, ob); } catch (e) {} }
      }
    });
  }
  function isAncestorId(ancestorId, nodeId) { var p = nodeId; while (p >= 0) { if (p === ancestorId) return true; p = __valor_parentNode(p); } return false; }
  function moRecord(rec) {
    if (!mObservers.length) return;
    for (var i = 0; i < mObservers.length; i++) {
      var ob = mObservers[i];
      for (var j = 0; j < ob.__targets.length; j++) {
        var t = ob.__targets[j], o = t.opts;
        var typeOk = (rec.type === 'childList' && o.childList) || (rec.type === 'attributes' && o.attributes) || (rec.type === 'characterData' && o.characterData);
        if (!typeOk) continue;
        if (t.id !== rec.targetId && !(o.subtree && isAncestorId(t.id, rec.targetId))) continue;
        if (rec.type === 'attributes' && o.attributeFilter && o.attributeFilter.indexOf(rec.attributeName) < 0) continue;
        ob.__queue.push({
          type: rec.type, target: wrap(rec.targetId),
          addedNodes: rec.addedNodes || [], removedNodes: rec.removedNodes || [],
          previousSibling: rec.previousSibling || null, nextSibling: rec.nextSibling || null,
          attributeName: rec.attributeName || null, attributeNamespace: null, oldValue: null
        });
        moSchedule(); break;
      }
    }
  }
  function MutationObserver(cb) { this.__cb = cb; this.__targets = []; this.__queue = []; }
  MutationObserver.prototype.observe = function (target, opts) {
    opts = opts || {};
    if (opts.attributeOldValue) opts.attributes = true;
    if (opts.characterDataOldValue) opts.characterData = true;
    if (opts.attributes === undefined && opts.attributeFilter) opts.attributes = true;
    this.__targets.push({ id: target.__id, opts: opts });
    if (mObservers.indexOf(this) < 0) mObservers.push(this);
  };
  MutationObserver.prototype.disconnect = function () { this.__targets = []; this.__queue = []; var k = mObservers.indexOf(this); if (k >= 0) mObservers.splice(k, 1); };
  MutationObserver.prototype.takeRecords = function () { var r = this.__queue; this.__queue = []; return r; };
  W.MutationObserver = MutationObserver; W.WebKitMutationObserver = MutationObserver;

  // --- IntersectionObserver / ResizeObserver (real: computed from layout
  //     rects, driven by a shared observer pump hooked into the layout/scroll
  //     update cycle via __valor_observers_pump) --------------------------------
  var ioList = [], roList = [];
  // The observer pump: recompute every observed target's geometry and fire the
  // callback on a state change. Called after each layout/scroll settle by the
  // host (__valor_observers_pump), and once via microtask after observe() so
  // the initial callback fires like a real browser.
  function viewportRect() {
    var w = W.innerWidth || 0, h = W.innerHeight || 0;
    return { x: 0, y: 0, left: 0, top: 0, right: w, bottom: h, width: w, height: h, toJSON: function () { return this; } };
  }
  function parseMargin(m) {
    var parts = String(m || '0px').trim().split(/\s+/).map(function (v) { return parseFloat(v) || 0; });
    if (parts.length === 1) parts = [parts[0], parts[0], parts[0], parts[0]];
    else if (parts.length === 2) parts = [parts[0], parts[1], parts[0], parts[1]];
    else if (parts.length === 3) parts = [parts[0], parts[1], parts[2], parts[1]];
    return { top: parts[0], right: parts[1], bottom: parts[2], left: parts[3] };
  }
  function intersect(a, b) {
    var left = Math.max(a.left, b.left), top = Math.max(a.top, b.top);
    var right = Math.min(a.right, b.right), bottom = Math.min(a.bottom, b.bottom);
    if (right <= left || bottom <= top) return null;
    return { x: left, y: top, left: left, top: top, right: right, bottom: bottom, width: right - left, height: bottom - top, toJSON: function () { return this; } };
  }

  function IntersectionObserver(cb, opts) {
    this.__cb = cb; this.root = (opts && opts.root) || null;
    this.rootMargin = (opts && opts.rootMargin) || '0px 0px 0px 0px';
    var t = (opts && opts.threshold);
    this.thresholds = (t == null) ? [0] : (Array.isArray(t) ? t.slice().sort(function (x, y) { return x - y; }) : [t]);
    this.__targets = [];
  }
  IntersectionObserver.prototype.__measure = function (rec) {
    var target = rec.target;
    var bounds = rec.target.getBoundingClientRect();
    var rootBounds = this.root ? this.root.getBoundingClientRect() : viewportRect();
    var m = parseMargin(this.rootMargin);
    var rb = { left: rootBounds.left - m.left, top: rootBounds.top - m.top, right: rootBounds.right + m.right, bottom: rootBounds.bottom + m.bottom };
    var inter = intersect(bounds, rb);
    var area = bounds.width * bounds.height;
    var ratio = (inter && area > 0) ? (inter.width * inter.height) / area : 0;
    // isIntersecting: ratio strictly exceeds the smallest threshold (or, for a
    // 0 threshold, any non-zero overlap) — matches the spec's crossing rule.
    var minT = this.thresholds[0];
    var isIntersecting = inter != null && (minT === 0 ? ratio > 0 : ratio >= minT);
    return {
      target: target, isIntersecting: isIntersecting, intersectionRatio: ratio,
      boundingClientRect: bounds,
      intersectionRect: inter || { x: 0, y: 0, left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0, toJSON: function () { return this; } },
      rootBounds: rootBounds, time: (W.performance && W.performance.now) ? W.performance.now() : 0
    };
  };
  IntersectionObserver.prototype.__pump = function () {
    var entries = [], self = this;
    for (var i = 0; i < this.__targets.length; i++) {
      var rec = this.__targets[i];
      var entry = this.__measure(rec);
      if (rec.__first || entry.isIntersecting !== rec.__wasIntersecting || Math.abs(entry.intersectionRatio - rec.__lastRatio) > 1e-6) {
        rec.__first = false; rec.__wasIntersecting = entry.isIntersecting; rec.__lastRatio = entry.intersectionRatio;
        entries.push(entry);
      }
    }
    if (entries.length) { try { self.__cb(entries, self); } catch (e) {} }
  };
  IntersectionObserver.prototype.observe = function (target) {
    if (!target) return;
    for (var i = 0; i < this.__targets.length; i++) if (this.__targets[i].target === target) return;
    this.__targets.push({ target: target, __first: true, __wasIntersecting: false, __lastRatio: -1 });
    if (ioList.indexOf(this) < 0) ioList.push(this);
    var self = this;
    W.queueMicrotask(function () { self.__pump(); });
  };
  IntersectionObserver.prototype.unobserve = function (target) {
    this.__targets = this.__targets.filter(function (r) { return r.target !== target; });
  };
  IntersectionObserver.prototype.disconnect = function () { this.__targets = []; var k = ioList.indexOf(this); if (k >= 0) ioList.splice(k, 1); };
  IntersectionObserver.prototype.takeRecords = function () { return []; };
  W.IntersectionObserver = IntersectionObserver;
  W.IntersectionObserverEntry = function () {};

  function ResizeObserver(cb) { this.__cb = cb; this.__targets = []; }
  function contentRectOf(target) {
    var b = target.getBoundingClientRect();
    // contentRect is content-box relative to the padding edge; approximate with
    // the border-box less padding+border via getComputedStyle used values.
    var cs = W.getComputedStyle(target);
    function px(p) { return parseFloat(cs.getPropertyValue(p)) || 0; }
    var pl = px('padding-left'), pr = px('padding-right'), pt = px('padding-top'), pb = px('padding-bottom');
    var bl = px('border-left-width'), br = px('border-right-width'), bt = px('border-top-width'), bb = px('border-bottom-width');
    var w = Math.max(0, b.width - pl - pr - bl - br), h = Math.max(0, b.height - pt - pb - bt - bb);
    return { x: pl + bl, y: pt + bt, left: pl + bl, top: pt + bt, right: pl + bl + w, bottom: pt + bt + h, width: w, height: h, toJSON: function () { return this; } };
  }
  ResizeObserver.prototype.__pump = function () {
    var entries = [], self = this;
    for (var i = 0; i < this.__targets.length; i++) {
      var rec = this.__targets[i];
      var cr = contentRectOf(rec.target);
      if (rec.__first || cr.width !== rec.__w || cr.height !== rec.__h) {
        rec.__first = false; rec.__w = cr.width; rec.__h = cr.height;
        entries.push({ target: rec.target, contentRect: cr,
          borderBoxSize: [{ inlineSize: cr.width, blockSize: cr.height }],
          contentBoxSize: [{ inlineSize: cr.width, blockSize: cr.height }],
          devicePixelContentBoxSize: [{ inlineSize: cr.width, blockSize: cr.height }] });
      }
    }
    if (entries.length) { try { self.__cb(entries, self); } catch (e) {} }
  };
  ResizeObserver.prototype.observe = function (target) {
    if (!target) return;
    for (var i = 0; i < this.__targets.length; i++) if (this.__targets[i].target === target) return;
    this.__targets.push({ target: target, __first: true, __w: -1, __h: -1 });
    if (roList.indexOf(this) < 0) roList.push(this);
    var self = this;
    W.queueMicrotask(function () { self.__pump(); });
  };
  ResizeObserver.prototype.unobserve = function (target) {
    this.__targets = this.__targets.filter(function (r) { return r.target !== target; });
  };
  ResizeObserver.prototype.disconnect = function () { this.__targets = []; var k = roList.indexOf(this); if (k >= 0) roList.splice(k, 1); };
  W.ResizeObserver = ResizeObserver;

  // Layout/scroll settle hook: the host calls this after each relayout so
  // observers recompute against fresh geometry and fire on state changes.
  W.__valor_observers_pump = function () {
    for (var i = 0; i < roList.length; i++) roList[i].__pump();
    for (var j = 0; j < ioList.length; j++) ioList[j].__pump();
  };

  // --- Timers + microtasks (driven by JsEngine::run_event_loop) --------------
  W.setTimeout = function (fn, delay) { return __valor_setTimeout(fn, delay || 0); };
  W.setInterval = function (fn, delay) { return __valor_setInterval(fn, delay || 0); };
  W.clearTimeout = function (id) { __valor_clearTimeout(id | 0); };
  W.clearInterval = function (id) { __valor_clearTimeout(id | 0); };

  // --- fetch(url[, opts]) → Promise<Response> --------------------------------
  W.fetch = function (url, opts) {
    var target = (url && url.url) ? url.url : String(url);
    return __valor_fetch(target).then(function (body) {
      return {
        ok: true, status: 200, statusText: 'OK', redirected: false, type: 'basic', url: target, bodyUsed: false,
        headers: { get: function () { return null; }, has: function () { return false; }, forEach: function () {}, entries: function () { return []; } },
        text: function () { return Promise.resolve(body); },
        json: function () { return Promise.resolve(JSON.parse(body)); },
        arrayBuffer: function () { var a = new Uint8Array(body.length); for (var i = 0; i < body.length; i++) a[i] = body.charCodeAt(i) & 255; return Promise.resolve(a.buffer); },
        blob: function () { return Promise.resolve(new W.Blob([body])); },
        formData: function () { return Promise.resolve(new W.FormData()); },
        clone: function () { return this; }
      };
    });
  };

  // --- XMLHttpRequest (functional, backed by the same fetch native) ----------
  // readyState constants; the native fetch surfaces only the body (no status
  // line or response headers yet), so status is reported as 200 on success /
  // 0 on network error, and response headers are empty. Request headers, method,
  // async flag, abort, and the full readyState progression are honored.
  function XMLHttpRequest() {
    this.UNSENT = 0; this.OPENED = 1; this.HEADERS_RECEIVED = 2; this.LOADING = 3; this.DONE = 4;
    this.readyState = 0; this.status = 0; this.statusText = ''; this.responseText = ''; this.response = '';
    this.responseType = ''; this.responseURL = ''; this.withCredentials = false; this.timeout = 0;
    this.__url = ''; this.__method = 'GET'; this.__async = true; this.__reqHeaders = {};
    this.__aborted = false; this.__sent = false; this.__listeners = Object.create(null);
    this.onreadystatechange = null; this.onload = null; this.onerror = null; this.onloadend = null;
    this.onloadstart = null; this.onprogress = null; this.onabort = null; this.ontimeout = null;
    this.upload = { addEventListener: function () {}, removeEventListener: function () {} };
  }
  XMLHttpRequest.prototype.__setReadyState = function (s) { this.readyState = s; this.__emit('readystatechange'); };
  XMLHttpRequest.prototype.open = function (method, url, async) {
    this.__method = String(method || 'GET').toUpperCase();
    this.__url = String(url); this.__async = (async === undefined) ? true : !!async;
    this.__reqHeaders = {}; this.__aborted = false; this.__sent = false;
    this.status = 0; this.statusText = ''; this.responseText = ''; this.response = '';
    this.__setReadyState(1);
  };
  XMLHttpRequest.prototype.setRequestHeader = function (name, value) {
    if (this.readyState !== 1) throw new Error("InvalidStateError: setRequestHeader before open()");
    name = String(name); var k = name.toLowerCase();
    this.__reqHeaders[k] = this.__reqHeaders[k] ? (this.__reqHeaders[k] + ', ' + value) : String(value);
  };
  XMLHttpRequest.prototype.getAllResponseHeaders = function () {
    // No response headers available from the native fetch; report a synthetic
    // content-type so `getAllResponseHeaders()` returns a non-empty, parseable
    // block (many libraries split on it) once the response is in.
    if (this.readyState < 2) return '';
    return 'content-type: text/plain\r\n';
  };
  XMLHttpRequest.prototype.getResponseHeader = function (name) {
    if (this.readyState < 2) return null;
    return (String(name).toLowerCase() === 'content-type') ? 'text/plain' : null;
  };
  XMLHttpRequest.prototype.overrideMimeType = function () {};
  XMLHttpRequest.prototype.abort = function () {
    this.__aborted = true;
    if (this.__sent && this.readyState !== 4 && this.readyState !== 0) {
      this.readyState = 4; this.status = 0; this.__emit('readystatechange');
    }
    this.readyState = 0;
    this.__emit('abort'); this.__emit('loadend');
  };
  XMLHttpRequest.prototype.addEventListener = function (t, f) { (this.__listeners[t] || (this.__listeners[t] = [])).push(f); };
  XMLHttpRequest.prototype.removeEventListener = function (t, f) { if (this.__listeners[t]) this.__listeners[t] = this.__listeners[t].filter(function (g) { return g !== f; }); };
  XMLHttpRequest.prototype.__emit = function (type) {
    var ev = { type: type, target: this, currentTarget: this, lengthComputable: false, loaded: 0, total: 0 };
    var h = this['on' + type]; if (typeof h === 'function') { try { h.call(this, ev); } catch (e) {} }
    var self = this; (this.__listeners[type] || []).slice().forEach(function (f) { try { f.call(self, ev); } catch (e) {} });
  };
  XMLHttpRequest.prototype.__finishOk = function (body) {
    if (this.__aborted) return;
    this.status = 200; this.statusText = 'OK'; this.responseURL = this.__url; this.responseText = body;
    var rt = this.responseType;
    this.response = (rt === 'json') ? (function () { try { return JSON.parse(body); } catch (e) { return null; } })()
      : (rt === '' || rt === 'text') ? body : body;
    this.__setReadyState(2); this.__setReadyState(3);
    this.readyState = 4; this.__emit('readystatechange'); this.__emit('load'); this.__emit('loadend');
  };
  XMLHttpRequest.prototype.__finishErr = function () {
    if (this.__aborted) return;
    this.status = 0; this.readyState = 4; this.__emit('readystatechange'); this.__emit('error'); this.__emit('loadend');
  };
  XMLHttpRequest.prototype.send = function (body) {
    var self = this;
    if (this.readyState !== 1) throw new Error("InvalidStateError: send before open()");
    this.__sent = true; this.__emit('loadstart');
    // Sync and async both go through the same native fetch promise; the event
    // loop settles it. True blocking sync XHR isn't possible on this host, so
    // sync requests still deliver via the microtask/timer drain (a documented
    // approximation — real blocking sync XHR is deprecated on the web anyway).
    __valor_fetch(this.__url).then(function (b) { self.__finishOk(b); }, function () { self.__finishErr(); });
  };
  W.XMLHttpRequest = XMLHttpRequest;
  W.XMLHttpRequest.UNSENT = 0; W.XMLHttpRequest.OPENED = 1; W.XMLHttpRequest.HEADERS_RECEIVED = 2;
  W.XMLHttpRequest.LOADING = 3; W.XMLHttpRequest.DONE = 4;

  // --- document --------------------------------------------------------------
  var document = {
    getElementById: function (id) { return wrap(__valor_getElementById(String(id))); },
    querySelector: function (s) { return wrap(__valor_querySelector(String(s))); },
    querySelectorAll: function (s) { return idList(__valor_querySelectorAll(String(s))); },
    getElementsByTagName: function (t) { return idList(__valor_querySelectorAll(String(t))); },
    getElementsByClassName: function (c) { return idList(__valor_querySelectorAll('.' + String(c).trim().split(/\s+/).join('.'))); },
    getElementsByName: function (n) { return idList(__valor_querySelectorAll('[name="' + String(n) + '"]')); },
    createElement: function (tag) { return wrap(__valor_createElement(String(tag))); },
    createElementNS: function (ns, tag) { return wrap(__valor_createElement(String(tag))); },
    createTextNode: function (text) { return wrap(__valor_createTextNode(String(text))); },
    createComment: function (text) { return wrap(__valor_createComment(String(text))); },
    createDocumentFragment: function () { var f = wrap(__valor_createElement('valor-fragment')); f.__fragment = true; try { Object.defineProperty(f, 'nodeType', { value: 11, configurable: true }); } catch (e) {} return f; },
    importNode: function (node, deep) { return wrap(__valor_cloneNode(node.__id, !!deep)); },
    adoptNode: function (node) { return node; },
    contains: function (node) { return node ? __valor_contains(0, node.__id) : false; },
    createEvent: function () {
      var e = {
        type: '', bubbles: false, cancelable: false, defaultPrevented: false, detail: null, target: null, currentTarget: null,
        initEvent: function (t, b, c) { this.type = t; this.bubbles = !!b; this.cancelable = !!c; },
        initCustomEvent: function (t, b, c, d) { this.type = t; this.bubbles = !!b; this.cancelable = !!c; this.detail = d; },
        initUIEvent: function (t, b, c) { this.type = t; this.bubbles = !!b; this.cancelable = !!c; },
        initMouseEvent: function (t, b, c) { this.type = t; this.bubbles = !!b; this.cancelable = !!c; },
        preventDefault: function () { this.defaultPrevented = true; }, stopPropagation: function () {}, stopImmediatePropagation: function () {}
      };
      return e;
    },
    elementFromPoint: function () { return null; }, elementsFromPoint: function () { return nodeList([]); }
  };
  Object.defineProperty(document, 'styleSheets', { get: function () { var a = nodeList([]); return a; } });
  Object.defineProperty(document, 'body', { get: function () { return wrap(__valor_querySelector('body')); } });
  Object.defineProperty(document, 'documentElement', { get: function () { return wrap(__valor_querySelector('html')); } });
  Object.defineProperty(document, 'head', { get: function () { return wrap(__valor_querySelector('head')); } });
  Object.defineProperty(document, 'activeElement', { get: function () { return wrap(__valor_activeElement()); } });
  Object.defineProperty(document, 'scrollingElement', { get: function () { return wrap(__valor_querySelector('html')); } });
  W.document = document;

  // getComputedStyle: resolved values. The native `__valor_computedStyle` now
  // returns *used* px for layout properties (width/height/top/left/right/bottom
  // + margin/padding/border-width) by querying the layout resolver, and cascaded
  // values for everything else — "" when a property is left at its initial.
  W.getComputedStyle = function (el) {
    var id = (el && el.__id !== undefined) ? el.__id : -1;
    function get(prop) { return id < 0 ? '' : __valor_computedStyle(id, kebab(String(prop))); }
    return new Proxy({}, {
      get: function (t, p) {
        if (p === 'getPropertyValue') return function (prop) { return get(prop); };
        if (p === 'getPropertyPriority') return function () { return ''; };
        if (p === 'length') return 0;
        if (p === 'item') return function () { return ''; };
        if (typeof p !== 'string') return undefined;
        return get(p);
      }
    });
  };

  // Non-standard helper to advance keyboard focus (real Tab-key wiring belongs
  // to the input layer): returns the newly-focused element.
  W.__valor_focusNextElement = function (forward) { return wrap(__valor_focusNext(forward !== false)); };

  // Canonical constructors (so `node instanceof Node/Element/HTMLElement` holds
  // for our wrappers). bootstrap.js must NOT overwrite these.
  W.Node = Element; W.Element = Element; W.HTMLElement = Element; W.CharacterData = Element; W.Text = Element;
})();
"#;
