//! DOM bindings exposed to JavaScript.
//!
//! A tiny native surface (`__valor_*` global functions operating on `NodeId`
//! integer handles) is installed onto the V8 global ([`callbacks`]), then a JS
//! prelude ([`prelude`]) builds an ergonomic `document` + `Element` API on top.
//! Mutations route through the existing engine seams — `Styler::set_inline_style`
//! for `element.style.*`, `set_class`/`set_attribute` + `restyle_subtree` for
//! class/attribute writes, and structural broadcasts for create/append — so
//! script-driven changes flow into incremental relayout.
//!
//! Layout of this module:
//! - [`mod@callbacks`] — V8 marshalling: native callbacks + `install`.
//! - [`mod@timers`] — the `setTimeout`/`clearTimeout` registry.
//! - [`mod@prelude`] — the JS that builds the web-like API.
//! - this file — [`DomBindings`] and the DOM operations the callbacks invoke.

mod callbacks;
mod prelude;
mod timers;

pub(crate) use callbacks::install;
pub(crate) use prelude::DOM_PRELUDE;

use core::cell::RefCell;
use rewrite_core::{DomBroadcast, NodeId, Parser, Subscriptions};
use rewrite_css::{Styler, matches_selector_list, parse_selector_list};
use rewrite_html::{DomTree, DomUpdate, HtmlParser, NodeData};
use std::collections::HashMap;
use std::sync::Arc;
use timers::{DueTimer, Timers};
use v8::{Function, Global, PromiseResolver};

/// A `fetch()` awaiting resolution by the event loop: the requested URL and the
/// promise resolver to settle once the body arrives.
pub(crate) struct PendingFetch {
    pub(crate) url: String,
    pub(crate) resolver: Global<PromiseResolver>,
}

/// Host state shared with every native DOM callback (via an `External` pointer).
pub struct DomBindings {
    tree: Arc<DomTree>,
    styler: Arc<Styler>,
    subscriptions: Arc<Subscriptions>,
    /// Pending `setTimeout` callbacks, drained by `JsEngine::run_event_loop`.
    /// `RefCell` because native callbacks hold only `&DomBindings` (the engine is
    /// single-threaded, so there is no cross-thread access to guard).
    timers: RefCell<Timers>,
    /// The currently focused element (`document.activeElement`), if any.
    focused: RefCell<Option<NodeId>>,
    /// `fetch()` calls awaiting resolution, settled by `run_event_loop`.
    fetches: RefCell<Vec<PendingFetch>>,
}

impl DomBindings {
    /// Create bindings over a page's DOM tree, styler, and subscription bus.
    pub fn new(tree: Arc<DomTree>, styler: Arc<Styler>, subscriptions: Arc<Subscriptions>) -> Self {
        Self {
            tree,
            styler,
            subscriptions,
            timers: RefCell::new(Timers::default()),
            focused: RefCell::new(None),
            fetches: RefCell::new(Vec::new()),
        }
    }

    /// Queue a `fetch()` to be performed by the event loop.
    fn queue_fetch(&self, url: String, resolver: Global<PromiseResolver>) {
        self.fetches.borrow_mut().push(PendingFetch { url, resolver });
    }

    /// Take one pending fetch to perform (driven by the event loop).
    pub(crate) fn take_fetch(&self) -> Option<PendingFetch> {
        self.fetches.borrow_mut().pop()
    }

    // --- Node handle helpers -------------------------------------------------

    /// Resolve a handle to an existing *element* node.
    fn node(&self, handle: i32) -> Option<NodeId> {
        let node = self.node_any(handle)?;
        matches!(self.tree.get_node(node), Some(NodeData::Element { .. })).then_some(node)
    }

    /// Resolve a handle to any existing node (element, text, …).
    fn node_any(&self, handle: i32) -> Option<NodeId> {
        if handle < 0 {
            return None;
        }
        let node = NodeId(handle as u32);
        self.tree.get_node(node).is_some().then_some(node)
    }

    // --- Queries -------------------------------------------------------------

    /// Find the first element with the given `id` attribute, in document order.
    fn get_element_by_id(&self, id: &str) -> i32 {
        for (idx, node) in self.tree.nodes.iter() {
            let node_id = NodeId(idx as u32);
            if matches!(node, NodeData::Element { .. })
                && self.is_connected(node_id)
                && self
                    .tree
                    .node_attribute(node_id, "id")
                    .is_some_and(|value| value.as_ref() == id)
            {
                return idx as i32;
            }
        }
        -1
    }

    /// Whether `node` is attached to the real document root. Fragment parsing
    /// (`innerHTML`) leaves orphan `<html>/<body>` nodes behind; queries must not
    /// match those, so they walk up to confirm a path to [`NodeId::ROOT`].
    fn is_connected(&self, node: NodeId) -> bool {
        let mut cursor = Some(node);
        while let Some(current) = cursor {
            if current == NodeId::ROOT {
                return true;
            }
            cursor = self.tree.parent(current);
        }
        false
    }

