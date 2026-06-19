//! DOM bindings exposed to JavaScript.
//!
//! A tiny native surface (`__valor_*` global functions operating on `NodeId`
//! integer handles) is installed onto the V8 global, then a JS prelude builds an
//! ergonomic `document` + `Element` API on top of it. Mutations route through the
//! existing engine seams — `Styler::set_inline_style` for `element.style.*` and
//! `DomTree::set_class`/`set_attribute` + `Styler::restyle_subtree` for class and
//! attribute writes — so script-driven changes flow into incremental relayout.

use core::ffi::c_void;
use rewrite_core::{DomBroadcast, NodeId, Subscriptions};
use rewrite_css::Styler;
use rewrite_html::{DomTree, DomUpdate, NodeData};
use std::collections::HashMap;
use std::sync::Arc;
use v8::{
    Context, ContextScope, External, Function, FunctionCallbackArguments, Global, Isolate, Local,
    ReturnValue, String as V8String,
};

/// Host state shared with every native DOM callback (via an `External` pointer).
pub struct DomBindings {
    tree: Arc<DomTree>,
    styler: Arc<Styler>,
    subscriptions: Arc<Subscriptions>,
}

impl DomBindings {
    /// Create bindings over a page's DOM tree, styler, and subscription bus.
    pub fn new(tree: Arc<DomTree>, styler: Arc<Styler>, subscriptions: Arc<Subscriptions>) -> Self {
        Self {
            tree,
            styler,
            subscriptions,
        }
    }

