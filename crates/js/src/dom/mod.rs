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
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use timers::{DueTimer, Timers};
use url::Url;
use v8::{Function, Global, PromiseResolver};

/// A `fetch()` awaiting resolution by the event loop: the requested URL and the
/// promise resolver to settle once the body arrives.
pub(crate) struct PendingFetch {
    pub(crate) url: String,
    pub(crate) resolver: Global<PromiseResolver>,
}

/// A callback that resolves a node's border-box geometry `[x, y, width,
/// height]` (CSS px) from a live layout view, or `None` if it has no box. The
/// host installs one so `getBoundingClientRect()` returns real coordinates
/// instead of zeros — without the `js` crate depending on the renderer.
pub type RectQuery = Box<dyn Fn(NodeId) -> Option<[f32; 4]>>;

/// A callback resolving a node's *used* px value for a box-model CSS property
/// (identified by its kebab-case name, e.g. `"margin-top"`), or `None` when the
/// property has no box-model used value. Backs `getComputedStyle`'s resolved
/// view for layout properties without the `js` crate depending on the renderer.
pub type UsedValueQuery = Box<dyn Fn(NodeId, &str) -> Option<f32>>;

/// A `<script>` element connected to the document that must still execute,
/// drained by the event loop (which has the V8 scope needed to evaluate it).
/// Dynamically-injected scripts (`document.head.appendChild(scriptEl)`) are how
/// SPAs load their main bundle, so honoring these is what lets a client-rendered
/// app actually boot.
pub(crate) enum PendingScript {
    /// An inline script: its source text, ready to evaluate.
    Inline(String),
    /// An external script: an absolute URL to fetch, then evaluate. Carries the
    /// script element's `NodeId` so the engine can fire its `load`/`error` event
    /// after execution — webpack/rspack's `__webpack_require__.l` resolves the
    /// dynamic-chunk-load promise on `script.onload`, so without it every
    /// code-split `import()` (React lazy, route chunks) hangs forever.
    External { url: String, node: NodeId },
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
    /// The page's base URL, used to resolve relative `<script src>` / `fetch()`
    /// targets against the document the scripts run in.
    base: RefCell<Option<Url>>,
    /// Connected `<script>` elements awaiting execution, in document order.
    pending_scripts: RefCell<VecDeque<PendingScript>>,
    /// Optional live-layout geometry source backing `getBoundingClientRect`.
    rect_query: RefCell<Option<RectQuery>>,
    /// Optional used-value source backing `getComputedStyle` for box-model
    /// layout properties (margin/padding/border-width).
    used_value_query: RefCell<Option<UsedValueQuery>>,
    /// Monotonic count of content-affecting DOM mutations (node create/insert/
    /// remove, attribute/class/text writes). A quiescence watchdog reads this to
    /// tell "still building the page" from "spinning in JS with the DOM settled",
    /// so it can stop a runaway script as soon as the page goes quiet instead of
    /// waiting out the hard deadline. `Arc` so the watchdog thread can share it.
    activity: Arc<std::sync::atomic::AtomicU64>,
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
            base: RefCell::new(None),
            pending_scripts: RefCell::new(VecDeque::new()),
            rect_query: RefCell::new(None),
            used_value_query: RefCell::new(None),
            activity: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// A shared handle to the content-mutation counter (for a quiescence
    /// watchdog). Reads observe every [`Self::touch`] from the JS thread.
    pub(crate) fn activity_counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.activity.clone()
    }

    /// Record one content-affecting DOM mutation.
    fn touch(&self) {
        self.activity
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Apply any restyles queued during a JS task (see
    /// [`rewrite_css::Styler::flush_pending_restyles`]). Called at task
    /// boundaries (end of `eval` / event-loop turn) so an embedder reading layout
    /// after JS — without going through a measuring native callback — still sees
    /// current style. Coalescing still applies *within* a task.
    pub(crate) fn flush_styles(&self) {
        self.styler.flush_pending_restyles();
    }

    /// Set the page base URL used to resolve relative script / fetch targets.
    pub(crate) fn set_base(&self, base: Option<Url>) {
        *self.base.borrow_mut() = base;
    }

    /// Install the live-layout geometry source backing `getBoundingClientRect`.
    pub(crate) fn set_rect_query(&self, query: RectQuery) {
        *self.rect_query.borrow_mut() = Some(query);
    }

    /// Install the used-value source backing `getComputedStyle` layout props.
    pub(crate) fn set_used_value_query(&self, query: UsedValueQuery) {
        *self.used_value_query.borrow_mut() = Some(query);
    }

    /// Resolve `handle`'s border-box `[x, y, width, height]` via the installed
    /// geometry source, formatted as a space-joined string for the JS side
    /// (empty when no source is installed or the node has no box).
    fn rect(&self, handle: i32) -> String {
        let Some(node) = self.node_any(handle) else {
            return String::new();
        };
        // Apply any queued re-cascades before measuring, so geometry reflects the
        // latest style (coalesced restyle — see `Styler::flush_pending_restyles`).
        self.styler.flush_pending_restyles();
        let borrow = self.rect_query.borrow();
        let Some(query) = borrow.as_ref() else {
            return String::new();
        };
        match query(node) {
            Some([x, y, w, h]) => format!("{x} {y} {w} {h}"),
            None => String::new(),
        }
    }

    /// Resolve `url` against the page base, returning an absolute URL string.
    /// Absolute inputs pass through unchanged; relative inputs join the base
    /// (and are dropped — `None` — if there is no base to resolve against).
    fn resolve_url(&self, url: &str) -> Option<String> {
        if let Ok(absolute) = Url::parse(url) {
            return Some(absolute.into());
        }
        self.base
            .borrow()
            .as_ref()
            .and_then(|base| base.join(url).ok())
            .map(Into::into)
    }

    /// Queue a `fetch()` to be performed by the event loop, resolving relative
    /// URLs against the page base first.
    fn queue_fetch(&self, url: String, resolver: Global<PromiseResolver>) {
        let url = self.resolve_url(&url).unwrap_or(url);
        self.fetches
            .borrow_mut()
            .push(PendingFetch { url, resolver });
    }

    /// Take one pending fetch to perform (driven by the event loop).
    pub(crate) fn take_fetch(&self) -> Option<PendingFetch> {
        self.fetches.borrow_mut().pop()
    }

    /// Take the next script awaiting execution, in document order (FIFO).
    pub(crate) fn take_script(&self) -> Option<PendingScript> {
        self.pending_scripts.borrow_mut().pop_front()
    }

    /// If `node` is a connected `<script>` element, enqueue it for execution:
    /// an external `src` becomes a fetch-then-eval, an inline body an eval. The
    /// `type` must be absent or a JS MIME (module/`text/javascript`/blank);
    /// data blocks (`application/json`, `text/template`, …) are ignored, as in a
    /// real browser.
    fn maybe_enqueue_script(&self, node: NodeId) {
        if !self.is_element_named(node, "script") || !self.is_connected(node) {
            return;
        }
        if let Some(kind) = self.tree.node_attribute(node, "type") {
            let kind = kind.trim().to_ascii_lowercase();
            let executable = kind.is_empty()
                || kind == "module"
                || kind == "text/javascript"
                || kind == "application/javascript"
                || kind == "text/ecmascript"
                || kind == "application/ecmascript";
            if !executable {
                return;
            }
        }
        if let Some(src) = self.tree.node_attribute(node, "src") {
            if let Some(url) = self.resolve_url(src.trim()) {
                self.pending_scripts
                    .borrow_mut()
                    .push_back(PendingScript::External { url, node });
            }
            return;
        }
        let mut text = String::new();
        self.collect_text(node, &mut text);
        if !text.trim().is_empty() {
            self.pending_scripts
                .borrow_mut()
                .push_back(PendingScript::Inline(text));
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
        let mut guard = self.tree.nodes.count() + 1;
        while let Some(current) = cursor {
            if current == NodeId::ROOT {
                return true;
            }
            if guard == 0 {
                break;
            }
            guard -= 1;
            cursor = self.tree.parent(current);
        }
        false
    }

    /// Whether to cascade `node` now. Normally a node is styled only once it is
    /// connected (detached subtrees are styled in one pass when their ancestor
    /// attaches — see [`Styler::register_node`]). `VALOR_EAGER_STYLE` forces the
    /// old eager behavior (style at every create/mutation) for A/B measurement.
    fn should_restyle(&self, node: NodeId) -> bool {
        self.eager_style() || self.is_connected(node)
    }

    /// Cached `VALOR_EAGER_STYLE` env check (diagnostic A/B toggle).
    fn eager_style(&self) -> bool {
        use std::sync::OnceLock;
        static EAGER: OnceLock<bool> = OnceLock::new();
        *EAGER.get_or_init(|| std::env::var_os("VALOR_EAGER_STYLE").is_some())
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
        let mut guard = self.tree.nodes.count() + 1;
        while let Some(parent) = current {
            chain.push(parent.0);
            if guard == 0 {
                break;
            }
            guard -= 1;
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
        // Index the node but defer its cascade: a detached node's match is
        // redone (with ancestor context) by the restyle when its subtree
        // connects, so matching now would be thrown away. See
        // `Styler::register_node`.
        if self.eager_style() {
            self.styler.style_node(node);
        } else {
            self.styler.register_node(node);
        }
        self.touch();
        node.0 as i32
    }

    /// Create a detached text node; returns its node handle.
    fn create_text_node(&self, text: &str) -> i32 {
        let node = self
            .tree
            .apply_update(DomUpdate::CreateNode(NodeData::Text(text.into())));
        self.touch();
        node.0 as i32
    }

    /// Create a detached comment node; returns its node handle. Frameworks use
    /// comments as placeholder/anchor nodes (Suspense, fragment boundaries) and
    /// navigate around them, so they must be real nodes in the tree.
    fn create_comment(&self, text: &str) -> i32 {
        let node = self
            .tree
            .apply_update(DomUpdate::CreateNode(NodeData::Comment(text.into())));
        self.touch();
        node.0 as i32
    }

    /// Append `child` (any node) to `parent` (an element) as its DOM-last child;
    /// equivalent to `insertBefore(child, null)`.
    fn append_child(&self, parent: i32, child: i32) {
        self.insert_before(parent, child, -1);
    }

    /// Insert `child` immediately before `reference` (a child of `parent`), or
    /// append when `reference` is -1. Handles moves (an already-parented child is
    /// unlinked first), re-cascades the subtree, broadcasts the structural change
    /// so layout revalidates, and — if `child` is a `<script>` — enqueues it for
    /// execution.
    fn insert_before(&self, parent: i32, child: i32, reference: i32) {
        let (Some(parent), Some(child)) = (self.node(parent), self.node_any(child)) else {
            return;
        };
        let reference = self.node_any(reference).filter(|&r| r != child);
        let old_parent = self.tree.insert_before(parent, child, reference);
        // Re-match ancestor-dependent (combinator) selectors over the moved
        // subtree, not just the node, so descendants pick up new context — but
        // only once it is actually connected to the document. A subtree built
        // detached (the common framework pattern) is styled in one pass when an
        // ancestor finally attaches, so styling each intermediate insert would
        // just be redone. See `Styler::register_node`.
        if self.should_restyle(child) {
            self.styler.queue_restyle(child);
        }
        match old_parent {
            Some(old_parent) if old_parent != parent => {
                self.subscriptions.notify_dom(DomBroadcast::MoveNode {
                    node: child,
                    old_parent,
                    new_parent: parent,
                });
            }
            _ => {
                self.subscriptions.notify_dom(DomBroadcast::CreateNode {
                    node: child,
                    parent,
                });
            }
        }
        self.touch();
        self.maybe_enqueue_script(child);
    }

    /// Remove `child` from `parent` (`removeChild` / `node.remove()`); broadcasts
    /// the removal so layout drops the subtree.
    fn remove_child(&self, parent: i32, child: i32) {
        let (Some(parent), Some(child)) = (self.node(parent), self.node_any(child)) else {
            return;
        };
        if self.tree.remove_child(parent, child) {
            self.subscriptions.notify_dom(DomBroadcast::RemoveNode {
                node: child,
                parent,
            });
            self.touch();
        }
    }

    /// Remove `node` from whatever parent it is attached to (`node.remove()`).
    fn remove(&self, handle: i32) {
        let Some(node) = self.node_any(handle) else {
            return;
        };
        if let Some(parent) = self.tree.parent(node) {
            self.remove_child(parent.0 as i32, handle);
        }
    }

    /// Replace `old_child` with `new_child` under `parent` (`replaceChild`).
    fn replace_child(&self, parent: i32, new_child: i32, old_child: i32) {
        let (Some(parent_id), Some(_new_id), Some(old_id)) = (
            self.node(parent),
            self.node_any(new_child),
            self.node_any(old_child),
        ) else {
            return;
        };
        if self.tree.parent(old_id) != Some(parent_id) {
            return;
        }
        self.insert_before(parent, new_child, old_child);
        self.remove_child(parent, old_child);
    }

    // --- Navigation ----------------------------------------------------------

    /// `parentNode`: the effective parent handle, or -1.
    fn parent_node(&self, handle: i32) -> i32 {
        self.node_any(handle)
            .and_then(|node| self.tree.parent(node))
            .map_or(-1, |parent| parent.0 as i32)
    }

    /// Children of `node` in DOM order, space-joined. `elements_only` restricts
    /// to element children (`children` vs `childNodes`).
    fn child_handles(&self, handle: i32, elements_only: bool) -> String {
        let Some(node) = self.node_any(handle) else {
            return String::new();
        };
        let mut kids: Vec<NodeId> = self.tree.children(node).collect();
        kids.reverse(); // children() yields reverse-DOM order
        kids.into_iter()
            .filter(|&kid| {
                !elements_only || matches!(self.tree.get_node(kid), Some(NodeData::Element { .. }))
            })
            .map(|kid| kid.0.to_string())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// First/last child handle (`elements_only` selects `firstElementChild` etc.).
    fn edge_child(&self, handle: i32, first: bool, elements_only: bool) -> i32 {
        let list = self.child_handles(handle, elements_only);
        let mut ids = list.split_whitespace();
        let chosen = if first { ids.next() } else { ids.last() };
        chosen.and_then(|id| id.parse::<i32>().ok()).unwrap_or(-1)
    }

    /// DOM-next or DOM-previous sibling handle (`elements_only` selects the
    /// `*ElementSibling` variants), or -1. Routes through the tree's
    /// allocation-free O(siblings) navigation (frameworks walk siblings per
    /// child during reconciliation, so this must not allocate per call).
    fn sibling(&self, handle: i32, next: bool, elements_only: bool) -> i32 {
        let Some(node) = self.node_any(handle) else {
            return -1;
        };
        let result = match (next, elements_only) {
            (true, false) => self.tree.next_sibling_dom(node),
            (true, true) => self.tree.next_element_sibling(node),
            (false, false) => self.tree.prev_sibling_dom(node),
            (false, true) => self.tree.prev_element_sibling(node),
        };
        result.map_or(-1, |id| id.0 as i32)
    }

    /// `node.contains(other)`: whether `other` is `node` or a descendant.
    fn contains(&self, handle: i32, other: i32) -> bool {
        let (Some(node), Some(other)) = (self.node_any(handle), self.node_any(other)) else {
            return false;
        };
        let mut cursor = Some(other);
        let mut guard = self.tree.nodes.count() + 1;
        while let Some(current) = cursor {
            if current == node {
                return true;
            }
            if guard == 0 {
                break;
            }
            guard -= 1;
            cursor = self.tree.parent(current);
        }
        false
    }

    /// `element.matches(selector)`.
    fn matches(&self, handle: i32, selector: &str) -> bool {
        let Some(node) = self.node(handle) else {
            return false;
        };
        let Some(list) = parse_selector_list(selector) else {
            return false;
        };
        matches_selector_list(&self.tree, node, &list)
    }

    /// `element.closest(selector)`: nearest self-or-ancestor element matching
    /// `selector`, or -1.
    fn closest(&self, handle: i32, selector: &str) -> i32 {
        let Some(node) = self.node(handle) else {
            return -1;
        };
        let Some(list) = parse_selector_list(selector) else {
            return -1;
        };
        let mut cursor = Some(node);
        let mut guard = self.tree.nodes.count() + 1;
        while let Some(current) = cursor {
            if matches!(self.tree.get_node(current), Some(NodeData::Element { .. }))
                && matches_selector_list(&self.tree, current, &list)
            {
                return current.0 as i32;
            }
            if guard == 0 {
                break;
            }
            guard -= 1;
            cursor = self.tree.parent(current);
        }
        -1
    }

    /// `node.nodeType`: 1 element, 3 text, 8 comment, 9 document, 0 unknown.
    fn node_type(&self, handle: i32) -> i32 {
        match self
            .node_any(handle)
            .and_then(|node| self.tree.get_node(node))
        {
            Some(NodeData::Element { .. }) => 1,
            Some(NodeData::Text(_)) => 3,
            Some(NodeData::Comment(_)) => 8,
            Some(NodeData::Document) => 9,
            None => 0,
        }
    }

    /// `node.nodeName`: uppercase tag for elements, `#text`/`#comment`/
    /// `#document` for the others.
    fn node_name(&self, handle: i32) -> String {
        match self
            .node_any(handle)
            .and_then(|node| self.tree.get_node(node))
        {
            Some(NodeData::Element { tag, .. }) => self.tree.interner.resolve(tag).to_uppercase(),
            Some(NodeData::Text(_)) => "#text".to_owned(),
            Some(NodeData::Comment(_)) => "#comment".to_owned(),
            Some(NodeData::Document) => "#document".to_owned(),
            None => String::new(),
        }
    }

    /// `characterData.data` / text-node `nodeValue`: the raw text of a text or
    /// comment node ("" for elements).
    fn node_value(&self, handle: i32) -> String {
        match self
            .node_any(handle)
            .and_then(|node| self.tree.get_node(node))
        {
            Some(NodeData::Text(text)) | Some(NodeData::Comment(text)) => text.to_string(),
            _ => String::new(),
        }
    }

    // --- Attribute extras ----------------------------------------------------

    /// `element.hasAttribute(name)`.
    fn has_attr(&self, handle: i32, name: &str) -> bool {
        self.node(handle)
            .and_then(|node| self.tree.node_attribute(node, name))
            .is_some()
    }

    /// `element.removeAttribute(name)`: model removal as setting the override to
    /// empty (the overlay shadows the parsed value), then re-cascade.
    fn remove_attr(&self, handle: i32, name: &str) {
        if let Some(node) = self.node(handle) {
            self.tree.set_attribute(node, name, "");
            self.touch();
            // Skip the restyle if no selector references this attribute — the
            // write can't change any match (see `Styler::attribute_affects_style`).
            if self.styler.attribute_affects_style(name) && self.should_restyle(node) {
                self.styler.queue_restyle(node);
            }
        }
    }

    /// Space-joined attribute names present on `element` (drives `attributes`
    /// and `dataset` enumeration). Parsed attributes plus any post-parse
    /// overrides, de-duplicated, skipping overrides cleared to "".
    fn attr_names(&self, handle: i32) -> String {
        let Some(node) = self.node(handle) else {
            return String::new();
        };
        self.tree.attribute_names(node).join(" ")
    }

    /// `node.cloneNode(deep)`: deep- or shallow-copy `node`, returning a detached
    /// clone's handle (-1 on failure).
    fn clone_node(&self, handle: i32, deep: bool) -> i32 {
        self.node_any(handle)
            .and_then(|node| self.clone_subtree(node, deep))
            .map_or(-1, |node| node.0 as i32)
    }

    /// Recursively copy `node` (its data + attribute overrides), optionally its
    /// descendants, into fresh detached nodes. Returns the clone's id.
    fn clone_subtree(&self, node: NodeId, deep: bool) -> Option<NodeId> {
        let data = match self.tree.get_node(node)? {
            NodeData::Element { tag, attributes } => NodeData::Element {
                tag: *tag,
                attributes: attributes.clone(),
            },
            NodeData::Text(text) => NodeData::Text(text.clone()),
            NodeData::Comment(text) => NodeData::Comment(text.clone()),
            NodeData::Document => return None,
        };
        let clone = self.tree.apply_update(DomUpdate::CreateNode(data));
        // Carry over post-parse attribute overrides (setAttribute/className).
        if let Some(NodeData::Element { attributes, .. }) = self.tree.get_node(node) {
            let names: Vec<String> = attributes
                .keys()
                .map(|key| self.tree.interner.resolve(key).to_owned())
                .collect();
            for name in names {
                if let Some(value) = self.tree.node_attribute(node, &name) {
                    self.tree.set_attribute(clone, &name, &value);
                }
            }
        }
        self.styler.style_node(clone);
        if deep {
            let mut kids: Vec<NodeId> = self.tree.children(node).collect();
            kids.reverse(); // DOM order
            for kid in kids {
                if let Some(child_clone) = self.clone_subtree(kid, true) {
                    self.tree.apply_update(DomUpdate::AppendChild {
                        parent: clone,
                        child: child_clone,
                    });
                }
            }
        }
        Some(clone)
    }

    /// Replace a node's children with a single text node (`textContent = …`).
    fn set_text_content(&self, handle: i32, text: &str) {
        let Some(node) = self.node(handle) else {
            return;
        };
        for child in self.tree.children(node).collect::<Vec<_>>() {
            self.tree.remove_node(child);
            self.subscriptions.notify_dom(DomBroadcast::RemoveNode {
                node: child,
                parent: node,
            });
        }
        let text_node = self
            .tree
            .apply_update(DomUpdate::CreateNode(NodeData::Text(text.into())));
        self.tree.apply_update(DomUpdate::AppendChild {
            parent: node,
            child: text_node,
        });
        self.subscriptions.notify_dom(DomBroadcast::CreateNode {
            node: text_node,
            parent: node,
        });
        self.touch();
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
            self.subscriptions.notify_dom(DomBroadcast::RemoveNode {
                node: child,
                parent: target,
            });
        }

        // Parse the fragment; newly-created nodes occupy [start, end).
        let start = self.tree.nodes.count() as u32;
        {
            let tree = self.tree.clone();
            let mut parser = HtmlParser::new(
                move |update| tree.apply_update(update),
                self.tree.interner.clone(),
            );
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
        // One cascade over the new subtree — and only if it is connected (a
        // detached target is styled when its ancestor attaches). `announce_subtree`
        // only registered the nodes, so this is their single match pass.
        if self.should_restyle(target) {
            self.styler.queue_restyle(target);
        }
        self.touch();
    }

    /// Serialize a node to HTML (`innerHTML`/`outerHTML` getter). `outer`
    /// includes the node's own tag; otherwise only its children are serialized.
    fn serialize(&self, handle: i32, outer: bool) -> String {
        let mut out = String::new();
        if let Some(node) = self.node_any(handle) {
            if outer {
                self.serialize_node(node, &mut out);
            } else {
                let mut kids: Vec<NodeId> = self.tree.children(node).collect();
                kids.reverse(); // DOM order
                for kid in kids {
                    self.serialize_node(kid, &mut out);
                }
            }
        }
        out
    }

    /// Append the HTML serialization of `node` (and its subtree) to `out`.
    fn serialize_node(&self, node: NodeId, out: &mut String) {
        match self.tree.get_node(node) {
            Some(NodeData::Element { tag, .. }) => {
                let name = self.tree.interner.resolve(tag).to_owned();
                out.push('<');
                out.push_str(&name);
                for attr_name in self.tree.attribute_names(node) {
                    if let Some(value) = self.tree.node_attribute(node, &attr_name) {
                        out.push(' ');
                        out.push_str(&attr_name);
                        out.push_str("=\"");
                        escape_into(&value, true, out);
                        out.push('"');
                    }
                }
                out.push('>');
                // Void elements have no closing tag or children.
                if is_void_element(&name) {
                    return;
                }
                let mut kids: Vec<NodeId> = self.tree.children(node).collect();
                kids.reverse();
                for kid in kids {
                    self.serialize_node(kid, out);
                }
                out.push_str("</");
                out.push_str(&name);
                out.push('>');
            }
            Some(NodeData::Text(text)) => escape_into(text, false, out),
            Some(NodeData::Comment(text)) => {
                out.push_str("<!--");
                out.push_str(text);
                out.push_str("-->");
            }
            Some(NodeData::Document) | None => {}
        }
    }

    /// Whether `node` is an element whose (lowercased) tag equals `name`.
    fn is_element_named(&self, node: NodeId, name: &str) -> bool {
        matches!(self.tree.get_node(node),
            Some(NodeData::Element { tag, .. }) if self.tree.interner.resolve(tag) == name)
    }

    /// Style every node in a freshly-attached subtree and broadcast each as a
    /// `CreateNode` so layout builds it (parents before children, DOM order).
    fn announce_subtree(&self, node: NodeId, parent: NodeId) {
        // Register (index) only; the caller runs one `restyle_subtree` over the
        // whole attached subtree, which is the actual match pass.
        if self.eager_style() {
            self.styler.style_node(node);
        } else {
            self.styler.register_node(node);
        }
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
            self.touch();
        }
    }

    /// Set an attribute and re-cascade the subtree (only if connected — a
    /// detached node is styled when its ancestor attaches).
    fn set_attr(&self, handle: i32, name: &str, value: &str) {
        if let Some(node) = self.node(handle) {
            self.tree.set_attribute(node, name, value);
            self.touch();
            // Skip the restyle if no selector references this attribute — the
            // write can't change any match (see `Styler::attribute_affects_style`).
            if self.styler.attribute_affects_style(name) && self.should_restyle(node) {
                self.styler.queue_restyle(node);
            }
        }
    }

    /// Read an attribute (empty string when absent).
    fn get_attr(&self, handle: i32, name: &str) -> String {
        self.node(handle)
            .and_then(|node| self.tree.node_attribute(node, name))
            .map(|value| value.into_string())
            .unwrap_or_default()
    }

    /// Replace the class list and re-cascade the subtree (only if connected — a
    /// detached node is styled when its ancestor attaches).
    fn set_class(&self, handle: i32, class_list: &str) {
        if let Some(node) = self.node(handle) {
            // Diff old vs new class tokens: a change only needs to re-cascade the
            // node's descendants if a class that was *added or removed* gates a
            // related element via a combinator (see
            // `Styler::class_change_affects_descendants`). A component toggling a
            // state class its own rules key on — the common case — then restyles
            // just the one node instead of its whole subtree.
            let old = self
                .tree
                .node_attribute(node, "class")
                .map(|value| value.into_string())
                .unwrap_or_default();
            self.tree.set_class(node, class_list);
            self.touch();
            if self.should_restyle(node) {
                let changed = symmetric_class_diff(&old, class_list);
                let changed_refs: Vec<&str> = changed.iter().map(String::as_str).collect();
                if self.styler.class_change_affects_descendants(&changed_refs) {
                    self.styler.queue_restyle(node);
                } else {
                    self.styler.queue_restyle_self(node);
                }
            }
        }
    }

    /// Read the class list (empty string when absent).
    fn get_class(&self, handle: i32) -> String {
        self.get_attr(handle, "class")
    }

    /// `getComputedStyle(el)[name]` / `.getPropertyValue(name)`: the node's
    /// cascaded computed value for the CSS property `name` (kebab-case), or "".
    fn computed_style(&self, handle: i32, name: &str) -> String {
        // Flush queued re-cascades so `getComputedStyle` reflects the latest
        // style (coalesced restyle — see `Styler::flush_pending_restyles`).
        self.styler.flush_pending_restyles();
        let Some(node) = self.node(handle) else {
            return String::new();
        };
        // Resolved-value serialization: for layout (box-model / size / offset)
        // properties, `getComputedStyle` must return the *used* px value (e.g.
        // "200px"), not the specified cascaded value (e.g. "100%" / "auto").
        // Non-layout props keep their cascaded value.
        if let Some(px) = self.used_layout_value(node, name) {
            return format_px(px);
        }
        self.styler
            .computed_property_css(node, name)
            .unwrap_or_default()
    }

    /// Resolve `name` to a used px value if it is a resolved-value layout
    /// property, else `None` (caller falls back to the cascaded value).
    ///
    /// * `width`/`height` and the box metrics come from the border-box rect
    ///   (content box = border box minus padding+border), matching what layout
    ///   committed.
    /// * `top`/`left` map to the border-box offset; `right`/`bottom` are derived
    ///   from the offset plus size (the used inset, not the cascaded one).
    /// * `margin-*`, `padding-*`, `border-*-width` resolve through the layout
    ///   resolver's per-side used values.
    fn used_layout_value(&self, node: NodeId, name: &str) -> Option<f32> {
        // Per-side box-model props resolve via the layout used-value query.
        let is_box_side = matches!(
            name,
            "margin-top"
                | "margin-right"
                | "margin-bottom"
                | "margin-left"
                | "padding-top"
                | "padding-right"
                | "padding-bottom"
                | "padding-left"
                | "border-top-width"
                | "border-right-width"
                | "border-bottom-width"
                | "border-left-width"
        );
        if is_box_side {
            let borrow = self.used_value_query.borrow();
            let query = borrow.as_ref()?;
            return query(node, name);
        }

        // Size / offset props come from the committed border-box rect.
        match name {
            "width" | "height" | "top" | "left" | "right" | "bottom" => {
                let borrow = self.rect_query.borrow();
                let query = borrow.as_ref()?;
                let [x, y, w, h] = query(node)?;
                Some(match name {
                    "width" => w,
                    "height" => h,
                    "top" => y,
                    "left" => x,
                    "right" => x + w,
                    "bottom" => y + h,
                    _ => unreachable!(),
                })
            }
            _ => None,
        }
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
        self.timers
            .borrow_mut()
            .add(delay_ms, Some(delay_ms), callback)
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

/// Format a used px length the way `getComputedStyle` serializes it: a decimal
/// with no trailing zeros, suffixed with `px` (e.g. `200px`, `12.5px`). Chrome
/// rounds resolved values to a fixed precision; we trim to avoid float noise.
/// The class tokens that differ between `old` and `new` (added or removed),
/// whitespace-split. Order/duplicates don't matter for the descendant-affect
/// check, so this is a simple set-symmetric-difference over the two token lists.
/// Small (class lists are short), so linear membership tests are fine.
fn symmetric_class_diff(old: &str, new: &str) -> Vec<String> {
    let old_tokens: Vec<&str> = old.split_whitespace().collect();
    let new_tokens: Vec<&str> = new.split_whitespace().collect();
    let mut out = Vec::new();
    for t in &new_tokens {
        if !old_tokens.contains(t) && !out.iter().any(|s: &String| s == t) {
            out.push((*t).to_owned());
        }
    }
    for t in &old_tokens {
        if !new_tokens.contains(t) && !out.iter().any(|s: &String| s == t) {
            out.push((*t).to_owned());
        }
    }
    out
}

fn format_px(value: f32) -> String {
    // Round to hundredths to suppress subpixel float noise, then trim zeros.
    let rounded = (f64::from(value) * 100.0).round() / 100.0;
    let mut text = format!("{rounded}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    text.push_str("px");
    text
}

/// Whether `tag` is a void (self-closing) HTML element — no closing tag or
/// children when serialized.
fn is_void_element(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

/// Append `text` to `out`, escaping the HTML-significant characters. In
/// attribute context (`attr`), `"` is escaped; in text context, `<`/`>` are.
fn escape_into(text: &str, attr: bool, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' if !attr => out.push_str("&lt;"),
            '>' if !attr => out.push_str("&gt;"),
            '"' if attr => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}
