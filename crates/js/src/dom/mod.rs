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
use rewrite_core::{DomBroadcast, NodeId, Subscriptions};
use rewrite_css::{Styler, matches_selector_list, parse_selector_list};
use rewrite_html::{DomTree, DomUpdate, NodeData};
use std::collections::HashMap;
use std::sync::Arc;
use timers::Timers;
use v8::{Function, Global};

/// Host state shared with every native DOM callback (via an `External` pointer).
pub struct DomBindings {
    tree: Arc<DomTree>,
    styler: Arc<Styler>,
    subscriptions: Arc<Subscriptions>,
    /// Pending `setTimeout` callbacks, drained by `JsEngine::run_event_loop`.
    /// `RefCell` because native callbacks hold only `&DomBindings` (the engine is
    /// single-threaded, so there is no cross-thread access to guard).
    timers: RefCell<Timers>,
}

impl DomBindings {
    /// Create bindings over a page's DOM tree, styler, and subscription bus.
    pub fn new(tree: Arc<DomTree>, styler: Arc<Styler>, subscriptions: Arc<Subscriptions>) -> Self {
        Self {
            tree,
            styler,
            subscriptions,
            timers: RefCell::new(Timers::default()),
        }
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
            if matches!(node, NodeData::Element { .. })
                && self
                    .tree
                    .node_attribute(NodeId(idx as u32), "id")
                    .is_some_and(|value| value.as_ref() == id)
            {
                return idx as i32;
            }
        }
        -1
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

    /// Schedule a `setTimeout` callback; returns its timer id.
    fn set_timeout(&self, callback: Global<Function>, delay_ms: f64) -> u32 {
        self.timers.borrow_mut().add(delay_ms, callback)
    }

    /// Cancel a pending timer.
    fn clear_timeout(&self, id: u32) {
        self.timers.borrow_mut().clear(id);
    }

    /// Remove and return the next-due timer callback (driven by the event loop).
    pub(crate) fn take_next_timer(&self) -> Option<Global<Function>> {
        self.timers.borrow_mut().take_next()
    }
}