    /// Document-order ancestor path from the document root down to `node`
    /// (inclusive), as a space-joined id list. Used by JS event dispatch to walk
    /// the capture/bubble path.
    fn ancestors(&self, handle: i32) -> String {
        let Some(start) = self.node_any(handle) else {
            return String::new();
        };
        let mut chain = vec![start.0];
        let mut current = self.tree.parent(start);
        while let Some(parent) = current {
            chain.push(parent.0);
            current = self.tree.parent(parent);
        }
        chain.reverse();
        chain
            .into_iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Create a detached element with the given tag; returns its node handle.
    fn create_element(&self, tag: &str) -> i32 {
        let interned = self.tree.interner.get_or_intern(tag.to_ascii_lowercase());
        let data = NodeData::Element {
            tag: interned,
            attributes: HashMap::new(),
        };
        let node = self.tree.apply_update(DomUpdate::CreateNode(data));
        self.styler.style_node(node);
        node.0 as i32
    }

    /// Append `child` to `parent`, re-cascade, and broadcast the structural
    /// change so layout picks up the new node.
    fn append_child(&self, parent: i32, child: i32) {
        let (Some(parent), Some(child)) = (self.node(parent), self.node_any(child)) else {
            return;
        };
        self.tree
            .apply_update(DomUpdate::AppendChild { parent, child });
        self.styler.restyle_node(child);
        self.subscriptions
            .notify_dom(DomBroadcast::CreateNode { node: child, parent });
    }

    /// Resolve a handle to any existing node (element or otherwise).
    fn node_any(&self, handle: i32) -> Option<NodeId> {
        if handle < 0 {
            return None;
        }
        let node = NodeId(handle as u32);
        (self.tree.get_node(node).is_some()).then_some(node)
    }

    /// Find the first element with the given `id` attribute, in document order.
    fn get_element_by_id(&self, id: &str) -> i32 {
        for (idx, node) in self.tree.nodes.iter() {
            if let NodeData::Element { .. } = node {
                let node_id = NodeId(idx as u32);
                if self
                    .tree
                    .node_attribute(node_id, "id")
                    .is_some_and(|value| value.as_ref() == id)
                {
                    return idx as i32;
                }
            }
        }
        -1
    }

    /// First element matching a simple selector (`#id`, `.class`, or `tag`).
    fn query_selector(&self, selector: &str) -> i32 {
        self.query_all(selector).first().copied().map_or(-1, |n| n as i32)
    }

    /// All elements matching a simple selector, as a space-joined id list.
    fn query_selector_all(&self, selector: &str) -> String {
        self.query_all(selector)
            .into_iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Shared matcher for `#id` / `.class` / `tag` selectors, in document order.
    fn query_all(&self, selector: &str) -> Vec<u32> {
        let selector = selector.trim();
        let mut out = Vec::new();
        for (idx, node) in self.tree.nodes.iter() {
            let NodeData::Element { tag, .. } = node else {
                continue;
            };
            let node_id = NodeId(idx as u32);
            let hit = if let Some(id) = selector.strip_prefix('#') {
                self.tree
                    .node_attribute(node_id, "id")
                    .is_some_and(|value| value.as_ref() == id)
            } else if let Some(class) = selector.strip_prefix('.') {
                self.tree
                    .node_attribute(node_id, "class")
                    .is_some_and(|value| value.split_whitespace().any(|c| c == class))
            } else {
                self.tree.interner.resolve(tag).eq_ignore_ascii_case(selector)
            };
            if hit {
                out.push(idx as u32);
            }
        }
        out
    }

    /// Resolve an integer handle to an existing element node.
    fn node(&self, handle: i32) -> Option<NodeId> {
        if handle < 0 {
            return None;
        }
        let node_id = NodeId(handle as u32);
        matches!(self.tree.get_node(node_id), Some(NodeData::Element { .. })).then_some(node_id)
    }

    /// Apply `element.style.* = …`: replace the node's inline declaration.
    fn set_style(&self, handle: i32, css_text: &str) {
        if let Some(node) = self.node(handle) {
            self.styler.set_inline_style(node, css_text);
        }
    }

    /// Set an attribute and re-cascade the subtree.
    fn set_attr(&self, handle: i32, name: &str, value: &str) {
        if let Some(node) = self.node(handle) {
            self.tree.set_attribute(node, name, value);
            self.styler.restyle_subtree(node);
        }
    }

    /// Read an attribute (empty string when absent).
    fn get_attr(&self, handle: i32, name: &str) -> String {
        self.node(handle)
            .and_then(|node| self.tree.node_attribute(node, name))
            .map(|value| value.into_string())
            .unwrap_or_default()
    }

    /// Replace the class list and re-cascade the subtree.
    fn set_class(&self, handle: i32, class_list: &str) {
        if let Some(node) = self.node(handle) {
            self.tree.set_class(node, class_list);
            self.styler.restyle_subtree(node);
        }
    }

    /// Read the class list (empty string when absent).
    fn get_class(&self, handle: i32) -> String {
        self.get_attr(handle, "class")
    }

    /// Read the (lowercased) tag name.
    fn tag_name(&self, handle: i32) -> String {
        self.node(handle)
            .and_then(|node| self.tree.get_node(node))
            .and_then(|node| match node {
                NodeData::Element { tag, .. } => Some(self.tree.interner.resolve(tag).to_owned()),
                _ => None,
            })
            .unwrap_or_default()
    }
}

/// Recover the `&DomBindings` an `External` callback-data pointer refers to.
fn bindings(args: &FunctionCallbackArguments) -> Option<&'static DomBindings> {
    let external = Local::<External>::try_from(args.data()).ok()?;
    let ptr = external.value();
    if ptr.is_null() {
        return None;
    }
    // SAFETY: the pointer was produced from a `&DomBindings` whose backing box is
    // owned by the `JsEngine` for at least as long as any callback can run.
    Some(unsafe { &*ptr.cast::<DomBindings>() })
}

/// Read callback argument `index` as a string ("" if missing/uncoercible).
fn arg_str(scope: &mut v8::PinScope<'_, '_>, args: &FunctionCallbackArguments, index: i32) -> String {
    args.get(index)
        .to_string(scope)
        .map_or_else(String::new, |value| value.to_rust_string_lossy(scope))
}

/// Read callback argument `index` as an i32 (-1 if missing/uncoercible).
fn arg_i32(scope: &mut v8::PinScope<'_, '_>, args: &FunctionCallbackArguments, index: i32) -> i32 {
    args.get(index).int32_value(scope).unwrap_or(-1)
}

fn cb_get_element_by_id(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let id = arg_str(scope, &args, 0);
    let result = bindings(&args).map_or(-1, |dom| dom.get_element_by_id(&id));
    ret.set_int32(result);
}

fn cb_query_selector(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let selector = arg_str(scope, &args, 0);
    let result = bindings(&args).map_or(-1, |dom| dom.query_selector(&selector));
    ret.set_int32(result);
}

fn cb_query_selector_all(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let selector = arg_str(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.query_selector_all(&selector));
    set_string(scope, &mut ret, &result);
}

fn cb_set_style(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let css = arg_str(scope, &args, 1);
    if let Some(dom) = bindings(&args) {
        dom.set_style(handle, &css);
    }
    ret.set_undefined();
}

fn cb_set_attr(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let name = arg_str(scope, &args, 1);
    let value = arg_str(scope, &args, 2);
    if let Some(dom) = bindings(&args) {
        dom.set_attr(handle, &name, &value);
    }
    ret.set_undefined();
}

fn cb_get_attr(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let name = arg_str(scope, &args, 1);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.get_attr(handle, &name));
    set_string(scope, &mut ret, &result);
}