    /// First element matching `selector` (full selector syntax), or -1.
    fn query_selector(&self, selector: &str) -> i32 {
        self.matching_nodes(selector, true)
            .first()
            .map_or(-1, |&node| node as i32)
    }

    /// All elements matching `selector`, as a space-joined id list.
    fn query_selector_all(&self, selector: &str) -> String {
        self.matching_nodes(selector, false)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Element ids matching `selector` in document order, using the full CSS
    /// matcher (parsed via the shared selector parser). `first_only` stops at the
    /// first hit. Returns empty for an invalid selector.
    fn matching_nodes(&self, selector: &str, first_only: bool) -> Vec<u32> {
        let Some(list) = parse_selector_list(selector) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (idx, node) in self.tree.nodes.iter() {
            let node_id = NodeId(idx as u32);
            if matches!(node, NodeData::Element { .. })
                && !self.tree.is_removed(node_id)
                && self.is_connected(node_id)
                && matches_selector_list(&self.tree, node_id, &list)
            {
                out.push(idx as u32);
                if first_only {
                    break;
                }
            }
        }
        out
    }

    /// Document-order ancestor path from the document root down to `node`
    /// (inclusive), as a space-joined id list — the event capture/bubble path.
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

    // --- Mutations -----------------------------------------------------------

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

    /// Create a detached text node; returns its node handle.
    fn create_text_node(&self, text: &str) -> i32 {
        let node = self
            .tree
            .apply_update(DomUpdate::CreateNode(NodeData::Text(text.into())));
        node.0 as i32
    }

    /// Append `child` (any node) to `parent` (an element), re-cascade, and
    /// broadcast the structural change so layout picks up the new node.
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

    /// Replace a node's children with a single text node (`textContent = …`).
    fn set_text_content(&self, handle: i32, text: &str) {
        let Some(node) = self.node(handle) else {
            return;
        };
        for child in self.tree.children(node).collect::<Vec<_>>() {
            self.tree.remove_node(child);
            self.subscriptions
                .notify_dom(DomBroadcast::RemoveNode { node: child, parent: node });
        }
        let text_node = self
            .tree
            .apply_update(DomUpdate::CreateNode(NodeData::Text(text.into())));
        self.tree
            .apply_update(DomUpdate::AppendChild {
                parent: node,
                child: text_node,
            });
        self.subscriptions.notify_dom(DomBroadcast::CreateNode {
            node: text_node,
            parent: node,
        });
    }

    /// Concatenated text of a node's descendants (`textContent` getter).
    fn get_text_content(&self, handle: i32) -> String {
        let mut out = String::new();
        if let Some(node) = self.node_any(handle) {
            self.collect_text(node, &mut out);
        }
        out
    }

    /// Depth-first text accumulation in DOM order.
    fn collect_text(&self, node: NodeId, out: &mut String) {
        if let Some(NodeData::Text(text)) = self.tree.get_node(node) {
            out.push_str(text);
            return;
        }
        // `children()` yields reverse DOM order; reverse for correct text order.
        let mut kids: Vec<NodeId> = self.tree.children(node).collect();
        kids.reverse();
        for kid in kids {
            self.collect_text(kid, out);
        }
    }

    /// Replace a node's children with the parsed `html` fragment (`innerHTML`).
    ///
    /// The fragment is parsed as a document into a fresh *orphan* document node
    /// (so it never attaches to the real page root), then the synthetic `<body>`'s
    /// children are reparented under `target`, styled, and announced to layout.
    fn set_inner_html(&self, handle: i32, html: &str) {
        let Some(target) = self.node(handle) else {
            return;
        };
        // Clear existing children.
        for child in self.tree.children(target).collect::<Vec<_>>() {
            self.tree.remove_node(child);
            self.subscriptions
                .notify_dom(DomBroadcast::RemoveNode { node: child, parent: target });
        }

        // Parse the fragment; newly-created nodes occupy [start, end).
        let start = self.tree.nodes.count() as u32;
        {
            let tree = self.tree.clone();
            let mut parser =
                HtmlParser::new(move |update| tree.apply_update(update), self.tree.interner.clone());
            parser.process(html);
            parser.finish();
        }
        let end = self.tree.nodes.count() as u32;

        // The document parser places flow content under a synthetic <body>.
        let Some(body) = (start..end)
            .map(NodeId)
            .find(|&node| self.is_element_named(node, "body"))
        else {
            return;
        };

        // Reparent the body's children to the target in DOM order (children()
        // yields reverse-DOM order, so reverse it), then style + announce them.
        let mut kids: Vec<NodeId> = self.tree.children(body).collect();
        kids.reverse();
        for &kid in &kids {
            self.tree.apply_update(DomUpdate::AppendChild {
                parent: target,
                child: kid,
            });
        }
        for &kid in &kids {
            self.announce_subtree(kid, target);
        }
        // Re-match ancestor-dependent (combinator) selectors over the new subtree.
        self.styler.restyle_subtree(target);
    }

    /// Whether `node` is an element whose (lowercased) tag equals `name`.
    fn is_element_named(&self, node: NodeId, name: &str) -> bool {
        matches!(self.tree.get_node(node),
            Some(NodeData::Element { tag, .. }) if self.tree.interner.resolve(tag) == name)
    }

    /// Style every node in a freshly-attached subtree and broadcast each as a
    /// `CreateNode` so layout builds it (parents before children, DOM order).
    fn announce_subtree(&self, node: NodeId, parent: NodeId) {
        self.styler.style_node(node);
        self.subscriptions
            .notify_dom(DomBroadcast::CreateNode { node, parent });
        let mut kids: Vec<NodeId> = self.tree.children(node).collect();
        kids.reverse();
        for kid in kids {
            self.announce_subtree(kid, node);
        }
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

    // --- Timers --------------------------------------------------------------

    /// Schedule a one-shot `setTimeout` callback; returns its timer id.
    fn set_timeout(&self, callback: Global<Function>, delay_ms: f64) -> u32 {
        self.timers.borrow_mut().add(delay_ms, None, callback)
    }

    /// Schedule a repeating `setInterval` callback; returns its timer id.
    fn set_interval(&self, callback: Global<Function>, delay_ms: f64) -> u32 {
        self.timers.borrow_mut().add(delay_ms, Some(delay_ms), callback)
    }

    /// Cancel a pending timer (`clearTimeout` / `clearInterval`).
    fn clear_timeout(&self, id: u32) {
        self.timers.borrow_mut().clear(id);
    }

    /// Remove and return the next-due timer (driven by the event loop).
    pub(crate) fn take_next_timer(&self) -> Option<DueTimer> {
        self.timers.borrow_mut().take_next()
    }

    /// Re-arm a repeating timer after it fires (keeps its id stable).
    pub(crate) fn rearm_timer(&self, id: u32, interval_ms: f64, callback: Global<Function>) {
        self.timers.borrow_mut().rearm(id, interval_ms, callback);
    }

    // --- Focus ---------------------------------------------------------------

    /// Focus an element (`element.focus()`): set `:focus` exclusively and update
    /// `document.activeElement`.
    fn focus(&self, handle: i32) {
        if let Some(node) = self.node(handle) {
            self.focus_node(node);
        }
    }

    /// Remove focus from an element if it currently has it (`element.blur()`).
    fn blur(&self, handle: i32) {
        let Some(node) = self.node(handle) else {
            return;
        };
        if self.focused.borrow().as_ref() == Some(&node) {
            self.focused.replace(None);
            self.styler.set_focus(node, false);
        }
    }

    /// The focused element's handle, or -1 (`document.activeElement`).
    fn active_element(&self) -> i32 {
        self.focused.borrow().map_or(-1, |node| node.0 as i32)
    }

    /// Move focus to the next/previous focusable element in tab order, wrapping
    /// around. Returns the newly-focused handle, or -1 if nothing is focusable.
    ///
    /// Tab order here is simply document order of focusable elements; positive
    /// `tabindex` priority ordering is not yet modeled.
    fn focus_next(&self, forward: bool) -> i32 {
        let focusables: Vec<NodeId> = (0..self.tree.nodes.count() as u32)
            .map(NodeId)
            .filter(|&node| self.is_focusable(node))
            .collect();
        if focusables.is_empty() {
            return -1;
        }
        let len = focusables.len();
        let current = *self.focused.borrow();
        let position = current.and_then(|node| focusables.iter().position(|&other| other == node));
        let next = match position {
            Some(index) if forward => (index + 1) % len,
            Some(index) => (index + len - 1) % len,
            None if forward => 0,
            None => len - 1,
        };
        let target = focusables[next];
        self.focus_node(target);
        target.0 as i32
    }

    /// Set `:focus` on `node`, clearing it from the previously-focused element.
    fn focus_node(&self, node: NodeId) {
        let previous = self.focused.replace(Some(node));
        if let Some(previous) = previous
            && previous != node
        {
            self.styler.set_focus(previous, false);
        }
        self.styler.set_focus(node, true);
    }

    /// Whether `node` participates in keyboard tab order: a connected element that
    /// is either naturally focusable or has a non-negative `tabindex`.
    fn is_focusable(&self, node: NodeId) -> bool {
        if !self.is_connected(node) {
            return false;
        }
        if let Some(tabindex) = self.tree.node_attribute(node, "tabindex") {
            return tabindex.trim().parse::<i32>().is_ok_and(|value| value >= 0);
        }
        matches!(self.tree.get_node(node),
            Some(NodeData::Element { tag, .. })
                if matches!(self.tree.interner.resolve(tag),
                    "a" | "button" | "input" | "select" | "textarea"))
    }
}