fn cb_set_class(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let class_list = arg_str(scope, &args, 1);
    if let Some(dom) = bindings(&args) {
        dom.set_class(handle, &class_list);
    }
    ret.set_undefined();
}

fn cb_get_class(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.get_class(handle));
    set_string(scope, &mut ret, &result);
}

fn cb_tag_name(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.tag_name(handle));
    set_string(scope, &mut ret, &result);
}

fn cb_ancestors(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let handle = arg_i32(scope, &args, 0);
    let result = bindings(&args).map_or_else(String::new, |dom| dom.ancestors(handle));
    set_string(scope, &mut ret, &result);
}

fn cb_create_element(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let tag = arg_str(scope, &args, 0);
    let result = bindings(&args).map_or(-1, |dom| dom.create_element(&tag));
    ret.set_int32(result);
}

fn cb_append_child(
    scope: &mut v8::PinScope<'_, '_>,
    args: FunctionCallbackArguments,
    mut ret: ReturnValue,
) {
    let parent = arg_i32(scope, &args, 0);
    let child = arg_i32(scope, &args, 1);
    if let Some(dom) = bindings(&args) {
        dom.append_child(parent, child);
    }
    ret.set_undefined();
}

/// Set a `ReturnValue` to a JS string (undefined if allocation fails).
fn set_string(scope: &mut v8::PinScope<'_, '_>, ret: &mut ReturnValue, text: &str) {
    if let Some(value) = V8String::new(scope, text) {
        ret.set(value.into());
    } else {
        ret.set_undefined();
    }
}

/// Install the native `__valor_*` functions onto the global object, then run the
/// JS prelude that builds `document` and the `Element` wrappers.
///
/// The `bindings_ptr` must point to a `DomBindings` that outlives every script
/// execution on this engine.
pub(crate) fn install(
    isolate_mut: &mut Isolate,
    context: &Global<Context>,
    bindings_ptr: *const DomBindings,
) {
    v8::scope!(let scope, isolate_mut);
    let local_context: Local<Context> = Local::new(scope, context);
    let scope = &mut ContextScope::new(scope, local_context);
    let global = local_context.global(scope);

    // Register one native callback under `name`, carrying the bindings pointer as
    // the function's `External` data.
    macro_rules! register {
        ($name:expr, $callback:expr) => {{
            // SAFETY: the External merely carries the bindings pointer; it is
            // read back (and null-checked) in `bindings()` before any deref.
            let external = External::new(scope, bindings_ptr as *mut c_void);
            if let Some(function) = Function::builder($callback).data(external.into()).build(scope)
                && let Some(key) = V8String::new(scope, $name)
            {
                let assigned: Option<bool> = global.set(scope, key.into(), function.into());
                drop(assigned);
            }
        }};
    }

    register!("__valor_getElementById", cb_get_element_by_id);
    register!("__valor_querySelector", cb_query_selector);
    register!("__valor_querySelectorAll", cb_query_selector_all);
    register!("__valor_setStyle", cb_set_style);
    register!("__valor_setAttr", cb_set_attr);
    register!("__valor_getAttr", cb_get_attr);
    register!("__valor_setClass", cb_set_class);
    register!("__valor_getClass", cb_get_class);
    register!("__valor_tagName", cb_tag_name);
    register!("__valor_ancestors", cb_ancestors);
    register!("__valor_createElement", cb_create_element);
    register!("__valor_appendChild", cb_append_child);
}

/// JS prelude: builds `document` + an `Element` wrapper over the native surface.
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

  globalThis.document = {
    getElementById: function (id) { return wrap(__valor_getElementById(String(id))); },
    querySelector: function (s) { return wrap(__valor_querySelector(String(s))); },
    querySelectorAll: function (s) {
      return __valor_querySelectorAll(String(s)).split(/\s+/).filter(Boolean).map(function (x) { return wrap(parseInt(x, 10)); });
    },
    createElement: function (tag) { return wrap(__valor_createElement(String(tag))); }
  };
  Object.defineProperty(globalThis.document, 'body', {
    get: function () { return wrap(__valor_querySelector('body')); }
  });
  globalThis.Element = Element;
})();
"#;
